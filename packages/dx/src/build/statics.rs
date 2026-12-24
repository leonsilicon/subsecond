//! Keeps the running program's statics across a hot-patch.
//!
//! A patch links whole crates, so it carries its own copy of every `static` and thread-local they define, freshly
//! initialised: the patched code would lose whatever the program had stored. Private statics are addressed relative to
//! the code, so the finished object can't be pointed elsewhere. The LLVM module it came from can: a definition the
//! program already has becomes a declaration, which compiles to an access through the GOT, and the stub object then
//! gives it the original's address like any other undefined symbol.

use super::HotpatchModuleCache;
use anyhow::{Context, Result, bail};
use object::{Object, ObjectSection, ObjectSymbol, SectionKind};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};
use target_lexicon::{BinaryFormat, Triple};

/// Where rustc's own LLVM tools (the `llvm-tools` component) are, whose version matches the bitcode.
pub(crate) fn llvm_tools(sysroot: &Path) -> PathBuf {
    sysroot
        .join("lib/rustlib")
        .join(Triple::host().to_string())
        .join("bin")
}

/// The patch's objects and rlibs with every static the program already has left to the program. Files that define none
/// come back as they are; rewritten ones are written to `out`.
pub(crate) fn adopt_statics(
    cache: &HotpatchModuleCache,
    files: &[PathBuf],
    triple: &Triple,
    tools: &Path,
    out: &Path,
) -> Result<Vec<PathBuf>> {
    let program = Program::new(cache, triple);
    let _ = std::fs::remove_dir_all(out);
    let mut adopted = 0;
    let mut result = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let dir = out.join(index.to_string());
        let rewritten = if file.extension().is_some_and(|ext| ext == "rlib") {
            rewrite_rlib(&program, file, tools, &dir, &mut adopted)?
        } else {
            let bytes = std::fs::read(file)?;
            match program.defines_kept_static(&bytes)? {
                true => Some(rewrite_object(
                    &program,
                    &file.with_extension("bc"),
                    file.file_name().unwrap().as_ref(),
                    tools,
                    &dir,
                    &mut adopted,
                )?),
                false => None,
            }
        };
        result.push(rewritten.unwrap_or_else(|| file.clone()));
    }
    tracing::debug!("Patch keeps {adopted} of the program's statics");
    Ok(result)
}

fn rewrite_rlib(
    program: &Program,
    rlib: &Path,
    tools: &Path,
    dir: &Path,
    adopted: &mut usize,
) -> Result<Option<PathBuf>> {
    let mut archive = ar::Archive::new(std::fs::File::open(rlib)?);
    let mut members = vec![];
    while let Some(entry) = archive.next_entry() {
        let mut entry = entry?;
        let name = String::from_utf8_lossy(entry.header().identifier()).to_string();
        if name.ends_with(".o") {
            let mut bytes = vec![];
            entry.read_to_end(&mut bytes)?;
            members.push((name, bytes));
        }
    }
    let kept = members
        .iter()
        .map(|(_, bytes)| program.defines_kept_static(bytes))
        .collect::<Result<Vec<_>>>()?;
    if !kept.contains(&true) {
        return Ok(None);
    }

    std::fs::create_dir_all(dir)?;
    let single = members.len() == 1;
    let mut objects = vec![];
    for ((name, bytes), kept) in members.iter().zip(kept) {
        if !kept {
            let path = dir.join(name);
            std::fs::write(&path, bytes)?;
            objects.push(path);
            continue;
        }
        let mut bitcode = rlib.with_file_name(name).with_extension("bc");
        if single && !bitcode.exists() {
            // rustc names a lone unit's bitcode after the crate.
            let stem = rlib.file_stem().unwrap().to_string_lossy();
            bitcode = rlib.with_file_name(format!("{}.bc", stem.trim_start_matches("lib")));
        }
        objects.push(rewrite_object(
            program,
            &bitcode,
            name.as_ref(),
            tools,
            dir,
            adopted,
        )?);
    }
    let path = dir.join(rlib.with_extension("a").file_name().unwrap());
    write_archive(tools, program.triple, &path, &objects)?;
    Ok(Some(path))
}

