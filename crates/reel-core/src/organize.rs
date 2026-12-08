//! Reorganize local footage: move clips between trips, rename a trip, and merge
//! one trip into another — the "wrong trip" fixes, the counterpart to import.
//!
//! A relocation is only safe if it keeps five things in step, so each of these
//! does all five together:
//!   - **files** — the master, its native `.LRF`/`.LRV`/`.THM`, any cached
//!     `.proxies/` proxy, and any cut `clips/*` derived from it, all moved as a
//!     unit. Whatever subpath the master sits under is preserved verbatim —
//!     `<person>/<camera>` from our own import, plain `<person>` from a friend's
//!     pull — so provenance and the cloud layout ride along unchanged.
//!   - **ledger** — each moved clip's `trip` is rewritten, so dedup and card
//!     reclaim keep pointing at the real owner.
//!   - **marks** — segments keyed on a moved master migrate to the destination
//!     trip's `marks.tsv`, repointed at the new path.
//!   - **cloud** — when the remote is reachable the same move is mirrored there
//!     (`rclone moveto`), so a shared trip stays provably complete; when it isn't,
//!     the destination's share is dropped to `unknown` instead of overstating
//!     safety (PRODUCT principle 3).
//!   - **share state** — the source keeps a valid `shared` claim (its remaining
//!     locals are still in the cloud); only the destination can regress.
//!
//! Pure engine — no GUI dep, so it's exercised headlessly in `tests/engine.rs`.

