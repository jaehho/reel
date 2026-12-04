//! Durability: what makes a write outlive a power cut. A write that returned sits
//! in the page cache, not on the disk. Only `fsync` on a file makes its bytes
//! durable, and only `fsync` on a directory makes a name created or renamed into
//! it durable. Every write the engine relies on after a crash goes through here,
//! so a test can see what was synced and cut the power on the rest
//! ([`journal::power_cut`]).

use std::fs::File;
use std::io;
use std::path::Path;

/// Make `f`'s bytes and metadata durable. `path` is where `f` was opened.
pub(crate) fn sync_file(f: &File, path: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::alive(Some(path))?;
    #[cfg(not(test))]
    let _ = path;
    f.sync_all()?;
    #[cfg(test)]
    journal::file_synced(f);
    Ok(())
}

/// Make the entries of `dir` durable: the files created in it or renamed into it.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::alive(None)?;
    File::open(dir)?.sync_all()?;
    #[cfg(test)]
    journal::dir_synced(dir);
    Ok(())
}

/// [`sync_dir`] on `dir` and each of its ancestors up to and including `top`. A
/// file renamed into a directory that was itself just created is only reachable
/// after a cut once every new directory on the way down is in its parent too.
pub(crate) fn sync_dirs_up_to(dir: &Path, top: &Path) -> io::Result<()> {
    for d in dir.ancestors().take_while(|d| d.starts_with(top)) {
        sync_dir(d)?;
    }
    Ok(())
}

/// BLAKE3 of a whole file.
pub(crate) fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut h = blake3::Hasher::new();
    h.update_reader(File::open(path)?)?;
    Ok(h.finalize())
}

/// [`hash_file`] on a file that was just synced, reading it from the disk rather
/// than from the copy of it still in memory: once synced its cached pages are
/// clean, and `POSIX_FADV_DONTNEED` drops clean pages. The kernel may ignore the
/// advice, so this makes a device read likely, not certain.
pub(crate) fn hash_from_disk(path: &Path) -> io::Result<blake3::Hash> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let f = File::open(path)?;
        // SAFETY: `f` is an open descriptor for the length of the call.
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
    hash_file(path)
}

#[cfg(test)]
pub(crate) mod journal {
    //! What this thread made durable, and a power cut that keeps only that. The
    //! model is a filesystem that loses what was not synced: a file whose bytes
    //! were never synced comes back at its full size but zeroed (the outcome a
    //! size check cannot tell from the real thing), and a synced file is lost
    //! when a directory on its path was not synced after it.

    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fs::{self, File};
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    struct Journal {
        clock: u64,
        /// `(dev, ino)` → when its bytes were last synced. Keyed by inode, not
        /// path, because a rename keeps the synced bytes under a new name.
        files: HashMap<(u64, u64), u64>,
        dirs: HashMap<PathBuf, u64>,
        crash_under: Option<PathBuf>,
        crashed: bool,
    }

    thread_local! {
        static JOURNAL: RefCell<Journal> = RefCell::new(Journal::default());
    }

    fn canon(p: &Path) -> PathBuf {
        p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
    }

    /// Forget what was recorded on this thread and clear any armed crash.
    pub fn reset() {
        JOURNAL.with(|j| *j.borrow_mut() = Journal::default());
    }

    /// Stop the process, as a power cut would, at the first file sync under
    /// `root`: that sync and every sync after it fail without syncing.
    pub fn crash_at_first_sync_under(root: &Path) {
        JOURNAL.with(|j| j.borrow_mut().crash_under = Some(canon(root)));
    }

    pub(super) fn alive(file: Option<&Path>) -> io::Result<()> {
        JOURNAL.with(|j| {
            let mut j = j.borrow_mut();
            let hit = match (file, &j.crash_under) {
                (Some(p), Some(root)) => canon(p).starts_with(root),
                _ => false,
            };
            if hit {
                j.crashed = true;
            }
            if j.crashed {
                return Err(io::Error::other("simulated power cut"));
            }
            Ok(())
        })
    }

    pub(super) fn file_synced(f: &File) {
        let Ok(m) = f.metadata() else { return };
        JOURNAL.with(|j| {
            let mut j = j.borrow_mut();
            j.clock += 1;
            let at = j.clock;
            j.files.insert((m.dev(), m.ino()), at);
        });
    }

    pub(super) fn dir_synced(dir: &Path) {
        let dir = canon(dir);
        JOURNAL.with(|j| {
            let mut j = j.borrow_mut();
            j.clock += 1;
            let at = j.clock;
            j.dirs.insert(dir, at);
        });
    }

    /// Cut the power: every file under `root` keeps only what was synced.
    pub fn power_cut(root: &Path) {
        let root = canon(root);
        let files: Vec<(PathBuf, fs::Metadata)> = walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| Some((e.path().to_path_buf(), e.metadata().ok()?)))
            .collect();
        JOURNAL.with(|j| {
            let j = j.borrow();
            for (path, meta) in files {
                match j.files.get(&(meta.dev(), meta.ino())) {
                    None => fs::write(&path, vec![0u8; meta.len() as usize]).unwrap(),
                    Some(&synced) => {
                        let named = path
                            .ancestors()
                            .skip(1)
                            .take_while(|d| d.starts_with(&root))
                            .all(|d| j.dirs.get(d).is_some_and(|&at| at > synced));
                        if !named {
                            fs::remove_file(&path).unwrap();
                        }
                    }
                }
            }
        });
    }
}
