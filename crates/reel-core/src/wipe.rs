//! Reclaim space on the card: delete the masters that are verified-imported AND
//! confirmed in the shared cloud, leaving anything unproven untouched. Two steps,
//! mirroring the script's `wipe`: `plan_reclaim` matches card files to their
//! local copies and cloud-checks them (no deletion), then `commit_reclaim` removes
//! exactly the planned files. Pure engine — progress streams through a callback.
//!
//! Only ledger-known masters with a matching local copy and a verified cloud copy
//! are ever deleted; a card file that's unimported, mismatched, or missing from
//! the cloud stays put. Losing the only copy of footage is unrecoverable, so the
//! cloud check aborts the whole reclaim on the first miss.
//!
//! "Matching" means the bytes, not the size: the local copy has to hash to the
//! BLAKE3 its ledger row recorded when import read the card. A row from before
//! imports hashed has nothing to compare against, so planning compares that card
//! file with its local copy whole and records the hash when they match; until
//! then, commit refuses it. A clip whose local copy is there but differs is named
//! in the plan, and `recopy_from_card` copies it again when its card file still
//! holds the bytes recorded at import.

use crate::cards::{card_panoramas, card_roots, RawPano};
use crate::config::Config;
use crate::durable::hash_file_counting;
use crate::import::{copy_clip, Publish};
use crate::ledger::{Ledger, LedgerRow};
use crate::media::{fileid_of, is_photo, masters_under, proxy_path};
use crate::model::{
    ImportProgress, ReclaimPlan, ReclaimResult, RecopyResult, WipePhase, WipeProgress,
};
use crate::rclone;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often the hashing's progress is reported: a few redraws a second.
const REDRAW_EVERY: Duration = Duration::from_millis(200);