use crate::config::Config;
use crate::durable;
use crate::import::{held_names, named_alike, number_in, numbered, MAX_SAME_NAME};
use crate::ledger::Ledger;
use crate::media::{fileid_of, masters_in, native_proxy_of, proxy_path, rel_stem, under};
use crate::model::{Mark, MoveResult};
use crate::rclone;
use crate::review::{read_marks, update_marks, write_marks};
use crate::store::{
    forget_in_cloud_cache, load_cloud_cache, note_in_cloud_cache, now_epoch, CloudCache, FileSet,
    Pending, PendingOp, PARTIAL_TAG,
};
use crate::sync::rel_of;
use crate::sync::TripFolderMove;
use crate::trips::{set_trip_meta, trip_meta};
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// A trip name from the UI must stay a single path segment under the library, so
/// it can't climb out of the root.
fn valid_trip(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

/// Is this trip's footage recorded in the shared cloud? (Same reading as
/// `trips::share_of`, kept local to avoid widening that module's surface.)
fn is_shared(dir: &Path) -> bool {
    matches!(
        trip_meta(dir, "share").as_deref(),
        Some("shared" | "verified" | "done" | "yes")
    )
}

/// The trip a library path sits in: its first component under `lib`.
fn trip_of(lib: &Path, master: &Path) -> Option<String> {
    master
        .strip_prefix(lib)
        .ok()?
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .map(str::to_string)
}

/// The owner folder and the whole sub-directory a master sits in under
/// `trip_dir`: `alice/gopro/CLIP.MP4` → `("alice", "alice/gopro")`. The sub-path
/// rides along across a move, so provenance and cloud paths hold.
///
/// This used to hard-code exactly two levels and read the second component as
/// "the camera" — the shape reel's own import writes. But `pull` copies a
/// friend's cloud folder down verbatim, and a friend whose footage sits at
/// `person/file` (no camera level) had the **filename** taken as the camera. The
/// move then built `alice/CLIP.MP4/CLIP.MP4`: a directory named after the clip
/// with the clip inside it, that bogus rel written into the baseline, and the
/// same nesting replayed at the cloud. Same reader-stricter-than-the-writer bug
/// as `sync::rel_of`, but this one reshapes the library on disk.
///
/// Taking the directory whole also stops anything deeper than two levels being
/// silently flattened onto `person/camera`, which could land two distinct clips
/// on one destination path.
///
/// `None` for a master loose in the trip root — no owner folder, no provenance.
fn owner_and_subdir(master: &Path, trip_dir: &Path) -> Option<(String, String)> {
    let rel = master.strip_prefix(trip_dir).ok()?;
    let dir = rel.parent()?; // "" for a stray, so the owner lookup below fails
    let owner = dir.components().next()?.as_os_str().to_str()?.to_string();
    Some((owner, dir.to_str()?.replace('\\', "/")))
}

/// The trip-relative path a ledger row names. Built the way `owner_and_subdir`
/// derives `rel`, which means skipping an absent camera level instead of emitting
/// an empty component: a friend's footage pulled as `alice/CLIP.MP4` has
/// `camera == ""`, and the old three-level `format!` produced `alice//CLIP.MP4`
/// — matching nothing, so the files moved and the ledger silently didn't follow.
/// A later `delete_trip` on the source would then tombstone that clip's content id
/// and make it un-reimportable.
pub(crate) fn row_rel(person: &str, camera: &str, base: &str) -> String {
    if camera.is_empty() {
        format!("{person}/{base}")
    } else {
        format!("{person}/{camera}/{base}")
    }
}

/// Rewrite every queued op that names `old` to name `new`, so a rename (or a
/// delete, via the `remove` module) doesn't strand an op pointing at a trip that no
/// longer exists. Covers a Move's source *and* destination, a Rename's endpoints,
/// and a Purge.
fn retarget_pending(p: &mut Pending, old: &str, new: &str) {
    for (_, op) in p.rows.iter_mut() {
        match op {
            PendingOp::Move { from, to, .. } => {
                if from == old {
                    *from = new.to_string();
                }
                if to == old {
                    *to = new.to_string();
                }
            }
            PendingOp::Rename { old: o, new: n } => {
                if o == old {
                    *o = new.to_string();
                }
                if n == old {
                    *n = new.to_string();
                }
            }
            PendingOp::Purge { trip } => {
                if trip == old {
                    *trip = new.to_string();
                }
            }
        }
    }
}

/// Move a file, preferring a rename (same filesystem — the whole library is one
/// tree) and falling back to copy+remove across devices, preserving mtime so the
/// clip's capture time survives.
///
/// The fallback copies through a unique temp sibling rather than straight to
/// `dst`: a copy that dies partway (full disk, unplugged drive) would otherwise
/// leave a truncated master sitting at the destination, and the next attempt reads
/// that as "the destination already owns this clip" and skips it forever.
fn relocate(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let tmp = crate::store::temp_sibling(dst);
    fs::copy(src, &tmp).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    if let Ok(mt) = fs::metadata(src).and_then(|m| m.modified()) {
        if let Ok(f) = File::options().write(true).open(&tmp) {
            let _ = f.set_modified(mt);
        }
    }
    fs::rename(&tmp, dst).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    fs::remove_file(src)
}

/// Move a file to `dst` without ever replacing one there: a hard link and an
/// unlink where the filesystem has links, else a copy through a temp file that
/// takes the name with tempfile's `persist_noclobber`. Either way a file that
/// holds `dst` already, or takes it in the meantime (an import publishing beside
/// us), fails this with `AlreadyExists` instead of being overwritten. The new
/// name is synced into every folder up to `lib` before the old one goes, and if
/// the old one can't go, the new one is taken back, so the clip is never in
/// neither place and never left in both.
fn relocate_beside(src: &Path, dst: &Path, lib: &Path) -> io::Result<()> {
    let (Some(dir), Some(name)) = (dst.parent(), dst.file_name()) else {
        return Err(io::Error::other("a move's destination has no folder"));
    };
    fs::create_dir_all(dir)?;
    let let_go_of_src = || {
        durable::sync_dirs_up_to(dir, lib)
            .and_then(|()| fs::remove_file(src))
            .inspect_err(|_| {
                let _ = fs::remove_file(dst);
            })
    };
    match fs::hard_link(src, dst) {
        Ok(()) => return let_go_of_src(),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {} // another device, or a filesystem without links
    }
    // The temp file follows the import's protocol (its partial tag, so Share
    // leaves it out, and a lock held from before its first byte, so an import's
    // sweep of abandoned copies leaves it alone while this copy runs).
    let mut prefix = name.to_os_string();
    prefix.push(PARTIAL_TAG);
    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .permissions(fs::metadata(src)?.permissions())
        .tempfile_in(dir)?;
    tmp.as_file().lock()?;
    io::copy(&mut File::open(src)?, tmp.as_file_mut())?;
    if let Ok(mt) = fs::metadata(src).and_then(|m| m.modified()) {
        let _ = tmp.as_file().set_modified(mt);
    }
    durable::sync_file(tmp.as_file(), tmp.path())?;
    tmp.persist_noclobber(dst).map_err(|e| e.error)?;
    let_go_of_src()
}

/// `name` with its leading `stem` swapped for `new_stem`, the way a master's
/// derived files follow it to a numbered name; `name` as it is when the stem
/// doesn't lead it.
fn restemmed(name: &str, stem: &str, new_stem: &str) -> String {
    match name.strip_prefix(stem) {
        Some(rest) => format!("{new_stem}{rest}"),
        None => name.to_string(),
    }
}

/// Move the sidecars that live beside a master and share its stem: the camera's
/// native proxy (`.LRF`/`.LRV`) and thumbnail (`.THM`). Best-effort — a missing
/// sidecar is normal, and one whose name is taken at the destination stays where
/// it is.
///
/// A master that took a numbered name takes its sidecars along under its new
/// stem. A GoPro `GL…LRV` pairs with its master by the camera's numbering, which
/// a numbered name lacks, so it lands as `<new stem>.LRV`, kept but unpaired.
fn move_sidecars(master_src: &Path, master_dst: &Path, lib: &Path) {
    let (Some(stem), Some(new_stem), Some(srcdir), Some(dstdir)) = (
        master_src.file_stem().and_then(|s| s.to_str()),
        master_dst.file_stem().and_then(|s| s.to_str()),
        master_src.parent(),
        master_dst.parent(),
    ) else {
        return;
    };
    let renamed = stem != new_stem;
    if let Some(np) = native_proxy_of(master_src) {
        if let Some(base) = np.file_name().and_then(|s| s.to_str()) {
            let to = match (renamed, np.extension().and_then(|s| s.to_str())) {
                (false, _) => base.to_string(),
                (true, _) if base.starts_with(stem) => restemmed(base, stem, new_stem),
                (true, Some(ext)) => format!("{new_stem}.{ext}"),
                (true, None) => new_stem.to_string(),
            };
            let _ = relocate_beside(&np, &dstdir.join(to), lib);
        }
    }
    for ext in ["THM", "thm"] {
        let thm = srcdir.join(format!("{stem}.{ext}"));
        if thm.is_file() {
            let _ = relocate_beside(&thm, &dstdir.join(format!("{new_stem}.{ext}")), lib);
        }
    }
}

/// Move a master's cached review proxy, if one was built, from its name in the
/// source trip to the one it has in the destination (the same unless the move
/// gave it a numbered name).
fn move_cached_proxy(p: &Plan, dst_dir: &Path) {
    crate::media::adopt_legacy_proxy(&p.master_src, &p.src_dir);
    let from = proxy_path(&p.master_src, &p.src_dir);
    if from.is_file() {
        let to = proxy_path(&p.master_dst, dst_dir);
        if relocate(&from, &to).is_ok() {
            let _ = relocate(
                &crate::media::proxy_source_path(&from),
                &crate::media::proxy_source_path(&to),
            );
        }
    }
}

/// Move the cut clips derived from one master (`clips/<stem>_c*`) into the
/// destination's `clips/` under the master's stem there, so a move after a cut
/// keeps the cut intact. A cut whose name is taken there belongs to another clip
/// and is never replaced: this one stays in the source, where a merge's
/// `carry_orphan_cuts` picks it up under a suffixed name. Returns how many moved.
fn move_cut_clips(src_dir: &Path, dst_dir: &Path, stem: &str, new_stem: &str, lib: &Path) -> usize {
    let prefix = format!("{stem}_c");
    let mut moved = 0;
    if let Ok(rd) = fs::read_dir(src_dir.join("clips")) {
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let to = dst_dir.join("clips").join(restemmed(name, stem, new_stem));
            if name.starts_with(&prefix) && relocate_beside(&p, &to, lib).is_ok() {
                moved += 1;
            }
        }
    }
    moved
}

