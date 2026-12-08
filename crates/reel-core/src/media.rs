//! Files on disk: camera classification, capture time, and a stable content id.

use crate::model::ClipHealth;
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::UNIX_EPOCH;

/// Camera bucket. Masters, proxies and thumbs of one camera share a bucket so a
/// proxy stays beside its master.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dji,
    Gopro,
    Iphone,
    Misc,
}

impl Kind {
    /// Folder name under `<trip>/<person>/`.
    pub fn dir(self) -> &'static str {
        match self {
            Kind::Dji => "dji",
            Kind::Gopro => "gopro",
            Kind::Iphone => "iphone",
            Kind::Misc => "misc",
        }
    }
}

/// Classify by filename: `DJI_*`, `G[XHL]*` (GoPro masters/proxies/thumbs),
/// `IMG_*` (iPhone), else misc.
pub fn kind_of(path: &Path) -> Kind {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let b = name.as_bytes();
    if name.starts_with("DJI_") {
        Kind::Dji
    } else if b.first() == Some(&b'G') && matches!(b.get(1), Some(b'X' | b'H' | b'L')) {
        Kind::Gopro
    } else if name.starts_with("IMG_") {
        Kind::Iphone
    } else {
        Kind::Misc
    }
}

/// Video masters — the files reel plays, marks, and cuts.
pub const VIDEO_EXT: &[&str] = &["mp4", "mov", "mkv"];
/// Photo captures reel imports alongside video: ordinary pictures, and DJI's
/// finished panoramas (the drone stitches its source frames on-board and writes
/// the result as a normal wide JPEG beside the videos — that's the one image).
pub const PHOTO_EXT: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "webp", "dng"];
/// Everything reel treats as a capture. A card's masters are videos and photos
/// together — imported, pushed, synced, and cleared the same way. Only proxy,
/// cut, and marks stay video-only (a photo has nothing to remux, scrub, or trim).
pub const CAPTURE_EXT: &[&str] = &[
    "mp4", "mov", "mkv", "jpg", "jpeg", "png", "heic", "heif", "webp", "dng",
];

pub fn has_ext(p: &Path, exts: &[&str]) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
        .unwrap_or(false)
}

/// A video master — playable, markable, cuttable.
pub fn is_video(p: &Path) -> bool {
    has_ext(p, VIDEO_EXT)
}
/// A photo capture — imported like a video, but shown as a still (no proxy/marks).
pub fn is_photo(p: &Path) -> bool {
    has_ext(p, PHOTO_EXT)
}

/// The photo kinds the webview decodes itself, measured on WebKitGTK 2.54 in the
/// dev reel: HEIC, HEIF and DNG read "won't load" (#73), so they are shown
/// through a JPEG proxy.
const WEBVIEW_PHOTO_EXT: &[&str] = &["jpg", "jpeg", "png", "webp"];

/// Where `master`'s review proxy is cached in `trip`: under `.proxies/`, named
/// by its path in the trip, its extension kept, so `X.MP4` and `X.MOV`, or
/// `X.HEIC` and `X.DNG`, in one folder never share one (#93).
pub fn proxy_path(master: &Path, trip: &Path) -> PathBuf {
    let ext = master.extension().unwrap_or_default().to_string_lossy();
    let kind = if is_photo(master) { "jpg" } else { "mp4" };
    let name = format!("{}.{ext}.{kind}", rel_stem(master, trip));
    trip.join(".proxies").join(name)
}

/// Give `master`'s video proxy the name [`proxy_path`] gives it now, if one was
/// made under the name without the master's extension (#93) from the file now
/// at `master`: by its stamp, so of the clips that shared that name only the
/// one it was made from takes it, or, made before stamps were kept, by its time
/// when no other video in the folder has that name. Done under the removal
/// count's lock, so a [`remove_proxy`] meanwhile can't leave it at the new name
/// without its stamp.
pub fn adopt_legacy_proxy(master: &Path, trip: &Path) {
    let to = proxy_path(master, trip);
    let Some(from) = legacy_proxy_path(master, trip) else {
        return;
    };
    let _removals = proxy_removals();
    if to.exists() || !proxy_is_current(&from, master) {
        return;
    }
    let shares_its_name = || {
        let stem = master.file_stem();
        let folder = master.parent().map(fs::read_dir);
        folder.into_iter().flatten().flatten().flatten().any(|e| {
            let p = e.path();
            p != master && is_video(&p) && p.file_stem() == stem
        })
    };
    let (from_stamp, to_stamp) = (proxy_source_path(&from), proxy_source_path(&to));
    if (from_stamp.exists() || !shares_its_name()) && fs::rename(&from, &to).is_ok() {
        // A stamp left at the new name belongs to no proxy there now.
        if fs::rename(&from_stamp, &to_stamp).is_err() {
            let _ = fs::remove_file(&to_stamp);
        }
    }
}