fn base_of(p: &Path) -> String {
    p.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

/// Where the ledger says `row`'s local copy lives.
fn local_copy(cfg: &Config, row: &LedgerRow) -> PathBuf {
    cfg.lib
        .join(&row.trip)
        .join(&row.person)
        .join(&row.camera)
        .join(&row.base)
}

/// Where the last plan wrote what it proved for each file it cleared, one line
/// each: the card path, then for a master its content id and its local copy's
/// [`stamp`] (both empty for a panorama frame, which rides its photo's fate).
/// Commit deletes only what this vouches for, so a card swapped at the confirm
/// dialog, or a local copy that changed while it was open, deletes nothing.
fn plan_memo(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("reclaim-plan.tsv")
}

/// What changes when a file's bytes do: a write moves its size or ctime, which no
/// caller can set back, and a replacement moves its inode.
fn stamp(p: &Path) -> Option<String> {
    let m = fs::metadata(p).ok()?;
    Some(format!(
        "{}:{}:{}.{:09}",
        m.ino(),
        m.len(),
        m.ctime(),
        m.ctime_nsec()
    ))
}

/// Can `recopy_from_card` mend `row`'s local copy? Only with a hash recorded at
/// import, which the card file has to match before anything is replaced; a row
/// without one leaves no way to tell whether the card or the copy went bad. And
/// only when no other row puts its clip at the same local path, where a copy for
/// one would overwrite the other's.
fn recopyable(ledger: &Ledger, row: &LedgerRow) -> bool {
    row.proof().is_some()
        && !ledger.rows.iter().any(|r| {
            r.id != row.id
                && (&r.trip, &r.person, &r.camera, &r.base)
                    == (&row.trip, &row.person, &row.camera, &row.base)
        })
}

/// Confirm `<lib>/<trip>/<rels…>` all hash-match in `<remote>/<trip>`, streaming
/// rclone's per-file check progress. The `--files-from` list scopes the check to
/// exactly the masters we're about to delete off the card.
fn verify_in_cloud(
    cfg: &Config,
    trip: &str,
    rels: &[String],
    on: &mut impl FnMut(WipeProgress),
) -> Result<(), String> {
    // `trip` here is a ledger `row.trip`, read from a TSV shared with the legacy
    // script and never validated on the way in. Unlike every other entry point in
    // these modules it isn't guarded, yet it lands in a `.wipe-check-{trip}.lst`
    // filename and in `lib`/`remote` paths — so a crafted `../../x` would escape the
    // state dir and misdirect the check. Refuse it; a reclaim that can't prove a
    // backup deletes nothing.
    if trip.is_empty() || trip.contains(['/', '\\']) || trip == "." || trip == ".." {
        return Err(format!("ledger has a bad trip name: {trip:?}"));
    }
    rclone::remote_ok(&cfg.remote)?;
    fs::create_dir_all(&cfg.state_dir).ok();
    let list = cfg.state_dir.join(format!(".wipe-check-{trip}.lst"));
    fs::write(&list, format!("{}\n", rels.join("\n")))
        .map_err(|e| format!("couldn't stage cloud check: {e}"))?;

    let lib_trip = cfg.lib.join(trip);
    let remote_trip = format!("{}/{}", cfg.remote.trim_end_matches('/'), trip);
    let args: Vec<OsString> = vec![
        "check".into(),
        "--files-from".into(),
        list.as_os_str().to_os_string(),
        "--one-way".into(),
        lib_trip.as_os_str().to_os_string(),
        remote_trip.into(),
    ];
    let ok = rclone::stream(args, |v| {
        let s = &v["stats"];
        on(WipeProgress {
            phase: WipePhase::Verify,
            done: s["checks"].as_u64().unwrap_or(0),
            total: s["totalChecks"].as_u64().unwrap_or(0),
            label: trip.to_string(),
            bytes_done: 0,
            bytes_total: 0,
        });
    });
    let _ = fs::remove_file(&list);
    match ok {
        Ok(true) => Ok(()),
        // As in Archive: Share is the step that loses a clip when two ledger rows
        // record one file, so the refusal must not send the owner there.
        Ok(false) => Err(match crate::push::doubled_paths(cfg, trip) {
            Some(doubled) => format!(
                "'{trip}' isn't fully in the cloud, and Share would replace a clip there: {doubled}. {}; nothing deleted",
                crate::push::doubled_paths_advice(cfg, trip)
            ),
            None => format!("'{trip}' isn't fully in the cloud — Share it first; nothing deleted"),
        }),
        Err(e) => Err(e),
    }
}

/// What a card file's ledger row proves about its local copy.
enum Proof {
    /// The local copy hashes to the hash recorded when it was copied.
    Recorded,
    /// The row has no hash, and the card file and the local copy hash the same.
    Matched(blake3::Hash),
    /// Nothing shown: the hashes differ, or a file can't be read.
    Differs,
}

/// `read` gets the bytes of each chunk hashed, of the local copy and then, for a
/// row with no hash, of the card file.
fn prove(row: &LedgerRow, card: &Path, local: &Path, mut read: impl FnMut(u64)) -> Proof {
    let Ok(here) = hash_file_counting(local, &mut read) else {
        return Proof::Differs;
    };
    match row.proof() {
        Some(recorded) if recorded == here => Proof::Recorded,
        Some(_) => Proof::Differs,
        None => match hash_file_counting(card, &mut read) {
            Ok(there) if there == here => Proof::Matched(here),
            _ => Proof::Differs,
        },
    }
}

/// A card capture whose ledger row puts a local copy of the same size in the
/// library, waiting to be hashed.
struct Placed<'a> {
    card: &'a Path,
    size: u64,
    fid: String,
    row: &'a LedgerRow,
    local: PathBuf,
}

impl Placed<'_> {
    /// What [`prove`] reads for it: the local copy, and the card file too for a
    /// row with no hash.
    fn bytes_to_hash(&self) -> u64 {
        if self.row.proof().is_some() {
            self.size
        } else {
            2 * self.size
        }
    }
}