/// Carry the cut clips derived from a master (`clips/<stem>_c*`) that is going away
/// (a pruned duplicate) over to the surviving copy's trip, so the deliverables
/// aren't stranded under a master that no longer exists. Unlike `move_cut_clips`
/// this never overwrites: a name already taken in the destination is a different
/// cut of a same-named clip, so the incoming one is kept beside it, suffixed with
/// its source trip. Returns how many moved.
pub(crate) fn carry_cuts(src_dir: &Path, dst_dir: &Path, stem: &str, src_trip: &str) -> usize {
    let prefix = format!("{stem}_c");
    let Ok(rd) = fs::read_dir(src_dir.join("clips")) else {
        return 0;
    };
    let mut moved = 0;
    for p in rd.filter_map(|e| e.ok()).map(|e| e.path()) {
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !p.is_file() || !name.starts_with(&prefix) {
            continue;
        }
        let mut dst = dst_dir.join("clips").join(name);
        if dst.exists() {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
            dst = dst_dir
                .join("clips")
                .join(format!("{stem}__{src_trip}.{ext}"));
        }
        if !dst.exists() && relocate(&p, &dst).is_ok() {
            moved += 1;
        }
    }
    moved
}

/// One master queued for a move: where it is, where it's going, and the cloud
/// bookkeeping needed once its bytes land.
struct Plan {
    src_dir: PathBuf,
    src_trip: String,
    master_src: PathBuf,
    master_dst: PathBuf,
    rel: String,       // <subdir>/base, whatever its depth — the cloud-relative path
    new_rel: String,   // the same in `dest`: `rel`, or `rel` with a numbered base
    stem: String,      // rel_stem, for proxies/clips
    new_stem: String,  // rel_stem in `dest`
    needs_cloud: bool, // this clip has a copy in the cloud that must follow
    old_abs: String,   // marks key on this
    new_abs: String,
}

/// Is the clip at `src` already in `dest`'s folder, under `dest`'s name or a
/// numbered one, or claimed by an earlier plan of this move? Same content id and
/// size, the import's test for "the same clip".
fn already_there(src: &Path, dest: &Path, claimed: &HashMap<PathBuf, PathBuf>) -> bool {
    let bytes = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let id = OnceCell::new();
    let same = |other: &Path| {
        fs::metadata(other).is_ok_and(|m| m.is_file() && m.len() == bytes)
            && id
                .get_or_init(|| fileid_of(src).ok())
                .as_deref()
                .is_some_and(|mine| fileid_of(other).ok().as_deref() == Some(mine))
    };
    named_alike(dest).iter().any(|p| same(p))
        || claimed
            .iter()
            .any(|(to, from)| number_in(to, dest).is_some() && same(from))
}