/// The raw photo kinds reel takes, whose sensor data ffmpeg either can't read (a
/// tiled DNG, as DJI's drones write since about 2023) or renders flat and dark.
pub(crate) const RAW_EXT: &[&str] = &["dng"];

/// Where the stamp of the master a proxy was made from is kept: beside the proxy.
pub fn proxy_source_path(proxy: &Path) -> PathBuf {
    let mut name = proxy.as_os_str().to_owned();
    name.push(".src");
    PathBuf::from(name)
}

/// `master`'s size and modification time to the nanosecond, as recorded beside a
/// proxy made from it.
pub(crate) fn master_stamp(master: &Path) -> Option<String> {
    let m = fs::metadata(master).ok()?;
    let nanos = match m.modified().ok()?.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    Some(format!("{} {nanos}", m.len()))
}

/// Whether the proxy at `proxy` was made from the file now at `master`: the size
/// and time recorded beside it when it was made are the master's now. Comparing
/// times alone, a master replaced by a file that kept an older time (`cp -p`,
/// `rsync -a`, a re-pull) or dated ahead of the clock kept its predecessor's
/// proxy (#79, #82). A proxy made before stamps were kept passes if it is no
/// older than its master, except a raw photo's: ffmpeg's dark rendering of one
/// was cached before the camera's own preview was used (#85).
pub fn proxy_is_current(proxy: &Path, master: &Path) -> bool {
    if !proxy.is_file() {
        return false;
    }
    match fs::read(proxy_source_path(proxy)) {
        Ok(recorded) => {
            let recorded = String::from_utf8_lossy(&recorded);
            return master_stamp(master).is_some_and(|now| now == recorded.trim());
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return false,
        Err(_) => {}
    }
    let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    !has_ext(master, RAW_EXT)
        && matches!((modified(proxy), modified(master)),
            (Some(p), Some(m)) if p >= m || m > std::time::SystemTime::now())
}

/// Where a video master's proxy was cached before its name kept the master's
/// extension (#93).
fn legacy_proxy_path(master: &Path, trip: &Path) -> Option<PathBuf> {
    let name = format!("{}.mp4", rel_stem(master, trip));
    is_video(master).then(|| trip.join(".proxies").join(name))
}

/// How many times each proxy was removed while reel runs (#94).
static PROXY_REMOVALS: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

fn proxy_removals() -> MutexGuard<'static, BTreeMap<PathBuf, u64>> {
    PROXY_REMOVALS.lock().unwrap_or_else(|e| e.into_inner())
}

/// How many times the proxy at `proxy` was removed so far: a build reads it as
/// it begins.
pub(crate) fn times_removed(proxy: &Path) -> u64 {
    proxy_removals().get(proxy).copied().unwrap_or(0)
}

/// Remove `master`'s cached proxy in `trip` and the stamp beside it, under its
/// name before #93 too, and count the removal, so that a build begun before it
/// isn't published (#94).
pub(crate) fn remove_proxy(master: &Path, trip: &Path) {
    let mut removals = proxy_removals();
    for proxy in std::iter::once(proxy_path(master, trip)).chain(legacy_proxy_path(master, trip)) {
        let _ = fs::remove_file(&proxy);
        let _ = fs::remove_file(proxy_source_path(&proxy));
        *removals.entry(proxy).or_default() += 1;
    }
}

/// Run `put`, which puts a finished proxy and its stamp at `proxy`, unless the
/// proxy was removed since its build began, when it had been removed `began`
/// times: the build may have read a file Copy again has since replaced keeping
/// its size and time, or one since deleted (#94). Two builds of one proxy each
/// put theirs under this lock, so one's stamp never lands on the other's proxy.
pub(crate) fn put_proxy_unless_removed<T>(
    proxy: &Path,
    began: u64,
    put: impl FnOnce() -> T,
) -> Option<T> {
    let removals = proxy_removals();
    let unremoved = removals.get(proxy).copied().unwrap_or(0) == began;
    unremoved.then(put)
}

/// The byte size a content id (`fileid_of`'s `<size>-<sha1>`) was made from.
fn fileid_size(id: &str) -> Option<u64> {
    id.split_once('-')?.0.parse().ok()
}