/// Work out what a reclaim would delete. `window` scopes it to one capture
/// session (`[w0, w1]`, as the card panel offers per session); `None` considers
/// every master on the card. With `offline` true the cloud check is skipped — the
/// card's footage then rests on a single local copy, so the caller must warn.
pub fn plan_reclaim(
    cfg: &Config,
    window: Option<(i64, i64)>,
    offline: bool,
    mut on: impl FnMut(WipeProgress),
) -> Result<ReclaimPlan, String> {
    let roots = card_roots(cfg);
    if roots.is_empty() {
        return Err("no card inserted".into());
    }
    let _ = fs::remove_file(plan_memo(cfg));
    // Captures eligible for reclaim — videos and photos both. `masters_under`
    // skips the PANORAMA/ source frames; those are swept below, riding the fate of
    // their stitched photo (which we did import) rather than matched on their own.
    let mut files = masters_under(&roots);
    if let Some((w0, w1)) = window {
        files.retain(|(at, _)| *at >= w0 && *at <= w1);
    }
    if files.is_empty() {
        return Err("no footage on the card for this selection".into());
    }

    let ledger = Ledger::load(&cfg.ledger_path());
    let mut ok: Vec<(PathBuf, u64)> = Vec::new();
    let mut memo = String::new();
    let mut matched: Vec<(String, blake3::Hash)> = Vec::new();
    let mut cloud_rels: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut not_imported = 0usize;
    let mut missing_locally = 0usize;
    let mut mismatched: Vec<String> = Vec::new();
    let mut recopy: Vec<String> = Vec::new();

    // A clip whose local copy is there but not proven to hold the card's bytes
    // stays on the card, named, and Copy again is offered where it can mend it.
    let mut refuse = |card: &Path, local: &Path, row: &LedgerRow| {
        crate::log::event(
            crate::log::Level::Warn,
            "engine",
            "reclaim: local copy not proven to match the card",
            Some(serde_json::json!({
                "card": card.display().to_string(),
                "local": local.display().to_string(),
                "recorded": row.proof().is_some(),
            })),
        );
        mismatched.push(card.display().to_string());
        if recopyable(&ledger, row) {
            recopy.push(card.display().to_string());
        }
    };

    // Match each card capture to its local copy via the ledger, first by content
    // id, which reads a little of each card file, so that the hashing after it,
    // which reads whole files, knows how many bytes it has ahead. Only files we
    // can place AND whose local copy is proven to hold their bytes are eligible;
    // the rest stay on the card. The local path and cloud rel use the ledger's
    // recorded `person/camera/base`.
    let total = files.len() as u64;
    let mut placed: Vec<Placed> = Vec::new();
    for (i, (_, path)) in files.iter().enumerate() {
        on(WipeProgress {
            phase: WipePhase::Identify,
            done: i as u64,
            total,
            label: base_of(path),
            bytes_done: 0,
            bytes_total: 0,
        });
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let Ok(fid) = fileid_of(path) else {
            not_imported += 1;
            continue;
        };
        let Some(row) = ledger.row_of(&fid) else {
            not_imported += 1;
            continue;
        };
        let local = local_copy(cfg, row);
        let Ok(local_size) = fs::metadata(&local).map(|m| m.len()) else {
            missing_locally += 1;
            continue;
        };
        if local_size != size {
            refuse(path, &local, row);
            continue;
        }
        placed.push(Placed {
            card: path,
            size,
            fid,
            row,
            local,
        });
    }

    let count = placed.len() as u64;
    let bytes_total: u64 = placed.iter().map(Placed::bytes_to_hash).sum();
    let mut bytes_done = 0u64;
    // Hashing reads a chunk in a few milliseconds from a fast disk; a report per
    // chunk would redraw the bar hundreds of times a second.
    let mut shown: Option<Instant> = None;
    for (i, p) in placed.iter().enumerate() {
        let label = base_of(p.card);
        let start = bytes_done;
        let mut tick = |read: u64| {
            bytes_done += read;
            if read > 0 && shown.is_some_and(|t| t.elapsed() < REDRAW_EVERY) {
                return;
            }
            shown = Some(Instant::now());
            on(WipeProgress {
                phase: WipePhase::Match,
                done: i as u64,
                total: count,
                label: label.clone(),
                bytes_done,
                bytes_total,
            });
        };
        tick(0);
        let proof = prove(p.row, p.card, &p.local, &mut tick);
        // A read that failed partway left the rest of this file unread.
        bytes_done = start + p.bytes_to_hash();
        match proof {
            Proof::Recorded => {}
            Proof::Matched(h) => matched.push((p.fid.clone(), h)),
            Proof::Differs => {
                refuse(p.card, &p.local, p.row);
                continue;
            }
        }
        let Some(local_stamp) = stamp(&p.local) else {
            missing_locally += 1;
            continue;
        };
        memo.push_str(&format!("{}\t{}\t{local_stamp}\n", p.card.display(), p.fid));
        ok.push((p.card.to_path_buf(), p.size));
        cloud_rels
            .entry(p.row.trip.clone())
            .or_default()
            .push(format!("{}/{}/{}", p.row.person, p.row.camera, p.row.base));
    }
    if let Some(last) = placed.last() {
        on(WipeProgress {
            phase: WipePhase::Match,
            done: count,
            total: count,
            label: base_of(last.card),
            bytes_done,
            bytes_total,
        });
    }

    if !matched.is_empty() {
        Ledger::update(&cfg.ledger_path(), |l| {
            for (id, h) in &matched {
                l.record_proof(id, h);
            }
        })
        .map_err(|e| format!("couldn't record the verified copies: {e}"))?;
    }

    // With nothing imported there is nothing to say but that. A plan with nothing
    // to delete but imported clips left behind still goes back, so the owner sees
    // which clips stay and why.
    if ok.is_empty() && missing_locally == 0 && mismatched.is_empty() {
        return Err(
            "nothing here is verified-imported yet — import and share these clips first".into(),
        );
    }

    // Cloud gate: every master must hash-match in its trip's cloud, or we plan no
    // deletion at all. Conservative on purpose.
    if !offline {
        for (trip, rels) in &cloud_rels {
            verify_in_cloud(cfg, trip, rels, &mut on)?;
        }
    }

    let mut bytes: u64 = ok.iter().map(|(_, s)| *s).sum();
    let mut files: Vec<String> = ok.iter().map(|(p, _)| p.display().to_string()).collect();

    // Sweep each cleared panorama's raw source frames off the card too. DJI keeps a
    // panorama's frames under PANORAMA/<seq>/ and the finished, stitched image as an
    // ordinary photo beside the videos — we imported the photo, so the frames would
    // otherwise linger. They ride the photo's fate: swept only once that photo is
    // itself cleared-safe (in `ok`, so it passed import + local + the cloud gate).
    //
    // The pairing is checked against *every* photo on the card, not just the ones
    // being cleared: the 4-digit seq is a per-camera counter, so it recurs (another
    // card, an ordinary photo numbered the same), and a cleared photo must not vouch
    // for some other capture's frames.
    let safe_photos: BTreeSet<&Path> = ok
        .iter()
        .map(|(p, _)| p.as_path())
        .filter(|p| is_photo(p))
        .collect();
    if !safe_photos.is_empty() {
        let card_photos: Vec<(i64, PathBuf)> = masters_under(&roots)
            .into_iter()
            .filter(|(_, p)| is_photo(p))
            .collect();
        for raw in card_panoramas(&roots) {
            if pano_cleared(&raw, &card_photos, &safe_photos) {
                for photo in raw.photos {
                    bytes += fs::metadata(&photo).map(|m| m.len()).unwrap_or(0);
                    memo.push_str(&format!("{}\t\t\n", photo.display()));
                    files.push(photo.display().to_string());
                }
            }
        }
    }

    crate::store::write_atomic(&plan_memo(cfg), &memo)
        .map_err(|e| format!("couldn't record the plan: {e}"))?;
    Ok(ReclaimPlan {
        bytes,
        files,
        trips: cloud_rels.keys().cloned().collect(),
        not_imported,
        missing_locally,
        mismatched,
        recopy,
        offline,
    })
}