/// Move `masters` (absolute library paths) into `dest`, creating `dest` if new.
/// The selection may span several source trips; each clip's `<person>/<camera>`
/// subpath is preserved. A clip already in `dest` is left alone (dedup). A
/// different clip whose name `dest` already has takes the next free numbered
/// name, as import names it (`import::held_names`), and is listed in `renamed`.
pub fn move_clips(cfg: &Config, masters: &[String], dest: &str) -> Result<MoveResult, String> {
    if !valid_trip(dest) {
        return Err(format!("invalid trip name: {dest:?}"));
    }
    let mut trips = crate::busy::trips_of(cfg, masters);
    trips.push(dest.to_string());
    let trips: Vec<&str> = trips.iter().map(String::as_str).collect();
    let _claim = crate::busy::own(cfg, &trips, "Move")?;
    let dst_dir = cfg.lib.join(dest);
    crate::trips::ensure_trip(&dst_dir).map_err(|e| format!("couldn't open trip '{dest}': {e}"))?;

    // ---- plan every move up front (no disk changes yet) ----
    let mut plans: Vec<Plan> = Vec::new();
    let mut skipped = 0usize;
    // A name the destination's ledger, baseline or cloud listing holds belongs to
    // a clip that may have no local file (archived, or freed by the reclaim), and
    // the next Share would push a clip moved onto that name over its only copy.
    let held = held_names(cfg, &Ledger::load(&cfg.ledger_path()), dest);
    // Destinations already spoken for by an earlier plan, and the master each
    // came from. Nothing is written until the move loop, so two selected masters
    // that resolve to the same `<subdir>/<base>` (the same camera filename in two
    // different trips, exactly what `dedup` exists to surface) would otherwise
    // both pick the same free name.
    let mut claimed: HashMap<PathBuf, PathBuf> = HashMap::new();
    for m in masters {
        let src = PathBuf::from(m);
        if !under(&src, &cfg.lib) || !src.is_file() {
            continue; // never touch anything outside the library
        }
        let Some(src_trip) = trip_of(&cfg.lib, &src) else {
            continue;
        };
        if src_trip == dest {
            skipped += 1; // already here
            continue;
        }
        let src_dir = cfg.lib.join(&src_trip);
        let Some((person, subdir)) = owner_and_subdir(&src, &src_dir) else {
            continue;
        };
        let base = src.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        let rel = format!("{subdir}/{base}");
        let named = dst_dir.join(&subdir).join(base);
        if already_there(&src, &named, &claimed) {
            skipped += 1; // the destination already owns this clip, or a peer claimed it
            continue;
        }
        let free = (1..=MAX_SAME_NAME).map(|n| numbered(&named, n)).find(|p| {
            !p.exists()
                && !claimed.contains_key(p)
                && !rel_of(p, &dst_dir).is_some_and(|r| held.contains(&r))
        });
        let Some(master_dst) = free else {
            skipped += 1; // every numbered name is taken; leave the clip where it is
            continue;
        };
        claimed.insert(master_dst.clone(), src.clone());
        let Some(new_rel) = rel_of(&master_dst, &dst_dir) else {
            continue;
        };
        let needs_cloud = person != cfg.user || is_shared(&src_dir);
        plans.push(Plan {
            src_dir: src_dir.clone(),
            src_trip,
            stem: rel_stem(&src, &src_dir),
            new_stem: rel_stem(&master_dst, &dst_dir),
            master_src: src,
            master_dst: master_dst.clone(),
            rel,
            new_rel,
            needs_cloud,
            old_abs: m.clone(),
            new_abs: master_dst.display().to_string(),
        });
    }

    // A file two ledger rows record holds only one of their clips. Moving it would
    // carry the first row, maybe the other clip's, and leave one row per path,
    // which hides the state from Share's refusal while the other clip's cloud copy
    // is still the one the next Share replaces.
    let mut by_trip: BTreeMap<&str, HashSet<&str>> = BTreeMap::new();
    for p in &plans {
        by_trip.entry(&p.src_trip).or_default().insert(&p.rel);
    }
    for (trip, rels) in &by_trip {
        if let Some(doubled) = crate::push::doubled_among(cfg, trip, |r| rels.contains(r)) {
            return Err(format!(
                "Move stopped before it could carry one clip's row onto another's file: {doubled}. {}; nothing moved",
                crate::push::doubled_paths_advice(cfg, trip)
            ));
        }
    }

    if plans.is_empty() {
        return Ok(MoveResult {
            dest: dest.to_string(),
            moved: 0,
            clips: 0,
            marks: 0,
            skipped,
            cloud_synced: true,
            renamed: Vec::new(),
        });
    }

    // ---- move the files ----
    // (src_trip, rel, new base) of each clip whose bytes actually landed — the
    // ledger rows to repoint. Applied after the loop, not during: `relocate_beside`
    // falls back to a full copy across devices, and holding the ledger across that
    // would let a concurrent import's rows disappear under us.
    let mut repoint: Vec<(String, String, String, &Path)> = Vec::new();
    let mut moved = 0usize;
    let mut clips = 0usize;
    let mut renamed: Vec<String> = Vec::new();
    let mut migrations: HashMap<PathBuf, Vec<(String, String)>> = HashMap::new();
    let mut moved_plans: Vec<&Plan> = Vec::new();

    for p in &plans {
        if relocate_beside(&p.master_src, &p.master_dst, &cfg.lib).is_err() {
            continue; // leave everything else consistent; just don't count it
        }
        move_sidecars(&p.master_src, &p.master_dst, &cfg.lib);
        move_cached_proxy(p, &dst_dir);
        clips += move_cut_clips(&p.src_dir, &dst_dir, &p.stem, &p.new_stem, &cfg.lib);
        let new_base = p
            .master_dst
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        if p.new_rel != p.rel {
            crate::log::event(
                crate::log::Level::Info,
                "engine",
                "move: a clip's name was taken in the trip, so it has the next free one",
                Some(serde_json::json!({
                    "from": p.old_abs, "to": p.new_abs,
                })),
            );
            renamed.push(new_base.clone());
        }
        // ledger: repoint this clip's owner to the destination trip (applied below).
        repoint.push((p.src_trip.clone(), p.rel.clone(), new_base, &p.master_dst));
        migrations
            .entry(p.src_dir.clone())
            .or_default()
            .push((p.old_abs.clone(), p.new_abs.clone()));
        moved += 1;
        moved_plans.push(p);
    }
    Ledger::update(&cfg.ledger_path(), |l| {
        for (src_trip, rel, new_base, landed) in &repoint {
            let at: Vec<usize> = (0..l.rows.len())
                .filter(|&i| {
                    let r = &l.rows[i];
                    &r.trip == src_trip && rel == &row_rel(&r.person, &r.camera, &r.base)
                })
                .collect();
            // Two rows on one path are refused above; should a concurrent import add
            // one after that check, carry the row of the clip the file holds.
            let pick = match at.as_slice() {
                [] => None,
                [only] => Some(*only),
                several => {
                    let held = fileid_of(landed).ok();
                    several
                        .iter()
                        .copied()
                        .find(|&i| Some(&l.rows[i].id) == held.as_ref())
                }
            };
            if let Some(row) = pick.map(|i| &mut l.rows[i]) {
                row.trip = dest.to_string();
                row.base = new_base.clone();
            }
        }
    })
    .map_err(|e| format!("moved the files, but couldn't update the ledger: {e}"))?;

    // ---- migrate marks: pull moved masters' segments out of each source trip,
    // repoint them, and append to the destination's marks.tsv ----
    // One lock across the whole migration, so the player's autosave can't land
    // between the read of a source and its write-back and undo the strip.
    let marks_guard = crate::store::state_guard();
    let mut dst_marks = read_marks(&dst_dir);
    let before = dst_marks.len();
    let mut stripped: Vec<(PathBuf, Vec<Mark>)> = Vec::new();
    for (src_dir, pairs) in &migrations {
        let mut kept = read_marks(src_dir);
        kept.retain(|m| {
            if let Some((_, np)) = pairs.iter().find(|(old, _)| old == &m.master) {
                dst_marks.push(Mark {
                    master: np.clone(),
                    start: m.start,
                    end: m.end,
                    label: m.label.clone(),
                });
                false
            } else {
                true
            }
        });
        stripped.push((src_dir.clone(), kept));
    }
    let marks = dst_marks.len() - before;
    // Publish the destination before stripping the sources, and surface a failure
    // instead of swallowing it. Marks are the only work the user authors by hand;
    // stripping first meant a destination write that failed (full disk, read-only
    // mount) destroyed the in/out points and still reported success.
    if marks > 0 {
        write_marks(&dst_dir, &dst_marks).map_err(|e| {
            format!("moved the files, but couldn't write '{dest}' marks — the originals are untouched: {e}")
        })?;
    }
    for (src_dir, kept) in &stripped {
        let _ = write_marks(src_dir, kept);
    }
    drop(marks_guard);

    // ---- mirror in the cloud, or drop the destination's share claim ----
    let any_cloud = moved_plans.iter().any(|p| p.needs_cloud);
    let sizes = cloud_sizes(cfg, &moved_plans);
    let cloud_synced = sync_cloud_moves(cfg, &moved_plans, dest, any_cloud);
    if any_cloud && !cloud_synced {
        let _ = set_trip_meta(&dst_dir, "share", "unknown");
    }

    // ---- keep the baseline pointing at where each in_cloud clip now lives ----
    if any_cloud {
        if cloud_synced {
            retarget_baseline(cfg, &moved_plans, dest, &sizes);
        } else {
            // Couldn't move in the cloud now — offline, or a move failed. Queue each
            // so a later sync replays it (server-side) rather than re-uploading
            // under the new trip. The baseline stays at the source and self-heals
            // once the queued move replays.
            let _ = Pending::update(&cfg.pending_path(), |pending| {
                for p in moved_plans.iter().filter(|p| p.needs_cloud) {
                    pending.push(
                        now_epoch(),
                        PendingOp::Move {
                            from: p.src_trip.clone(),
                            to: dest.to_string(),
                            rel: p.rel.clone(),
                            to_rel: (p.new_rel != p.rel).then(|| p.new_rel.clone()),
                        },
                    );
                }
            });
        }
    }

    if moved > 0 {
        crate::log::event(
            crate::log::Level::Info,
            "engine",
            "move_clips",
            Some(serde_json::json!({
                "dest": dest, "moved": moved, "clips": clips,
                "marks": marks, "skipped": skipped, "cloud_synced": cloud_synced,
                "renamed": renamed.len(),
            })),
        );
    }
    Ok(MoveResult {
        dest: dest.to_string(),
        moved,
        clips,
        marks,
        skipped,
        cloud_synced,
        renamed,
    })
}

