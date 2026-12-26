//! What a hot-patch reuses from the ones before it.
//!
//! A patch links every crate modified since the fat build, but an edit usually changes one codegen unit of one crate.
//! Everything else (the tip's objects, the units whose statics were left to the program, each crate's archive and
//! symbols) is kept here, for as long as the fat build it belongs to.

use super::statics;
use super::{Additions, HeldFiles, HotpatchModuleCache, Mirrored, NearCrates};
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

    /// What compiles load, where they find it faster.
    pub(crate) near: Option<NearCrates>,

    /// The folders of the sources' mirror as they were last brought up to date.
    pub(crate) mirrored: Mirrored,

    /// What compiles and links read, held in memory.
    pub(crate) held: HeldFiles,

    /// The tip as last compiled.
    pub tip: Option<Tip>,
    units: HashMap<u64, Arc<Unit>>,
    archives: HashMap<PathBuf, Archive>,
    /// The units the running program was linked from, and the crates they are known of.
    base: HashSet<u64>,
    based: HashSet<String>,
}

pub struct Tip {
    pub artifacts: BuildArtifacts,
    pub units: Vec<Arc<Unit>>,
}

/// An object ready to link into a patch.
pub struct Unit {
    id: u64,
    pub path: PathBuf,
    pub undefined: Vec<String>,
    pub defined: Vec<String>,
}

/// A crate's units.
#[derive(Clone)]
pub struct Archive {
    source: (u64, SystemTime),
    pub units: Vec<Arc<Unit>>,
}

pub struct Tools<'a> {
    pub cache: &'a HotpatchModuleCache,
    pub triple: &'a Triple,
    pub llvm: PathBuf,
    /// Where the units go.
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

    /// Remember a crate's units as the running program has them. Call before the crate is first compiled again.
    pub fn keep_base(&mut self, tools: &Tools, name: &str, rlib: &Path) -> Result<()> {
        if !self.based.contains(name) {
            let units = self.archive(tools, rlib)?.units;
            self.base.extend(units.iter().map(|unit| unit.id));
            self.based.insert(name.to_string());
        }
        Ok(())
    }

    /// The rlib's units, reusing them while the rlib stays as it is.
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
        let archive = Archive { source, units };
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
            id,
            path,
            undefined,
            defined,
        })
    }
}

impl PatchSession {
    /// The units a patch needs: `tip`, and of the crates' `units` those the running program doesn't have, those that lead
    /// to them, and those with something no other place has. The rest stays in the program, which the patch calls.
    pub fn needed(
        &self,
        tip: &[Arc<Unit>],
        units: &[Arc<Unit>],
        in_program: impl Fn(&str) -> bool,
    ) -> Vec<Arc<Unit>> {
        let (mut definers, mut users) = (HashMap::new(), HashMap::new());
        for (at, unit) in units.iter().enumerate() {
            for name in &unit.defined {
                definers
                    .entry(name.as_str())
                    .or_insert_with(Vec::new)
                    .push(at);
            }
            for name in &unit.undefined {
                users.entry(name.as_str()).or_insert_with(Vec::new).push(at);
            }
        }
        let mut needed = vec![false; units.len()];
        let mut next: Vec<usize> = vec![];
        // The program holds the tip's callees, unless they are new.
        for name in tip.iter().flat_map(|unit| &unit.undefined) {
            if !in_program(name) {
                next.extend(definers.get(name.as_str()).into_iter().flatten());
            }
        }
        next.extend((0..units.len()).filter(|at| !self.base.contains(&units[*at].id)));
        while let Some(at) = next.pop() {
            if std::mem::replace(&mut needed[at], true) {
                continue;
            }
            for name in &units[at].defined {
                next.extend(users.get(name.as_str()).into_iter().flatten());
            }
            for name in units[at].undefined.iter().filter(|it| !in_program(it)) {
                next.extend(definers.get(name.as_str()).into_iter().flatten());
            }
        }
        let units = units.iter().zip(needed).filter(|(_, needed)| *needed);
        tip.iter()
            .chain(units.map(|(unit, _)| unit))
            .cloned()
            .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(id: u64, defined: &[&str], undefined: &[&str]) -> Arc<Unit> {
        let names = |of: &[&str]| of.iter().map(|it| it.to_string()).collect();
        Arc::new(Unit {
            id,
            path: PathBuf::from(id.to_string()),
            undefined: names(undefined),
            defined: names(defined),
        })
    }

    fn needed(units: &[Arc<Unit>], base: &[u64], new: &[&str]) -> Vec<u64> {
        let session = PatchSession {
            base: base.iter().copied().collect(),
            ..Default::default()
        };
        let tip = [unit(0, &["main"], &["frame"])];
        let found = session.needed(&tip, units, |name| !new.contains(&name));
        found.iter().map(|unit| unit.id).collect()
    }

    #[test]
    fn a_patch_holds_what_leads_to_the_edit() {
        let units = [
            unit(1, &["frame"], &["cursor", "sound"]),
            unit(20, &["cursor"], &["math"]),
            unit(3, &["sound"], &["math"]),
            unit(4, &["math"], &[]),
        ];
        assert_eq!(needed(&units, &[1, 2, 3, 4], &[]), [0, 1, 20]);
        assert_eq!(needed(&units, &[1, 20, 3, 4], &[]), [0]);
    }

    #[test]
    fn a_patch_holds_what_the_program_lacks() {
        let units = [
            unit(10, &["frame"], &["fresh"]),
            unit(2, &["fresh"], &["math"]),
            unit(3, &["math"], &[]),
        ];
        assert_eq!(needed(&units, &[1, 2, 3], &["fresh"]), [0, 10, 2]);
    }
}
