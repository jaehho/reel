//! Durability: what makes a write outlive a power cut. A write that returned sits
//! in the page cache, not on the disk. Only `fsync` on a file makes its bytes
//! durable, and only `fsync` on a directory makes a name created or renamed into
//! it durable. Every write the engine relies on after a crash goes through here,
//! so a test can see what was synced and cut the power on the rest
//! ([`journal::power_cut`]).

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Make `f`'s bytes and metadata durable. `path` is where `f` was opened.
pub(crate) fn sync_file(f: &File, path: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::alive(Some(path))?;
    #[cfg(not(test))]
    let _ = path;
    f.sync_all()?;
    #[cfg(test)]
    journal::file_synced(f, path);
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

/// Read/write granularity of a copy or a hash, and how often its progress ticks.
pub(crate) const READ_CHUNK: usize = 4 * 1024 * 1024;

/// BLAKE3 of a whole file.
pub(crate) fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut h = blake3::Hasher::new();
    h.update_reader(File::open(path)?)?;
    Ok(h.finalize())
}

/// [`hash_file`], calling `read` with the bytes of each chunk as it is hashed.
pub(crate) fn hash_file_counting(
    path: &Path,
    mut read: impl FnMut(u64),
) -> io::Result<blake3::Hash> {
    let mut f = File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finalize());
        }
        h.update(&buf[..n]);
        read(n as u64);
    }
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
    //! model is a filesystem that loses what was not synced. A file sync makes the
    //! bytes the file holds at that moment durable, and a directory sync makes the
    //! names the directory holds at that moment durable. After the cut, a file whose
    //! bytes differ from its last sync, or were never synced, comes back at its full
    //! size but zeroed (the outcome a size check cannot tell from the real thing). A
    //! file whose name is not in its directory's last synced listing goes back to
    //! the name that listing gave it (a rename that was never made durable), or is
    //! lost when the listing never held it, and so is everything under a directory
    //! whose own name was never made durable.

    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs::{self, File};
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    /// A file or directory, by `(dev, ino)`: a rename keeps the inode, so what was
    /// synced follows the file to its new name.
    type Inode = (u64, u64);

    #[derive(Default)]
    struct Journal {
        /// Each file's length and BLAKE3 at its last sync.
        files: HashMap<Inode, (u64, blake3::Hash)>,
        /// Each directory's entries, name → inode, at its last sync.
        dirs: HashMap<PathBuf, HashMap<OsString, Inode>>,
        crash_under: Option<PathBuf>,
        crashed: bool,
    }

    thread_local! {
        static JOURNAL: RefCell<Journal> = RefCell::new(Journal::default());
    }

    fn canon(p: &Path) -> PathBuf {
        p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
    }

    fn inode(m: &fs::Metadata) -> Inode {
        (m.dev(), m.ino())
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

    pub(super) fn file_synced(f: &File, path: &Path) {
        let m = f.metadata().unwrap();
        assert_eq!(
            inode(&fs::metadata(path).unwrap()),
            inode(&m),
            "a file is synced through the path it was opened at"
        );
        let content = (m.len(), super::hash_file(path).unwrap());
        JOURNAL.with(|j| j.borrow_mut().files.insert(inode(&m), content));
    }

    pub(super) fn dir_synced(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        // Another thread's temp file can go between the listing and its stat.
        let names = entries
            .filter_map(|e| {
                let e = e.ok()?;
                Some((e.file_name(), inode(&e.metadata().ok()?)))
            })
            .collect();
        JOURNAL.with(|j| j.borrow_mut().dirs.insert(canon(dir), names));
    }

    /// Cut the power: every file under `root` keeps only what was synced.
    pub fn power_cut(root: &Path) {
        let root = canon(root);
        let files: Vec<PathBuf> = walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.path().to_path_buf())
            .collect();
        JOURNAL.with(|j| {
            let j = j.borrow();
            let named = |p: &Path, dir: &Path| {
                let synced = j.dirs.get(dir)?;
                let name = p.file_name()?;
                Some(synced.get(name) == Some(&inode(&fs::metadata(p).ok()?)))
            };
            for path in files {
                let Some(dir) = path.parent() else { continue };
                let reachable = dir
                    .ancestors()
                    .take_while(|d| *d != root)
                    .all(|d| d.parent().is_some_and(|up| named(d, up) == Some(true)));
                if !reachable {
                    fs::remove_file(&path).unwrap();
                    continue;
                }
                let meta = fs::metadata(&path).unwrap();
                let mut at = path.clone();
                if named(&path, dir) != Some(true) {
                    let was = j.dirs.get(dir).and_then(|names| {
                        names
                            .iter()
                            .find(|(_, &ino)| ino == inode(&meta))
                            .map(|(name, _)| dir.join(name))
                    });
                    match was {
                        Some(old) => {
                            fs::rename(&path, &old).unwrap();
                            at = old;
                        }
                        None => {
                            fs::remove_file(&path).unwrap();
                            continue;
                        }
                    }
                }
                let now = (meta.len(), super::hash_file(&at).unwrap());
                if j.files.get(&inode(&meta)) != Some(&now) {
                    fs::write(&at, vec![0u8; meta.len() as usize]).unwrap();
                }
            }
        });
    }
}