/// Mirror the moved masters in the cloud. Only clips that actually have a cloud copy
/// (`needs_cloud`) are moved; if the remote is unreachable, or any required move
/// fails, we report `false` so the caller drops the destination's share to
/// `unknown`. When nothing needed the cloud, it's trivially in sync.
fn sync_cloud_moves(cfg: &Config, plans: &[&Plan], dest: &str, any_cloud: bool) -> bool {
    if !any_cloud {
        return true;
    }
    // Offline or misconfigured: can't prove the cloud followed. A failed move
    // makes its destination's folders, so none runs under a missing root.
    if rclone::remote_ok(&cfg.remote).is_err() || crate::sync::require_cloud_root(cfg).is_err() {
        return false;
    }
    let remote = cfg.remote.trim_end_matches('/');
    let mut ok = true;
    for p in plans.iter().filter(|p| p.needs_cloud) {
        let from = format!("{}/{}/{}", remote, p.src_trip, p.rel);
        let to = format!("{}/{}/{}", remote, dest, p.new_rel);
        ok &= rclone::move_path(&from, &to).unwrap_or(false);
    }
    ok
}

/// The size of each in-cloud clip's cloud copy, by its new rel, as the source
/// trip's cached listing or baseline has it: the local file's can differ (#68).
/// Read before the cloud move, while a Sync of the source trip can still find
/// them there; one during the move would drop the rows.
fn cloud_sizes(cfg: &Config, plans: &[&Plan]) -> HashMap<String, u64> {
    let mut sources: HashMap<&str, (CloudCache, FileSet)> = HashMap::new();
    plans
        .iter()
        .filter(|p| p.needs_cloud)
        .map(|p| {
            let (cache, base) = sources.entry(&p.src_trip).or_insert_with(|| {
                (
                    load_cloud_cache(&cfg.cloud_cache_path(&p.src_trip)),
                    FileSet::load(&cfg.base_path(&p.src_trip)),
                )
            });
            let size = cache
                .checked
                .and(cache.files.get(&p.rel))
                .or_else(|| base.get(&p.rel))
                .or_else(|| std::fs::metadata(&p.master_dst).ok().map(|m| m.len()))
                .unwrap_or(0);
            (p.new_rel.clone(), size)
        })
        .collect()
}

