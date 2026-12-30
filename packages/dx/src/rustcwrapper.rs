use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env::{args, vars},
    path::{Path, PathBuf},
    process::ExitCode,
};

/// A "capture" of a workspace's rustc commands, cumulated by reading the various rustc commands
/// from disk.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceRustcArgs {
    pub link_args: Vec<String>,
    /// Shared: every patch hands them around, and a large workspace has millions of them.
    pub rustc_args: HashMap<String, std::sync::Arc<RustcArgs>>,
}

impl WorkspaceRustcArgs {
    pub fn new(link_args: Vec<String>) -> Self {
        Self {
            link_args,
            rustc_args: Default::default(),
        }
    }

    /// The captured rustc invocation used to replay a workspace crate in a thin build.
    /// `None` means the fat build never compiled the crate.
    pub fn replay_args(&self, crate_name: &str) -> Option<&RustcArgs> {
        self.rustc_args
            .get(&format!("{crate_name}.lib"))
            .or_else(|| self.rustc_args.get(&format!("{crate_name}.bin")))
            .map(|args| &**args)
    }
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RustcArgs {
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub cwd: PathBuf,
}

/// The environment variable indicating where the args directory is located.
///
/// When `dx-rustc` runs, it writes each workspace crate's arguments to a
/// separate file in this directory: `{dir}/{package}.lib.json`, or `{dir}/{crate_name}.bin.json`.
pub const DX_RUSTC_WRAPPER_ENV_VAR: &str = "DX_RUSTC";

/// Flags, one per line, that the wrapper adds to every workspace crate built for the app itself.
pub const DX_RUSTC_FLAGS_ENV_VAR: &str = "DX_RUSTC_FLAGS";

/// Is `dx` being used as a rustc wrapper?
///
/// This is primarily used to intercept cargo, enabling fast hot-patching by caching the environment
/// cargo setups up for the user's current project.
///
/// In a different world we could simply rely on cargo printing link args and the rustc command, but
/// it doesn't seem to output that in a reliable, parseable, cross-platform format (ie using command
/// files on windows...), so we're forced to do this interception nonsense.
pub fn is_wrapping_rustc() -> bool {
    std::env::var(DX_RUSTC_WRAPPER_ENV_VAR).is_ok()
}

/// Run rustc directly, but output the result to a per-crate file in the args directory.
///
/// <https://doc.rust-lang.org/cargo/reference/config.html#buildrustc>
pub fn run_rustc() -> ExitCode {
    let args_dir: PathBuf = std::env::var(DX_RUSTC_WRAPPER_ENV_VAR)
        .expect("DX_RUSTC env var must be set")
        .into();

    // Cargo invokes a workspace wrapper like: `wrapper-name rustc [args...]`
    // We skip our own executable name (`wrapper-name`) to get the args passed to us.
    let mut captured_args = args().skip(1).collect::<Vec<_>>();
    let cache = caching_wrapper(&captured_args);
    let (mut steady_dir, mut built_for_host) = (None, false);
    if let Ok(flags) = std::env::var(DX_RUSTC_FLAGS_ENV_VAR) {
        if is_app_crate(&captured_args) {
            captured_args.extend(flags.lines().map(String::from));
            if cache.is_some() {
                embed_bitcode(&mut captured_args);
            } else if let Some(package) = package_of(&captured_args) {
                own_incremental_dir(&mut captured_args, &package);
                steady_dir = steady_output(&args_dir, &package, &captured_args);
            }
        } else {
            built_for_host = true;
        }
    }

    let rustc_args = RustcArgs {
        args: captured_args.clone(),
        envs: vars().collect::<_>(),
        cwd: std::env::current_dir().expect("Failed to get current dir"),
    };

    // Always persist the captured rustc invocation, even for link steps.
    // The tip crate's bin target is typically only observed during the final link invocation,
    // so returning early before writing would lose the exact args/envs we need for fat-link replay.
    write_rustc_args(&args_dir, &rustc_args, built_for_host);

    // If we are being asked to link, delegate to the linker action after capturing.
    if has_linking_args() {
        return crate::link::LinkAction::from_env()
            .expect("Linker action not found")
            .run_link();
    }

    // Run the actual rustc command.
    // We want all stdout/stderr to be inherited, so the user sees the compiler output.
    let mut cmd = match cache {
        Some(cache) => cached_rustc_command(&cache, &args_dir, &captured_args),
        None => rustc_command(&steady_dir.unwrap_or(captured_args)),
    };
    cmd.envs(rustc_args.envs);
    cmd.current_dir(rustc_args.cwd);
    cmd.stdout(std::process::Stdio::inherit());
    cmd.stderr(std::process::Stdio::inherit());

    // Spawn the process and propagate its exit code.
    let status = cmd.status().expect("Failed to execute rustc command");
    std::process::exit(status.code().unwrap_or(1)); // Exit with 1 if process was killed by signal
}

/// The package a compile belongs to, with underscores: what tells the crates of a workspace apart. Several may give
/// their library one name, and a build script may have changed what `CARGO_PKG_NAME` says.
///
/// Cargo spells an entry file from the folder of its manifest. Of `parts/a/../empty.rs`, that is `parts/a`, and not the
/// `parts` that `parts/a/..` is, which all of the crates with that file would share.
fn package_of(args: &[String]) -> Option<String> {
    let entry = std::path::absolute(entry_file(args)?).ok()?;
    let manifest = entry
        .ancestors()
        .skip(1)
        .filter(|folder| !folder.ends_with(".."))
        .map(|folder| folder.join("Cargo.toml"))
        .find(|it| it.exists())?;
    let manifest: toml::Table = toml::from_str(&std::fs::read_to_string(manifest).ok()?).ok()?;
    let name = manifest.get("package")?.get("name")?.as_str()?;
    Some(name.replace('-', "_"))
}

/// The file rustc starts reading a crate at.
pub fn entry_file(args: &[String]) -> Option<&String> {
    args.iter().skip(1).find(|arg| is_entry_file(arg))
}

fn is_entry_file(arg: &str) -> bool {
    arg.ends_with(".rs") && !arg.starts_with('-')
}

pub fn crate_name(args: &[String]) -> Option<&str> {
    let flag = args.iter().position(|arg| arg == "--crate-name")?;
    args.get(flag + 1).map(String::as_str)
}

pub const INCREMENTAL: &str = "incremental=";

/// Has rustc keep what it reuses in a folder for this package. It names what it keeps after the crate, so otherwise
/// nothing tells which of the crates with one name it belongs to.
fn own_incremental_dir(args: &mut [String], package: &str) {
    for arg in args {
        let flag = arg.strip_prefix("-C").unwrap_or(arg);
        if let Some(dir) = flag.strip_prefix(INCREMENTAL) {
            let own = Path::new(dir).join(package).display().to_string();
            let at = arg.len() - dir.len();
            arg.replace_range(at.., &own);
        }
    }
}

/// The arguments of a library's compile with its output folder named through its steady link.
fn steady_output(args_dir: &Path, package: &str, args: &[String]) -> Option<Vec<String>> {
    let after = |flag: &str| args.iter().position(|arg| arg == flag).map(|at| at + 1);
    if args.get(after("--crate-type")?)? != "lib" {
        return None;
    }
    let out_dir = after("--out-dir")?;
    let link = steady_out_dir(args_dir, package, Path::new(args.get(out_dir)?)).ok()?;
    let mut args = args.to_vec();
    args[out_dir] = link.display().to_string();
    steady_entry(&sources_link(args_dir), &mut args);
    Some(args)
}

/// The link through which rustc reads the workspace, so that a patch can put other sources in the same place.
pub fn sources_link(args_dir: &Path) -> PathBuf {
    args_dir.join("src")
}

/// Names a crate's entry file through the sources link. Tells whether it could.
pub fn steady_entry(link: &Path, args: &mut [String]) -> bool {
    let entry = args.iter_mut().skip(1).find(|arg| is_entry_file(arg));
    let Some(entry) = entry.filter(|it| Path::new(it.as_str()).is_relative()) else {
        return false;
    };
    let steady = link.join(&*entry);
    let there = steady.exists();
    if there {
        *entry = steady.display().to_string();
    }
    there
}

/// Points a crate's own link at `out_dir` and returns the link, for rustc to write through.
///
/// rustc reuses no compiled unit when the *name* of its output folder changes. Going through one link lets a patch
/// put its outputs elsewhere and still reuse everything cargo's build compiled.
pub fn steady_out_dir(args_dir: &Path, package: &str, out_dir: &Path) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let links = args_dir.join("out");
        std::fs::create_dir_all(&links)?;
        let link = links.join(package);
        point_link(&link, out_dir)?;
        Ok(link)
    }
    #[cfg(not(unix))]
    {
        let _ = (args_dir, package);
        Ok(out_dir.to_path_buf())
    }
}

