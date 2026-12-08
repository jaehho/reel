//! Durable state behind cloud sync: the comparison unit (`FileSet`), the owed-op
//! queue (`Pending`), and the cloud-listing cache. All three are tiny TSVs written
//! atomically (temp sibling + rename, like `ledger.rs`), so a crash mid-write can
//! never leave a half-file.
//!
//! A clip's identity across local disk, the baseline, and the cloud is its
//! cloud-relative path `person/camera/base` plus byte size — the same key the
//! push/pull/reclaim paths already use. No content hashing here; that stays in
//! the import/delete paths where a stable id actually matters.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Process-wide guard for the shared state files (ledger, tombstones, the owed-op
/// queue, per-trip baselines).
///
/// Every Tauri command runs on its own blocking thread with no coordination, so a
/// background sweep and a user action can interleave a read-modify-write on the
/// same TSV. The atomic write below stops a *torn* file but not a **lost update**:
/// both sides load, both mutate, the last save wins and the other's change is gone.
/// A dropped baseline row self-heals on the next refresh, but a dropped tombstone
/// lets footage you deleted re-import, and a dropped queue row strands an owed cloud
/// op forever — neither comes back.
///
/// Held only across load → mutate → save (microseconds). Never hold it across a
/// copy, an ffmpeg run, or a network call: the `update_*` helpers exist so callers
/// do the slow work first and merge their result into fresh state at the end.
static STATE_LOCK: Mutex<()> = Mutex::new(());

/// Take the state lock, ignoring poisoning — a panicking writer leaves the files
/// themselves consistent (every write is atomic), so refusing later writes would
/// turn one failed op into a dead app.
pub fn state_guard() -> MutexGuard<'static, ()> {
    STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A temp sibling name unique to this process and call. A fixed `.tmp` name is a
/// second race: two writers both create it, and one's `rename` can publish the
/// other's half-written body (or fail outright once the first rename moved it).
pub(crate) fn temp_sibling(path: &Path) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), n));
    path.with_file_name(name)
}

/// Marks a work-in-progress file. Shared so [`sweep_stale_partials`] can find them.
pub(crate) const PARTIAL_TAG: &str = ".partial.";

/// Like [`temp_sibling`], but keeping `path`'s extension: ffmpeg infers its output
/// container from the filename, so a `.tmp` suffix makes it refuse to write at all.
/// Same purpose otherwise — unique per process and call, so two writers racing on
/// one output never share a scratch file.
pub(crate) fn temp_sibling_keep_ext(path: &Path) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("tmp");
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("out");
    path.with_file_name(format!(
        "{stem}.{}.{n}{PARTIAL_TAG}{ext}",
        std::process::id()
    ))
}

/// Delete abandoned scratch files in `dir` — a build killed mid-encode or an import
/// cut off mid-copy leaves one, and nothing else ever removes them. They're
/// invisible to `masters_in` (wrong extension) but counted by the trip's size, so
/// they quietly inflate what the dashboard reports. Only files untouched for an
/// hour are removed, which is far beyond any encode or clip copy here and keeps
/// this from racing a live writer.
pub(crate) fn sweep_stale_partials(dir: &Path) {
    const STALE_SECS: i64 = 3600;
    sweep_partials_changed_before(dir, now_epoch() - STALE_SECS);
}

/// [`sweep_stale_partials`] with the cutoff given, in epoch seconds. Age is the
/// status-change time, not the mtime: an import sets its copy's mtime back to the
/// card's capture time before the copy takes its name, while every write moves
/// the ctime, which nothing can set back.
fn sweep_partials_changed_before(dir: &Path, cutoff: i64) {
    use std::os::unix::fs::MetadataExt;
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        // `.partial` alone is the fixed temp name imports used before they had
        // names of their own.
        if !p.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
            n.contains(PARTIAL_TAG)
                || n.ends_with(".partial")
                || n.ends_with(".partial.mp4")
                || n.ends_with(".partial.jpg")
        }) {
            continue;
        }
        if e.metadata()
            .is_ok_and(|m| m.is_file() && m.ctime() < cutoff)
        {
            let _ = fs::remove_file(&p);
        }
    }
}

/// Escape a value going into a tab-separated field. A trip name or a filename can
/// legally contain a tab (a text input accepts one; unlike a newline, a paste
/// keeps it), and an unescaped tab shifts every field after it: a queued
/// `purge` of `"bali\tarchive"` reloads as a purge of `"bali"` and wipes an
/// unrelated trip's cloud subtree. Round-trips through `tsv_unescape`.
fn tsv_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// Inverse of [`tsv_escape`]. An unrecognised escape passes through with its
/// backslash intact, so a file written before escaping existed still reads back
/// byte-for-byte.
fn tsv_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('\\') => out.push('\\'),
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Wall-clock epoch seconds, for stamping queued ops (informational ordering).
pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `person/camera/base` → size. Used for the baseline `B`, a fetched cloud
/// listing `R`, and the local set `L`; sync status is set arithmetic over three
/// of these.
#[derive(Default, Clone, Debug)]
pub struct FileSet {
    pub files: BTreeMap<String, u64>,
}