/// After a successful cloud move, move each in_cloud clip's baseline row from its
/// source trip's file to the destination's, so sync keeps reading it as synced.
fn retarget_baseline(cfg: &Config, plans: &[&Plan], dest: &str, sizes: &HashMap<String, u64>) {
    // Work out the edits first, then apply each file under the state lock so a
    // concurrent push/pull's rows survive.
    let mut adds: Vec<(String, u64)> = Vec::new();
    let mut removes: HashMap<String, Vec<String>> = HashMap::new();
    for p in plans.iter().filter(|p| p.needs_cloud) {
        removes
            .entry(p.src_trip.clone())
            .or_default()
            .push(p.rel.clone());
        adds.push((
            p.new_rel.clone(),
            sizes.get(&p.new_rel).copied().unwrap_or(0),
        ));
    }
    let _ = crate::sync::update_baseline(cfg, dest, |b| {
        for (rel, size) in &adds {
            b.insert(rel, *size);
        }
    });
    note_in_cloud_cache(&cfg.cloud_cache_path(dest), &adds);
    for (trip, rels) in removes {
        let _ = crate::sync::update_baseline(cfg, &trip, |b| {
            for rel in &rels {
                b.remove(rel);
            }
        });
        // The source's cached listing still holds them; the cloud no longer does.
        forget_in_cloud_cache(&cfg.cloud_cache_path(&trip), &rels);
    }
}