/// The ledger's content id `id` for `master`, to key its poster, while the file
/// is still the size the id was made from. One replaced outside reel would show
/// the old clip's poster (#82); a stat-based id then keys a poster of its own.
pub(crate) fn ledger_id_if_current(id: &str, master: &Path) -> Option<String> {
    let bytes = fs::metadata(master).ok()?.len();
    (fileid_size(id) == Some(bytes)).then(|| id.to_string())
}

/// The extension of `master`'s proxy: a JPEG for a photo, an mp4 for video.
pub fn proxy_ext(master: &Path) -> &'static str {
    if is_photo(master) {
        "jpg"
    } else {
        "mp4"
    }
}

/// A photo the webview shows as it is, with no proxy.
pub fn shown_as_is(master: &Path) -> bool {
    has_ext(master, WEBVIEW_PHOTO_EXT)
}

/// DJI writes a panorama's raw source frames under `DCIM/PANORAMA/<seq>/` and the
/// finished, stitched panorama as an ordinary photo beside the videos. reel imports
/// the stitched photo; the source frames are disposable sidecars (swept off the card
/// with everything else once that photo is cloud-safe — see `wipe`). So capture
/// discovery on a card skips the `PANORAMA/` subtree.
pub(crate) fn is_pano_source(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == "PANORAMA")
}

/// Capture time as epoch seconds. mtime is the capture time on the card and is
/// preserved on copy, so it's stable across the pipeline (action-cam ffprobe
/// creation_time is often zeroed). Unknown → 0.
pub fn captured_at(p: &Path) -> i64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) const CHUNK: u64 = 4 * 1024 * 1024;

/// Stable content id that survives renames without reading whole files: the byte
/// size plus a sha1 of (size + first 4 MiB + last 4 MiB). Constant ~8 MiB read
/// per file regardless of length. Byte-compatible with the original script's id.
pub fn fileid_of(p: &Path) -> io::Result<String> {
    let size = fs::metadata(p)?.len();
    let n = CHUNK.min(size);
    let mut f = File::open(p)?;

    let mut head = vec![0u8; n as usize];
    f.read_exact(&mut head)?;
    let tail = if size > CHUNK {
        f.seek(SeekFrom::Start(size - n))?;
        let mut t = vec![0u8; n as usize];
        f.read_exact(&mut t)?;
        t
    } else {
        head.clone()
    };

    Ok(fileid_from(size, &head, &tail))
}

/// The content id of a file of `size` bytes whose first and last `CHUNK` bytes are
/// `head` and `tail` (both its whole bytes when it is no longer than `CHUNK`), so a
/// file read some other way, as from the cloud, gets the id `fileid_of` gives.
pub(crate) fn fileid_from(size: u64, head: &[u8], tail: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(size.to_string().as_bytes());
    h.update([0u8]);
    h.update(head);
    h.update(tail);
    format!("{}-{}", size, hex::encode(h.finalize()))
}

/// A cheap thumbnail-cache id from a single stat — no content read. Unlike
/// `fileid_of` it isn't content-addressed (won't survive a rename or match a
/// card copy's poster), but computing it is a `stat` rather than an ~8 MiB read.
/// Review uses it for masters not on the ledger, so opening a big, un-ledgered
/// trip stays instant instead of hashing hundreds of clips up front.
pub fn quick_fileid(p: &Path) -> String {
    let (size, mtime) = fs::metadata(p)
        .map(|m| {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (m.len(), mt)
        })
        .unwrap_or((0, 0));
    let mut h = Sha1::new();
    h.update(p.to_string_lossy().as_bytes());
    h.update([0u8]);
    h.update(size.to_le_bytes());
    h.update(mtime.to_le_bytes());
    format!("q{}", hex::encode(h.finalize()))
}

/// Clips shorter than this are accidental taps — too brief to review, and short
/// enough that the webview's media pipeline can stall trying to open them.
const MIN_PLAYABLE_SECS: f64 = 0.6;

/// A quick ffprobe verdict on a clip (reads only headers, tens of ms): does it
/// have a video stream, and is it long enough to bother loading? Lets the player
/// flag empty / blip / corrupt clips immediately instead of waiting out a doomed
/// load. Errs toward `ok` when ffprobe is missing so a probe can't block playback.
pub fn clip_health(path: &Path) -> ClipHealth {
    let ok = |duration| ClipHealth {
        ok: true,
        tag: String::new(),
        reason: String::new(),
        duration,
    };
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("this clip");
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output();
    let text = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(_) => {
            return ClipHealth {
                ok: false,
                tag: "unreadable".into(),
                reason: format!("“{name}” looks corrupt — nothing to play."),
                duration: 0.0,
            }
        }
        Err(_) => return ok(0.0), // no ffprobe → don't block on a probe we can't run
    };
    let has_video = text.lines().any(|l| l.trim() == "codec_type=video");
    let duration = text
        .lines()
        .find_map(|l| l.strip_prefix("duration="))
        .and_then(|d| d.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    if !has_video {
        return ClipHealth {
            ok: false,
            tag: "empty".into(),
            reason: format!("“{name}” has no video to play."),
            duration,
        };
    }
    if duration > 0.0 && duration < MIN_PLAYABLE_SECS {
        return ClipHealth {
            ok: false,
            tag: "brief".into(),
            reason: format!("“{name}” is too brief to play ({duration:.1}s)."),
            duration,
        };
    }
    ok(duration)
}