impl FileSet {
    /// Parse `rel\tsize` rows, tolerating (and skipping) `#`-prefixed header
    /// lines like the cloud cache's timestamp.
    pub fn load(path: &Path) -> Self {
        let mut files = BTreeMap::new();
        if let Ok(txt) = fs::read_to_string(path) {
            for line in txt.lines() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let mut f = line.split('\t');
                if let Some(rel) = f.next().filter(|r| !r.is_empty()) {
                    let size = f.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    // A rel with an unescaped tab used to load back truncated with
                    // size 0, so the clip never matched the cloud and was re-pushed
                    // on every sync, forever.
                    files.insert(tsv_unescape(rel), size);
                }
            }
        }
        FileSet { files }
    }

    /// Write `rel\tsize` rows, sorted (BTreeMap iterates sorted), atomically.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut s = String::new();
        for (rel, size) in &self.files {
            s.push_str(&format!("{}\t{size}\n", tsv_escape(rel)));
        }
        write_atomic(path, &s)
    }

    pub fn insert(&mut self, rel: &str, size: u64) {
        self.files.insert(rel.to_string(), size);
    }
    pub fn remove(&mut self, rel: &str) {
        self.files.remove(rel);
    }
    pub fn contains(&self, rel: &str) -> bool {
        self.files.contains_key(rel)
    }
    pub fn get(&self, rel: &str) -> Option<u64> {
        self.files.get(rel).copied()
    }
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Load → mutate → save under the state lock, so a concurrent writer can't
    /// clobber the change. Do the slow part (upload, cloud listing, delete) *first*
    /// and merge only the result in here; the closure must not touch another state
    /// file, since the lock isn't reentrant.
    pub fn update(path: &Path, f: impl FnOnce(&mut FileSet)) -> io::Result<()> {
        let _g = state_guard();
        let mut set = FileSet::load(path);
        f(&mut set);
        set.save(path)
    }
}

/// One cloud op owed because the remote was down when it ran. These are exactly
/// the ops the local/base/cloud compare can't reconstruct: a move and a rename
/// (which would otherwise look like a delete + a re-add), and a whole-trip purge
/// (whose local trip is already gone, so nothing anchors the compare).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingOp {
    /// Move one clip's cloud copy `<remote>/<from>/<rel>` → `<remote>/<to>/<rel>`,
    /// or to `<remote>/<to>/<to_rel>` when the move gave the clip a numbered name
    /// because its own was taken in `to`.
    Move {
        from: String,
        to: String,
        rel: String,
        to_rel: Option<String>,
    },
    /// Rename the trip's cloud folder `<remote>/<old>` → `<remote>/<new>`, or only
    /// your `<old>/<user>` when `<new>` is already there (`move_trip_folder`).
    Rename { old: String, new: String },
    /// Purge your subtree of a trip deleted while offline: `<remote>/<trip>/<user>`.
    Purge { trip: String },
}

impl PendingOp {
    /// Where a move puts the clip in its destination trip.
    pub fn dest_rel(&self) -> Option<&str> {
        match self {
            PendingOp::Move { rel, to_rel, .. } => Some(to_rel.as_deref().unwrap_or(rel)),
            _ => None,
        }
    }

    /// Every trip this op touches in the cloud.
    pub fn trips(&self) -> Vec<&str> {
        match self {
            PendingOp::Move { from, to, .. } => vec![from, to],
            PendingOp::Rename { old, new } => vec![old, new],
            PendingOp::Purge { trip } => vec![trip],
        }
    }

    /// The trip this op is "about" for panel grouping (the destination for a
    /// move, since that's the trip the user is looking at).
    pub fn trip(&self) -> &str {
        match self {
            PendingOp::Move { to, .. } => to,
            PendingOp::Rename { new, .. } => new,
            PendingOp::Purge { trip } => trip,
        }
    }
}

/// The owed-op queue. Rows are `when\tkind\ta\tb\tc` (`move2` adds a `d`); extra
/// columns are unused per kind. Order is preserved so a move then a rename replay
/// in sequence.
#[derive(Default)]
pub struct Pending {
    pub rows: Vec<(i64, PendingOp)>,
}

