//! How files get on the disk. What has to survive a power cut is written with these functions, inside a [`promise`].
//!
//! A forgotten fsync shows in no ordinary test: the data is in memory, and a killed process does not lose that. So a
//! debug build, and all tests are one, keeps a list of what the thread has written and not synced yet. It panics if a
//! promise ends with something on that list, if a file gets its final name while its content is on it, and if anything
//! is deleted while its replacement is. In a release build all this is only a thin layer over `std::fs`.
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

thread_local! {
    /// Files whose content, and folders whose list of names, may not be on the disk.
    static UNSYNCED: RefCell<BTreeSet<PathBuf>> = const { RefCell::new(BTreeSet::new()) };
}

/// Runs `work`, all of whose writes are on the disk if it ends well.
pub fn promise<T, E>(work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let outer = UNSYNCED.take();
    let done = work();
    let left = UNSYNCED.replace(outer);
    assert!(done.is_err() || left.is_empty(), "called durable without an fsync: {left:?}");
    done
}

/// This may be in memory only. Says who writes, and who finds what a process wrote that is gone.
fn doubt(path: &Path) {
    if cfg!(debug_assertions) {
        UNSYNCED.with_borrow_mut(|unsynced| unsynced.insert(key(path)));
    }
}

fn settle(path: &Path) {
    if cfg!(debug_assertions) {
        UNSYNCED.with_borrow_mut(|unsynced| unsynced.remove(&key(path)));
    }
}

/// The same for all names of a file.
fn key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The folder that has the name of this file or folder in its list.
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if dir == Path::new("") => Path::new("."),
        Some(dir) => dir,
        None => path,
    }
}

/// An open file that knows its name.
pub struct SafeFile {
    file: File,
    path: PathBuf,
}

impl SafeFile {
    pub fn create(path: &Path) -> io::Result<SafeFile> {
        SafeFile::open(OpenOptions::new().write(true).create(true).truncate(true), path)
    }

    pub fn open(options: &OpenOptions, path: &Path) -> io::Result<SafeFile> {
        let file = options.open(path)?;
        doubt(path);
        doubt(folder_of(path));
        Ok(SafeFile { file, path: path.to_owned() })
    }

    pub fn set_len(&mut self, len: u64) -> io::Result<()> {
        doubt(&self.path);
        self.file.set_len(len)
    }

    pub fn rewind(&mut self) -> io::Result<()> {
        self.file.rewind()
    }

    /// Without the times of the file, but with its length.
    pub fn sync_data(&mut self) -> io::Result<()> {
        self.file.sync_data()?;
        settle(&self.path);
        Ok(())
    }

    pub fn sync_all(&mut self) -> io::Result<()> {
        self.file.sync_all()?;
        settle(&self.path);
        Ok(())
    }

    /// In the same folder. Counts once that is synced.
    pub fn rename(&mut self, to: &Path) -> io::Result<()> {
        let open = UNSYNCED.with_borrow(|unsynced| !unsynced.is_empty() && unsynced.contains(&key(&self.path)));
        assert!(!open, "renamed without an fsync: {:?}", self.path);
        fs::rename(&self.path, to)?;
        self.path = to.to_owned();
        doubt(folder_of(to));
        Ok(())
    }
}

impl Write for SafeFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        doubt(&self.path);
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// What was made, renamed or deleted in this folder stays so.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()?;
    settle(dir);
    Ok(())
}

/// Says in the error which file or folder it is about. The system leaves that out.
pub fn at(path: &Path) -> impl FnOnce(io::Error) -> io::Error + '_ {
    move |e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// Makes the folder and those above it that are missing.
pub fn make_dir(dir: &Path, mode: u32) -> io::Result<()> {
    let missing = dir.ancestors().take_while(|dir| *dir != Path::new("") && !dir.exists());
    let missing: Vec<_> = missing.map(folder_of).collect();
    DirBuilder::new().recursive(true).mode(mode).create(dir)?;
    missing.into_iter().for_each(doubt);
    Ok(())
}

/// Makes sure that the way to this folder survives, whoever made the folders above it, and whether or not they waited
/// for the disk. Stops where another file system begins.
pub fn sync_way_to(dir: &Path) -> io::Result<()> {
    let full = fs::canonicalize(dir)?;
    let device = fs::metadata(&full)?.dev();
    for above in full.ancestors().skip(1) {
        if fs::metadata(above)?.dev() != device {
            break;
        }
        match sync_dir(above) {
            // Not ours, so it was there before us.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
            done => done?,
        }
    }
    Ok(())
}

/// Deletes a file that no longer counts. If it comes back after a power cut, that must not matter.
pub fn remove(path: &Path) -> io::Result<()> {
    let left = UNSYNCED.with_borrow(BTreeSet::len);
    assert!(left == 0, "{path:?} is deleted before its replacement is on the disk");
    fs::remove_file(path)
}

// In a release build nothing is on the list.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    /// What each of these leaves out must be noticed, or the tests of the storage prove nothing.
    #[test]
    fn a_forgotten_fsync_is_noticed() {
        let dir = std::env::temp_dir().join(format!("kin-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let (draft, name) = (dir.join("draft"), dir.join("name"));
        let fails = |work: &dyn Fn() -> io::Result<()>| catch_unwind(AssertUnwindSafe(|| promise(work))).is_err();
        let write = || {
            let mut file = SafeFile::create(&draft)?;
            file.write_all(b"text").map(|()| file)
        };
        let publish = || {
            let mut file = write()?;
            file.sync_all()?;
            file.rename(&name).map(|()| file)
        };
        assert!(!fails(&|| publish().and_then(|_| sync_dir(&dir))));
        assert!(fails(&|| publish().map(drop)), "the folder");
        assert!(fails(&|| write()?.rename(&name).and_then(|()| sync_dir(&dir))), "the file before its rename");
        assert!(fails(&|| publish()?.write_all(b"more").and_then(|()| sync_dir(&dir))), "the file after a write");
        assert!(fails(&|| publish()?.set_len(1).and_then(|()| sync_dir(&dir))), "the file after a cut");
        assert!(fails(&|| publish().and_then(|_| remove(&name)).and_then(|()| sync_dir(&dir))), "a delete too early");
        assert!(fails(&|| make_dir(&dir.join("a/b"), 0o700).and_then(|()| sync_dir(&dir.join("a")))), "the way");
        assert!(!fails(&|| make_dir(&dir.join("c/d"), 0o700).and_then(|()| sync_way_to(&dir.join("c/d")))));
        // Nothing was promised.
        assert!(!fails(&|| Ok(())) && promise(|| write().and_then(|_| Err::<(), _>(io::Error::other("no")))).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    /// The list only knows that our functions were called. The system refuses an fsync of these two, so an error
    /// shows that it was asked.
    #[test]
    fn the_system_is_asked_for_each_fsync() {
        let mut nothing = SafeFile::create(Path::new("/dev/null")).unwrap();
        assert!(nothing.sync_data().is_err());
        assert!(nothing.sync_all().is_err());
        assert!(sync_dir(Path::new("/proc")).is_err());
    }
}