/// Make `link` a link to `target`, in one step if it already is one to something else.
pub fn point_link(link: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if std::fs::read_link(link).ok().as_deref() == Some(target) {
            return Ok(());
        }
        let mut new = link.as_os_str().to_owned();
        new.push(".new");
        let new = PathBuf::from(new);
        let _ = std::fs::remove_file(&new);
        std::os::unix::fs::symlink(target, &new)?;
        std::fs::rename(&new, link)
    }
    #[cfg(not(unix))]
    {
        let _ = (link, target);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Whether cargo is compiling a crate for the app's target: not probing rustc, and not building a macro or build
/// script, which get no `--target`.
fn is_app_crate(args: &[String]) -> bool {
    crate_name(args).is_some_and(|name| name != "___")
        && args.iter().any(|arg| arg.starts_with("--target"))
}

/// The rustc command for the arguments cargo hands a workspace wrapper.
///
/// The first argument in `captured_args` is the rustc path cargo chose (from `RUSTC`, `build.rustc`,
/// or its own lookup), and the rest are its arguments. We run that rustc rather than whichever `rustc`
/// happens to be first on `PATH`, which may be another toolchain.
fn rustc_command(captured_args: &[String]) -> std::process::Command {
    let rustc = captured_args
        .first()
        .expect("cargo passes the rustc path as the first argument to a workspace wrapper");
    let mut cmd = std::process::Command::new(rustc);
    cmd.args(&captured_args[1..]);
    cmd
}

/// The `RUSTC_WRAPPER` to compile a crate through, if that can cache it.
///
/// Cargo runs `RUSTC_WRAPPER dx rustc ...`, in which a compiler cache sees a compiler it doesn't know. So the wrapper is
/// run once more inside of dx, around rustc itself.
///
/// Not for what dx links, because a cached link would never reach dx's linker, and not for incremental compiles, which
/// no cache keeps: they go through the steady links instead.
fn caching_wrapper(args: &[String]) -> Option<PathBuf> {
    let wrapper = PathBuf::from(std::env::var_os("RUSTC_WRAPPER").filter(|it| !it.is_empty())?);
    let itself = |path: &Path| {
        let path = dunce::canonicalize(path).ok();
        path.is_some() && path == std::env::current_exe().and_then(dunce::canonicalize).ok()
    };
    (is_cacheable(args) && !itself(&wrapper)).then_some(wrapper)
}

fn is_cacheable(args: &[String]) -> bool {
    let mut types = args
        .iter()
        .zip(args.iter().skip(1))
        .filter(|(flag, _)| *flag == "--crate-type")
        .map(|(_, kind)| kind.as_str())
        .peekable();
    let for_host = !is_app_crate(args);
    types.peek().is_some()
        && types.all(|kind| matches!(kind, "lib" | "rlib") || for_host && kind == "proc-macro")
        && !args.iter().any(|arg| {
            arg.strip_prefix("-C")
                .unwrap_or(arg)
                .starts_with(INCREMENTAL)
        })
}

/// Has rustc put the bitcode into the objects, which a cache restores with the library. It knows nothing of the files
/// that `--emit=llvm-bc` leaves beside it.
fn embed_bitcode(args: &mut Vec<String>) {
    args.retain(|arg| arg != "--emit=llvm-bc");
    args.push("-Cembed-bitcode=yes".to_string());
}

/// The arguments without paths that differ between checkouts and machines, and that change nothing in a library: the
/// steady links, which only help incremental compiles, and the linker.
fn cached_rustc_command(cache: &Path, args_dir: &Path, args: &[String]) -> std::process::Command {
    let sources = format!("--remap-path-prefix={}=", sources_link(args_dir).display());
    let links = !args
        .iter()
        .any(|arg| matches!(arg.as_str(), "lib" | "rlib"));
    let mut cmd = std::process::Command::new(cache);
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        if *arg == sources || !links && arg.starts_with("-Clinker=") {
            continue;
        }
        if !links && arg == "-C" && rest.peek().is_some_and(|it| it.starts_with("linker=")) {
            rest.next();
            continue;
        }
        cmd.arg(arg);
    }
    cmd
}