impl Pending {
    pub fn load(path: &Path) -> Self {
        let mut rows = Vec::new();
        if let Ok(txt) = fs::read_to_string(path) {
            for line in txt.lines() {
                if line.is_empty() {
                    continue;
                }
                let f: Vec<&str> = line.split('\t').collect();
                if f.len() < 2 {
                    continue;
                }
                let when: i64 = f[0].parse().unwrap_or(0);
                let op = match f[1] {
                    "move" if f.len() >= 5 => PendingOp::Move {
                        from: tsv_unescape(f[2]),
                        to: tsv_unescape(f[3]),
                        rel: tsv_unescape(f[4]),
                        to_rel: None,
                    },
                    "move2" if f.len() >= 6 => PendingOp::Move {
                        from: tsv_unescape(f[2]),
                        to: tsv_unescape(f[3]),
                        rel: tsv_unescape(f[4]),
                        to_rel: Some(tsv_unescape(f[5])),
                    },
                    "rename" if f.len() >= 4 => PendingOp::Rename {
                        old: tsv_unescape(f[2]),
                        new: tsv_unescape(f[3]),
                    },
                    "purge" if f.len() >= 3 => PendingOp::Purge {
                        trip: tsv_unescape(f[2]),
                    },
                    _ => continue,
                };
                rows.push((when, op));
            }
        }
        Pending { rows }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut s = String::new();
        for (when, op) in &self.rows {
            let line = match op {
                PendingOp::Move {
                    from,
                    to,
                    rel,
                    to_rel: None,
                } => format!(
                    "{when}\tmove\t{}\t{}\t{}",
                    tsv_escape(from),
                    tsv_escape(to),
                    tsv_escape(rel)
                ),
                // A kind of its own, not a sixth column on "move": a build from
                // before numbered names skips a kind it doesn't know, but reads a
                // "move" row by its first five columns and would replay this one
                // onto the plain name, over the cloud clip the number avoids.
                PendingOp::Move {
                    from,
                    to,
                    rel,
                    to_rel: Some(to_rel),
                } => format!(
                    "{when}\tmove2\t{}\t{}\t{}\t{}",
                    tsv_escape(from),
                    tsv_escape(to),
                    tsv_escape(rel),
                    tsv_escape(to_rel)
                ),
                PendingOp::Rename { old, new } => {
                    format!("{when}\trename\t{}\t{}\t", tsv_escape(old), tsv_escape(new))
                }
                PendingOp::Purge { trip } => format!("{when}\tpurge\t{}\t\t", tsv_escape(trip)),
            };
            s.push_str(&line);
            s.push('\n');
        }
        write_atomic(path, &s)
    }

    /// Enqueue an op (idempotent — a duplicate op isn't queued twice).
    pub fn push(&mut self, when: i64, op: PendingOp) {
        if !self.rows.iter().any(|(_, o)| o == &op) {
            self.rows.push((when, op));
        }
    }

    pub fn count_for(&self, trip: &str) -> usize {
        self.rows.iter().filter(|(_, o)| o.trip() == trip).count()
    }

    /// Load → mutate → save under the state lock. Replay is a network op, so a
    /// reconcile must run it *outside* this and then drop the ops that landed —
    /// re-reading here keeps an op queued by another command in the meantime.
    pub fn update(path: &Path, f: impl FnOnce(&mut Pending)) -> io::Result<()> {
        let _g = state_guard();
        let mut p = Pending::load(path);
        f(&mut p);
        p.save(path)
    }
}

/// A cached cloud listing plus when it was fetched (`None` = never / unparseable).
pub struct CloudCache {
    pub checked: Option<i64>,
    pub files: FileSet,
}

/// Read a cloud cache: a `#checked\t<epoch>` header line then `rel\tsize` rows.
pub fn load_cloud_cache(path: &Path) -> CloudCache {
    let checked = fs::read_to_string(path).ok().and_then(|t| {
        t.lines()
            .find_map(|l| l.strip_prefix("#checked\t").and_then(|v| v.parse().ok()))
    });
    CloudCache {
        checked,
        files: FileSet::load(path), // FileSet::load skips the '#' header
    }
}

/// Write a cloud cache (timestamp header + the listing), atomically.
pub fn save_cloud_cache(path: &Path, checked: i64, files: &FileSet) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut s = format!("#checked\t{checked}\n");
    for (rel, size) in &files.files {
        s.push_str(&format!("{rel}\t{size}\n"));
    }
    write_atomic(path, &s)
}

/// The cached listings someone holds, as [`listing_guard`] hands them out.
static LISTED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static UNLISTED: Condvar = Condvar::new();

