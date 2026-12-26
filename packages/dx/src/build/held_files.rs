//! Files kept in memory while a program is patched.
//!
//! A patch reads the same crates, compiler and linker as the one before it, about 2 GB. Where other work fills the
//! memory, the system drops them within seconds, and the next patch waits for the disk: seconds instead of a tenth of one.

use memmap2::Mmap;
use rayon::prelude::*;
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// What is held at most, so that the machine keeps room for everything else.
const LIMIT: u64 = 3 << 30;

/// How often programs are read. Memory runs out within seconds where a machine is short of it.
const AGAIN: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct HeldFiles {
    /// The files of each name something was held under, and their size.
    held: HashMap<String, (Vec<Mmap>, u64)>,
    /// The programs are read until this is dropped.
    reading: Option<Arc<()>>,
}

impl HeldFiles {
    /// Holds the files, instead of those held under this name before. What can't be held is read when it is needed.
    pub(crate) fn hold(&mut self, name: &str, files: &[PathBuf]) {
        self.hold_within(name, files, LIMIT)
    }

    fn hold_within(&mut self, name: &str, files: &[PathBuf], limit: u64) {
        let started = std::time::Instant::now();
        let before = self.held.remove(name);
        let total = AtomicU64::new(self.size());
        let maps: Vec<Mmap> = files
            .par_iter()
            .filter_map(|path| {
                let file = File::open(path).ok()?;
                let size = file.metadata().ok()?.len();
                if size == 0 || total.fetch_add(size, Ordering::Relaxed) + size > limit {
                    return None;
                }
                // Safety: nothing reads the mapping.
                let map = unsafe { Mmap::map(&file) }.ok()?;
                lock(&map).then_some(map)
            })
            .collect();
        // The files that stay are held throughout.
        drop(before);
        let size = maps.iter().map(|map| map.len() as u64).sum();
        tracing::debug!(
            "Holding {} of {} files, {} MB, for {name} after {:?}",
            maps.len(),
            files.len(),
            size >> 20,
            started.elapsed()
        );
        self.held.insert(name.to_string(), (maps, size));
    }

    /// Reads programs and their libraries again and again, instead of those before. macOS on an M4 stops a program with
    /// "Invalid Page" while its file is locked in memory, but one that was just read stays there too.
    pub(crate) fn keep_reading(&mut self, programs: Vec<PathBuf>) {
        let reading = Arc::new(());
        let until = Arc::downgrade(&reading);
        self.reading = Some(reading);
        read_all(&programs);
        std::thread::spawn(move || {
            while until.strong_count() > 0 {
                std::thread::sleep(AGAIN);
                read_all(&programs);
            }
        });
    }

    fn size(&self) -> u64 {
        self.held.values().map(|(_, size)| size).sum()
    }
}

fn read_all(files: &[PathBuf]) {
    let mut into = vec![0; 1 << 20];
    for file in files {
        if let Ok(mut file) = File::open(file) {
            while file.read(&mut into).is_ok_and(|read| read > 0) {}
        }
    }
}

/// Whether the Mac's loader maps the file, and so checks its signature.
pub(crate) fn is_program(file: &Path) -> bool {
    file.extension()
        .is_none_or(|it| it == "dylib" || it == "exe" || it == "dll")
}

#[cfg(unix)]
fn lock(map: &Mmap) -> bool {
    map.lock().is_ok()
}

#[cfg(not(unix))]
fn lock(_: &Mmap) -> bool {
    false
}

/// The files in a folder, and in the folders `deep` levels below it.
pub(crate) fn files_in(dir: &Path, deep: usize) -> Vec<PathBuf> {
    let mut files = vec![];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_file() {
            files.push(path);
        } else if deep > 0 {
            files.extend(files_in(&path, deep - 1));
        }
    }
    files
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn holds_files_up_to_the_limit() {
        let root = std::env::temp_dir().join(format!("dx-held-files-{}", std::process::id()));
        std::fs::create_dir_all(root.join("deep")).unwrap();
        for name in ["a", "deep/b", "empty"] {
            let bytes = vec![1u8; if name == "empty" { 0 } else { 1000 }];
            std::fs::write(root.join(name), bytes).unwrap();
        }
        assert_eq!(files_in(&root, 0).len(), 2);
        let files = files_in(&root, 1);
        assert_eq!(files.len(), 3);

        let mut held = HeldFiles::default();
        held.hold_within("crates", &files, 5000);
        assert_eq!(held.size(), 2000);
        // Again under the same name replaces, and another name shares the limit.
        held.hold_within("crates", &files, 5000);
        assert_eq!(held.size(), 2000);
        held.hold_within("tools", &files, 3000);
        assert_eq!(held.size(), 3000);
        held.hold_within("tools", &[root.join("gone")], 3000);
        assert_eq!(held.size(), 2000);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