/// Gives the outputs in a folder that can't be written files of their own. A compiler cache may have linked them to what
/// it keeps, so that nothing changes it, and then rustc can't replace them either.
pub fn own_outputs(out_dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(out_dir)?.flatten() {
        let (path, metadata) = (entry.path(), entry.metadata()?);
        if metadata.is_file() && metadata.permissions().readonly() {
            let mut own = path.clone().into_os_string();
            own.push(".own");
            std::fs::write(&own, std::fs::read(&path)?)?;
            std::fs::rename(&own, &path)?;
        }
    }
    Ok(())
}

/// The name that cargo knows dx by as its workspace wrapper, and the folder to find it in.
///
/// Cargo puts the wrapper as it is named into the hash of every workspace crate. By its path, no two machines would
/// have a crate in common.
#[cfg(unix)]
pub fn wrapper_link(args_dir: &Path, dx: &Path) -> std::io::Result<(&'static str, PathBuf)> {
    const NAME: &str = "dx-rustc";
    let folder = args_dir.join("bin");
    std::fs::create_dir_all(&folder)?;
    point_link(&folder.join(NAME), dx)?;
    Ok((NAME, folder))
}

fn write_rustc_args(args_dir: &PathBuf, rustc_args: &RustcArgs, built_for_host: bool) {
    // Extract the crate name from the args to use as the filename.
    // Skip non-sensical args when a build is completely fresh (rustc is invoked with --crate-name ___)
    if let Some(crate_name) = crate_name(&rustc_args.args) {
        if crate_name != "___" {
            std::fs::create_dir_all(args_dir)
                .expect("Failed to create args directory for rustc wrapper");

            let crate_type = rustc_args
                .args
                .iter()
                .skip_while(|arg| *arg != "--crate-type")
                .nth(1)
                .map(|s| s.as_str());

            let serialized_args =
                serde_json::to_string(rustc_args).expect("Failed to serialize rustc args");

            // Write args with an explicit target suffix: {package}.lib.json or
            // {crate_name}.bin.json. This avoids the ambiguity of a bare {crate_name}.json
            // and ensures lib+bin crates don't overwrite each other.
            //
            // A library is found by its package, as everything that asks for one knows it. A package that macros or
            // build scripts use too is compiled a second time for them, which a patch never needs.
            let is_lib = matches!(crate_type, Some("lib" | "rlib"));
            let package = is_lib.then(|| package_of(&rustc_args.args)).flatten();
            let name = package.as_deref().unwrap_or(crate_name);
            let suffix = match is_lib {
                true if built_for_host => "host",
                true => "lib",
                false => "bin", // bin, proc-macro, cdylib, etc.
            };

            std::fs::write(
                args_dir.join(format!("{name}.{suffix}.json")),
                &serialized_args,
            )
            .expect("Failed to write rustc args to file");
        }
    }
}