fn rewrite_object(
    program: &Program,
    bitcode: &Path,
    name: &Path,
    tools: &Path,
    dir: &Path,
    adopted: &mut usize,
) -> Result<PathBuf> {
    if !bitcode.exists() {
        bail!("No bitcode at {} to keep its statics with", bitcode.display());
    }
    std::fs::create_dir_all(dir)?;
    let object = dir.join(name);
    let ir = object.with_extension("ll");
    run(Command::new(tools.join("llvm-dis")).arg(bitcode).arg("-o").arg(&ir))?;
    let (text, count) = program.leave_statics(&std::fs::read_to_string(&ir)?)?;
    *adopted += count;
    std::fs::write(&ir, text)?;
    run(Command::new(tools.join("llc"))
        .args(["-O2", "-filetype=obj", "-relocation-model=pic"])
        .arg(&ir)
        .arg("-o")
        .arg(&object))?;
    Ok(object)
}

/// Archives `members` with LLVM's archiver, which aligns them as Apple's linker requires.
pub(crate) fn write_archive(
    tools: &Path,
    triple: &Triple,
    path: &Path,
    members: &[PathBuf],
) -> Result<()> {
    let format = match triple.binary_format {
        BinaryFormat::Macho => "--format=darwin",
        _ => "--format=gnu",
    };
    let _ = std::fs::remove_file(path);
    // `L` adds an archive's members instead of the archive.
    run(Command::new(tools.join("llvm-ar"))
        .args([format, "qcsL"])
        .arg(path)
        .args(members))
}

