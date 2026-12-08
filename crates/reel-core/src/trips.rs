//! Local trips: discovery, `.reel` metadata, and pipeline-state detection.

use crate::config::Config;
use crate::ledger::Ledger;
use crate::media::{captured_at, masters_in};
use crate::model::{ClipRef, Share, Trip, TripState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A trip is a direct child of the library holding a `.reel` marker.
///
/// Depth 1 only. Trips are named by their bare directory name everywhere else —
/// `lib.join(name)` in every op, `valid_trip` rejecting `/`, and the ledger,
/// baseline, cloud cache and pending queue all keyed by that name — so a trip
/// nested at `parent/child` was listed under the name `child`, then failed every
/// action ("no trip 'child'"), and two nested trips (or one beside a top-level
/// trip) sharing a child name collided on one set of state files. Listing only
/// what the ops can address keeps the dashboard honest.
pub fn trip_dirs(cfg: &Config) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(&cfg.lib)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join(".reel").is_file())
        .collect();
    v.sort();
    v
}

/// Read a `key=value` from a trip's `.reel`.
pub fn trip_meta(dir: &Path, key: &str) -> Option<String> {
    let txt = std::fs::read_to_string(dir.join(".reel")).ok()?;
    let prefix = format!("{key}=");
    txt.lines()
        .find_map(|l| l.strip_prefix(&prefix).map(|v| v.to_string()))
}

/// Write `key=value` into a trip's `.reel`, replacing that key's line or
/// appending one, and leaving every other line intact. Matches the script's
/// `trip_meta_set` so the CLI and GUI read each other's metadata. Written through
/// a synced temp sibling so a crash never leaves a half-rewritten marker.
pub fn set_trip_meta(dir: &Path, key: &str, value: &str) -> std::io::Result<()> {
    let path = dir.join(".reel");
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .ok()
        .map(|t| t.lines().map(str::to_string).collect())
        .unwrap_or_default();
    if lines.is_empty() {
        lines.push("reel project".to_string());
    }
    let prefix = format!("{key}=");
    let row = format!("{key}={value}");
    match lines.iter_mut().find(|l| l.starts_with(&prefix)) {
        Some(slot) => *slot = row,
        None => lines.push(row),
    }
    let mut body = lines.join("\n");
    body.push('\n');
    crate::store::write_atomic(&path, &body)
}

/// Make `dir` a trip: create it and drop a `.reel` marker if absent (idempotent),
/// for import, a pull into a trip you don't have yet, and a move into a new one.
/// The marker and the trip's own name are synced, so a power cut doesn't take a
/// trip out of the list while its footage stays on disk.
pub(crate) fn ensure_trip(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let marker = dir.join(".reel");
    if !marker.exists() {
        crate::store::write_atomic(&marker, "reel project\n")?;
        // Best-effort, as in `write_atomic`: it costs the name's durability only.
        if let Some(lib) = dir.parent() {
            let _ = crate::durable::sync_dir(lib);
        }
    }
    Ok(())
}

/// Share state from the `.reel` `share=` line. `Unknown` unless explicitly
/// recorded, so the UI never claims footage is safe without proof.
fn share_of(dir: &Path) -> Share {
    match trip_meta(dir, "share").as_deref() {
        Some("shared" | "verified" | "done" | "yes") => Share::Shared,
        Some("local" | "no" | "pending") => Share::Local,
        _ => Share::Unknown,
    }
}

/// name → share state for every trip, reading only each `.reel` (cheap; used to
/// decide whether a card session is safe to clear).
pub fn trip_shares(cfg: &Config) -> HashMap<String, Share> {
    trip_dirs(cfg)
        .into_iter()
        .filter_map(|d| {
            let name = d.file_name()?.to_str()?.to_string();
            Some((name, share_of(&d)))
        })
        .collect()
}

/// The person a master belongs to: the first path segment under the trip dir
/// (`<trip>/<person>/<camera>/file`). `None` for a stray master at the root.
fn person_of(master: &Path, trip: &Path) -> Option<String> {
    let rel = master.strip_prefix(trip).ok()?;
    // The first component is only an owner if the master is actually nested —
    // on a stray at the trip root it *is* the filename, which the contributor
    // list then showed as a person.
    rel.parent()?
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .map(|s| s.to_string())
}

