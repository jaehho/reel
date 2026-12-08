//! Cloud sync: compute a trip's drift from the shared cloud and reconcile it.
//!
//! A clip's identity across the three sets is its cloud-relative path
//! `person/camera/base` + byte size:
//!   - **L** — local masters now (`masters_in` + `stat`, free)
//!   - **B** — the baseline: clips this machine considers correctly synced with
//!     the cloud (your uploaded-and-verified masters ∪ others' footage you pulled).
//!     Persisted per trip; maintained inline by every cloud op.
//!   - **R** — the live cloud listing (one `rclone lsjson`, cached with a stamp).
//!
//! Status is set arithmetic over (L, B, R). The one subtlety worth stating: a
//! **delete drops the clip from B** (online or offline), while **archive leaves B
//! alone** (the raw is freed locally but still belongs in the cloud). So an
//! archived clip is `L✗ B✓ R✓` → *in sync*, and an offline-deleted clip is
//! `L✗ B✗ R✓` → a zombie to clean. Deriving deletion from B (intent), never from
//! local absence, is what keeps the two apart — the load-bearing invariant.

use crate::config::Config;
use crate::ledger::{Ledger, LedgerRow};
use crate::media::{has_ext, masters_in, CAPTURE_EXT};
use crate::model::{
    CloudClip, CloudClips, SyncActions, SyncBrief, SyncItem, SyncPhase, SyncPlan, SyncPlanFailure,
    SyncPlanTrip, SyncProgress, SyncResult, TripSync,
};
use crate::organize::row_rel;
use crate::rclone;
use crate::store::{
    forget_in_cloud_cache, listing_guard, load_cloud_cache, now_epoch, save_cloud_cache,
    state_guard, CloudCache, FileSet, Pending, PendingOp,
};
use crate::trips::{reads_archived, trip_dirs, trip_meta};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Cloud-relative path for a master under `trip_dir` (`person/…/base`), or `None`
/// for a stray sitting loose in the trip root with no owner folder. `/`-joined so
/// it matches rclone's `Path` on any platform.
///
/// Only the *owner* segment is required. This used to demand `person/camera/base`,
/// which is the shape reel's own import writes — but `pull` copies a friend's cloud
/// folder down verbatim, and a friend whose footage sits at `person/base` (no
/// camera level) got rels this rejected while `push`/`pull` happily wrote them into
/// the baseline. The reader being stricter than every writer meant those clips were
/// never in L, so `L✗ B✓ R✓` classified them cloud-only **forever**: present on
/// disk, permanently reported as missing, and impossible to clear.
pub(crate) fn rel_of(master: &Path, trip_dir: &Path) -> Option<String> {
    let rel = master.strip_prefix(trip_dir).ok()?;
    if rel.components().count() < 2 {
        return None; // no owner folder → no provenance, not a in_cloud clip
    }
    Some(rel.to_str()?.replace('\\', "/"))
}

