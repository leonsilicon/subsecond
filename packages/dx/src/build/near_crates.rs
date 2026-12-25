//! The crates a compile loads, together in one folder with a short path.
//!
//! rustc loads the metadata of every crate below the one it compiles, for a crate near the top more than a thousand
//! files, and asks the system for the real path of each: one lookup for every folder on the way. Cargo keeps each crate
//! in a folder of its own, about ten deep. That is a fifth of such a compile, and most of it while other builds keep the
//! disk busy. Hard links in one folder are the same files a few lookups away. A build on another disk than that folder
//! can't be linked to, so its crates are copied once.

use crate::RustcArgs;
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

pub(crate) struct NearCrates {
    folder: PathBuf,
    /// Cargo's folders whose crates are here.
    of: HashSet<PathBuf>,
}

impl NearCrates {
    /// Links what the compiles of `crates` load into `folder`, which it empties first.
    pub(crate) fn gather<'a>(
        folder: PathBuf,
        crates: impl Iterator<Item = &'a RustcArgs>,
    ) -> Result<Self> {
        let (mut of, mut files) = (HashSet::new(), HashSet::new());
        for args in crates {
            for (flag, value) in args.args.iter().zip(args.args.iter().skip(1)) {
                match flag.as_str() {
                    "-L" => of.extend(value.strip_prefix("dependency=").map(PathBuf::from)),
                    "--extern" => {
                        files.extend(extern_file(value).map(|(_, file)| file.to_path_buf()))
                    }
                    _ => {}
                }
            }
        }
        of.retain(|dir| dir.is_dir());
        files.retain(|file| file.parent().is_some_and(|dir| of.contains(dir)) && file.exists());
        for dir in &of {
            files.extend(loaded_from(dir)?);
        }

        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder)?;
        // Where two crates have one name, every compile looks where cargo said.
        files.par_iter().try_for_each(|file| {
            let near = folder.join(file.file_name().unwrap());
            anyhow::ensure!(!near.exists(), "Two crates are called {near:?}");
            link_or_copy(file, &near)
        })?;
        Ok(Self { folder, of })
    }

    pub(crate) fn files(&self) -> Vec<PathBuf> {
        super::files_in(&self.folder, 0)
    }

    /// Links a crate's files again, after a compile replaced them in cargo's folder.
    pub(crate) fn renew(&self, dir: &Path) -> Result<()> {
        if !self.of.contains(dir) {
            return Ok(());
        }
        let mut files = loaded_from(dir)?;
        for entry in std::fs::read_dir(dir)?.flatten() {
            if self.folder.join(entry.file_name()).exists() {
                files.insert(entry.path());
            }
        }
        for file in files {
            let link = self.folder.join(file.file_name().unwrap());
            let _ = std::fs::remove_file(&link);
            link_or_copy(&file, &link)?;
        }
        Ok(())
    }

    /// A compile's arguments, with everything that is here loaded from here.
    pub(crate) fn redirect(&self, args: Vec<String>) -> Vec<String> {
        let mut out = Vec::with_capacity(args.len());
        let mut args = args.into_iter().peekable();
        while let Some(arg) = args.next() {
            let value = args.peek().map(String::as_str).unwrap_or_default();
            if arg == "-L" {
                let dir = value.strip_prefix("dependency=").map(Path::new);
                if dir.is_some_and(|dir| self.of.contains(dir)) {
                    args.next();
                    continue;
                }
            }
            if arg == "--extern"
                && let Some((name, file)) = extern_file(value)
                && file.parent().is_some_and(|dir| self.of.contains(dir))
            {
                let link = self.folder.join(file.file_name().unwrap());
                if link.exists() {
                    out.extend([arg, format!("{name}={}", link.display())]);
                    args.next();
                    continue;
                }
            }
            out.push(arg);
        }
        out.extend(["-L".into(), format!("dependency={}", self.folder.display())]);
        out
    }
}

fn link_or_copy(file: &Path, near: &Path) -> Result<()> {
    if std::fs::hard_link(file, near).is_err() {
        std::fs::copy(file, near).with_context(|| format!("Failed to copy {file:?}"))?;
    }
    Ok(())
}

/// `[options:]name=path`, split at the path.
fn extern_file(value: &str) -> Option<(&str, &Path)> {
    let (name, path) = value.split_once('=')?;
    Some((name, Path::new(path)))
}

/// What rustc reads of the crates in a folder: the metadata, or the whole library where there is none beside it, and macros.
fn loaded_from(dir: &Path) -> Result<HashSet<PathBuf>> {
    let mut files = HashSet::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let loaded = match path.extension().and_then(|it| it.to_str()) {
            Some("rmeta" | "so" | "dylib" | "dll") => true,
            Some("rlib") => !path.with_extension("rmeta").exists(),
            _ => false,
        };
        if loaded {
            files.insert(path);
        }
    }
    Ok(files)
}

/// Where the crates of a build go. The same for every run of it, so that nothing is left behind.
pub(crate) fn near_folder(build: &Path) -> PathBuf {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    build.hash(&mut hasher);
    // macOS's own temporary folder is deep, and `/tmp` is a link there.
    let short = [Path::new("/private/tmp"), Path::new("/tmp")];
    let root = short.into_iter().find(|it| it.is_dir());
    root.map_or_else(std::env::temp_dir, Path::to_path_buf)
        .join(format!("dx-{:016x}", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|it| it.to_string()).collect()
    }

    #[test]
    fn a_compile_loads_its_crates_from_one_folder() {
        let root = std::env::temp_dir().join(format!("dx-near-crates-{}", std::process::id()));
        let (a, b, near) = (root.join("a/out"), root.join("b/out"), root.join("near"));
        write(&a.join("liba-1.rmeta"), "a");
        write(&a.join("liba-1.rlib"), "code");
        write(&b.join("libb-2.rlib"), "b");
        let dirs = [&a, &b].map(|dir| format!("dependency={}", dir.display()));
        let args = strings(&[
            "-L",
            &dirs[0],
            "-L",
            &dirs[1],
            "-L",
            "native=/lib",
            "--extern",
            &format!("a={}", a.join("liba-1.rmeta").display()),
            "--extern",
            &format!("priv:a={}", a.join("liba-1.rlib").display()),
            "--extern",
            "core",
        ]);
        let captured = RustcArgs {
            args: args.clone(),
            ..Default::default()
        };
        let crates = NearCrates::gather(near.clone(), [&captured].into_iter()).unwrap();
        let expected = strings(&[
            "-L",
            "native=/lib",
            "--extern",
            &format!("a={}", near.join("liba-1.rmeta").display()),
            "--extern",
            &format!("priv:a={}", near.join("liba-1.rlib").display()),
            "--extern",
            "core",
            "-L",
            &format!("dependency={}", near.display()),
        ]);
        assert_eq!(crates.redirect(args), expected);
        assert_eq!(std::fs::read(near.join("libb-2.rlib")).unwrap(), b"b");

        // rustc puts a new file where the old one was, which the link doesn't follow by itself.
        std::fs::remove_file(a.join("liba-1.rmeta")).unwrap();
        write(&a.join("liba-1.rmeta"), "newer");
        crates.renew(&a).unwrap();
        assert_eq!(std::fs::read(near.join("liba-1.rmeta")).unwrap(), b"newer");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