/// A clip Copy again will copy: its card file, its local copy, its trip folder,
/// the proof of what the card held, and its size.
type RecopyJob = (PathBuf, PathBuf, PathBuf, blake3::Hash, u64);

/// What Copy again would copy of `files`, and a line for each it can't.
fn plan_recopy(cfg: &Config, roots: &[PathBuf], files: &[String]) -> (Vec<RecopyJob>, Vec<String>) {
    let ledger = Ledger::load(&cfg.ledger_path());
    let mut left: Vec<String> = Vec::new();
    let mut jobs: Vec<RecopyJob> = Vec::new();
    for f in files {
        let card = PathBuf::from(f);
        let row = fileid_of(&card).ok().and_then(|id| ledger.row_of(&id));
        let proof = row.and_then(|r| r.proof());
        match (row, proof) {
            (Some(row), Some(proof))
                if roots.iter().any(|r| under(&card, r)) && recopyable(&ledger, row) =>
            {
                let bytes = fs::metadata(&card).map(|m| m.len()).unwrap_or(0);
                jobs.push((
                    card,
                    local_copy(cfg, row),
                    cfg.lib.join(&row.trip),
                    proof,
                    bytes,
                ));
            }
            _ => left.push(format!(
                "{}: not a clip reel can copy again",
                base_of(&card)
            )),
        }
    }
    (jobs, left)
}

