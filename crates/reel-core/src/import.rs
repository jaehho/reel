//! Import a card's capture session into a trip: copy its masters into
//! `<lib>/<trip>/<user>/<camera>/`, dedup against the content-id ledger, and
//! preserve each clip's capture time. Pure engine — progress is reported through
//! a callback, so the GUI layer can stream it without reel-core taking a UI dep.
//!
//! A clip is recorded only once its bytes are proven on disk: hashed with BLAKE3
//! as they come off the card, synced, read back from the disk to the same hash,
//! and its new name synced into its directory. The hash goes in the ledger, where
//! the wipe gate (`wipe.rs`) checks it before the card copy can be deleted.
//!
//! Scope note: this copies masters only. The cameras' native `.LRF`/`.LRV`
//! proxies stay a separate step; the shared-cloud push that marks a trip "shared"
//! lives in `push.rs` and runs as its own action after import.

use crate::cards::card_roots;
use crate::config::Config;
use crate::durable;
use crate::idcache::IdCache;
use crate::ledger::{Ledger, LedgerRow, Tombstones};
use crate::media::{fileid_of, is_photo, kind_of, masters_under};
use crate::model::{ImportProgress, ImportResult};
use crate::organize::row_rel;
use crate::store::{load_cloud_cache, FileSet, PARTIAL_TAG};
use crate::sync::rel_of;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

/// A trip name comes from the UI; keep it a single path segment so it can't climb
/// out of the library root.
fn valid_trip(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn ledger_row(
    id: &str,
    trip: &str,
    person: &str,
    cam: &str,
    base: &str,
    bytes: u64,
    at: i64,
    proof: Option<&blake3::Hash>,
) -> LedgerRow {
    LedgerRow {
        id: id.to_string(),
        trip: trip.to_string(),
        person: person.to_string(),
        camera: cam.to_string(),
        base: base.to_string(),
        bytes: bytes.to_string(),
        captured: at.to_string(),
        imported_at: now_epoch().to_string(),
        blake3: proof.map(|h| h.to_hex().to_string()).unwrap_or_default(),
    }
}

/// One clip to copy: source on the card, its destination in the trip, and the
/// bookkeeping needed to ledger it once the bytes land.
struct Job {
    src: PathBuf,
    dest: PathBuf,
    fileid: String,
    camera: &'static str,
    base: String,
    bytes: u64,
    at: i64,
}

/// How far [`Publish::Beside`] counts before it gives up on a free name.
pub(crate) const MAX_SAME_NAME: u32 = 9_999;

/// How a proven copy takes its name in the library.
pub(crate) enum Publish<'a> {
    /// Over whatever holds the name: Copy again, replacing a library copy that no
    /// longer hashes to what its import recorded.
    Over,
    /// Never over another file. The copy takes the first of `dest`,
    /// `<stem>-2.<ext>`, `<stem>-3.<ext>`, … that no file holds and that the
    /// predicate does not reserve, as photo importers name duplicates.
    Beside(&'a dyn Fn(&Path) -> bool),
}

/// `dest` for `n` 1, else `<stem>-<n>.<ext>` beside it.
pub(crate) fn numbered(dest: &Path, n: u32) -> PathBuf {
    if n == 1 {
        return dest.to_path_buf();
    }
    let mut name = dest.file_stem().unwrap_or_default().to_os_string();
    name.push(format!("-{n}"));
    if let Some(ext) = dest.extension() {
        name.push(".");
        name.push(ext);
    }
    dest.with_file_name(name)
}

/// The `n` for which [`numbered`] gives `p` from `dest`: 1 for `dest` itself.
pub(crate) fn number_in(p: &Path, dest: &Path) -> Option<u32> {
    if p == dest {
        return Some(1);
    }
    let name = p.file_name()?.to_str()?;
    let rest = name
        .strip_prefix(dest.file_stem()?.to_str()?)?
        .strip_prefix('-')?;
    let digits = match dest.extension() {
        Some(ext) => rest.strip_suffix(ext.to_str()?)?.strip_suffix('.')?,
        None => rest,
    };
    let n: u32 = digits.parse().ok()?;
    (n > 1 && numbered(dest, n) == p).then_some(n)
}

/// The files in `dest`'s folder under `dest`'s name or a numbered one.
pub(crate) fn named_alike(dest: &Path) -> Vec<PathBuf> {
    let Some(entries) = dest.parent().and_then(|d| fs::read_dir(d).ok()) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| number_in(p, dest).is_some())
        .collect();
    found.sort();
    found
}

