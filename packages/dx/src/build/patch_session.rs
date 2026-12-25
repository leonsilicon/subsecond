//! What a hot-patch reuses from the ones before it.
//!
//! A patch links every crate modified since the fat build, but an edit usually changes one codegen unit of one crate.
//! Everything else (the tip's objects, the units whose statics were left to the program, each crate's archive and
//! symbols) is kept here, for as long as the fat build it belongs to.

use super::statics::{self, write_archive};
use super::{Additions, HotpatchModuleCache};
use crate::BuildArtifacts;
use anyhow::{Context, Result};
use object::{Object, ObjectSymbol};
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use target_lexicon::Triple;

/// The crates a patch has to compile, by how far their edits reach.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PatchScope {
    /// Crates that changed in nothing another compiled crate sees, such as the bodies of ordinary functions.
    pub bodies: HashSet<String>,
    /// What some of them gained that a crate edited later may use.
    pub additions: HashMap<String, Additions>,
    /// Crates whose dependents may see the change.
    pub interfaces: HashSet<String>,
    /// The edited files, with the text they had before.
    pub before: HashMap<PathBuf, String>,
    /// What the running program may hold in a layout the edits changed. Not empty: it has to start again.
    pub shapes: Vec<String>,
}

impl PatchScope {
    pub fn extend(&mut self, other: PatchScope) {
        self.bodies.extend(other.bodies);
        self.interfaces.extend(other.interfaces);
        merge_additions(&mut self.additions, other.additions);
        keep_first(&mut self.before, other.before);
        self.shapes.extend(other.shapes);
    }
}

pub(crate) fn keep_first(into: &mut HashMap<PathBuf, String>, from: HashMap<PathBuf, String>) {
    for (path, text) in from {
        into.entry(path).or_insert(text);
    }
}

pub(crate) fn merge_additions(
    into: &mut HashMap<String, Additions>,
    from: HashMap<String, Additions>,
) {
    for (name, additions) in from {
        into.entry(name).or_default().extend(additions);
    }
}

#[derive(Default)]
pub struct PatchSession {
    /// Crates whose newest objects are in their side folder instead of where cargo put them.
    pub sides: HashSet<String>,
    /// What crates have gained since the metadata in cargo's folder was written.
    pub additions: HashMap<String, Additions>,
    /// The files edited since the full build, with the text it compiled.
    pub before: HashMap<PathBuf, String>,

    /// The tip as last compiled.
    pub tip: Option<Tip>,
    units: HashMap<u64, Arc<Unit>>,
    archives: HashMap<PathBuf, Archive>,
}

pub struct Tip {
    pub artifacts: BuildArtifacts,
    pub units: Vec<Arc<Unit>>,
}

/// An object ready to link into a patch.
pub struct Unit {
    pub path: PathBuf,
    pub undefined: Vec<String>,
    pub defined: Vec<String>,
}

/// A crate's units, archived for the linker.
#[derive(Clone)]
pub struct Archive {
    source: (u64, SystemTime),
    pub path: PathBuf,
    pub units: Vec<Arc<Unit>>,
}

pub struct Tools<'a> {
    pub cache: &'a HotpatchModuleCache,
    pub triple: &'a Triple,
    pub llvm: PathBuf,
    /// Where the units and archives go.
    pub dir: PathBuf,
}

impl PatchSession {
    /// The objects as units, reusing those seen before.
    pub fn units(&mut self, tools: &Tools, objects: &[PathBuf]) -> Result<Vec<Arc<Unit>>> {
        let objects = objects
            .iter()
            .map(|path| Ok((path.with_extension("bc"), std::fs::read(path)?)))
            .collect::<Result<Vec<_>>>()?;
        self.process(tools, objects)
    }