/// Check if the arguments indicate a linking step, including those in command files.
fn has_linking_args() -> bool {
    for arg in std::env::args() {
        // Direct check for linker-like arguments
        if arg.ends_with(".o") || arg == "-flavor" {
            return true;
        }

        // Check inside command files
        if let Some(path_str) = arg.strip_prefix('@') {
            if let Ok(file_binary) = std::fs::read(path_str) {
                // Handle both UTF-8 and UTF-16LE encodings for response files.
                let content = String::from_utf8(file_binary.clone()).unwrap_or_else(|_| {
                    let (pairs, _) = file_binary.as_chunks::<2>();
                    let binary_u16le: Vec<u16> =
                        pairs.iter().map(|&p| u16::from_le_bytes(p)).collect();
                    String::from_utf16_lossy(&binary_u16le)
                });

                // Check if any line in the command file contains linking indicators.
                if content.lines().any(|line| {
                    let trimmed_line = line.trim().trim_matches('"');
                    trimmed_line.ends_with(".o") || trimmed_line == "-flavor"
                }) {
                    return true;
                }
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustc_command_runs_the_rustc_cargo_hands_the_wrapper() {
        let captured_args = vec![
            "/toolchains/stable/bin/rustc".to_string(),
            "--crate-name".to_string(),
            "app".to_string(),
            "src/main.rs".to_string(),
        ];
        let cmd = rustc_command(&captured_args);
        assert_eq!(cmd.get_program(), "/toolchains/stable/bin/rustc");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["--crate-name", "app", "src/main.rs"]
        );
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn a_cache_gets_libraries_but_nothing_dx_links() {
        let cacheable = |args: &[&str]| is_cacheable(&strings(args));
        let app = ["rustc", "--crate-name", "app", "--target", "t"];
        let with = |more: &[&str]| cacheable(&[&app, more].concat());
        assert!(with(&["--crate-type", "lib"]));
        assert!(!with(&["--crate-type", "lib", "--crate-type", "cdylib"]));
        assert!(!with(&["--crate-type", "cdylib"]));
        assert!(!with(&["--crate-type", "bin"]));
        assert!(!with(&["--crate-type", "lib", "-C", "incremental=/t"]));
        assert!(!with(&["--crate-type", "lib", "-Cincremental=/t"]));
        assert!(!with(&["--print", "cfg"]));
        let host = ["rustc", "--crate-name", "app", "--crate-type", "proc-macro"];
        assert!(cacheable(&host));
    }

    #[test]
    fn a_cache_sees_no_path_of_this_checkout_that_changes_nothing() {
        let mut args = strings(&["/bin/rustc", "--crate-type", "lib", "a/lib.rs"]);
        args.extend(strings(&["-C", "linker=/ndk/clang", "-Clinker=/ndk/clang"]));
        args.extend(strings(&["-C", "embed-bitcode=no", "--emit=llvm-bc"]));
        args.push("--remap-path-prefix=/args/src=".to_string());
        embed_bitcode(&mut args);
        let command = cached_rustc_command(Path::new("cache"), Path::new("/args"), &args);
        assert_eq!(command.get_program(), "cache");
        let seen = command.get_args().collect::<Vec<_>>();
        let compile = ["/bin/rustc", "--crate-type", "lib", "a/lib.rs"];
        let bitcode = ["-C", "embed-bitcode=no", "-Cembed-bitcode=yes"];
        assert_eq!(seen, [&compile[..], &bitcode].concat());

        // A macro is linked, by the linker cargo names.
        let macros = strings(&["/bin/rustc", "--crate-type", "proc-macro", "-Clinker=ld"]);
        let command = cached_rustc_command(Path::new("cache"), Path::new("/args"), &macros);
        assert!(command.get_args().any(|arg| arg == "-Clinker=ld"));
    }

    #[cfg(unix)]
    #[test]
    fn outputs_linked_to_a_cache_become_files_of_their_own() {
        let tmp = tempfile::tempdir().unwrap();
        let (kept, out) = (tmp.path().join("kept"), tmp.path().join("out"));
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&kept, "kept").unwrap();
        let mut permissions = kept.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&kept, permissions).unwrap();
        let output = out.join("libapp.rlib");
        std::fs::hard_link(&kept, &output).unwrap();
        own_outputs(&out).unwrap();
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "kept");
        std::fs::write(&output, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn cargo_knows_the_wrapper_by_one_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (name, folder) = wrapper_link(tmp.path(), Path::new("/somewhere/dx")).unwrap();
        assert_eq!(name, "dx-rustc");
        let link = std::fs::read_link(folder.join(name)).unwrap();
        assert_eq!(link, Path::new("/somewhere/dx"));
    }

    #[test]
    fn crates_with_one_name_are_told_apart_by_their_package() {
        let tmp = tempfile::tempdir().unwrap();
        let args_dir = tmp.path().join("args");
        for package in ["part-a", "part-b"] {
            let folder = tmp.path().join("-crates").join(package);
            std::fs::create_dir_all(&folder).unwrap();
            let manifest = format!("[package]\nname = \"{package}\"\n\n[lib]\nname = \"app\"\n");
            std::fs::write(folder.join("Cargo.toml"), manifest).unwrap();
            let entry = folder.join("-lib.rs");
            std::fs::write(&entry, "").unwrap();
            let mut args = [
                "rustc",
                "--crate-name",
                "app",
                "--crate-type",
                "lib",
                &entry.display().to_string(),
                "-C",
                "incremental=/t/incremental",
                "-Cincremental=/t/incremental",
            ]
            .map(String::from)
            .to_vec();
            let name = package_of(&args).unwrap();
            assert_eq!(name, package.replace('-', "_"));
            own_incremental_dir(&mut args, &name);
            assert_eq!(args[7], format!("incremental=/t/incremental/{name}"));
            assert_eq!(args[8], format!("-Cincremental=/t/incremental/{name}"));
            let captured = RustcArgs {
                args,
                ..Default::default()
            };
            write_rustc_args(&args_dir, &captured, false);
            write_rustc_args(&args_dir, &captured, true);
            assert!(args_dir.join(format!("{name}.lib.json")).exists());
            assert!(args_dir.join(format!("{name}.host.json")).exists());
        }
    }

    #[test]
    fn crates_with_one_entry_file_are_told_apart_by_their_package() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = "[package]\nname = \"parts\"\n";
        std::fs::write(tmp.path().join("Cargo.toml"), shared).unwrap();
        std::fs::write(tmp.path().join("empty.rs"), "").unwrap();
        for package in ["part-a", "part-b"] {
            let folder = tmp.path().join(package);
            std::fs::create_dir_all(&folder).unwrap();
            let manifest = format!("[package]\nname = \"{package}\"\n");
            std::fs::write(folder.join("Cargo.toml"), manifest).unwrap();
            let entry = folder.join("../empty.rs").display().to_string();
            let args = ["rustc".to_string(), entry];
            assert_eq!(package_of(&args), Some(package.replace('-', "_")));
        }
    }

    #[test]
    fn rustc_command_with_only_the_rustc_path_passes_no_arguments() {
        let cmd = rustc_command(&["rustc".to_string()]);
        assert_eq!(cmd.get_program(), "rustc");
        assert_eq!(cmd.get_args().count(), 0);
    }
}