/// A copy of the clip in `at` under a lower number than `at`'s, with the same
/// bytes: one that an import of the same clip running at the same time published
/// first. Only a lower number counts, so of two such copies the lower one is the
/// one that stays.
fn earlier_twin(at: &Path, dest: &Path, fileid: &str, proof: &blake3::Hash) -> Option<PathBuf> {
    let mine = number_in(at, dest)?;
    let bytes = fs::metadata(at).ok()?.len();
    named_alike(dest).into_iter().find(|f| {
        number_in(f, dest).is_some_and(|n| n < mine)
            && fs::metadata(f).is_ok_and(|m| m.is_file() && m.len() == bytes)
            && fileid_of(f).ok().as_deref() == Some(fileid)
            && durable::hash_file(f).ok().as_ref() == Some(proof)
    })
}

/// Remove the copies an import cut off mid-copy left in `dir` under `prefix`. A
/// copy in progress holds a lock on its temp file from before its first byte, and
/// a killed process's lock is gone, so a temp file with bytes in it that takes the
/// lock belongs to no live import.
fn sweep_abandoned_copies(dir: &Path, prefix: &std::ffi::OsStr) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for p in entries.filter_map(|e| Some(e.ok()?.path())) {
        let ours = p
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(prefix.as_encoded_bytes()));
        if !ours {
            continue;
        }
        let Ok(f) = File::open(&p) else { continue };
        if f.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) && f.try_lock().is_ok() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// Give the proven copy in `tmp` the first free name from `dest` on. A name is
/// taken with a rename that refuses to replace a file (tempfile's
/// `persist_noclobber`: renameat2 with RENAME_NOREPLACE, or a hard link and an
/// unlink where the filesystem lacks that), so a name another writer took after
/// it was checked fails here with `AlreadyExists`, and the copy tries the next.
fn publish_beside(
    mut tmp: NamedTempFile,
    dest: &Path,
    reserved: &dyn Fn(&Path) -> bool,
) -> io::Result<PathBuf> {
    for n in 1..=MAX_SAME_NAME {
        let at = numbered(dest, n);
        if reserved(&at) {
            continue;
        }
        match tmp.persist_noclobber(&at) {
            Ok(_) => return Ok(at),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => tmp = e.file,
            Err(e) => return Err(e.error),
        }
    }
    Err(io::Error::other(format!(
        "{} and its numbered names up to -{MAX_SAME_NAME} are all taken",
        dest.display()
    )))
}

/// Copy `src` beside `dest` into a temp file of its own, so an interrupted copy
/// never looks complete and two writers never share one, preserving mtime. `tick`
/// gets the bytes copied so far after every chunk, with `false`, and once more
/// with `true` when the last chunk is written, while the copy is synced and read
/// back. Once the copy on disk is proven to hash the same as the bytes read off
/// the card, it takes a name as `publish` says, made durable everywhere up to
/// `lib`. Returns that path and the hash. With `expect`, the bytes read off the
/// card must hash to it too, or nothing is published.
pub(crate) fn copy_clip(
    src: &Path,
    dest: &Path,
    lib: &Path,
    expect: Option<&blake3::Hash>,
    publish: Publish,
    mut tick: impl FnMut(u64, bool),
) -> io::Result<(PathBuf, blake3::Hash)> {
    let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(io::Error::other("a clip's destination has no folder"));
    };
    fs::create_dir_all(dir)?;
    crate::store::sweep_stale_partials(dir);
    let mut prefix = name.to_os_string();
    prefix.push(PARTIAL_TAG);
    sweep_abandoned_copies(dir, &prefix);
    // tempfile makes its files 0o600; a clip keeps the mode `File::create` gave
    // it, 0o666 less the umask, so the library reads as it always has.
    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)?;
    tmp.as_file().lock()?;
    let mut hasher = blake3::Hasher::new();
    {
        let mut r = File::open(src)?;
        let w = tmp.as_file_mut();
        let mut buf = vec![0u8; durable::READ_CHUNK];
        let mut done = 0u64;
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            w.write_all(&buf[..n])?;
            done += n as u64;
            tick(done, false);
        }
        tick(done, true);
        // Capture time rides on mtime; keep it so the imported clip still clusters
        // and sorts like it did on the card.
        if let Ok(mt) = fs::metadata(src).and_then(|m| m.modified()) {
            let _ = w.set_modified(mt);
        }
    }
    durable::sync_file(tmp.as_file(), tmp.path())?;
    let copied = hasher.finalize();
    // Every return before the copy is published drops `tmp`, which removes it.
    let refuse = |why: &str| -> io::Result<(PathBuf, blake3::Hash)> {
        Err(io::Error::new(io::ErrorKind::InvalidData, why.to_string()))
    };
    if expect.is_some_and(|want| *want != copied) {
        return refuse("the card file no longer holds the bytes it had when it was imported");
    }
    if durable::hash_from_disk(tmp.path())? != copied {
        return refuse("the copy on disk doesn't match the card");
    }
    let at = match publish {
        Publish::Over => {
            tmp.persist(dest).map_err(|e| e.error)?;
            dest.to_path_buf()
        }
        Publish::Beside(reserved) => publish_beside(tmp, dest, reserved)?,
    };
    durable::sync_dirs_up_to(dir, lib)?;
    Ok((at, copied))
}