/// Rename a trip. The directory move carries its footage, cached proxies, cut,
/// and `.reel` (share state included); we then repoint the ledger and marks, and
/// rename the trip's cloud folder so a shared trip stays complete. Refuses if a
/// trip named `new` already exists — that's a merge, not a rename.
pub fn rename_trip(cfg: &Config, old: &str, new: &str) -> Result<MoveResult, String> {
    if !valid_trip(old) || !valid_trip(new) {
        return Err("invalid trip name".into());
    }
    if old == new {
        return Err("that's already its name".into());
    }
    let _claim = crate::busy::own(cfg, &[old, new], "Rename")?;
    let old_dir = cfg.lib.join(old);
    let new_dir = cfg.lib.join(new);
    if !old_dir.join(".reel").is_file() {
        return Err(format!("no such trip: {old}"));
    }
    if new_dir.exists() {
        return Err(format!(
            "a trip named '{new}' already exists — merge into it instead"
        ));
    }

    let masters_v = masters_in(&old_dir);
    // The trip's cloud folder follows it, friends' footage and shares included,
    // whenever this computer saw one: shared, or synced with friends' footage.
    let needs_cloud = is_shared(&old_dir) || crate::sync::cloud_has_trip(cfg, old);
    if needs_cloud {
        // When `<new>` is already in the cloud only `<old>/<you>` moves, which
        // takes a usable user.
        cfg.user_scope()?;
    }
    // Checked under the old name, which the cloud still has.
    let cloud_ready = needs_cloud
        && rclone::remote_ok(&cfg.remote).is_ok()
        && crate::sync::require_cloud_root(cfg).is_ok();

    fs::rename(&old_dir, &new_dir).map_err(|e| format!("couldn't rename '{old}': {e}"))?;

    // ledger: every row that named the old trip now names the new one.
    let ledger = Ledger::update(&cfg.ledger_path(), |l| {
        for row in l.rows.iter_mut() {
            if row.trip == old {
                row.trip = new.to_string();
            }
        }
    })
    .map_err(|e| format!("renamed, but couldn't update the ledger: {e}"));
    // The baseline and cached listing follow the folder even when the ledger
    // can't (#84); their rows are trip-local, so each is a file rename.
    crate::sync::rename_trip_records(cfg, old, new);
    ledger?;

    // marks: repoint absolute paths from the old dir to the new one.
    let old_prefix = old_dir.display().to_string();
    let new_prefix = new_dir.display().to_string();
    let mut n_marks = 0;
    let _ = update_marks(&new_dir, |marks| {
        for m in marks.iter_mut() {
            if let Some(rest) = m.master.strip_prefix(&old_prefix) {
                m.master = format!("{new_prefix}{rest}");
            }
        }
        n_marks = marks.len();
    });

    // Any queued op still naming the old trip has to follow the rename, or it
    // replays against a trip that no longer exists — a queued Move *into* this trip
    // would land the clip under the old name in the cloud (an orphan) while the
    // footage lives under the new one.
    let _ = Pending::update(&cfg.pending_path(), |p| retarget_pending(p, old, new));

    // cloud: move the trip's folder, so its shares and friends' footage follow
    // (`move_trip_folder`). Offline, queue it.
    let mut cloud_synced = true;
    let mut moved = TripFolderMove::Failed;
    if needs_cloud {
        if cloud_ready {
            moved = crate::sync::move_trip_folder(cfg, old, new).unwrap_or(TripFolderMove::Failed);
        }
        cloud_synced = moved != TripFolderMove::Failed;
        if !cloud_synced {
            // Couldn't move your cloud folder now — offline, OR the move failed.
            // Queue the rename so a later sync replays it, and DON'T leave the trip
            // looking like fresh footage to upload (that would re-upload under the
            // new name and orphan the old one). Sync suppresses re-upload while a
            // rename is queued and replays it first.
            let _ = Pending::update(&cfg.pending_path(), |p| {
                p.push(
                    now_epoch(),
                    PendingOp::Rename {
                        old: old.to_string(),
                        new: new.to_string(),
                    },
                )
            });
            let _ = set_trip_meta(&new_dir, "share", "unknown");
        }
    }
    // Who the trip is shared with follows it only with its whole cloud folder
    // (#87); otherwise it is looked up again rather than carried over.
    let (old_shares, new_shares) = (cfg.share_cache_path(old), cfg.share_cache_path(new));
    if moved == TripFolderMove::Whole {
        let _ = fs::rename(old_shares, new_shares);
    } else {
        let _ = fs::remove_file(old_shares);
    }

    Ok(MoveResult {
        dest: new.to_string(),
        moved: masters_v.len(),
        clips: 0,
        marks: n_marks,
        skipped: 0,
        cloud_synced,
        renamed: Vec::new(),
    })
}