/// Held by a live cloud listing from before its fetch until it is saved, and by
/// every op that edits, moves or deletes a cached listing. An op's edit then lands
/// after a listing begun before the op's upload or delete instead of under it: a
/// listing saved whole over a Share's note put the shared clips back to "gone"
/// (#69). A guard holds only its own trips' caches, since a listing spans a
/// network fetch that an offline cloud can stretch to minutes. For the same
/// reason never take `state_guard` first and then this.
pub struct ListingGuard(Vec<PathBuf>);

/// Wait until none of `caches` is held, then hold them all at once, so a rename
/// holding two can't deadlock with another guard.
pub fn listing_guard(caches: &[&Path]) -> ListingGuard {
    let mut held = LISTED.lock().unwrap_or_else(|e| e.into_inner());
    while caches.iter().any(|c| held.contains(*c)) {
        held = UNLISTED.wait(held).unwrap_or_else(|e| e.into_inner());
    }
    let caches: Vec<PathBuf> = caches.iter().map(|c| c.to_path_buf()).collect();
    held.extend(caches.iter().cloned());
    ListingGuard(caches)
}

impl Drop for ListingGuard {
    fn drop(&mut self) {
        let mut held = LISTED.lock().unwrap_or_else(|e| e.into_inner());
        for c in &self.0 {
            held.remove(c);
        }
        UNLISTED.notify_all();
    }
}

/// Edit a cached cloud listing under its listing guard, keeping when it was
/// listed. A trip never listed has no cache to edit.
fn update_cloud_cache(path: &Path, f: impl FnOnce(&mut FileSet)) {
    let _g = listing_guard(&[path]);
    let cache = load_cloud_cache(path);
    if let Some(checked) = cache.checked {
        let mut files = cache.files;
        f(&mut files);
        let _ = save_cloud_cache(path, checked, &files);
    }
}

/// Drop `rels` from a cached cloud listing, for clips that just left the cloud
/// folder it describes. The cache is only rewritten by a live listing, so an op
/// that removes a clip must edit it too or the clip keeps counting (a delete
/// confirm would name footage that is gone, and a status would read the baseline
/// drop as a zombie to clean).
pub fn forget_in_cloud_cache(path: &Path, rels: &[String]) {
    update_cloud_cache(path, |files| {
        for rel in rels {
            files.remove(rel);
        }
    });
}

/// Add `rows` (rel, size) to a cached cloud listing, for clips an op just put in
/// the cloud folder it describes and verified there: the other half of
/// [`forget_in_cloud_cache`]. Without it a listing taken before a Share kept
/// counting the shared clips as gone, so an archived trip read "0 in cloud".
pub fn note_in_cloud_cache(path: &Path, rows: &[(String, u64)]) {
    update_cloud_cache(path, |files| {
        for (rel, size) in rows {
            files.insert(rel, *size);
        }
    });
}

/// Write `body` to `path` through a temp sibling + rename, so a reader never sees
/// a partial file. Mirrors `Ledger::save`.
///
/// The temp file is fsynced *before* the rename. Rename alone buys atomicity
/// against a concurrent reader, not durability against power loss: with delayed
/// allocation the rename can reach the disk before the data blocks, leaving a
/// zero-length file. That failure is not cosmetic here — an empty-but-present
/// baseline still counts as "a baseline exists", which deliberately suppresses the
/// first-run migration seed, so every archived clip in that trip reads as an
/// offline-delete zombie and gets offered for cloud deletion. Syncing the parent
/// directory too is what makes the rename itself durable.
pub(crate) fn write_atomic(path: &Path, body: &str) -> io::Result<()> {
    let tmp = temp_sibling(path);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(body.as_bytes()).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        crate::durable::sync_file(&f, &tmp).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp); // don't leave a stray temp behind
    })?;
    // Best-effort: not every filesystem allows opening a directory for sync, and a
    // failure here costs durability of the rename, not correctness of the content.
    if let Some(parent) = path.parent() {
        let _ = crate::durable::sync_dir(parent);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_live_copy_whose_mtime_was_set_back_survives_the_sweep() {
        let d = tempfile::tempdir().unwrap();
        let copy = d.path().join("GX010001.MP4.partial.AbC123");
        let f = fs::File::create(&copy).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        sweep_stale_partials(d.path());
        assert!(copy.exists());
    }

    #[test]
    fn an_abandoned_copy_is_swept_and_nothing_else() {
        let d = tempfile::tempdir().unwrap();
        for name in [
            "GX010001.MP4",
            "GX010001.MP4.partial.AbC123",
            "GX010001.partial",
            "x.partial.mp4",
        ] {
            fs::write(d.path().join(name), b"x").unwrap();
        }
        sweep_partials_changed_before(d.path(), now_epoch() + 1);
        assert_eq!(names(d.path()), vec!["GX010001.MP4"]);
    }
}