fn run(command: &mut Command) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("Failed to run {:?}", command.get_program()))?;
    if !output.status.success() {
        bail!(
            "{:?} failed: {}",
            command.get_program(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// The running program's symbols, as LLVM names them.
struct Program<'a> {
    triple: &'a Triple,
    /// Mach-O symbols carry an extra leading underscore.
    prefix: &'static str,
    names: HashMap<&'a str, ()>,
    /// Every name under the part before LLVM's own suffixes (`.0`, `.b`, `.llvm.123`).
    stems: HashMap<&'a str, Vec<&'a str>>,
}

fn stem(name: &str) -> &str {
    match name.starts_with("_R") || name.starts_with("_ZN") {
        true => name.split('.').next().unwrap_or(name),
        false => name,
    }
}

impl<'a> Program<'a> {
    fn new(cache: &'a HotpatchModuleCache, triple: &'a Triple) -> Self {
        let prefix = match triple.binary_format {
            BinaryFormat::Macho => "_",
            _ => "",
        };
        let mut names = HashMap::new();
        let mut stems: HashMap<_, Vec<_>> = HashMap::new();
        for (name, symbol) in &cache.symbol_table {
            if symbol.is_undefined || name.ends_with("$tlv$init") {
                continue;
            }
            let Some(name) = name.strip_prefix(prefix) else {
                continue;
            };
            // Android's emulated thread-locals are reached through a control variable.
            let name = name.strip_prefix("__emutls_v.").unwrap_or(name);
            names.insert(name, ());
            stems.entry(stem(name)).or_default().push(name);
        }
        Self {
            triple,
            prefix,
            names,
            stems,
        }
    }

    /// Whether the object defines a writable static that the program has too.
    fn defines_kept_static(&self, object: &[u8]) -> Result<bool> {
        let file = object::File::parse(object)?;
        Ok(file.symbols().any(|symbol| {
            let writable = symbol
                .section_index()
                .and_then(|index| file.section_by_index(index).ok())
                .is_some_and(|section| {
                    matches!(
                        section.kind(),
                        SectionKind::Data
                            | SectionKind::UninitializedData
                            | SectionKind::Common
                            | SectionKind::Tls
                            | SectionKind::UninitializedTls
                            | SectionKind::TlsVariables
                    )
                });
            writable
                && symbol.name().is_ok_and(|name| {
                    let name = name.strip_prefix(self.prefix).unwrap_or(name);
                    let name = name.strip_prefix("__emutls_v.").unwrap_or(name);
                    self.stems.contains_key(stem(name))
                })
        }))
    }

    /// The module's text with each static the program has declared instead of defined, and how many there were.
    fn leave_statics(&self, ir: &str) -> Result<(String, usize)> {
        let mut renamed = vec![];
        let mut count = 0;
        let mut text = String::with_capacity(ir.len());
        for line in ir.lines() {
            // The module summary, which describes definitions this removes.
            if line.starts_with('^') {
                continue;
            }
            match Static::parse(line) {
                Some(found) if self.stems.contains_key(stem(found.name)) => {
                    if !self.names.contains_key(found.name) {
                        renamed.push((found.name.to_string(), self.counterpart(found.name)?));
                    }
                    count += 1;
                    text.push_str(&found.declaration());
                }
                _ => text.push_str(line),
            }
            text.push('\n');
        }
        for (from, to) in renamed {
            text = text.replace(&format!("@{from}"), &format!("@{to}"));
        }
        Ok((text, count))
    }

    /// The program's name for a static whose own name LLVM gave another suffix in this build.
    fn counterpart(&self, name: &str) -> Result<String> {
        let candidates = &self.stems[stem(name)];
        // Only a promoted static's suffix, which names the module, may differ: any other says it was split or shrunk.
        let promoted = |name: &str| name == stem(name) || name[stem(name).len()..].starts_with(".llvm.");
        match candidates.as_slice() {
            [only] if promoted(only) && promoted(name) => Ok(only.to_string()),
            _ => bail!(
                "The static {name} is laid out differently in the running program ({candidates:?}): rebuild and restart"
            ),
        }
    }
}

/// A mutable static's definition in LLVM's text form.
struct Static<'a> {
    name: &'a str,
    thread_local: Option<&'a str>,
    ty: &'a str,
    align: Option<&'a str>,
}

impl<'a> Static<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (name, rest) = line.strip_prefix('@')?.split_once(" = ")?;
        // A static in a section of its own belongs to whoever walks that section.
        if name.starts_with("llvm.") || rest.contains(", section \"") {
            return None;
        }
        let (head, body) = rest.split_once("global ")?;
        let words = || head.split_whitespace();
        if words().any(|word| matches!(word, "constant" | "alias" | "ifunc" | "external" | "appending")) {
            return None;
        }
        let ty = &body[..type_length(body)?];
        Some(Self {
            name,
            thread_local: words().find(|word| word.starts_with("thread_local")),
            ty,
            align: body
                .rsplit_once(", align ")
                .map(|(_, align)| align.split([',', ' ']).next().unwrap_or(align)),
        })
    }

    fn declaration(&self) -> String {
        let thread_local = self.thread_local.map(|word| format!("{word} ")).unwrap_or_default();
        let align = self.align.map(|align| format!(", align {align}")).unwrap_or_default();
        format!("@{} = external {thread_local}global {}{align}", self.name, self.ty)
    }
}

/// The length of the LLVM type that `text` starts with.
fn type_length(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (at, character) in text.char_indices() {
        match character {
            '[' | '{' | '<' | '(' => depth += 1,
            ']' | '}' | '>' | ')' => depth = depth.checked_sub(1)?,
            ' ' if depth == 0 => return Some(at),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_what_it_defined() {
        let line = "@_RNvA = hidden thread_local local_unnamed_addr global <{ [8 x i8], ptr }> <{ [8 x i8] zeroinitializer, ptr @x }>, align 8, !guid !1";
        assert_eq!(
            Static::parse(line).unwrap().declaration(),
            "@_RNvA = external thread_local global <{ [8 x i8], ptr }>, align 8"
        );
    }

    #[test]
    fn leaves_everything_else() {
        for line in [
            "@a = external global i8",
            "@a = private unnamed_addr constant [2 x i8] c\"a \", align 1",
            "@llvm.used = appending global [1 x ptr] [ptr @a], section \"llvm.metadata\"",
            "@a = internal global i8 0, section \"__DATA,__mod_init_func\", align 1",
            "@a = hidden alias void (ptr), ptr @b",
        ] {
            assert!(Static::parse(line).is_none(), "{line}");
        }
    }
}
