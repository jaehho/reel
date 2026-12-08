//! Push your raw masters in a trip up to the shared cloud with rclone, verify the
//! upload, then record `share=shared` in the trip's `.reel`. Pure engine —
//! progress is reported through a callback, so the GUI streams it without
//! reel-core taking a UI dep.
//!
//! Mirrors the script's `push_user_raw`: it uploads only `<trip>/<you>/`, masters
//! only (the cameras' `.LRF`/`.LRV`/`.THM` proxies stay local), and refuses to
//! mark a trip shared unless rclone's own `check` confirms every byte landed —
//! the share state is what lets the UI call a card "safe to clear", so it must
//! never be claimed without proof. The upload never replaces a file already in
//! the cloud: a different file under one of your names may be another clip's
//! only copy, put there by another computer or before this one's records were
//! reset (#61).

use crate::config::Config;
use crate::ledger::{Ledger, LedgerRow};
use crate::media::{fileid_of, masters_in};
use crate::model::{PushPhase, PushProgress, PushResult};
use crate::organize::row_rel;
use crate::rclone;
use crate::store::{temp_sibling, FileSet};
use crate::trips::set_trip_meta;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;

/// Camera proxies/thumbs sit beside masters but never go to the cloud, and
/// neither does a copy an import has not finished: its temp file
/// (`GX010001.MP4.partial.AbC123`, or `GX010001.partial` from before temp files
/// had names of their own) until it takes its name.
const EXCLUDES: &[&str] = &["*.LRF", "*.LRV", "*.THM", "*.partial", "*.partial.*"];