fn count_marks(marks: &Path) -> usize {
    std::fs::read_to_string(marks)
        .map(|t| {
            t.lines()
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .count()
        })
        .unwrap_or(0)
}

fn count_clips(clips_dir: &Path) -> usize {
    std::fs::read_dir(clips_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("mp4"))
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0)
}

fn dir_bytes(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Was this trip deliberately archived? Written by `commit_archive` rather than
/// guessed, so "I freed this" is distinguishable from "the footage went missing".
fn archived_flag(dir: &Path) -> bool {
    matches!(
        trip_meta(dir, "archived").as_deref(),
        Some("1" | "yes" | "true")
    )
}

/// Whether the trip at `dir`, holding `masters` masters, reads as archived, as
/// `derive_state` decides it (the counts it takes for the other states don't
/// change this one).
pub(crate) fn reads_archived(dir: &Path, masters: usize) -> bool {
    derive_state(
        archived_flag(dir),
        masters,
        0,
        count_clips(&dir.join("clips")),
        0,
    ) == TripState::Archived
}

fn derive_state(
    archived: bool,
    masters: usize,
    marks: usize,
    clips: usize,
    watched: usize,
) -> TripState {
    // The marker wins, but only while the raw is actually gone: bringing footage
    // back clears it (see `restore`), and a stale marker on a trip that has masters
    // again would otherwise keep it filed away with no way to reach it.
    if archived && masters == 0 {
        return TripState::Archived;
    }
    match (masters, marks, clips) {
        // Trips archived before the marker existed. The old inference, kept as a
        // fallback so an existing library doesn't read as Empty overnight — but it
        // can't see an archive that was never cut, which is why the flag exists.
        // This is the one place `clips` still decides anything: cutting is an
        // export, not a stage, so having run it says nothing about how far along a
        // trip is (see `TripState`). Marked outranks it and keeps outranking it.
        (0, _, c) if c > 0 => TripState::Archived,
        (0, _, _) => TripState::Empty,
        (_, m, _) if m > 0 => TripState::Marked,
        // Every clip has been on screen and none was marked: the review is
        // finished (#55). Marked outranks it — a trip with marks is still asking
        // to be edited, however much of it you've seen.
        (_, _, _) if watched >= masters => TripState::Reviewed,
        _ => TripState::Imported,
    }
}

/// The cover and date range for a trip whose raw is gone. Both normally come from
/// the masters on disk, so an archived trip degraded to a blank, undated tile the
/// moment you freed the disk — as if the footage had never existed.
///
/// It hasn't: the ledger remembers every capture (content id and when), and the
/// poster cache is keyed by that same id and lives *outside* the trip, so it
/// survives the delete. The card keeps its face without a single byte coming back
/// down. Best-effort — a cleared cache just falls back to today's blank tile.
fn archived_face(ledger: &Ledger, name: &str) -> (Option<ClipRef>, Option<i64>, Option<i64>) {
    let mut rows: Vec<(i64, &str)> = ledger
        .rows
        .iter()
        .filter(|r| r.trip == name)
        .map(|r| (r.captured.parse::<i64>().unwrap_or(0), r.id.as_str()))
        .collect();
    rows.sort();
    // No path: the file is genuinely gone. The id alone resolves the poster, since
    // `ensure_poster` returns a cache hit before it ever looks at the clip — and on
    // a miss it fails cleanly to the placeholder, which is the old behaviour anyway.
    let cover = rows.first().map(|(_, id)| ClipRef {
        path: String::new(),
        fileid: id.to_string(),
    });
    let start = rows.first().map(|&(t, _)| t).filter(|&t| t > 0);
    let end = rows.last().map(|&(t, _)| t).filter(|&t| t > 0);
    (cover, start, end)
}

/// The cover clip's poster-cache key. The poster cache is keyed by the content id,
/// so an imported clip's cover reuses a poster already built for its card preview —
/// hence the ledger lookup first (a lookup, no I/O). When the ledger doesn't know
/// the clip (footage dropped in by hand, or imported by the old script), fall back
/// to the cheap stat-based `quick_fileid` rather than `fileid_of`: reading and
/// SHA-1ing 8 MiB per trip was ~150 ms each and the whole cost of a dashboard
/// refresh at nine trips. A poster keyed by `quick_fileid` just regenerates once if
/// the file is renamed or replaced, which for a cover thumbnail is free.
fn cover_fileid(trip_dir: &Path, master: &Path, ledger: &Ledger) -> Option<String> {
    if let (Ok(rel), Some(trip)) = (
        master.strip_prefix(trip_dir),
        trip_dir.file_name().and_then(|s| s.to_str()),
    ) {
        let comps: Vec<&str> = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();
        // <person>/<camera>/<base> or <person>/<base> (a friend's pulled clip).
        let hit = match comps.as_slice() {
            [person, camera, base] => ledger.id_at(trip, person, camera, base),
            [person, base] => ledger.id_at(trip, person, "", base),
            _ => None,
        };
        if let Some(id) = hit.and_then(|id| crate::media::ledger_id_if_current(id, master)) {
            return Some(id);
        }
    }
    Some(crate::media::quick_fileid(master))
}

fn build_trip(cfg: &Config, dir: &Path, ledger: &Ledger) -> Trip {
    let me = cfg.user.as_str();
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let masters_v = masters_in(dir);
    let masters = masters_v.len();
    let marks = count_marks(&dir.join("marks.tsv"));
    let clips = count_clips(&dir.join("clips"));
    // How much of the trip has been on screen (reviewed.tsv, see review.rs) —
    // drives the card's "34 / 58 reviewed" and the Reviewed state (#55).
    let review = crate::review::read_review_state(dir);
    let watched = masters_v
        .iter()
        .filter(|m| review.watched.iter().any(|w| Path::new(w) == m.as_path()))
        .count();
    let state = derive_state(archived_flag(dir), masters, marks, clips, watched);
    // Provenance: yours (under `<trip>/<you>/`) vs. footage pulled from others.
    let mut mine = 0usize;
    let mut contributors: Vec<String> = Vec::new();
    for p in &masters_v {
        match person_of(p, dir) {
            Some(person) if person == me => mine += 1,
            Some(person) if !contributors.contains(&person) => contributors.push(person),
            _ => {}
        }
    }
    contributors.sort();
    // Prefer the first real-sized clip for the cover; skip tiny/corrupt files
    // (a stray 1 KB "master" has no decodable frame, so its poster would fail).
    let cover = masters_v
        .iter()
        .find(|p| {
            std::fs::metadata(p)
                .map(|m| m.len() > 1_048_576)
                .unwrap_or(false)
        })
        .or_else(|| masters_v.first())
        .and_then(|p| {
            Some(ClipRef {
                path: p.display().to_string(),
                fileid: cover_fileid(dir, p, ledger)?,
            })
        });
    // Capture window straight from the footage: masters are capture-ordered, so
    // the first and last clips' timestamps bound the trip.
    let start = masters_v.first().map(|p| captured_at(p)).filter(|&t| t > 0);
    let end = masters_v.last().map(|p| captured_at(p)).filter(|&t| t > 0);
    // An archived trip has no masters to read any of that from — fall back to what
    // the ledger and the poster cache still remember about it.
    let (cover, start, end) = if state == TripState::Archived && cover.is_none() {
        archived_face(ledger, &name)
    } else {
        (cover, start, end)
    };
    let sync = crate::sync::brief(
        cfg,
        &name,
        &masters_v,
        dir,
        ledger,
        state == TripState::Archived,
    );
    let shared_with = crate::share::cached_shares(cfg, &name);
    Trip {
        name,
        path: dir.display().to_string(),
        masters,
        marks,
        clips,
        watched,
        bytes: dir_bytes(dir),
        from: trip_meta(dir, "from"),
        to: trip_meta(dir, "to"),
        start,
        end,
        state,
        next: state.next().to_string(),
        cover,
        share: share_of(dir),
        mine,
        pulled: masters - mine,
        contributors,
        sync,
        shared_with,
    }
}

pub fn list_trips(cfg: &Config) -> Vec<Trip> {
    // Loaded once for the whole dashboard, not per trip: it's only read for
    // archived trips, but it's one file and the alternative is re-parsing it n times.
    let ledger = Ledger::load(&cfg.ledger_path());
    trip_dirs(cfg)
        .iter()
        .map(|d| build_trip(cfg, d, &ledger))
        .collect()
}