/// Copy each of `files`, card paths a plan listed in `recopy`, over its local
/// copy again, through the same copy, sync and read-back as an import. The bytes
/// read off the card have to hash to what the import recorded, or that local copy
/// stays as it is. Streams import-shaped progress through `on`.
pub fn recopy_from_card(
    cfg: &Config,
    files: &[String],
    mut on: impl FnMut(ImportProgress),
) -> Result<RecopyResult, String> {
    let roots = card_roots(cfg);
    if roots.is_empty() {
        return Err("no card inserted".into());
    }
    let trips_of_jobs = |jobs: &[RecopyJob]| {
        let locals: Vec<&PathBuf> = jobs.iter().map(|j| &j.1).collect();
        crate::busy::trips_of(cfg, &locals)
    };
    let trips = trips_of_jobs(&plan_recopy(cfg, &roots, files).0);
    let trips: Vec<&str> = trips.iter().map(String::as_str).collect();
    let _claim = crate::busy::own(cfg, &trips, "Copy again")?;
    // Planned again under the claim: a Rename or Move that finished just before
    // it moved these clips out from under the first plan.
    let (jobs, mut left) = plan_recopy(cfg, &roots, files);
    if trips_of_jobs(&jobs) != trips {
        return Err("those clips moved to another trip meanwhile; try Copy again once more".into());
    }
    let total: u64 = jobs.iter().map(|j| j.4).sum();
    let count = jobs.len();
    let mut copied = 0usize;
    let mut bytes = 0u64;
    for (i, (card, local, trip, proof, size)) in jobs.iter().enumerate() {
        let file = base_of(card);
        let res = copy_clip(
            card,
            local,
            &cfg.lib,
            Some(proof),
            Publish::Over,
            |done, checking| {
                on(ImportProgress {
                    file: file.clone(),
                    file_index: i + 1,
                    file_count: count,
                    bytes_done: done,
                    bytes_total: *size,
                    copied_bytes: bytes + done,
                    total_bytes: total,
                    checking,
                })
            },
        );
        match res {
            Ok(_) => {
                // Made from the copy just mended, and the mend keeps the clip's
                // time, so only removing it gets a new one made (#79).
                crate::media::remove_proxy(&proxy_path(local, trip));
                copied += 1;
                bytes += size;
            }
            Err(e) => left.push(format!("{file}: {e}")),
        }
    }
    crate::log::event(
        crate::log::Level::Info,
        "engine",
        "recopy from card",
        Some(serde_json::json!({ "copied": copied, "bytes": bytes, "left": left })),
    );
    Ok(RecopyResult {
        copied,
        bytes,
        left,
    })
}

/// The panorama sequence number in a DJI name — the last underscore-separated run
/// of exactly four digits. A stitched photo `DJI_<ts>_0039_D.JPG` and its source
/// folder `001_0039` both yield `0039`, so one maps to the other. `None` when
/// there's no such group (an ordinary photo with no matching folder just won't
/// match, which is what we want).
fn seq_num(name: &str) -> Option<String> {
    name.split('_')
        .rfind(|c| c.len() == 4 && c.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_string)
}

/// A raw panorama source frame — anything under a `PANORAMA/` component. The
/// ledger never holds these (reel imports the stitched photo, not the frames), so
/// the commit-time identity check has to reach them by their sequence instead.
fn is_pano_frame(p: &Path) -> bool {
    p.components()
        .any(|c| c.as_os_str().to_str() == Some("PANORAMA"))
}

/// The sequence a source frame belongs to, from its `PANORAMA/<seq>/` folder.
fn seq_of_pano_frame(p: &Path) -> Option<String> {
    p.parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
        .and_then(seq_num)
}

/// How far apart (seconds) a stitched photo and its source frames can be captured
/// and still be one panorama. The stitch lands within moments of the last frame.
const PANO_SLOP_SECS: i64 = 900;

/// Is this panorama's raw-frame folder safe to sweep? Its candidates are the card
/// photos carrying the same `seq` *and* captured close in time; the frames go only
/// when there is at least one and every one of them is cleared. A seq with no
/// close photo (never stitched, or stitched elsewhere) and a seq shared with a
/// photo that isn't being cleared both keep the frames.
fn pano_cleared(raw: &RawPano, card_photos: &[(i64, PathBuf)], safe: &BTreeSet<&Path>) -> bool {
    let Some(seq) = seq_num(&raw.seq) else {
        return false;
    };
    let mut near = card_photos
        .iter()
        .filter(|(at, p)| {
            (at - raw.at).abs() <= PANO_SLOP_SECS
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .and_then(seq_num)
                    .is_some_and(|s| s == seq)
        })
        .peekable();
    near.peek().is_some() && near.all(|(_, p)| safe.contains(p.as_path()))
}