fn valid_trip(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

/// Build a copy/check arg list: the verb and its flags, then the proxy excludes,
/// then src and dest. Shared stats flags are added by `rclone::stream`.
fn cloud_args(lead: &[&str], src: &Path, dest: &str) -> Vec<OsString> {
    let mut a: Vec<OsString> = lead.iter().map(OsString::from).collect();
    for ex in EXCLUDES {
        a.push("--exclude".into());
        a.push((*ex).into());
    }
    a.push(src.as_os_str().to_os_string());
    a.push(dest.into());
    a
}

/// What rclone 1.76 logs for a file `--immutable` would not replace, and, before
/// that, for one whose bytes it compared by hash and found the same, only the
/// times differing. A change in either wording makes Share refuse more, never less.
const IMMUTABLE_REFUSED: &str = "immutable file modified";
const IMMUTABLE_SAME_BYTES: &str = "Timestamp mismatch between immutable objects";

/// Share's refusal for `names`, your files (relative to `src`, `<trip>/<you>`)
/// whose name the cloud holds for a different file at `dest`. When this computer's
/// baseline records that name at your file's size, this computer shared it, and
/// when the cloud's file is also the same clip as yours by content id (its size and
/// first and last 4 MiB), the two differ only inside: a bad copy that Copy again
/// mended on your side, likely. When the cloud's file is the clip your ledger row
/// for that name records and yours isn't, your file is the stray: an older build's
/// Move could leave a file under another clip's name, with that clip in the cloud
/// (#62), and moving the row with the file would carry the cloud clip's record
/// onto it (#70); so could damage to your copy. Anything else may be another
/// clip's only copy. Reading the ids takes up to 8 MiB a file each side, so each
/// file shows as a Verify step, and a name neither the baseline nor a ledger row
/// speaks for reads none.
fn already_in_cloud(
    cfg: &Config,
    trip: &str,
    src: &Path,
    dest: &str,
    names: &[String],
    on: &mut impl FnMut(PushProgress),
) -> String {
    let base = FileSet::load(&cfg.base_path(trip));
    let ledger = Ledger::load(&cfg.ledger_path());
    let mut ours = Vec::new();
    let mut strays = Vec::new();
    let mut others = Vec::new();
    for (i, n) in names.iter().enumerate() {
        on(PushProgress {
            phase: PushPhase::Verify,
            file: n.rsplit('/').next().unwrap_or(n).to_string(),
            done: i as u64,
            total: names.len() as u64,
            speed: 0,
            eta: -1,
        });
        let file = src.join(n);
        let rel = format!("{}/{n}", cfg.user);
        let size = std::fs::metadata(&file).map(|m| m.len()).ok();
        let shared = size.is_some() && base.get(&rel) == size;
        let recorded = ledger
            .rows
            .iter()
            .find(|r| r.trip == trip && row_rel(&r.person, &r.camera, &r.base) == rel)
            .map(|r| r.id.clone());
        let cloud = (shared || recorded.is_some())
            .then(|| rclone::fileid_at(&format!("{dest}/{n}")))
            .flatten();
        let yours = cloud.as_ref().and_then(|_| fileid_of(&file).ok());
        match (cloud, yours) {
            (Some(cloud), Some(yours)) if yours == cloud && shared => ours.push(n),
            (Some(cloud), Some(yours)) if recorded == Some(cloud.clone()) && yours != cloud => {
                strays.push(n)
            }
            _ => others.push(n),
        }
    }
    let named = |v: &[&String]| {
        v.iter()
            .map(|n| format!("{trip}/{}/{n}", cfg.user))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut why = Vec::new();
    if !others.is_empty() {
        why.push(format!(
            "the cloud already holds a different file under {}. It may be another clip's only copy, \
             shared from another computer or before this computer's records were reset, so Share leaves it; \
             see the README on a name the cloud already holds",
            named(&others)
        ));
    }
    if !strays.is_empty() {
        why.push(format!(
            "under {}, the cloud holds the clip this computer's records give that name, and your file \
             is another clip or a damaged copy of it, so Share leaves the cloud's. If the card reclaim \
             offers Copy again for that clip, use it: it mends a damaged copy. Otherwise rename your \
             file, and its path in marks.tsv if it has marks, to a name neither the trip nor the cloud \
             holds, but not its row in imported.tsv, which records the cloud's clip; then Share",
            named(&strays)
        ));
    }
    if !ours.is_empty() {
        let delete: Vec<String> = ours
            .iter()
            .map(|n| format!("rclone deletefile {dest}/{n}"))
            .collect();
        why.push(format!(
            "the cloud's copy of {} differs from yours, though this computer shared it. \
             If Copy again mended your copy, the cloud's is the bad one: delete it ({}) and Share again",
            named(&ours),
            delete.join("; ")
        ));
    }
    format!(
        "Share stopped before it replaced anything in the cloud: {}",
        why.join("; and ")
    )
}

/// Your library files in `trip` that two or more ledger rows record, each named
/// with the content ids of the rows whose clip the file does not hold. An import
/// from before the same-name rule, or a Move from before it, could leave this:
/// the file is one clip, and the others' remaining copies may be the cloud's under
/// that same name, which a Share would replace with the file. `None` when every
/// file is one clip's.
pub(crate) fn doubled_paths(cfg: &Config, trip: &str) -> Option<String> {
    doubled_among(cfg, trip, |_| true)
}

/// [`doubled_paths`] for only the files whose trip-relative path (`row_rel`)
/// `pick` accepts: a Move checks the clips it was given.
pub(crate) fn doubled_among(
    cfg: &Config,
    trip: &str,
    pick: impl Fn(&str) -> bool,
) -> Option<String> {
    let ledger = Ledger::load(&cfg.ledger_path());
    let dir = cfg.lib.join(trip);
    let mut by_rel: BTreeMap<String, Vec<&LedgerRow>> = BTreeMap::new();
    for r in ledger
        .rows
        .iter()
        .filter(|r| r.trip == trip && r.person == cfg.user)
    {
        let rel = row_rel(&r.person, &r.camera, &r.base);
        if pick(&rel) {
            by_rel.entry(rel).or_default().push(r);
        }
    }
    let found: Vec<String> = by_rel
        .iter()
        .filter(|(rel, rows)| rows.len() > 1 && dir.join(rel).is_file())
        .map(|(rel, rows)| {
            let holds = fileid_of(&dir.join(rel)).ok();
            let others: Vec<&str> = rows
                .iter()
                .filter(|r| Some(&r.id) != holds.as_ref())
                .map(|r| r.id.as_str())
                .collect();
            let (whose, ids) = if others.len() == 1 {
                ("the other's row has content id", others[0].to_string())
            } else {
                ("the others' rows have content ids", others.join(", "))
            };
            format!(
                "{trip}/{rel} is recorded for {} clips but holds only one; {whose} {ids}",
                rows.len()
            )
        })
        .collect();
    (!found.is_empty()).then(|| found.join("; "))
}

/// What to do about [`doubled_paths`], for the refusals of Share, Archive, the
/// card reclaim and Move.
pub(crate) fn doubled_paths_advice(cfg: &Config, trip: &str) -> String {
    format!(
        "Don't Share, Archive, Move or merge '{trip}' until it is mended: delete each named row from {}, \
         then import that clip's card again, and the clip lands under a numbered name. \
         If its card was cleared, the cloud's copy under that name is its only one: \
         leave the trip unshared and see the README",
        cfg.ledger_path().display()
    )
}

/// Upload your masters in `trip` to `<remote>/<trip>/<you>`, verify them, and on
/// success mark the trip shared. `on` streams progress for both legs. Errors
/// leave the trip *not* marked shared — local copies are never touched, so a
/// failed or half-finished push is always safe to retry.
pub fn push_trip(
    cfg: &Config,
    trip: &str,
    on: impl FnMut(PushProgress),
) -> Result<PushResult, String> {
    push(cfg, trip, on, false)
}

/// [`push_trip`] for a Sync, which has checked the cloud folder already.
pub(crate) fn push_checked_trip(
    cfg: &Config,
    trip: &str,
    on: impl FnMut(PushProgress),
) -> Result<PushResult, String> {
    push(cfg, trip, on, true)
}

fn push(
    cfg: &Config,
    trip: &str,
    mut on: impl FnMut(PushProgress),
    root_checked: bool,
) -> Result<PushResult, String> {
    if !valid_trip(trip) {
        return Err(format!("invalid trip name: {trip:?}"));
    }
    let _claim = crate::busy::share(cfg, &[trip], "Share")?;
    let dir = cfg.lib.join(trip);
    if !dir.join(".reel").is_file() {
        return Err(format!("no such trip: {trip}"));
    }
    let src = dir.join(&cfg.user);
    let mine = masters_in(&src);
    if mine.is_empty() {
        return Err(format!("nothing of yours to share in '{trip}'"));
    }
    if let Some(doubled) = doubled_paths(cfg, trip) {
        return Err(format!(
            "Share stopped before it could push one clip over another's cloud copy: {doubled}. {}",
            doubled_paths_advice(cfg, trip)
        ));
    }
    let checked = rclone::remote_ok(&cfg.remote)
        .and_then(|()| {
            if root_checked {
                Ok(())
            } else {
                crate::sync::require_cloud_root(cfg)
            }
        })
        .and_then(|()| crate::sync::require_trip_footage_now(cfg, trip));
    match checked {
        // A stop ends a cloud call with an error; it is reported as the stop it is.
        Err(_) if crate::cancel::stopped() => {
            return Ok(PushResult {
                trip: trip.to_string(),
                files: 0,
                bytes: 0,
                uploaded: 0,
                stopped: true,
            })
        }
        checked => checked?,
    }
    let me = cfg.user_scope()?;
    let dest = format!("{}/{}/{}", cfg.remote.trim_end_matches('/'), trip, me);

    // ---- upload (resumable: rclone skips files already in the cloud) ----
    let mut uploaded = 0u64;
    let mut landed = 0usize; // files rclone reports done — what a stop keeps
    let mut planned = 0usize; // totalTransfers: the leg's full set on success
    let mut refused: BTreeSet<String> = BTreeSet::new();
    let mut same_bytes: BTreeSet<String> = BTreeSet::new();
    let copied = rclone::stream_logged(
        cloud_args(
            &[
                "copy",
                "--immutable",
                "--transfers",
                "2",
                "--checkers",
                "4",
                "--retries",
                "5",
                "--low-level-retries",
                "20",
            ],
            &src,
            &dest,
        ),
        |v| {
            let s = &v["stats"];
            let done = s["bytes"].as_u64().unwrap_or(0);
            uploaded = uploaded.max(done);
            landed = s["transfers"].as_u64().unwrap_or(0) as usize;
            planned = s["totalTransfers"].as_u64().unwrap_or(0) as usize;
            let file = s["transferring"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|t| t["name"].as_str())
                .unwrap_or("")
                .to_string();
            on(PushProgress {
                phase: PushPhase::Upload,
                file,
                done,
                total: s["totalBytes"].as_u64().unwrap_or(0),
                // rclone reports speed/eta as numbers (speed can be fractional).
                speed: s["speed"].as_f64().unwrap_or(0.0) as u64,
                eta: s["eta"].as_f64().map(|x| x as i64).unwrap_or(-1),
            });
        },
        |v| {
            let (Some(msg), Some(file)) = (v["msg"].as_str(), v["object"].as_str()) else {
                return;
            };
            if msg.contains(IMMUTABLE_REFUSED) {
                refused.insert(file.to_string());
            }
            if msg.contains(IMMUTABLE_SAME_BYTES) {
                same_bytes.insert(file.to_string());
            }
        },
    )?;
    // A deliberate stop (#56): the files that landed are safe and resumable.
    // Nothing is marked shared and the baseline is untouched — the next Share
    // picks up where this left off. `files` counts what landed, so the caller can
    // say "stopped after 14 of 31".
    if !copied && crate::cancel::stopped() {
        return Ok(PushResult {
            trip: trip.to_string(),
            files: landed,
            bytes: 0,
            uploaded,
            stopped: true,
        });
    }

    // `--immutable` failed the upload on each cloud file it would have replaced.
    // Only one whose bytes rclone found the same, by a hash both sides have, is
    // harmless; on a cloud with no hash in common the check after this compares
    // sizes alone, so any other refusal stops the Share here.
    let unproven: Vec<String> = refused.difference(&same_bytes).cloned().collect();
    if !unproven.is_empty() {
        return Err(already_in_cloud(cfg, trip, &src, &dest, &unproven, &mut on));
    }
    if !copied && refused.is_empty() {
        return Err(
            "upload didn't finish — your local copies are safe; Share again to resume".into(),
        );
    }

    // ---- verify every master is byte-present before claiming the trip shared ----
    // `--differ` names a cloud file of your size and time whose bytes differ, which
    // the upload skips as unchanged: a bad copy of your clip, or another clip.
    on(PushProgress {
        phase: PushPhase::Verify,
        file: String::new(),
        done: 0,
        total: mine.len() as u64,
        speed: 0,
        eta: -1,
    });
    std::fs::create_dir_all(&cfg.state_dir)
        .map_err(|e| format!("couldn't open the state dir: {e}"))?;
    let differ_list = temp_sibling(&cfg.state_dir.join("share-differ.lst"));
    let verified = rclone::stream(
        cloud_args(
            &[
                "check",
                "--one-way",
                "--differ",
                &differ_list.to_string_lossy(),
            ],
            &src,
            &dest,
        ),
        |v| {
            let s = &v["stats"];
            on(PushProgress {
                phase: PushPhase::Verify,
                file: String::new(),
                done: s["checks"].as_u64().unwrap_or(0),
                total: s["totalChecks"].as_u64().unwrap_or(0),
                speed: 0,
                eta: -1,
            });
        },
    );
    let differ: Vec<String> = std::fs::read_to_string(&differ_list)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let _ = std::fs::remove_file(&differ_list);
    let verified = verified?;
    if !differ.is_empty() {
        return Err(already_in_cloud(cfg, trip, &src, &dest, &differ, &mut on));
    }
    if !verified {
        return Err(
            "cloud check failed — not marking shared; your local copies are safe. Share again to retry"
                .into(),
        );
    }

    // ---- record: now it's provably in the cloud ----
    set_trip_meta(&dir, "share", "shared")
        .map_err(|e| format!("uploaded and verified, but couldn't record share state: {e}"))?;

    // Baseline: your subtree is now verified in the cloud. Replace your rows with
    // exactly what we just uploaded (rel + size), keeping any pulled rows so
    // others' footage in the cloud stays accounted for.
    // Stat outside the lock, then merge the rows in — the upload above is the slow
    // part and must not hold the shared state.
    let rows: Vec<(String, u64)> = mine
        .iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(&dir).ok()?.to_str()?.replace('\\', "/");
            Some((rel, std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)))
        })
        .collect();
    let _ = crate::sync::update_baseline(cfg, trip, |base| {
        // Drop only the rows this push actually re-states: yours *and* still on
        // disk. A row of yours with no local file is archived footage — freed
        // locally, still in the cloud, and deliberately left in the baseline by
        // `commit_archive`. Clearing it here would make the next sync classify it
        // as a completed delete (local absent, baseline absent, cloud present is a
        // zombie to clean) and offer to erase the only remaining copy.
        base.files.retain(|rel, _| {
            rel.split('/').next() != Some(cfg.user.as_str()) || !dir.join(rel).exists()
        });
        for (rel, size) in &rows {
            base.insert(rel, *size);
        }
    });
    crate::store::note_in_cloud_cache(&cfg.cloud_cache_path(trip), &rows);

    let bytes = mine
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    Ok(PushResult {
        trip: trip.to_string(),
        // What this run did: the files rclone moved, so a sweep can total the
        // transfers against its plan. rclone exiting zero means every planned
        // transfer finished, and `totalTransfers` is that count. When nothing
        // was uploaded everything was already up — the count the "already
        // shared" line wants is then every master the check just re-verified.
        files: if uploaded == 0 {
            mine.len()
        } else {
            landed.max(planned)
        },
        bytes,
        uploaded,
        stopped: false,
    })
}
