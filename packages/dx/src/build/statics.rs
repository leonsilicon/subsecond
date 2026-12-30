//! Keeps the running program's statics across a hot-patch.
//!
//! A patch links whole crates, so it carries its own copy of every `static` and thread-local they define, freshly
//! initialised: the patched code would lose whatever the program had stored. Private statics are addressed relative to
//! the code, so the finished object can't be pointed elsewhere. The LLVM module it came from can: a definition the
//! program already has becomes a declaration, which compiles to an access through the GOT, and the stub object then
//! gives it the original's address like any other undefined symbol.

use anyhow::{Context, Result, bail};
use object::{Object, ObjectSection, ObjectSymbol, SectionKind};
use std::{
    collections::HashMap,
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

/// Writes the object to `out` with every static the program already has left to the program. Whether there was any: an
/// object that names none isn't written.
pub(crate) fn adopt(
    statics: &ProgramStatics,
    object: &[u8],
    bitcode: &Path,
    tools: &Path,
    out: &Path,
) -> Result<bool> {
    if !statics.concerns(object)? {
        return Ok(false);
    }
    // What a compiler cache restored has it in the object. A file would be from an earlier build.
    let embedded =
        embedded_bitcode(object)?.map(|bytes| (out.with_extension("embedded.bc"), bytes));
    let bitcode = match &embedded {
        Some((path, bytes)) => {
            std::fs::write(path, bytes)?;
            path
        }
        None => bitcode,
    };
    if !bitcode.exists() {
        bail!(
            "No bitcode at {} to keep its statics with",
            bitcode.display()
        );
    }
    let ir = out.with_extension("ll");
    run(Command::new(tools.join("llvm-dis"))
        .arg(bitcode)
        .arg("-o")
        .arg(&ir))?;
    if embedded.is_some() {
        let _ = std::fs::remove_file(bitcode);
    }
    let (text, count) = statics.leave(&std::fs::read_to_string(&ir)?)?;
    if count > 0 {
        std::fs::write(&ir, text)?;
        // rustc has optimised the module already, and generates code at this level for `opt-level = 1`.
        run(Command::new(tools.join("llc"))
            .args(["-O1", "-filetype=obj", "-relocation-model=pic"])
            .arg(&ir)
            .arg("-o")
            .arg(out))?;
    }
    let _ = std::fs::remove_file(&ir);
    Ok(count > 0)
}

/// The bitcode that `-Cembed-bitcode=yes` puts into an object.
fn embedded_bitcode(object: &[u8]) -> Result<Option<Vec<u8>>> {
    let file = object::File::parse(object)?;
    let section = file
        .section_by_name(".llvmbc")
        .or_else(|| file.section_by_name("__bitcode"));
    let Some(section) = section else {
        return Ok(None);
    };
    let data = section.data()?;
    // Only a marker when rustc was asked for no bitcode.
    let bitcode = data.starts_with(b"BC\xC0\xDE") || data.starts_with(&[0xDE, 0xC0, 0x17, 0x0B]);
    Ok(bitcode.then(|| data.to_vec()))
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

/// The running program's writable statics, as LLVM names them.
#[derive(Default)]
pub struct ProgramStatics {
    /// Mach-O symbols carry an extra leading underscore.
    prefix: &'static str,
    /// Every name under the part before LLVM's own suffixes (`.0`, `.b`, `.llvm.123`).
    stems: HashMap<String, Vec<String>>,
}

fn stem(name: &str) -> &str {
    match name.starts_with("_R") || name.starts_with("_ZN") {
        true => name.split('.').next().unwrap_or(name),
        false => name,
    }
}

fn is_writable(file: &object::File, symbol: &object::Symbol) -> bool {
    symbol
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
        })
}

impl ProgramStatics {
    pub(crate) fn new(program: &object::File, triple: &Triple) -> Self {
        let prefix = match triple.binary_format {
            BinaryFormat::Macho => "_",
            _ => "",
        };
        let mut stems: HashMap<String, Vec<String>> = HashMap::new();
        for symbol in program.symbols() {
            let Ok(name) = symbol.name() else { continue };
            if symbol.is_undefined()
                || name.ends_with("$tlv$init")
                || !is_writable(program, &symbol)
            {
                continue;
            }
            let Some(name) = name.strip_prefix(prefix) else {
                continue;
            };
            // Android's emulated thread-locals are reached through a control variable.
            let name = name.strip_prefix("__emutls_v.").unwrap_or(name);
            let names = stems.entry(stem(name).to_string()).or_default();
            if !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
        Self { prefix, stems }
    }

    /// Whether the object defines one of the statics, or uses one that another unit of its crate defines.
    fn concerns(&self, object: &[u8]) -> Result<bool> {
        let file = object::File::parse(object)?;
        Ok(file.symbols().any(|symbol| {
            (symbol.is_undefined() || is_writable(&file, &symbol))
                && symbol.name().is_ok_and(|name| {
                    let name = name.strip_prefix(self.prefix).unwrap_or(name);
                    let name = name.strip_prefix("__emutls_v.").unwrap_or(name);
                    self.stems.contains_key(stem(name))
                })
        }))
    }

    /// The module's text with each of the statics declared to be elsewhere, and how many lines that changed.
    fn leave(&self, ir: &str) -> Result<(String, usize)> {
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
                    let counterpart = self.counterpart(found.name)?;
                    if counterpart != found.name {
                        renamed.push((found.name.to_string(), counterpart));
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
        if candidates.iter().any(|known| known == name) {
            return Ok(name.to_string());
        }
        // Only a promoted static's suffix, which names the module, may differ: any other says it was split or shrunk.
        let promoted =
            |name: &str| name == stem(name) || name[stem(name).len()..].starts_with(".llvm.");
        match candidates.as_slice() {
            [only] if promoted(only) && promoted(name) => Ok(only.to_string()),
            _ => bail!(
                "The static {name} is laid out differently in the running program ({candidates:?}): rebuild and restart"
            ),
        }
    }
}

/// A mutable static in LLVM's text form: defined here, or in another unit of the crate.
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
        if words().any(|word| matches!(word, "constant" | "alias" | "ifunc" | "appending")) {
            return None;
        }
        // One of another crate's is already reached through the GOT.
        if words().any(|word| word == "external") && !words().any(|word| word == "hidden") {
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
        let thread_local = self
            .thread_local
            .map(|word| format!("{word} "))
            .unwrap_or_default();
        let align = self
            .align
            .map(|align| format!(", align {align}"))
            .unwrap_or_default();
        format!(
            "@{} = external {thread_local}global {}{align}",
            self.name, self.ty
        )
    }
}

/// The length of the LLVM type that `text` starts with.
fn type_length(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (at, character) in text.char_indices() {
        match character {
            '[' | '{' | '<' | '(' => depth += 1,
            ']' | '}' | '>' | ')' => depth = depth.checked_sub(1)?,
            ' ' | ',' if depth == 0 => return Some(at),
            _ => {}
        }
    }
    Some(text.len())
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
    fn reaches_another_units_through_the_got() {
        let line = "@_RNvA = external hidden global <{ [8 x i8] }>, align 8";
        assert_eq!(
            Static::parse(line).unwrap().declaration(),
            "@_RNvA = external global <{ [8 x i8] }>, align 8"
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
