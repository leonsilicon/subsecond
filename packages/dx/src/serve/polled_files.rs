use std::{
    collections::HashMap,
    fs::Metadata,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

/// Watches files by asking for their times again and again, for folders that the system reports no changes in: macOS
/// passes over some, and says nothing about it. Asking for a few thousand files takes milliseconds.
pub(crate) struct PolledFiles {
    seen: Arc<Mutex<HashMap<PathBuf, Option<Version>>>>,
}

/// What differs once a file was written, or replaced by another one.
#[derive(Clone, Copy, PartialEq)]
struct Version(SystemTime, u64);

impl Version {
    fn of(path: &Path) -> Option<Self> {
        let it: Metadata = path.metadata().ok()?;
        Some(Self(it.modified().ok()?, it.len()))
    }
}

/// How often to ask, if the user wants files watched this way.
pub(crate) fn poll_interval() -> Option<Duration> {
    let millis = std::env::var("DX_POLL_MS").ok()?.parse().ok()?;
    Some(Duration::from_millis(millis))
}

impl PolledFiles {
    /// Calls `changed` with the files that changed, from a thread that ends with this value.
    pub(crate) fn new(every: Duration, changed: impl Fn(Vec<PathBuf>) + Send + 'static) -> Self {
        let seen = Arc::new(Mutex::new(HashMap::new()));
        let files = Arc::downgrade(&seen);
        std::thread::spawn(move || {
            while let Some(paths) = changes(&files) {
                if !paths.is_empty() {
                    changed(paths);
                }
                std::thread::sleep(every);
            }
        });
        Self { seen }
    }

    /// Watches these files, too, from how they are now.
    pub(crate) fn add<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>) {
        let mut seen = self.seen.lock().unwrap();
        for path in paths {
            if !seen.contains_key(path) {
                seen.insert(path.clone(), Version::of(path));
            }
        }
    }
}

/// The files that changed since the last call. `None` once nobody watches anymore.
fn changes(files: &Weak<Mutex<HashMap<PathBuf, Option<Version>>>>) -> Option<Vec<PathBuf>> {
    let files = files.upgrade()?;
    let mut files = files.lock().unwrap();
    let mut changed = vec![];
    for (path, seen) in files.iter_mut() {
        let now = Version::of(path);
        // A file that is gone is about to be back: editors replace files.
        if now.is_some() && now != *seen {
            *seen = now;
            changed.push(path.clone());
        }
    }
    Some(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_of_written_and_replaced_files_once() {
        let folder = tempfile::tempdir().unwrap();
        let [written, replaced, same] = ["a.rs", "b.rs", "c.rs"].map(|it| folder.path().join(it));
        for file in [&written, &replaced, &same] {
            std::fs::write(file, "1").unwrap();
        }
        let files = PolledFiles {
            seen: Default::default(),
        };
        files.add([&written, &replaced, &same]);
        let watched = Arc::downgrade(&files.seen);
        assert!(changes(&watched).unwrap().is_empty());

        std::fs::write(&written, "22").unwrap();
        std::fs::remove_file(&replaced).unwrap();
        assert_eq!(changes(&watched).unwrap(), [written.clone()]);

        std::fs::write(folder.path().join("new"), "333").unwrap();
        std::fs::rename(folder.path().join("new"), &replaced).unwrap();
        assert_eq!(changes(&watched).unwrap(), [replaced.clone()]);
        assert!(changes(&watched).unwrap().is_empty());

        drop(files);
        assert!(changes(&watched).is_none());
    }
}