/// Merge every clip of `src` into `dst`, then remove `src` once it's empty — the
/// whole-session "wrong trip" fix. Builds on `move_clips`, so files, ledger,
/// marks, cut, and cloud all move with the footage.
pub fn merge_trips(cfg: &Config, src: &str, dst: &str) -> Result<MoveResult, String> {
    if !valid_trip(src) || !valid_trip(dst) {
        return Err("invalid trip name".into());
    }
    if src == dst {
        return Err("a trip can't merge into itself".into());
    }
    let _claim = crate::busy::own(cfg, &[src, dst], "Move all")?;
    let src_dir = cfg.lib.join(src);
    if !src_dir.join(".reel").is_file() {
        return Err(format!("no such trip: {src}"));
    }
    let masters: Vec<String> = masters_in(&src_dir)
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    if masters.is_empty() {
        return Err(format!("'{src}' has no footage to merge"));
    }
    // Move carries only clips that are here; an archived one would stay in the
    // cloud under the old name, with no trip left to show it or bring it back
    // (#83). The ledger counts them too, for a trip whose sync records were lost.
    let mut freed: std::collections::BTreeSet<String> = crate::sync::cloud_clips(cfg, src)?
        .clips
        .into_iter()
        .filter(|c| c.item.mine)
        .map(|c| c.item.rel)
        .collect();
    freed.extend(
        Ledger::load(&cfg.ledger_path())
            .rows
            .iter()
            .filter(|r| r.trip == src)
            .map(|r| row_rel(&r.person, &r.camera, &r.base))
            .filter(|rel| !src_dir.join(rel).exists()),
    );
    let freed = freed.len();
    if freed > 0 {
        return Err(format!(
            "'{src}' has {freed} of your clips only in the cloud, which Move all can't \
             carry. Bring them back first (Sync → Freed here, still in the cloud), then \
             Move all again"
        ));
    }

    let result = move_clips(cfg, &masters, dst)?;

    // Fold the emptied source away — but "no masters" is not "nothing of value".
    // `masters_in` deliberately skips `clips/`, `_sheets/` and `.proxies/`, so a
    // finished cut whose master was deleted earlier (a supported flow — `remove`
    // promises it "leaves finished clips alone") lives *only* under `clips/`, and
    // `move_cut_clips` only carries cuts whose master moved. Deleting on the
    // masters-only test destroyed exactly the deliverables the rest of the code
    // goes out of its way to preserve. Carry the orphans over first; keep the
    // directory if anything irreplaceable is still in it.
    if masters_in(&src_dir).is_empty() {
        carry_orphan_cuts(&src_dir, &cfg.lib.join(dst), src);
        if !holds_originals(&src_dir) && fs::remove_dir_all(&src_dir).is_ok() {
            crate::sync::forget_trip(cfg, src);
        }
    }
    crate::log::event(
        crate::log::Level::Info,
        "engine",
        "merge_trips",
        Some(serde_json::json!({
            "src": src, "dst": dst, "moved": result.moved,
            "src_removed": !src_dir.exists(),
        })),
    );
    Ok(result)
}

/// Move cuts left in `src_dir/clips` — the ones whose master is already gone, so
/// `move_cut_clips` never saw them — into the destination's `clips/`. Suffixed
/// with the source trip name on a collision, since two trips can hold cuts of the
/// same stem.
fn carry_orphan_cuts(src_dir: &Path, dst_dir: &Path, src_trip: &str) {
    let Ok(rd) = fs::read_dir(src_dir.join("clips")) else {
        return;
    };
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Cut's bookkeeping for this folder, not a cut: the clips it listed are
        // untracked in the destination, which is the safe side (see cut.rs).
        if name == crate::cut::MANIFEST {
            continue;
        }
        let mut dst = dst_dir.join("clips").join(name);
        if dst.exists() {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
            dst = dst_dir
                .join("clips")
                .join(format!("{stem}__{src_trip}.{ext}"));
        }
        if !dst.exists() {
            let _ = relocate(&p, &dst);
        }
    }
}

/// Does this trip still hold something that can't be rebuilt? Caches
/// (`.proxies/`, `_sheets/`), the `.reel` marker, archive's record of the posters
/// it kept (of clips the merge leaves behind), `marks.tsv` (already migrated),
/// Cut's `clips/.manifest` and a `.kdenlive` project (regenerated from marks on
/// demand) are all disposable; anything else is the user's and blocks the
/// fold-away.
fn holds_originals(dir: &Path) -> bool {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .any(|e| {
            let p = e.path();
            let rel = p.strip_prefix(dir).unwrap_or(p);
            let derived = rel
                .components()
                .any(|c| matches!(c.as_os_str().to_str(), Some(".proxies") | Some("_sheets")));
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let meta = matches!(
                name,
                ".reel" | "marks.tsv" | crate::cut::MANIFEST | crate::archive::KEPT_POSTERS
            ) || p.extension().and_then(|s| s.to_str()) == Some("kdenlive");
            !derived && !meta
        })
}
