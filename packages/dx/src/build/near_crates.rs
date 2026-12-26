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
    /// Whether they are on another disk.
    apart: bool,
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
        let apart = files
            .iter()
            .next()
            .is_some_and(|file| !same_disk(file, &folder));
        // Where two crates have one name, every compile looks where cargo said.
        files.par_iter().try_for_each(|file| {
            let near = folder.join(file.file_name().unwrap());
            anyhow::ensure!(!near.exists(), "Two crates are called {near:?}");
            link_or_copy(file, &near)
        })?;
        Ok(Self { folder, of, apart })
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

    /// Where a compile keeps what the next one of its crate reuses. rustc writes it anew each time, so it goes to this disk too.
    fn incremental(&self, name: &str, cargos: &Path) -> Option<PathBuf> {
        if !self.apart {
            return None;
        }
        let kept = self.folder.join("incremental");
        for from in own_incremental(name, cargos) {
            let to = kept.join(from.file_name()?);
            if !to.exists() {
                copy_folder(&from, &to).ok()?;
            }
        }
        Some(kept)
    }

    /// A compile's arguments, with everything that is here loaded from here.
    pub(crate) fn redirect(&self, args: Vec<String>) -> Vec<String> {
        let mut out = Vec::with_capacity(args.len());
        let name = crate_name(&args).map(String::from);
        let mut args = args.into_iter().peekable();
        while let Some(mut arg) = args.next() {
            if let (Some(at), Some(name)) = (arg.find(INCREMENTAL), &name) {
                let (flag, dir) = arg.split_at(at + INCREMENTAL.len());
                if let Some(near) = self.incremental(name, Path::new(dir)) {
                    arg = format!("{flag}{}", near.display());
                }
            }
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

const INCREMENTAL: &str = "incremental=";

fn crate_name(args: &[String]) -> Option<&str> {
    let flag = args.iter().position(|arg| arg == "--crate-name")?;
    args.get(flag + 1).map(String::as_str)
}

/// The folders that rustc keeps for a crate, one for each way it is compiled.
fn own_incremental(name: &str, all: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(all).into_iter().flatten().flatten();
    let own = |it: &std::fs::DirEntry| {
        let folder = it.file_name();
        let of = folder.to_str().and_then(|it| it.rsplit_once('-'));
        of.is_some_and(|(of, _)| of == name)
    };
    entries.filter(own).map(|it| it.path()).collect()
}

/// What the last compile of a crate left for the next one.
pub(crate) fn incremental_files(near: Option<&NearCrates>, args: &RustcArgs) -> Vec<PathBuf> {
    let dir = args.args.iter().find_map(|arg| arg.split_once(INCREMENTAL));
    let (Some((_, dir)), Some(name)) = (dir, crate_name(&args.args)) else {
        return vec![];
    };
    let near = near.and_then(|near| near.incremental(name, Path::new(dir)));
    let dir = near.as_deref().unwrap_or(Path::new(dir));
    let own = own_incremental(name, dir).into_iter();
    own.flat_map(|it| super::files_in(&it, 1)).collect()
}

fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)?.flatten() {
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        match from.is_dir() {
            true => copy_folder(&from, &to)?,
            false => std::fs::copy(&from, &to).map(|_| ())?,
        }
    }
    Ok(())
}

#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let disk = |path: &Path| path.metadata().map(|it| it.dev()).ok();
    disk(a) == disk(b)
}

#[cfg(not(unix))]
fn same_disk(_: &Path, _: &Path) -> bool {
    true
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

        // On another disk, what a compile reuses is copied once, for that crate alone.
        let cargos = root.join("incremental");
        write(&cargos.join("a-1x/s-1/dep-graph.bin"), "graph");
        write(&cargos.join("a_b-2x/s-1/dep-graph.bin"), "other");
        let args = strings(&[
            "--crate-name",
            "a",
            &format!("-Cincremental={}", cargos.display()),
        ]);
        assert_eq!(crates.redirect(args.clone())[2], args[2]);
        let apart = NearCrates {
            apart: true,
            ..crates
        };
        let kept = near.join("incremental");
        let expected = format!("-Cincremental={}", kept.display());
        assert_eq!(apart.redirect(args.clone())[2], expected);
        let captured = RustcArgs {
            args,
            ..Default::default()
        };
        let files = [kept.join("a-1x/s-1/dep-graph.bin")];
        assert_eq!(incremental_files(Some(&apart), &captured), files);
        assert!(!kept.join("a_b-2x").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