fn person_of(rel: &str) -> &str {
    rel.split('/').next().unwrap_or("")
}
fn base_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Same guard every other trip-taking module applies. It matters more here than
/// most: a trip name reaches `base_path`/`cloud_cache_path` as `{trip}.tsv` (so
/// `../..` escapes the state dir) and `{remote}/{trip}/…` on the delete and purge
/// paths.
fn valid_trip(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

/// Local masters of a trip as rel → size (skips derived dirs via `masters_in`).
pub fn local_set(cfg: &Config, trip: &str) -> FileSet {
    let trip_dir = cfg.lib.join(trip);
    local_set_from(&masters_in(&trip_dir), &trip_dir)
}

/// Build the local set from an already-walked master list — lets `build_trip`
/// reuse its `masters_in` result instead of walking twice.
pub fn local_set_from(masters: &[PathBuf], trip_dir: &Path) -> FileSet {
    let mut fs = FileSet::default();
    for m in masters {
        if let Some(rel) = rel_of(m, trip_dir) {
            let size = std::fs::metadata(m).map(|md| md.len()).unwrap_or(0);
            fs.insert(&rel, size);
        }
    }
    fs
}

/// The live cloud listing for a trip as rel → size (masters only). An absent path
/// reads as empty (`lsjson` returns nothing), not an error.
pub fn cloud_set(cfg: &Config, trip: &str) -> Result<FileSet, String> {
    let root = format!("{}/{}", cfg.remote.trim_end_matches('/'), trip);
    let entries = rclone::lsjson(&root)?;
    let mut fs = FileSet::default();
    for e in &entries {
        let path = e["Path"].as_str().unwrap_or("");
        if path.is_empty() || !has_ext(Path::new(path), CAPTURE_EXT) {
            continue;
        }
        fs.insert(&path.replace('\\', "/"), e["Size"].as_u64().unwrap_or(0));
    }
    Ok(fs)
}

fn is_shared_flag(dir: &Path) -> bool {
    matches!(
        trip_meta(dir, "share").as_deref(),
        Some("shared" | "verified" | "done" | "yes")
    )
}

/// Per-trip "is your footage here provably in the cloud?" — pure filesystem, no
/// network, so `scan_card` can gate "safe to clear" truthfully. A post-share
/// import (L grows past B) flips the trip out of the set; card reclaim's own
/// per-file `rclone check` remains the hard delete gate on top of this. Trips
/// with no baseline yet fall back to the `.reel share=` flag (no regression for
/// footage shared before this feature).
pub fn trips_in_cloud(cfg: &Config) -> HashMap<String, bool> {
    let user = cfg.user.as_str();
    let mut out = HashMap::new();
    for dir in trip_dirs(cfg) {
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Only your own subtree decides whether your footage is up — walking it
        // alone (not the whole trip, which may hold big pulled footage) keeps this
        // cheap enough to run on every card scan.
        let mine = local_set_from(&masters_in(&dir.join(user)), &dir);
        let base_p = cfg.base_path(name);
        let in_cloud = if base_p.exists() {
            let b = FileSet::load(&base_p);
            mine.files.iter().all(|(rel, sz)| b.get(rel) == Some(*sz))
        } else {
            mine.files.is_empty() || is_shared_flag(&dir)
        };
        out.insert(name.to_string(), in_cloud);
    }
    out
}

/// The buckets a (L, B, R) comparison sorts clips into, plus the baseline edits
/// the comparison implies (backfills and orphan-drops) — applied only when R was
/// fetched live.
#[derive(Default)]
struct Diff {
    to_push: Vec<SyncItem>,
    to_pull: Vec<SyncItem>,
    deleted_local: Vec<SyncItem>,
    deleted_upstream: Vec<SyncItem>,
    cloud_only: Vec<SyncItem>,
    conflicts: Vec<SyncItem>,
    b_updates: Vec<(String, u64)>,
    b_removes: Vec<String>,
}

fn item(rel: &str, size: u64, mine: bool) -> SyncItem {
    SyncItem {
        rel: rel.to_string(),
        person: person_of(rel).to_string(),
        name: base_of(rel).to_string(),
        bytes: size,
        mine,
    }
}

/// Sort every clip across L/B/R into a bucket. `skip` holds rels whose cloud copy
/// is mid-move (a queued `Move`), so they aren't misread as push/zombie.
fn classify(user: &str, l: &FileSet, b: &FileSet, r: &FileSet, skip: &HashSet<String>) -> Diff {
    let mut d = Diff::default();
    let keys: BTreeSet<&String> = l
        .files
        .keys()
        .chain(b.files.keys())
        .chain(r.files.keys())
        .collect();
    for rel in keys {
        if skip.contains(rel) {
            continue;
        }
        let mine = person_of(rel) == user;
        match (l.get(rel), b.get(rel), r.get(rel)) {
            // present all three — synced, or a size disagreement, or a stale B.
            (Some(ls), Some(bs), Some(rs)) => {
                if ls == rs {
                    if bs != ls {
                        d.b_updates.push((rel.clone(), ls)); // refresh stale B
                    }
                } else {
                    d.conflicts.push(item(rel, ls, mine));
                }
            }
            // local + intended, but the cloud lost it.
            (Some(ls), Some(_), None) => {
                if mine {
                    d.to_push.push(item(rel, ls, mine)); // you still hold it → re-share
                } else {
                    d.deleted_upstream.push(item(rel, ls, mine)); // friend removed it
                }
            }
            // local + cloud, no baseline row — backfill (first run / other machine).
            (Some(ls), None, Some(rs)) => {
                if ls == rs {
                    d.b_updates.push((rel.clone(), ls));
                } else {
                    d.conflicts.push(item(rel, ls, mine));
                }
            }
            // local only.
            (Some(ls), None, None) => {
                if mine {
                    d.to_push.push(item(rel, ls, mine)); // local-new, never shared
                }
                // else: a stray under a friend's folder that isn't in_cloud — no action.
            }
            // not local, but intended and present — footage that's in the cloud but
            // not on this machine: your archived raw (freed locally), or a pulled
            // clip you cleared. Safe and re-downloadable — surface it, keep B.
            (None, Some(bs), Some(_)) => d.cloud_only.push(item(rel, bs, mine)),
            // intended but gone both places — the delete completed; forget it.
            (None, Some(_), None) => d.b_removes.push(rel.clone()),
            // cloud only.
            (None, None, Some(rs)) => {
                if mine {
                    // In the cloud, not intended (a delete dropped it from B), not
                    // local → an offline-delete zombie to clean. (Single-writer: a
                    // clip you shared from another machine also lands here; it's
                    // surfaced, never auto-removed.)
                    d.deleted_local.push(item(rel, rs, mine));
                } else {
                    d.to_pull.push(item(rel, rs, mine)); // someone else's new footage
                }
            }
            (None, None, None) => {}
        }
    }
    d
}

/// Rels of this trip's queued moves, into it or out of it, to skip while
/// classifying: a clip moved out offline stays in this trip's baseline and cloud
/// until the move replays, and read as freed here, still in the cloud.
fn pending_move_rels(pending: &Pending, trip: &str) -> HashSet<String> {
    pending
        .rows
        .iter()
        .filter_map(|(_, o)| match o {
            PendingOp::Move { to, .. } if to == trip => o.dest_rel().map(str::to_string),
            PendingOp::Move { from, rel, .. } if from == trip => Some(rel.clone()),
            _ => None,
        })
        .collect()
}

/// A trip whose footage is being relocated in the cloud by a queued rename or
/// whole-trip purge — the clips are up there under the OLD name until the op
/// replays. While migrating we must NOT offer to re-upload/pull them (that would
/// duplicate them under the new name and orphan the old); a reconcile replays the
/// queued op first, after which the normal diff takes over.
fn is_migrating(pending: &Pending, trip: &str) -> bool {
    pending.rows.iter().any(|(_, o)| match o {
        PendingOp::Rename { new, .. } => new == trip,
        PendingOp::Purge { trip: t } => t == trip,
        _ => false,
    })
}

/// Whether this computer last saw your own footage of `trip` in the cloud: its
/// baseline has rows under your folder or, for a trip shared before baselines
/// were kept, its share flag says so. A friend's footage alone doesn't count:
/// they may rightly take all of it away.
fn cloud_should_hold(cfg: &Config, trip: &str) -> bool {
    let base = cfg.base_path(trip);
    if base.exists() {
        let mine = format!("{}/", cfg.user);
        FileSet::load(&base)
            .files
            .keys()
            .any(|rel| rel.starts_with(&mine))
    } else {
        is_shared_flag(&cfg.lib.join(trip))
    }
}

/// Whether `trip` has a folder in the cloud as this computer last saw it: its
/// baseline has rows, anyone's, or for a trip with no baseline yet its share
/// flag says it was shared. An emptied baseline says the folder may be gone.
pub(crate) fn cloud_has_trip(cfg: &Config, trip: &str) -> bool {
    let base = cfg.base_path(trip);
    if base.exists() {
        !FileSet::load(&base).files.is_empty()
    } else {
        is_shared_flag(&cfg.lib.join(trip))
    }
}

/// Refuse to sync `trip` when its cloud folder, as `listed`, holds none of your
/// footage though this computer last saw some there. Read as a cloud emptied on
/// purpose, a sync forgets every freed clip's cloud copy and Share uploads the
/// rest again; a later sync against the right folder then offers those copies,
/// the only ones, as leftovers to delete. Most often `REEL_REMOTE` names the
/// wrong folder.
pub(crate) fn require_trip_footage(
    cfg: &Config,
    trip: &str,
    listed: &FileSet,
) -> Result<(), String> {
    let mine = format!("{}/", cfg.user);
    if listed.files.keys().any(|rel| rel.starts_with(&mine)) || !cloud_should_hold(cfg, trip) {
        return Ok(());
    }
    Err(format!(
        "{}/{trip} holds none of your footage, though this computer last saw some there, so reel changed \
         nothing. If REEL_REMOTE is the wrong folder, set it to the one that holds your trips \
         and start reel again; if the trip's cloud folder was emptied on purpose, see Sync in \
         reel's README.",
        cfg.remote.trim_end_matches('/')
    ))
}

/// [`require_trip_footage`] against a fresh listing of your own folder, for an
/// op about to write to the trip's cloud. A trip whose rename or purge is
/// queued is skipped: its footage is still under the old name, so its folder is
/// rightly empty.
pub(crate) fn require_trip_footage_now(cfg: &Config, trip: &str) -> Result<(), String> {
    if !cloud_should_hold(cfg, trip) || is_migrating(&Pending::load(&cfg.pending_path()), trip) {
        return Ok(());
    }
    let remote = cfg.remote.trim_end_matches('/');
    let mut listed = FileSet::default();
    for e in rclone::lsjson(&format!("{remote}/{trip}/{}", cfg.user))? {
        let path = e["Path"].as_str().unwrap_or("");
        if has_ext(Path::new(path), CAPTURE_EXT) {
            listed.insert(
                &format!("{}/{path}", cfg.user),
                e["Size"].as_u64().unwrap_or(0),
            );
        }
    }
    require_trip_footage(cfg, trip, &listed)
}

/// Refuse any cloud write while the folder that holds every trip holds none of
/// the trips this computer knows to be there, before a queued op, a first Share
/// or a move could write under the wrong folder and hide the mistake from
/// [`require_trip_footage`]. A missing folder holds none. Before anything was
/// shared any folder will do, and the first Share makes it.
pub(crate) fn require_cloud_root(cfg: &Config) -> Result<(), String> {
    let known = trips_known_in_cloud(cfg);
    if known.is_empty() {
        return Ok(());
    }
    let root = cfg.remote.trim_end_matches('/');
    let present: Vec<String> = rclone::dirs(root)?
        .into_iter()
        .filter(|d| known.contains(d))
        .collect();
    if !present.is_empty() && holds_your_footage(cfg, root, &known, &present)? {
        return Ok(());
    }
    Err(format!(
        "The cloud folder {root} holds none of the trips this computer shared or synced there, \
         or none of your footage in them, so reel changed nothing. Set REEL_REMOTE to the folder \
         that holds your trips, then start reel again; if you emptied your trips' cloud folders \
         on purpose, see Sync in reel's README."
    ))
}

/// How many trips [`holds_your_footage`] asks about before it concludes: enough
/// that footage removed from one trip by hand doesn't refuse the whole cloud.
const TRIPS_SAMPLED: usize = 3;

/// Whether your folder in one of `present`, the `known` trips found at `root`,
/// holds any file (#95): a wrong folder can hold a folder named like one of
/// your trips, but not your footage in it. Asked of trips whose baselines list
/// footage of yours, any file, not one the baseline names, since a mend renames
/// clips in the cloud by hand; none, while known trips list footage of yours,
/// reads as a wrong folder. A trip a queued op still has to reach may not hold
/// its footage yet, so it isn't asked. With no known trip listing footage of
/// yours (all known by a share flag or a queued op), names are taken on trust.
fn holds_your_footage(
    cfg: &Config,
    root: &str,
    known: &HashSet<String>,
    present: &[String],
) -> Result<bool, String> {
    let pending = Pending::load(&cfg.pending_path());
    let mine = format!("{}/", cfg.user);
    let lists_yours = |trip: &&String| {
        let base = FileSet::load(&cfg.base_path(trip));
        !is_migrating(&pending, trip) && base.files.keys().any(|rel| rel.starts_with(&mine))
    };
    if !known.iter().any(|trip| lists_yours(&trip)) {
        return Ok(true);
    }
    for trip in present.iter().filter(lists_yours).take(TRIPS_SAMPLED) {
        if !rclone::lsjson(&format!("{root}/{trip}/{}", cfg.user))?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The trips whose folders this computer last saw in the cloud: each with a
/// baseline row or, with no baseline, a share flag, and each a queued op still has to reach (a
/// purge's trip keeps its folder, as only your own folder in it goes).
fn trips_known_in_cloud(cfg: &Config) -> HashSet<String> {
    let mut known: HashSet<String> = std::fs::read_dir(cfg.synced_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !FileSet::load(&e.path()).files.is_empty())
        .filter_map(|e| Some(e.path().file_stem()?.to_str()?.to_string()))
        .collect();
    known.extend(
        trip_dirs(cfg)
            .iter()
            .filter_map(|d| d.file_name()?.to_str())
            .filter(|t| cloud_has_trip(cfg, t))
            .map(str::to_string),
    );
    for (_, op) in &Pending::load(&cfg.pending_path()).rows {
        known.extend(op.trips().into_iter().map(str::to_string));
    }
    known
}

/// Compute a trip's sync status. `refresh` fetches the cloud live (and rewrites
/// the cache + persists any baseline backfills); otherwise the cached listing is
/// used, or tier-1 only (push/deletions unknown) if the cloud was never fetched.
pub fn sync_status(cfg: &Config, trip: &str, refresh: bool) -> Result<TripSync, String> {
    if !valid_trip(trip) {
        return Err(format!("invalid trip name: {trip:?}"));
    }
    let l = local_set(cfg, trip);
    let base_p = cfg.base_path(trip);
    // Whether a baseline was ever written — distinguishes a pre-feature trip (no
    // file → migrate-seed) from one a delete emptied (empty file → don't re-adopt
    // the clip you just deleted, so it reads as a zombie to clean).
    let base_existed = base_p.exists();
    let mut b = FileSet::load(&base_p);
    let pending = Pending::load(&cfg.pending_path());
    let skip = pending_move_rels(&pending, trip);
    // Resolved before anything reads or writes the cloud. While a rename/purge is
    // queued this trip's footage sits in the cloud under the OLD name, so a fetch
    // here legitimately comes back empty — and an empty listing must not be
    // allowed to edit the baseline or land in the cache. Clearing the *reported*
    // buckets afterwards (as this used to do alone) is too late: by then the
    // baseline write below has already dropped every archived row, and the next
    // status reads those clips as zombies to clean.
    let migrating = is_migrating(&pending, trip);

    // Rows adopted by the first-run migration below, replayed against fresh state
    // when we persist (the cloud fetch in between is a network round trip).
    let mut b_adopt: Vec<(String, u64)> = Vec::new();
    // Resolve R: live, or the cache, tracking whether we have one and its age.
    let mut offline = false;
    let (r, last_check, live): (Option<FileSet>, Option<i64>, bool) = if refresh {
        if rclone::remote_ok(&cfg.remote).is_ok() {
            let cache = cfg.cloud_cache_path(trip);
            let listing = listing_guard(&[&cache]);
            let fetched = cloud_set(cfg, trip)?;
            if !migrating {
                require_trip_footage(cfg, trip, &fetched)?;
            }
            let now = now_epoch();
            // Not while migrating: the listing is empty because the footage is
            // still under the old name, and caching that would outlive the rename.
            // Nor for a trip deleted or renamed while this listing was fetched:
            // they drop or move its cache under this lock after the folder.
            if !migrating && cfg.has_trip(trip) {
                let _ = save_cloud_cache(&cache, now, &fetched);
            }
            drop(listing);
            // Migration: the first time we see a trip's cloud with no baseline file
            // yet, adopt what's already synced — clips present both sides, plus your
            // own cloud footage (e.g. archived raw) — so footage shared/archived
            // before this feature doesn't read as new-to-upload or a zombie. (An
            // *empty* baseline file means a delete emptied it — never re-adopt.)
            if !base_existed {
                for (rel, size) in &fetched.files {
                    if l.contains(rel) || person_of(rel) == cfg.user {
                        b.insert(rel, *size);
                        b_adopt.push((rel.clone(), *size));
                    }
                }
            }
            (Some(fetched), Some(now), true)
        } else {
            offline = true;
            let c = load_cloud_cache(&cfg.cloud_cache_path(trip));
            (c.checked.map(|_| c.files), c.checked, false)
        }
    } else {
        let c = load_cloud_cache(&cfg.cloud_cache_path(trip));
        (c.checked.map(|_| c.files), c.checked, false)
    };

    let mut ts = TripSync {
        trip: trip.to_string(),
        last_cloud_check: last_check,
        offline,
        pending: pending.count_for(trip),
        ..Default::default()
    };

    if let Some(r) = &r {
        let d = classify(&cfg.user, &l, &b, r, &skip);
        ts.to_push = d.to_push;
        ts.to_pull = d.to_pull;
        ts.deleted_local = d.deleted_local;
        ts.deleted_upstream = d.deleted_upstream;
        ts.cloud_only = d.cloud_only;
        ts.conflicts = d.conflicts;
        if live && !migrating {
            // Replay the edits against fresh state under the lock — a push, pull or
            // delete may have written this baseline while the cloud listing above was
            // in flight, and a wholesale save of our snapshot would drop it.
            let _ = update_baseline(cfg, trip, |base| {
                for (rel, size) in &b_adopt {
                    base.insert(rel, *size);
                }
                for (rel, size) in &d.b_updates {
                    base.insert(rel, *size);
                }
                for rel in &d.b_removes {
                    base.remove(rel);
                }
            });
        }
    } else {
        // Tier-1: only "to share" is knowable without the cloud. Deletions/pulls
        // stay hidden rather than guessed (an archived clip must not read as a
        // zombie).
        ts.to_push = tier1_to_push(cfg, &l, &b, trip);
    }

    // A queued rename/purge means this footage is already in the cloud (under the
    // old name); don't offer to re-upload or pull it — the reconcile replays the
    // move first.
    // What it does count is what the card and an archived trip's footage count, so
    // the Restore they open has the clips to offer: the listing under the new name
    // is empty until the rename replays, and the reconcile replays it first.
    if migrating {
        ts.to_push.clear();
        ts.to_pull.clear();
        ts.deleted_local.clear();
        ts.conflicts.clear();
        let dir = cfg.lib.join(trip);
        ts.cloud_only = cloud_only_items(
            cfg,
            trip,
            &l,
            &b,
            &load_cloud_cache(&cfg.cloud_cache_path(trip)),
            &pending,
            &Ledger::load(&cfg.ledger_path()),
            reads_archived(&dir, masters_in(&dir).len()),
        );
    }

    ts.in_sync = ts.to_push.is_empty()
        && ts.to_pull.is_empty()
        && ts.deleted_local.is_empty()
        && ts.conflicts.is_empty()
        && ts.pending == 0;
    Ok(ts)
}

/// Drop a trip's baseline and cached listing once its folder is gone, each under
/// the lock its writers take, so no write that checked the trip was there lands
/// after (`update_baseline`).
pub(crate) fn forget_trip(cfg: &Config, trip: &str) {
    {
        let _state = state_guard();
        let _ = std::fs::remove_file(cfg.base_path(trip));
    }
    let cache = cfg.cloud_cache_path(trip);
    let _listing = crate::store::listing_guard(&[&cache]);
    let _ = std::fs::remove_file(cache);
}

/// Move a trip's baseline and cached listing to its new name once its folder has
/// moved, under the same locks as [`forget_trip`].
pub(crate) fn rename_trip_records(cfg: &Config, old: &str, new: &str) {
    {
        let _state = state_guard();
        let _ = std::fs::rename(cfg.base_path(old), cfg.base_path(new));
    }
    let (from, to) = (cfg.cloud_cache_path(old), cfg.cloud_cache_path(new));
    let _listing = crate::store::listing_guard(&[&from, &to]);
    let _ = std::fs::rename(from, to);
}

/// Edit `trip`'s baseline as [`FileSet::update`] does, unless the trip went while
/// the op that edits it was in flight. Delete and rename remove or move a trip's
/// folder first and its baseline after, under this same lock, so the edit either
/// lands before they reach the baseline or finds the folder gone and is dropped.
/// Written under the name the trip left, it outlived a delete's purge, and a trip
/// made later under that name took it over (#77, #78).
pub(crate) fn update_baseline(
    cfg: &Config,
    trip: &str,
    f: impl FnOnce(&mut FileSet),
) -> std::io::Result<()> {
    let _g = state_guard();
    if !cfg.has_trip(trip) {
        return Ok(());
    }
    let path = cfg.base_path(trip);
    let mut base = FileSet::load(&path);
    f(&mut base);
    base.save(&path)
}

/// Your local masters not yet in the baseline — the network-free "to share" set.
/// With no baseline at all, fall back to the `.reel share=` flag so a trip shared
/// before this feature doesn't read as entirely unshared.
fn tier1_to_push(cfg: &Config, l: &FileSet, b: &FileSet, trip: &str) -> Vec<SyncItem> {
    let user = cfg.user.as_str();
    let base_exists = cfg.base_path(trip).exists();
    if !base_exists && is_shared_flag(&cfg.lib.join(trip)) {
        return Vec::new();
    }
    l.files
        .iter()
        .filter(|(rel, sz)| person_of(rel) == user && b.get(rel) != Some(**sz))
        .map(|(rel, sz)| item(rel, *sz, true))
        .collect()
}

/// Your clips in this trip's cloud folder as this machine's own records have it,
/// no network. A trip's purge takes the whole folder, so for a confirm that names
/// the loss a clip too many beats one too few: the baseline (what you uploaded
/// and verified; archive leaves it alone) joined with the last cloud listing,
/// since a push moves B but not the cached R, and an other-machine upload shows
/// only in R. With neither record, a `share=` flag means what's here went up.
pub(crate) fn your_cloud_set(cfg: &Config, trip: &str, local: &FileSet) -> FileSet {
    let base_p = cfg.base_path(trip);
    let cache = load_cloud_cache(&cfg.cloud_cache_path(trip));
    let mut known = FileSet::load(&base_p);
    known.files.extend(cache.files.files);
    if !base_p.exists() && cache.checked.is_none() && is_shared_flag(&cfg.lib.join(trip)) {
        known = local.clone();
    }
    known.files.retain(|rel, _| person_of(rel) == cfg.user);
    known
}

/// The clips of `trip` in the cloud and not here (`l`): what the dashboard card
/// counts as "in cloud" and an archived trip's footage lists (#17). The cached
/// cloud listing decides when there is one and no queued rename or purge has left
/// it describing the old name. Without it the baseline does, a network-free
/// estimate that lets an archived trip read "☁ N in cloud" before any refresh.
/// With no baseline rows either (a trip archived by the old script, or a state
/// folder lost since), an archived trip's own ledger rows whose files aren't here
/// do, since archive frees only what it verified in the cloud; two rows that
/// record one file are one clip.
#[allow(clippy::too_many_arguments)]
fn cloud_only_items(
    cfg: &Config,
    trip: &str,
    l: &FileSet,
    b: &FileSet,
    c: &CloudCache,
    pending: &Pending,
    ledger: &Ledger,
    archived: bool,
) -> Vec<SyncItem> {
    let skip = pending_move_rels(pending, trip);
    if c.checked.is_some() && !is_migrating(pending, trip) {
        return classify(&cfg.user, l, b, &c.files, &skip).cloud_only;
    }
    if !b.files.is_empty() {
        return b
            .files
            .iter()
            .filter(|(rel, _)| !l.contains(rel) && !skip.contains(*rel))
            .map(|(rel, &size)| item(rel, size, person_of(rel) == cfg.user))
            .collect();
    }
    if !archived {
        return Vec::new();
    }
    let rows: BTreeMap<String, &LedgerRow> = ledger
        .rows
        .iter()
        .filter(|r| r.trip == trip)
        .map(|r| (row_rel(&r.person, &r.camera, &r.base), r))
        .filter(|(rel, _)| !l.contains(rel))
        .collect();
    rows.iter()
        .map(|(rel, r)| item(rel, r.bytes.parse().unwrap_or(0), r.person == cfg.user))
        .collect()
}

/// [`cloud_only_items`] for `trip`, each with what the ledger remembers of it, so
/// an archived trip's footage can be looked through with nothing coming back down
/// (#17): the content id keys the poster cache, which outlives the footage, and
/// the capture time orders the clips. A clip this computer never imported (a
/// friend's) takes both from what archive kept of it. Network-free, like `brief`.
pub fn cloud_clips(cfg: &Config, trip: &str) -> Result<CloudClips, String> {
    if !valid_trip(trip) {
        return Err(format!("not a trip name: {trip:?}"));
    }
    let dir = cfg.lib.join(trip);
    let masters = masters_in(&dir);
    let l = local_set_from(&masters, &dir);
    let ledger = Ledger::load(&cfg.ledger_path());
    let cache = load_cloud_cache(&cfg.cloud_cache_path(trip));
    let items = cloud_only_items(
        cfg,
        trip,
        &l,
        &FileSet::load(&cfg.base_path(trip)),
        &cache,
        &Pending::load(&cfg.pending_path()),
        &ledger,
        reads_archived(&dir, masters.len()),
    );
    let rows: HashMap<String, &LedgerRow> = ledger
        .rows
        .iter()
        .filter(|r| r.trip == trip)
        .map(|r| (row_rel(&r.person, &r.camera, &r.base), r))
        .collect();
    let kept = crate::archive::kept_posters(&dir);
    let mut clips: Vec<CloudClip> = items
        .into_iter()
        .map(|item| {
            let (fileid, captured) = match (rows.get(&item.rel), kept.get(&item.rel)) {
                (Some(r), _) => (Some(r.id.clone()), r.captured.parse().ok()),
                (None, Some((id, at))) => (Some(id.clone()), Some(*at)),
                (None, None) => (None, None),
            };
            CloudClip {
                fileid,
                captured: captured.filter(|&t| t > 0),
                item,
            }
        })
        .collect();
    clips.sort_by(|a, b| {
        (a.captured.is_none(), a.captured, &a.item.rel).cmp(&(
            b.captured.is_none(),
            b.captured,
            &b.item.rel,
        ))
    });
    Ok(CloudClips {
        clips,
        checked: cache.checked,
    })
}

/// Compact status for the dashboard card — tier-1 "to share" always, plus the
/// cloud-side buckets from the cache when one exists. Network-free.
pub fn brief(
    cfg: &Config,
    trip: &str,
    masters: &[PathBuf],
    trip_dir: &Path,
    ledger: &Ledger,
    archived: bool,
) -> SyncBrief {
    let l = local_set_from(masters, trip_dir);
    let b = FileSet::load(&cfg.base_path(trip));
    let pending = Pending::load(&cfg.pending_path());
    let skip = pending_move_rels(&pending, trip);
    let c = load_cloud_cache(&cfg.cloud_cache_path(trip));
    // A queued rename/purge: the footage is in the cloud under the old name, so
    // don't count it as "to share"/"to pull" — the chip shows the owed op instead.
    let migrating = is_migrating(&pending, trip);

    let to_push = if migrating {
        0
    } else {
        tier1_to_push(cfg, &l, &b, trip).len()
    };
    let (mut to_pull, mut deleted_local, mut deleted_upstream, mut conflicts) = (0, 0, 0, 0);
    if !migrating && c.checked.is_some() {
        let d = classify(&cfg.user, &l, &b, &c.files, &skip);
        to_pull = d.to_pull.len();
        deleted_local = d.deleted_local.len();
        deleted_upstream = d.deleted_upstream.len();
        conflicts = d.conflicts.len();
    }
    let cloud_only = cloud_only_items(cfg, trip, &l, &b, &c, &pending, ledger, archived).len();
    let pending = pending.count_for(trip);
    SyncBrief {
        to_push,
        to_pull,
        deleted_local,
        deleted_upstream,
        cloud_only,
        conflicts,
        pending,
        last_cloud_check: c.checked,
        in_sync: to_push == 0
            && to_pull == 0
            && deleted_local == 0
            && conflicts == 0
            && pending == 0,
    }
}

/// Move a renamed trip's cloud folder `<old>` to `<new>`: the whole folder, so
/// its shares and friends' footage follow it, since Nextcloud keys a share to
/// the folder's file id and a server-side move keeps it (#87). When `<new>` is
/// already in the cloud a move would merge file by file and leave the shares on
/// `<old>`, so then only your own `<old>/<you>` moves.
pub(crate) fn move_trip_folder(
    cfg: &Config,
    old: &str,
    new: &str,
) -> Result<TripFolderMove, String> {
    let remote = cfg.remote.trim_end_matches('/');
    let me = cfg.user_scope()?;
    let (from, to) = (format!("{remote}/{old}"), format!("{remote}/{new}"));
    let landed = |moved: bool, how| if moved { how } else { TripFolderMove::Failed };
    if rclone::exists(&to)? {
        let (mine_from, mine_to) = (format!("{from}/{me}"), format!("{to}/{me}"));
        // Nothing of yours there, as in a trip of friends' footage alone: none to move.
        if !rclone::exists(&mine_from)? {
            return Ok(TripFolderMove::YoursOnly);
        }
        return Ok(landed(
            rclone::move_path(&mine_from, &mine_to)?,
            TripFolderMove::YoursOnly,
        ));
    }
    Ok(landed(
        rclone::move_path(&from, &to)?,
        TripFolderMove::Whole,
    ))
}

/// What [`move_trip_folder`] moved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TripFolderMove {
    /// The whole folder, its shares with it.
    Whole,
    /// Only your folder in it, into a `<new>` already there; the shares stay on `<old>`.
    YoursOnly,
    Failed,
}

/// Replay one owed cloud op: `Ok(true)` when it landed, `Ok(false)` when it
/// failed and stays queued, and an error when the cloud didn't answer, after
/// which the rest of the queue waits too rather than each op spend its own
/// timeouts. A landed Move takes its baseline row along, as one made online
/// does, so its source trip doesn't still expect the clip there.
fn replay(cfg: &Config, op: &PendingOp) -> Result<bool, String> {
    let landed = replay_call(cfg, op) || (!crate::cancel::stopped() && already_landed(cfg, op)?);
    if landed {
        if let PendingOp::Move { from, to, rel, .. } = op {
            let dest = op.dest_rel().unwrap_or(rel).to_string();
            let mut size = None;
            let _ = update_baseline(cfg, from, |b| {
                size = b.get(rel);
                b.remove(rel);
            });
            if let Some(size) = size {
                let _ = update_baseline(cfg, to, |b| b.insert(&dest, size));
            }
        }
    }
    Ok(landed)
}

fn replay_call(cfg: &Config, op: &PendingOp) -> bool {
    let remote = cfg.remote.trim_end_matches('/');
    match op {
        PendingOp::Move { from, to, rel, .. } => rclone::move_path(
            &format!("{remote}/{from}/{rel}"),
            &format!("{remote}/{to}/{}", op.dest_rel().unwrap_or(rel)),
        )
        .unwrap_or(false),
        PendingOp::Rename { old, new } => {
            move_trip_folder(cfg, old, new).is_ok_and(|m| m != TripFolderMove::Failed)
        }
        // Scoped to your own folder, never the whole trip an unusable user would leave.
        PendingOp::Purge { trip } => cfg
            .user_scope()
            .is_ok_and(|me| rclone::purge(&format!("{remote}/{trip}/{me}")).unwrap_or(false)),
    }
}

/// Whether a queued op's change is in the cloud though its call failed, as when
/// a timeout or a stop cut the call off after the server acted. Its source then
/// is gone, so the op would fail every replay and stay queued for good. Each
/// check asks for something there as well as something gone, so a wrong cloud
/// folder, where everything is gone, never reads as landed.
fn already_landed(cfg: &Config, op: &PendingOp) -> Result<bool, String> {
    let remote = cfg.remote.trim_end_matches('/');
    let moved = |from: String, to: String| -> Result<bool, String> {
        Ok(!rclone::exists(&from)? && rclone::exists(&to)?)
    };
    match op {
        PendingOp::Move { from, to, rel, .. } => moved(
            format!("{remote}/{from}/{rel}"),
            format!("{remote}/{to}/{}", op.dest_rel().unwrap_or(rel)),
        ),
        PendingOp::Rename { old, new } => moved(
            format!("{remote}/{old}/{}", cfg.user),
            format!("{remote}/{new}/{}", cfg.user),
        ),
        // A purge takes only your folder, so the trip's own stays.
        PendingOp::Purge { trip } => moved(
            format!("{remote}/{trip}/{}", cfg.user),
            format!("{remote}/{trip}"),
        ),
    }
}

/// Reconcile one trip: replay its owed ops, refresh the cloud, then apply the
/// chosen push/pull/cleanup. Each leg persists its own baseline slice on success,
/// so a mid-reconcile stop leaves the baseline consistent with what actually ran.
pub fn reconcile(
    cfg: &Config,
    trip: &str,
    actions: SyncActions,
    on: impl FnMut(SyncProgress),
) -> Result<SyncResult, String> {
    reconcile_trip(cfg, trip, actions, on, false)
}

/// [`reconcile`], skipping the check of the cloud folder when `root_checked`:
/// the sweep checks it once for all its trips.
fn reconcile_trip(
    cfg: &Config,
    trip: &str,
    actions: SyncActions,
    mut on: impl FnMut(SyncProgress),
    root_checked: bool,
) -> Result<SyncResult, String> {
    if !valid_trip(trip) {
        return Err(format!("invalid trip name: {trip:?}"));
    }
    let _claim = crate::busy::share(cfg, &[trip], "Sync")?;
    // A trip deleted or renamed after a sweep listed it: a Pull would make it again.
    if !cfg.has_trip(trip) {
        return Err(format!("no such trip: {trip}"));
    }
    // A stop ends a cloud call with an error; it is reported as the stop it is.
    let stopped_here = |replayed| SyncResult {
        trip: trip.to_string(),
        replayed,
        still_pending: Pending::load(&cfg.pending_path()).count_for(trip),
        stopped: true,
        ..Default::default()
    };
    let checked = rclone::remote_ok(&cfg.remote).and_then(|()| {
        if root_checked {
            Ok(())
        } else {
            require_cloud_root(cfg)
        }
    });
    match checked {
        Err(_) if crate::cancel::stopped() => return Ok(stopped_here(0)),
        checked => checked?,
    }

    // 1) replay this trip's owed ops first (a queued rename must run before a push
    // that would otherwise upload to the new name).
    let pending = Pending::load(&cfg.pending_path());
    let mut replayed = 0usize;
    let mut applied: Vec<PendingOp> = Vec::new();
    for (_, op) in pending.rows.iter().filter(|(_, o)| o.trip() == trip) {
        on(SyncProgress {
            phase: SyncPhase::Replay,
            file: op.trip().to_string(),
            done: replayed as u64,
            total: 0,
            trip: trip.to_string(),
            ..Default::default()
        });
        // A trip the op names that another op is renaming or moving keeps it
        // queued for the next sync.
        let Ok(_claim) = crate::busy::share(cfg, &op.trips(), "Sync") else {
            continue;
        };
        match replay(cfg, op) {
            Ok(true) => {
                replayed += 1;
                applied.push(op.clone());
            }
            Ok(false) => {}
            Err(_) => break,
        }
    }
    // Drop only what actually landed, re-read under the lock: replay is a network
    // call, so an op queued by another command meanwhile must survive (the old
    // wholesale rewrite of the queue would have erased it).
    if !applied.is_empty() {
        let _ = Pending::update(&cfg.pending_path(), |p| {
            p.rows.retain(|(_, o)| !applied.contains(o))
        });
    }

    // 2) refresh + classify (persists baseline backfills, rewrites the cache).
    on(SyncProgress {
        phase: SyncPhase::Check,
        trip: trip.to_string(),
        ..Default::default()
    });
    let status = match sync_status(cfg, trip, true) {
        Err(_) if crate::cancel::stopped() => return Ok(stopped_here(replayed)),
        status => status?,
    };

    // 3) apply chosen actions.
    let mut pushed = 0usize;
    let mut pulled = 0usize;
    let mut restored = 0usize;
    let mut deleted = 0usize;

    if actions.push && !status.to_push.is_empty() {
        let r = crate::push::push_checked_trip(cfg, trip, |p| {
            on(SyncProgress {
                phase: SyncPhase::Push,
                file: p.file,
                done: p.done,
                total: p.total,
                trip: trip.to_string(),
                ..Default::default()
            })
        })?;
        pushed = r.files;
    }

    if actions.pull {
        let people: BTreeSet<String> = status.to_pull.iter().map(|i| i.person.clone()).collect();
        for person in people {
            let r = crate::pull::pull_person(cfg, trip, &person, |p| {
                on(SyncProgress {
                    phase: SyncPhase::Pull,
                    file: p.file,
                    done: p.done,
                    total: p.total,
                    trip: trip.to_string(),
                    ..Default::default()
                })
            })?;
            pulled += r.files;
        }
    }

    // Bring back what you archived or cleared. After push/pull so a restore always
    // lands against the freshest cloud listing, and before the deletion leg — the two
    // touch disjoint sets (`cloud_only` is L✗B✓R✓, `deleted_local` is L✗B✗R✓), but
    // ordering it this way means a run that both restores and cleans can't have the
    // clean racing a download.
    if actions.restore_cloud && !status.cloud_only.is_empty() {
        let rels: Vec<String> = status.cloud_only.iter().map(|i| i.rel.clone()).collect();
        let r = crate::restore::restore(cfg, trip, &rels, |p| {
            on(SyncProgress {
                phase: SyncPhase::Restore,
                file: p.file,
                done: p.done,
                total: p.total,
                trip: trip.to_string(),
                ..Default::default()
            })
        })?;
        restored = r.files;
    }

    if actions.push_deletions && !status.deleted_local.is_empty() {
        let remote = cfg.remote.trim_end_matches('/');
        let total = status.deleted_local.len() as u64;
        let mut gone = Vec::new();
        for (i, it) in status.deleted_local.iter().enumerate() {
            on(SyncProgress {
                phase: SyncPhase::Delete,
                file: it.name.clone(),
                done: i as u64,
                total,
                trip: trip.to_string(),
                ..Default::default()
            });
            if rclone::delete_file(&format!("{remote}/{trip}/{}", it.rel)).unwrap_or(false) {
                deleted += 1; // B already lacks it (dropped at delete time)
                gone.push(it.rel.clone());
            }
        }
        // A stopped run skips the refresh below, which would otherwise drop them.
        forget_in_cloud_cache(&cfg.cloud_cache_path(trip), &gone);
    }

    let still_pending = Pending::load(&cfg.pending_path()).count_for(trip);
    // A stopped run (#56) doesn't spend another cloud fetch to certify what it
    // didn't do: report the stop, and leave in_sync false.
    let stopped = crate::cancel::stopped();
    let in_sync = if stopped {
        false
    } else {
        sync_status(cfg, trip, true)?.in_sync
    };
    Ok(SyncResult {
        trip: trip.to_string(),
        pushed,
        pulled,
        restored,
        deleted,
        replayed,
        still_pending,
        in_sync,
        stopped,
        // A single-trip reconcile propagates its failure with `?` rather than
        // collecting it, so there is never a partial success to report here.
        failed: Vec::new(),
    })
}

/// Global sync: replay every owed op, then fetch/diff/push/pull each trip. The
/// additive legs run for all trips (upload your unshared footage, pull what others
/// added); removing cloud footage and resolving conflicts stay a per-trip, opt-in
/// decision, so a whole-library sync can never delete anything.
///
/// The replay comes first and sweeps ALL trips — including a purge owed from a
/// trip you deleted offline, whose local dir is gone so no per-trip reconcile would
/// reach it.
pub fn reconcile_all(cfg: &Config, mut on: impl FnMut(SyncProgress)) -> Result<SyncResult, String> {
    let _job = crate::cancel::Job::start();
    match rclone::remote_ok(&cfg.remote).and_then(|()| require_cloud_root(cfg)) {
        Err(_) if crate::cancel::stopped() => {
            return Ok(SyncResult {
                still_pending: Pending::load(&cfg.pending_path()).rows.len(),
                stopped: true,
                ..Default::default()
            })
        }
        checked => checked?,
    }

    // 1) flush the whole owed-op queue (covers orphaned purges).
    let pending = Pending::load(&cfg.pending_path());
    let mut replayed = 0usize;
    let total = pending.rows.len() as u64;
    let mut applied: Vec<PendingOp> = Vec::new();
    for (_, op) in pending.rows.iter() {
        if crate::cancel::stopped() {
            break;
        }
        on(SyncProgress {
            phase: SyncPhase::Replay,
            file: op.trip().to_string(),
            done: replayed as u64,
            total,
            trip: op.trip().to_string(),
            ..Default::default()
        });
        // A trip the op names that another op is renaming or moving keeps it
        // queued for the next sync.
        let Ok(_claim) = crate::busy::share(cfg, &op.trips(), "Sync") else {
            continue;
        };
        match replay(cfg, op) {
            Ok(true) => {
                replayed += 1;
                applied.push(op.clone());
            }
            Ok(false) => {}
            Err(_) => break,
        }
    }
    // Drop only what landed, re-read under the lock (see `reconcile`).
    if !applied.is_empty() {
        let _ = Pending::update(&cfg.pending_path(), |p| {
            p.rows.retain(|(_, o)| !applied.contains(o))
        });
    }

    // 2) fetch/diff/push/pull each existing trip (additive only).
    // Additive legs only. `restore_cloud` is additive too, but it re-fills disk you
    // deliberately freed — a whole-library sync that silently pulled back every
    // archived master would undo an archive in one click, so it stays per-trip.
    let acts = SyncActions {
        push: true,
        pull: true,
        push_deletions: false,
        restore_cloud: false,
    };
    let mut pushed = 0usize;
    let mut pulled = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();
    let dirs = trip_dirs(cfg);
    let trip_count = dirs.len() as u32;
    for (i, dir) in dirs.iter().enumerate() {
        // Stop lands between trips — and within a trip, between files (see
        // rclone::stream). Whatever ran is persisted; the rest is not started.
        if crate::cancel::stopped() {
            break;
        }
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !cfg.has_trip(name) {
            continue;
        }
        let trip_index = i as u32 + 1;
        // One trip failing (a bad remote path, say) shouldn't abort the sweep.
        // Each event is stamped with this trip's place in the sweep so the UI can
        // show an overall "trip X of Y" alongside the per-trip line.
        let progress = |mut p: SyncProgress| {
            p.trip_index = trip_index;
            p.trip_count = trip_count;
            on(p);
        };
        match reconcile_trip(cfg, name, acts, progress, true) {
            Ok(r) => {
                pushed += r.pushed;
                pulled += r.pulled;
            }
            Err(_) if crate::cancel::stopped() => break,
            // Carry the reason out rather than dropping it. Swallowing meant a trip
            // whose upload died halfway still rendered as "✓ updated".
            Err(e) => {
                crate::log::event(
                    crate::log::Level::Warn,
                    "engine",
                    "sync: trip failed during the sweep",
                    Some(serde_json::json!({ "trip": name, "err": e })),
                );
                failed.push((name.to_string(), e));
            }
        }
    }

    let still_pending = Pending::load(&cfg.pending_path()).rows.len();
    let stopped = crate::cancel::stopped();
    Ok(SyncResult {
        trip: String::new(),
        pushed,
        pulled,
        restored: 0,
        deleted: 0,
        replayed,
        still_pending,
        in_sync: !stopped && pushed == 0 && pulled == 0 && still_pending == 0 && failed.is_empty(),
        stopped,
        failed,
    })
}

/// What `reconcile_all` would move, checked first and transferred never (#56).
/// One fresh cloud fetch per trip — the same check the sweep runs — streamed as
/// `Check` progress so the plan dialog can show where it is. The Go button then
/// runs the sweep, which re-checks and transfers what is still owed.
pub fn plan_all(cfg: &Config, mut on: impl FnMut(SyncProgress)) -> Result<SyncPlan, String> {
    let _job = crate::cancel::Job::start();
    let mut plan = SyncPlan {
        replay: Pending::load(&cfg.pending_path()).rows.len(),
        ..Default::default()
    };
    match rclone::remote_ok(&cfg.remote).and_then(|()| require_cloud_root(cfg)) {
        Err(_) if crate::cancel::stopped() => return Ok(plan),
        checked => checked?,
    }
    let dirs = trip_dirs(cfg);
    let trip_count = dirs.len() as u32;
    for (i, dir) in dirs.iter().enumerate() {
        if crate::cancel::stopped() {
            break;
        }
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        on(SyncProgress {
            phase: SyncPhase::Check,
            trip: name.to_string(),
            trip_index: i as u32 + 1,
            trip_count,
            ..Default::default()
        });
        match sync_status(cfg, name, true) {
            Ok(s) => {
                if s.offline {
                    plan.failed.push(SyncPlanFailure {
                        trip: name.to_string(),
                        why: "couldn't reach the cloud".into(),
                    });
                }
                let push_clips = s.to_push.len();
                let pull_clips = s.to_pull.len();
                if push_clips > 0 || pull_clips > 0 {
                    plan.trips.push(SyncPlanTrip {
                        trip: name.to_string(),
                        push_clips,
                        push_bytes: s.to_push.iter().map(|it| it.bytes).sum(),
                        pull_clips,
                        pull_bytes: s.to_pull.iter().map(|it| it.bytes).sum(),
                    });
                }
            }
            Err(_) if crate::cancel::stopped() => break,
            Err(why) => plan.failed.push(SyncPlanFailure {
                trip: name.to_string(),
                why,
            }),
        }
    }
    Ok(plan)
}