/// `(epoch, path)` for every capture under `roots`, capture-ordered — videos and
/// photos both. On a card this skips the `PANORAMA/` source-frame subtree (see
/// `is_pano_source`); the stitched panoramas sit beside the videos and are picked
/// up as ordinary photos.
pub fn masters_under(roots: &[PathBuf]) -> Vec<(i64, PathBuf)> {
    let mut v = Vec::new();
    for r in roots {
        for e in walkdir::WalkDir::new(r).into_iter().filter_map(|e| e.ok()) {
            let p = e.path();
            if e.file_type().is_file() && has_ext(p, CAPTURE_EXT) && !is_pano_source(p) {
                v.push((captured_at(p), p.to_path_buf()));
            }
        }
    }
    v.sort();
    v
}

fn in_excluded_dir(p: &Path, base: &Path) -> bool {
    p.strip_prefix(base)
        .map(|rel| {
            rel.components().any(|c| {
                matches!(
                    c.as_os_str().to_str(),
                    Some("clips") | Some("_sheets") | Some(".proxies")
                )
            })
        })
        .unwrap_or(false)
}

/// Captures inside a trip (videos and photos, excluding derived dirs),
/// capture-ordered.
pub fn masters_in(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(i64, PathBuf)> = Vec::new();
    for e in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let p = e.path();
        if e.file_type().is_file() && has_ext(p, CAPTURE_EXT) && !in_excluded_dir(p, dir) {
            v.push((captured_at(p), p.to_path_buf()));
        }
    }
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// Is `target` inside `root`? Both are canonicalized so symlinks and `..` can't
/// dodge the check — used to keep the clip server and proxy builder confined to
/// the library. A lexical fallback covers the case where `target` doesn't exist
/// yet (canonicalize fails) but its prefix clearly sits under `root`.
pub fn under(target: &Path, root: &Path) -> bool {
    match (target.canonicalize(), root.canonicalize()) {
        (Ok(t), Ok(r)) => t.starts_with(r),
        _ => root
            .canonicalize()
            .ok()
            .map(|r| target.starts_with(&r) || target.starts_with(root))
            .unwrap_or_else(|| target.starts_with(root)),
    }
}

fn first_existing(dir: &Path, names: &[String]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// A camera's native low-res proxy beside a master, if one was recorded: DJI's
/// `.LRF` or GoPro's `GL######.LRV`. These ride the master's exact timeline, so
/// they're what `review` scrubs for speed while marks stay in master seconds.
/// (Cards write them uppercase; a lowercase fallback covers migrated footage.)
pub fn native_proxy_of(master: &Path) -> Option<PathBuf> {
    let name = master.file_name()?.to_str()?;
    let dir = master.parent()?;
    let stem = master.file_stem()?.to_str()?;
    if !has_ext(master, &["mp4"]) {
        return None;
    }
    // DJI_0001.MP4 -> DJI_0001.LRF
    if name.starts_with("DJI_") {
        return first_existing(dir, &[format!("{stem}.LRF"), format!("{stem}.lrf")]);
    }
    // GX010123.MP4 / GH010123.MP4 -> GL010123.LRV
    let b = name.as_bytes();
    if b.first() == Some(&b'G')
        && matches!(b.get(1), Some(b'X' | b'H'))
        && stem.len() == 8
        && stem.as_bytes()[2..8].iter().all(u8::is_ascii_digit)
    {
        let digits = &stem[2..8];
        return first_existing(dir, &[format!("GL{digits}.LRV"), format!("GL{digits}.lrv")]);
    }
    None
}

/// Collision-safe stem for derived files: the master's path relative to the
/// trip, extension dropped, `/` → `__`. Matches the script's `rel_stem` so the
/// GUI and CLI name generated proxies/sheets/clips identically.
pub fn rel_stem(master: &Path, trip: &Path) -> String {
    let rel = master.strip_prefix(trip).unwrap_or(master);
    rel.with_extension("").to_string_lossy().replace('/', "__")
}
