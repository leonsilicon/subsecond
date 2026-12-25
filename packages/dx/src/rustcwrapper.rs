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
/// separate file in this directory: `{dir}/{crate_name}.json`.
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
    let mut steady_dir = None;
    if let Ok(flags) = std::env::var(DX_RUSTC_FLAGS_ENV_VAR) {
        if is_app_crate(&captured_args) {
            captured_args.extend(flags.lines().map(String::from));
            steady_dir = steady_output(&args_dir, &captured_args);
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
    write_rustc_args(&args_dir, &rustc_args);

    // If we are being asked to link, delegate to the linker action after capturing.
    if has_linking_args() {
        return crate::link::LinkAction::from_env()
            .expect("Linker action not found")
            .run_link();
    }

    // Run the actual rustc command.
    // We want all stdout/stderr to be inherited, so the user sees the compiler output.
    let mut cmd = rustc_command(&steady_dir.unwrap_or(captured_args));
    cmd.envs(rustc_args.envs);
    cmd.current_dir(rustc_args.cwd);
    cmd.stdout(std::process::Stdio::inherit());
    cmd.stderr(std::process::Stdio::inherit());

    // Spawn the process and propagate its exit code.
    let status = cmd.status().expect("Failed to execute rustc command");
    std::process::exit(status.code().unwrap_or(1)); // Exit with 1 if process was killed by signal
}

/// The arguments of a library's compile with its output folder named through its steady link.
fn steady_output(args_dir: &Path, args: &[String]) -> Option<Vec<String>> {
    let after = |flag: &str| args.iter().position(|arg| arg == flag).map(|at| at + 1);
    if args.get(after("--crate-type")?)? != "lib" {
        return None;
    }
    let (name, out_dir) = (args.get(after("--crate-name")?)?, after("--out-dir")?);
    let link = steady_out_dir(args_dir, name, Path::new(args.get(out_dir)?)).ok()?;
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
    let entry = args
        .iter_mut()
        .skip(1)
        .find(|arg| arg.ends_with(".rs") && !arg.starts_with('-'));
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
pub fn steady_out_dir(
    args_dir: &Path,
    crate_name: &str,
    out_dir: &Path,
) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let links = args_dir.join("out");
        std::fs::create_dir_all(&links)?;
        let link = links.join(crate_name);
        point_link(&link, out_dir)?;
        Ok(link)
    }
    #[cfg(not(unix))]
    {
        let _ = (args_dir, crate_name);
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
    let name = args.iter().skip_while(|arg| *arg != "--crate-name").nth(1);
    name.is_some_and(|name| name != "___") && args.iter().any(|arg| arg.starts_with("--target"))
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

fn write_rustc_args(args_dir: &PathBuf, rustc_args: &RustcArgs) {
    // Extract the crate name from the args to use as the filename.
    // Skip non-sensical args when a build is completely fresh (rustc is invoked with --crate-name ___)
    let crate_name = rustc_args
        .args
        .iter()
        .skip_while(|arg| *arg != "--crate-name")
        .nth(1);

    if let Some(crate_name) = crate_name {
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

            // Write args with an explicit target suffix: {crate_name}.lib.json or
            // {crate_name}.bin.json. This avoids the ambiguity of a bare {crate_name}.json
            // and ensures lib+bin crates don't overwrite each other.
            let suffix = match crate_type {
                Some("lib" | "rlib") => "lib",
                Some("bin") => "bin",
                _ => "bin", // proc-macro, cdylib, etc. — treat as bin
            };

            std::fs::write(
                args_dir.join(format!("{crate_name}.{suffix}.json")),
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

    #[test]
    fn rustc_command_with_only_the_rustc_path_passes_no_arguments() {
        let cmd = rustc_command(&["rustc".to_string()]);
        assert_eq!(cmd.get_program(), "rustc");
        assert_eq!(cmd.get_args().count(), 0);
    }
}