/// The trip-relative names in `trip` that clips hold where no file may be: a
/// clip archived or freed locally keeps its ledger row and its cloud copy, and
/// Share would push a new clip under that name over the only copy. A file on disk
/// needs no entry here; a publish that refuses to replace it covers that. Every
/// way a clip enters a trip (import, Move, merge) keeps clear of these names.
pub(crate) fn held_names(cfg: &Config, ledger: &Ledger, trip: &str) -> HashSet<String> {
    let mut held: HashSet<String> = ledger
        .rows
        .iter()
        .filter(|r| r.trip == trip)
        .map(|r| row_rel(&r.person, &r.camera, &r.base))
        .collect();
    held.extend(FileSet::load(&cfg.base_path(trip)).files.into_keys());
    held.extend(
        load_cloud_cache(&cfg.cloud_cache_path(trip))
            .files
            .files
            .into_keys(),
    );
    held
}

/// Copy every master captured in `[w0, w1]` on the inserted card into `trip`,
/// skipping clips already owned (here or elsewhere). Creates the trip if new.
/// Returns a summary; `on` streams per-chunk progress.
pub fn import_window(
    cfg: &Config,
    trip: &str,
    w0: i64,
    w1: i64,
    mut on: impl FnMut(ImportProgress),
) -> Result<ImportResult, String> {
    if !valid_trip(trip) {
        return Err(format!("invalid trip name: {trip:?}"));
    }
    let _claim = crate::busy::share(cfg, &[trip], "Import")?;
    let roots = card_roots(cfg);
    if roots.is_empty() {
        return Err("no card inserted".into());
    }
    let dir = cfg.lib.join(trip);
    crate::trips::ensure_trip(&dir).map_err(|e| format!("couldn't create trip '{trip}': {e}"))?;

    let mut ledger = Ledger::load(&cfg.ledger_path());
    let tombs = Tombstones::load(&cfg.tombstones_path());
    // The card scan just read these ids; unchanged files are not hashed again.
    // The destination check below still hashes directly.
    let mut ids = IdCache::load(cfg);
    // Rows go into the ledger on disk one clip at a time, each as soon as its clip
    // is proven, through `Ledger::update`: the copy loop below moves gigabytes, and
    // holding the ledger across it would let our stale copy overwrite a delete's
    // tombstoning that landed in the meantime, while an import that stops partway
    // still keeps the proofs it already made. The local `ledger` stays updated
    // too, so the planning loop's dedup checks still see what we've already claimed
    // in this run.
    let record = |rows: &[LedgerRow]| {
        Ledger::update(&cfg.ledger_path(), |l| {
            for row in rows {
                l.upsert(row.clone());
            }
        })
        .map_err(|e| format!("couldn't write ledger: {e}"))
    };
    let mut here_rows: Vec<LedgerRow> = Vec::new();
    let held = held_names(cfg, &ledger, trip);

    // Plan: which in-window masters are new here, already here, or another trip's.
    let mut jobs: Vec<Job> = Vec::new();
    let mut in_this_import: HashSet<String> = HashSet::new();
    let mut skipped_here = 0usize;
    let mut skipped_other = 0usize;

    for (at, p) in masters_under(&roots) {
        if at < w0 || at > w1 {
            continue;
        }
        let fileid = match ids.fileid(&p) {
            Ok(id) => id,
            Err(_) => continue, // unreadable on the card; leave it
        };
        // Deleted for good: skip it silently, so footage you threw away can't be
        // re-imported just because its ledger row is gone.
        if tombs.contains(&fileid) {
            continue;
        }
        match ledger.trip_of(&fileid) {
            Some(o) if o == trip => {
                skipped_here += 1;
                continue;
            }
            Some(_) => {
                skipped_other += 1;
                continue;
            }
            None => {}
        }
        // The same clip twice on one card, in two of its folders, is copied once.
        if !in_this_import.insert(fileid.clone()) {
            skipped_here += 1;
            continue;
        }
        let kind = kind_of(&p);
        let base = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let dest = dir.join(&cfg.user).join(kind.dir()).join(&base);
        let bytes = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        // A byte-identical copy already sitting in the trip, under the clip's name
        // or a numbered one, is a pre-ledger import: record it and move on, so the
        // ledger self-heals without re-copying.
        //
        // "Byte-identical" has to mean the content id, not the length. Same name +
        // same size is not the same clip: reformat a GoPro and it restarts at
        // `GX010001.MP4`, so a *different* clip of a coincidentally equal size
        // claims this one's id, is never copied, and the card original is then
        // cleared — `plan_reclaim` resolves it by content id, finds this row, and
        // its cloud gate hash-checks the old local file, which really is up there.
        // `fileid_of` is already computed for the source, so this costs one read of
        // a file we were about to trust.
        let here = named_alike(&dest).into_iter().find(|f| {
            fs::metadata(f).is_ok_and(|m| m.is_file() && m.len() == bytes)
                && fileid_of(f).ok().as_deref() == Some(fileid.as_str())
        });
        if let Some(name) = here
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
        {
            // Nothing was copied, so there is no proof to record: the wipe gate
            // compares the card file and this copy whole before trusting the row.
            let row = ledger_row(&fileid, trip, &cfg.user, kind.dir(), name, bytes, at, None);
            ledger.upsert(row.clone());
            here_rows.push(row);
            skipped_here += 1;
            continue;
        }
        jobs.push(Job {
            src: p,
            dest,
            fileid,
            camera: kind.dir(),
            base,
            bytes,
            at,
        });
    }

    ids.save();
    if !here_rows.is_empty() {
        record(&here_rows)?;
    }

    let grand_total: u64 = jobs.iter().map(|j| j.bytes).sum();
    let file_count = jobs.len();
    let mut copied = 0usize;
    let mut photos = 0usize;
    let mut copied_bytes = 0u64;
    let mut renamed: Vec<String> = Vec::new();

    for (i, job) in jobs.iter().enumerate() {
        let reserved = |p: &Path| rel_of(p, &dir).is_some_and(|rel| held.contains(&rel));
        let (at, proof) = copy_clip(
            &job.src,
            &job.dest,
            &cfg.lib,
            None,
            Publish::Beside(&reserved),
            |done, checking| {
                on(ImportProgress {
                    file: job.base.clone(),
                    file_index: i + 1,
                    file_count,
                    bytes_done: done,
                    bytes_total: job.bytes,
                    copied_bytes: copied_bytes + done,
                    total_bytes: grand_total,
                    checking,
                })
            },
        )
        .map_err(|e| format!("copy failed for {}: {e}", job.base))?;
        let at = match earlier_twin(&at, &job.dest, &job.fileid, &proof) {
            Some(twin) => {
                fs::remove_file(&at)
                    .and_then(|()| durable::sync_dir(at.parent().unwrap_or(&dir)))
                    .map_err(|e| format!("couldn't remove a second copy of {}: {e}", job.base))?;
                twin
            }
            None => at,
        };
        let name = at.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if name != job.base {
            crate::log::event(
                crate::log::Level::Info,
                "engine",
                "import: a clip's name was taken, so its copy has the next free one",
                Some(serde_json::json!({
                    "card": job.src.display().to_string(),
                    "local": at.display().to_string(),
                })),
            );
            renamed.push(name.to_string());
        }
        record(&[ledger_row(
            &job.fileid,
            trip,
            &cfg.user,
            job.camera,
            name,
            job.bytes,
            job.at,
            Some(&proof),
        )])?;
        copied += 1;
        if is_photo(&job.src) {
            photos += 1;
        }
        copied_bytes += job.bytes;
    }

    Ok(ImportResult {
        trip: trip.to_string(),
        copied,
        bytes: copied_bytes,
        skipped_here,
        skipped_other,
        photos,
        renamed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::journal;
    use std::time::Duration;

    const AT: i64 = 1_700_000_000;

    /// A card holding one clip, and an empty library and state folder.
    fn card_with_one_clip() -> (tempfile::TempDir, Config, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let dcim = d.path().join("card/DCIM");
        fs::create_dir_all(&dcim).unwrap();
        let card = dcim.join("DJI_0001.MP4");
        fs::write(&card, vec![0xA1u8; 2_000_000]).unwrap();
        File::options()
            .write(true)
            .open(&card)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(AT as u64))
            .unwrap();
        let cfg = Config {
            lib: d.path().join("Videos"),
            remote: "test:cloud".into(),
            user: "jaeho".into(),
            state_dir: d.path().join("state"),
            cache_dir: d.path().join("cache"),
            session_gap: 21600,
            dji_sd: Some(dcim),
            gopro_sd: None,
            media_user: "jaeho".into(),
        };
        (d, cfg, card)
    }

    fn local_copy(cfg: &Config, row: &LedgerRow) -> PathBuf {
        cfg.lib
            .join(&row.trip)
            .join(&row.person)
            .join(&row.camera)
            .join(&row.base)
    }

    fn assert_every_row_holds_the_card_bytes(cfg: &Config, card: &Path) {
        let want = fs::read(card).unwrap();
        for row in Ledger::load(&cfg.ledger_path()).rows {
            assert!(
                fs::read(local_copy(cfg, &row)).ok() == Some(want.clone()),
                "the ledger records {} but its bytes did not survive the cut",
                row.base
            );
        }
    }

    #[test]
    fn a_power_cut_right_after_import_leaves_every_recorded_clip_whole() {
        let (_d, cfg, card) = card_with_one_clip();
        journal::reset();
        import_window(&cfg, "bali", AT, AT, |_| {}).unwrap();
        journal::power_cut(&cfg.lib);

        assert_every_row_holds_the_card_bytes(&cfg, &card);
        let plan = crate::wipe::plan_reclaim(&cfg, None, true, |_| {}).unwrap();
        let want = fs::read(&card).unwrap();
        let ledger = Ledger::load(&cfg.ledger_path());
        for f in &plan.files {
            let row = ledger.row_of(&fileid_of(Path::new(f)).unwrap()).unwrap();
            assert!(
                fs::read(local_copy(&cfg, row)).unwrap() == want,
                "the wipe plan would delete {f} with no whole copy left"
            );
        }
    }

    /// A trip is listed by its `.reel` marker, and its marks are the owner's
    /// work: both outlive a power cut right after they were written.
    #[test]
    fn a_power_cut_keeps_a_new_trips_marker_and_its_marks() {
        let (_d, cfg, _card) = card_with_one_clip();
        journal::reset();
        import_window(&cfg, "bali", AT, AT, |_| {}).unwrap();
        let trip = cfg.lib.join("bali");
        let marks = vec![crate::model::Mark {
            master: trip.join("jaeho/dji/DJI_0001.MP4").display().to_string(),
            start: 1.0,
            end: 2.5,
            label: "jump".into(),
        }];
        crate::review::write_marks(&trip, &marks).unwrap();
        let written = fs::read_to_string(trip.join("marks.tsv")).unwrap();
        journal::power_cut(&cfg.lib);

        assert_eq!(
            fs::read_to_string(trip.join(".reel")).unwrap(),
            "reel project\n"
        );
        assert_eq!(fs::read_to_string(trip.join("marks.tsv")).unwrap(), written);
    }

    #[test]
    fn a_power_cut_between_copy_and_fsync_records_nothing() {
        let (_d, cfg, card) = card_with_one_clip();
        journal::reset();
        // Under the owner's folder, past the trip's marker, which is synced first.
        let mine = cfg.lib.join("bali/jaeho");
        fs::create_dir_all(&mine).unwrap();
        journal::crash_at_first_sync_under(&mine);
        let cut = import_window(&cfg, "bali", AT, AT, |_| {});
        journal::power_cut(&cfg.lib);

        assert!(
            Ledger::load(&cfg.ledger_path()).rows.is_empty(),
            "a clip whose bytes never reached the disk was recorded"
        );
        assert!(cut.is_err(), "the import stops at the cut");
        assert!(
            !cfg.lib.join("bali/jaeho/dji/DJI_0001.MP4").exists(),
            "an unsynced copy never takes the clip's name"
        );

        journal::reset();
        let again = import_window(&cfg, "bali", AT, AT, |_| {}).unwrap();
        assert_eq!(again.copied, 1, "the next import copies the clip again");
        assert_every_row_holds_the_card_bytes(&cfg, &card);
    }
}