/// True if `p` resolves to a location inside `root` (symlinks resolved), so a
/// delete can't escape the card.
fn under(p: &Path, root: &Path) -> bool {
    match (p.canonicalize(), root.canonicalize()) {
        (Ok(pc), Ok(rc)) => pc.starts_with(rc),
        _ => p.starts_with(root),
    }
}

/// Delete the planned card files. Each path is re-checked to live under a current
/// card root before removal, so a stale or stray path can never touch anything
/// off the card. Returns what actually left the card.
pub fn commit_reclaim(cfg: &Config, files: &[String]) -> Result<ReclaimResult, String> {
    let roots = card_roots(cfg);
    if roots.is_empty() {
        return Err("no card inserted".into());
    }
    let mut deleted = 0usize;
    let mut bytes = 0u64;
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();

    // Re-establish *identity*, not just location. Plan and commit are two separate
    // user-driven calls with a confirm dialog between them, and a card mount path
    // (`/run/media/<user>/GOPRO/DCIM/100GOPRO/…`) is stable across cards from the
    // same camera — so swapping cards at the dialog would otherwise delete
    // never-imported footage off the new one. `clear_discarded` already re-derives
    // the content id before each delete; this is the same rule, against the ledger.
    // A row without a hash has never had its copy compared with the card, and the
    // content check itself is planning's, so commit refuses such a row outright,
    // and any file the last plan's memo does not vouch for as it is now.
    let ledger = Ledger::load(&cfg.ledger_path());
    let memo_text = fs::read_to_string(plan_memo(cfg)).unwrap_or_default();
    let memo: HashMap<&str, (&str, &str)> = memo_text
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?, (f.next()?, f.next()?)))
        })
        .collect();
    let verified = |p: &Path| -> bool {
        let Ok(fid) = fileid_of(p) else { return false };
        let Some(&(planned_fid, planned_stamp)) = p.to_str().and_then(|s| memo.get(s)) else {
            return false;
        };
        let Some(row) = ledger.row_of(&fid) else {
            return false;
        };
        if fid != planned_fid || row.proof().is_none() {
            return false;
        }
        let localf = local_copy(cfg, row);
        stamp(&localf).as_deref() == Some(planned_stamp)
            && fs::metadata(&localf).map(|m| m.len()).ok() == fs::metadata(p).map(|m| m.len()).ok()
    };
    let planned = |p: &Path| p.to_str().is_some_and(|s| memo.contains_key(s));
    // Panorama source frames are raw stock the ledger never holds — they ride their
    // stitched photo's fate, so re-derive which sequences are still safe from the
    // photos that just passed above, exactly as `plan_reclaim` does.
    let safe_seqs: BTreeSet<String> = files
        .iter()
        .map(PathBuf::from)
        .filter(|p| !is_pano_frame(p) && is_photo(p) && verified(p))
        .filter_map(|p| p.file_name().and_then(|s| s.to_str()).and_then(seq_num))
        .collect();

    for f in files {
        let p = Path::new(f);
        if !roots.iter().any(|r| under(p, r)) {
            continue; // never delete anything that isn't on the card
        }
        let safe = if is_pano_frame(p) {
            planned(p) && seq_of_pano_frame(p).is_some_and(|s| safe_seqs.contains(&s))
        } else {
            verified(p)
        };
        if !safe {
            continue; // not the file that was planned — a different card, or changed
        }
        let size = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if fs::remove_file(p).is_ok() {
            deleted += 1;
            bytes += size;
            if let Some(parent) = p.parent() {
                dirs.insert(parent.to_path_buf());
            }
        }
    }
    // A plan is good for one commit.
    let _ = fs::remove_file(plan_memo(cfg));
    // Tidy up directories we just emptied — a panorama's `<seq>/` source folder,
    // and its `PANORAMA/` parent once that folder held the last one. `remove_dir`
    // only removes an empty directory, so this never touches a folder with files
    // left (the camera's DCIM/<model>/ dirs stay unless every file in them went).
    for d in &dirs {
        if fs::remove_dir(d).is_ok() {
            if let Some(parent) = d.parent() {
                if parent.file_name().and_then(|s| s.to_str()) == Some("PANORAMA") {
                    let _ = fs::remove_dir(parent);
                }
            }
        }
    }
    crate::log::event(
        crate::log::Level::Info,
        "engine",
        "reclaim",
        Some(serde_json::json!({ "deleted": deleted, "bytes": bytes })),
    );
    Ok(ReclaimResult { deleted, bytes })
}