    /// The rlib's units in an archive of their own, reusing it while the rlib stays as it is.
    pub fn archive(&mut self, tools: &Tools, rlib: &Path) -> Result<Archive> {
        let metadata = rlib.metadata()?;
        let source = (metadata.len(), metadata.modified()?);
        if let Some(archive) = self.archives.get(rlib).filter(|it| it.source == source) {
            return Ok(archive.clone());
        }

        let mut reader = ar::Archive::new(std::io::Cursor::new(std::fs::read(rlib)?));
        let mut objects = vec![];
        while let Some(entry) = reader.next_entry() {
            let mut entry = entry?;
            let name = String::from_utf8_lossy(entry.header().identifier()).to_string();
            if !name.ends_with(".o") {
                continue;
            }
            let mut bytes = Vec::with_capacity(entry.header().size() as usize);
            entry.read_to_end(&mut bytes)?;
            objects.push((rlib.with_file_name(name).with_extension("bc"), bytes));
        }
        if let [(bitcode, _)] = objects.as_mut_slice() {
            if !bitcode.exists() {
                // rustc names a lone unit's bitcode after the crate.
                let stem = rlib.file_stem().unwrap().to_string_lossy();
                *bitcode = rlib.with_file_name(format!("{}.bc", stem.trim_start_matches("lib")));
            }
        }

        let units = self.process(tools, objects)?;
        let mut hasher = DefaultHasher::new();
        rlib.hash(&mut hasher);
        let path = tools.dir.join(format!("{:016x}.a", hasher.finish()));
        let members: Vec<_> = units.iter().map(|unit| unit.path.clone()).collect();
        write_archive(&tools.llvm, tools.triple, &path, &members)?;
        let archive = Archive {
            source,
            path,
            units,
        };
        self.archives.insert(rlib.to_path_buf(), archive.clone());
        Ok(archive)
    }

    fn process(
        &mut self,
        tools: &Tools,
        objects: Vec<(PathBuf, Vec<u8>)>,
    ) -> Result<Vec<Arc<Unit>>> {
        std::fs::create_dir_all(&tools.dir)?;
        let known = &self.units;
        let units = objects
            .par_iter()
            .map(|(bitcode, bytes)| {
                let mut hasher = DefaultHasher::new();
                bytes.hash(&mut hasher);
                let id = hasher.finish();
                let unit = match known.get(&id) {
                    Some(unit) => unit.clone(),
                    None => Arc::new(Unit::new(tools, id, bitcode, bytes)?),
                };
                Ok((id, unit))
            })
            .collect::<Result<Vec<_>>>()?;
        self.units.extend(units.iter().cloned());
        Ok(units.into_iter().map(|(_, unit)| unit).collect())
    }
}

impl Unit {
    fn new(tools: &Tools, id: u64, bitcode: &Path, bytes: &[u8]) -> Result<Self> {
        let path = tools.dir.join(format!("{id:016x}.o"));
        let adopted = statics::adopt(&tools.cache.statics, bytes, bitcode, &tools.llvm, &path)
            .with_context(|| format!("Failed to keep the program's statics in {bitcode:?}"))?;
        let bytes = match adopted {
            true => std::fs::read(&path)?,
            false => {
                std::fs::write(&path, bytes)?;
                bytes.to_vec()
            }
        };
        let (mut undefined, mut defined) = (vec![], vec![]);
        for symbol in object::File::parse(&*bytes)?.symbols() {
            if symbol.is_undefined() {
                undefined.push(symbol.name()?.to_string());
            } else if symbol.is_global() {
                defined.push(symbol.name()?.to_string());
            }
        }
        Ok(Self {
            path,
            undefined,
            defined,
        })
    }
}

/// The symbols the units need and none of them has.
pub fn missing_symbols<'a>(units: impl Iterator<Item = &'a Arc<Unit>> + Clone) -> Vec<String> {
    let defined: HashSet<&str> = units
        .clone()
        .flat_map(|unit| unit.defined.iter().map(String::as_str))
        .collect();
    let mut missing: Vec<_> = units
        .flat_map(|unit| unit.undefined.iter().map(String::as_str))
        .filter(|name| !defined.contains(name))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    missing.into_iter().map(String::from).collect()
}
