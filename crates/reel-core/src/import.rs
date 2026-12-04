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
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Read/write granularity, and how often progress ticks.
const COPY_CHUNK: usize = 4 * 1024 * 1024;

/// A trip name comes from the UI; keep it a single path segment so it can't climb
/// out of the library root.
fn valid_trip(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

/// Make `dir` a trip: create it and drop a `.reel` marker if absent (idempotent).
fn ensure_project(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let marker = dir.join(".reel");
    if !marker.exists() {
        fs::write(marker, "reel project\n")?;
    }
    Ok(())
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

/// Copy `src` → `dest` through a temp sibling (so an interrupted copy never looks
/// complete), preserving mtime. `tick` gets the bytes copied so far after every
/// chunk, with `false`, and once more with `true` when the last chunk is written,
/// while the copy is synced and read back. Returns the BLAKE3 of the bytes read
/// off the card, once the copy on disk is proven to hash the same and its name is
/// durable everywhere up to `lib`. With `expect`, the bytes read off the card must
/// hash to it too, or `dest` is left as it was.
pub(crate) fn copy_clip(
    src: &Path,
    dest: &Path,
    lib: &Path,
    expect: Option<&blake3::Hash>,
    mut tick: impl FnMut(u64, bool),
) -> io::Result<blake3::Hash> {
    let Some(dir) = dest.parent() else {
        return Err(io::Error::other("a clip's destination has no folder"));
    };
    fs::create_dir_all(dir)?;
    let tmp = dest.with_extension("partial");
    let mut hasher = blake3::Hasher::new();
    {
        let mut r = File::open(src)?;
        let mut w = File::create(&tmp)?;
        let mut buf = vec![0u8; COPY_CHUNK];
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
        durable::sync_file(&w, &tmp)?;
    }
    let copied = hasher.finalize();
    let refuse = |why: &str| -> io::Result<blake3::Hash> {
        let _ = fs::remove_file(&tmp);
        Err(io::Error::new(io::ErrorKind::InvalidData, why.to_string()))
    };
    if expect.is_some_and(|want| *want != copied) {
        return refuse("the card file no longer holds the bytes it had when it was imported");
    }
    if durable::hash_from_disk(&tmp)? != copied {
        return refuse("the copy on disk doesn't match the card");
    }
    fs::rename(&tmp, dest)?;
    durable::sync_dirs_up_to(dir, lib)?;
    Ok(copied)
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
    let roots = card_roots(cfg);
    if roots.is_empty() {
        return Err("no card inserted".into());
    }
    let dir = cfg.lib.join(trip);
    ensure_project(&dir).map_err(|e| format!("couldn't create trip '{trip}': {e}"))?;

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

    // Plan: which in-window masters are new here, already here, or another trip's.
    let mut jobs: Vec<Job> = Vec::new();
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
        let kind = kind_of(&p);
        let base = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let dest = dir.join(&cfg.user).join(kind.dir()).join(&base);
        let bytes = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        // A byte-identical copy already sitting in the trip is a pre-ledger import:
        // record it and move on, so the ledger self-heals without re-copying.
        //
        // "Byte-identical" has to mean the content id, not the length. Same name +
        // same size is not the same clip: reformat a GoPro and it restarts at
        // `GX010001.MP4`, so a *different* clip of a coincidentally equal size
        // claims this one's id, is never copied, and the card original is then
        // cleared — `plan_reclaim` resolves it by content id, finds this row, and
        // its cloud gate hash-checks the old local file, which really is up there.
        // `fileid_of` is already computed for the source, so this costs one read of
        // a file we were about to trust.
        if dest.is_file()
            && fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) == bytes
            && fileid_of(&dest).ok().as_deref() == Some(fileid.as_str())
        {
            // Nothing was copied, so there is no proof to record: the wipe gate
            // compares the card file and this copy whole before trusting the row.
            let row = ledger_row(&fileid, trip, &cfg.user, kind.dir(), &base, bytes, at, None);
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

    for (i, job) in jobs.iter().enumerate() {
        let proof = copy_clip(&job.src, &job.dest, &cfg.lib, None, |done, checking| {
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
        })
        .map_err(|e| format!("copy failed for {}: {e}", job.base))?;
        record(&[ledger_row(
            &job.fileid,
            trip,
            &cfg.user,
            job.camera,
            &job.base,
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

    #[test]
    fn a_power_cut_between_copy_and_fsync_records_nothing() {
        let (_d, cfg, card) = card_with_one_clip();
        journal::reset();
        journal::crash_at_first_sync_under(&cfg.lib);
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
