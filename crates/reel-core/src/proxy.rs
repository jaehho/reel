//! On-demand proxies, cached under `<trip>/.proxies/`.
//!
//! Two reasons a clip needs one: the GUI plays in a webview, and (a) native DJI
//! `.LRF` / GoPro `.LRV` proxies are mp4s carrying a *second* video stream (an
//! MJPEG thumbnail) plus telemetry data tracks that WebKitGTK's demuxer chokes
//! on; (b) a bare master is often HEVC, which the webview can't decode.
//!
//! Both paths **re-encode**, all-intra (see `INTRA`), differing only in whether the
//! source needs shrinking: a native proxy is already 720p and only wants a clean
//! single stream, while a master is scaled into a 720 box on the way through.
//!
//! The native-proxy path used to be a straight remux, which was far cheaper (~0.2s
//! against ~0.9s) and is why the code still prefers that source — decoding 720p
//! H.264 beats decoding a 4K HEVC master. What it couldn't do is change the GOP,
//! and a camera's proxy is long-GOP: measured on real DJI footage, one keyframe
//! every ~26 frames. Every seek then had to walk from the last keyframe, in the two
//! places that seek hardest — the marking scrubber here, and the Kdenlive timeline
//! this same file is handed to.
//!
//! Either way the result is one cached, webview-friendly, seekable file per master,
//! frame-for-frame with its master so it can stand in for it in a timeline.

use crate::config::Config;
use crate::media::{
    has_ext, is_photo, master_stamp, native_proxy_of, proxy_ext, proxy_is_current, proxy_path,
    proxy_source_path, quick_fileid, shown_as_is, under, RAW_EXT,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const FF_BASE: &[&str] = &["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"];

/// Every frame a keyframe, no B-frames — so seeking anywhere costs one decode
/// instead of walking forward from the last keyframe. Kdenlive's own shipped proxy
/// profile opens with exactly these two flags, for exactly this reason.
///
/// It's the whole point of a proxy: nothing here is ever rendered, so the file is
/// judged on how fast it scrubs rather than how small it is. That trade is cheaper
/// than it looks — all-intra at CRF 23 lands within a few percent of the size the
/// old remux had, because the bitrate saved by dropping to a proxy's resolution
/// pays for the keyframes.
const INTRA: &[&str] = &["-g", "1", "-bf", "0"];

/// The long side of a video's review proxy: Review is laid out around it. An
/// embedded raw preview shorter than this and than its photo is a thumbnail.
const PROXY_SIDE: u32 = 720;

/// Return a cached, webview-playable proxy for `master` in `trip`, building it if
/// absent. Prefers remuxing a native proxy (fast) over transcoding the master.
/// The master must live under the library (the path comes from the UI).
pub fn ensure_proxy(cfg: &Config, trip: &str, master: &Path) -> Result<PathBuf, String> {
    if !under(master, &cfg.lib) {
        return Err("clip is outside the library".into());
    }
    if shown_as_is(master) {
        return Ok(master.to_path_buf());
    }
    let dir = cfg.lib.join(trip);
    crate::media::adopt_legacy_proxy(master, &dir);
    build(master, &proxy_path(master, &dir))
}

/// A card-preview proxy for a clip still on the card, cached by content id under
/// the cache dir (a card clip has no trip). Guarded to the same roots the clip
/// server streams from, so only a real card/library path is ever transcoded.
pub fn ensure_card_proxy(cfg: &Config, master: &Path) -> Result<PathBuf, String> {
    if !cfg.clip_roots().iter().any(|r| under(master, r)) {
        return Err("clip is outside the library or a card".into());
    }
    if shown_as_is(master) {
        return Ok(master.to_path_buf());
    }
    let out = cfg
        .card_proxy_path(&quick_fileid(master))
        .with_extension(proxy_ext(master));
    build(master, &out)
}

/// How many times a proxy is built before giving up while it keeps being
/// removed during its build.
const BUILD_TRIES: usize = 2;

/// `master`'s proxy at `out`, built again if it was removed while being built.
fn build(master: &Path, out: &Path) -> Result<PathBuf, String> {
    for _ in 0..BUILD_TRIES {
        let began = crate::media::times_removed(out);
        let built = if is_photo(master) {
            build_photo_proxy(master, out, began)?
        } else {
            build_proxy(master, out, began)?
        };
        if let Some(proxy) = built {
            return Ok(proxy);
        }
    }
    Err(format!(
        "{} changed while its preview was being made; open it again",
        master.display()
    ))
}

/// A JPEG of `master`, a photo the webview can't decode, at `out`, or `out` if
/// already cached: a raw photo's own preview where it carries one, else what
/// ffmpeg makes of it. ffmpeg reads HEIC whole even as a phone's grid of tiles.
fn build_photo_proxy(master: &Path, out: &Path, began: u64) -> Result<Option<PathBuf>, String> {
    if proxy_is_current(out, master) {
        return Ok(Some(out.to_path_buf()));
    }
    let source = master_stamp(master);
    let parent = out.parent().ok_or("no proxy dir")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("couldn't make proxy dir: {e}"))?;
    crate::store::sweep_stale_partials(parent);
    let tmp = crate::store::temp_sibling_keep_ext(out);
    let render = || {
        Command::new("ffmpeg")
            .args(FF_BASE)
            .arg(master)
            .args(["-frames:v", "1", "-q:v", PHOTO_QUALITY])
            .arg(&tmp)
            .status()
            .is_ok_and(|s| s.success())
    };
    // A raw photo shows its camera's preview, unless that is only a thumbnail:
    // then ffmpeg's rendering, dark as it is, and the thumbnail when ffmpeg
    // can't read the raw at all, as with DJI's tiled DNGs.
    let made = if has_ext(master, RAW_EXT) {
        let enough = raw_preview_is_enough(master);
        (enough && raw_preview(master, &tmp)) || render() || (!enough && raw_preview(master, &tmp))
    } else {
        render()
    };
    if made && std::fs::metadata(&tmp).is_ok_and(|m| m.len() > 0) {
        return publish(&tmp, out, source, began);
    }
    let _ = std::fs::remove_file(&tmp);
    Err(format!("ffmpeg couldn't read {}", master.display()))
}

/// How much older than its master a camera's proxy beside it can be and still be
/// that master's: the camera closes the two together.
const SIDECAR_SLACK: Duration = Duration::from_secs(60);

/// Whether the camera's proxy `native` was recorded with the file now at
/// `master`. One older than the master by more than [`SIDECAR_SLACK`] is a
/// replaced master's, and a proxy made from it showed the old clip again (#79).
fn shot_with(native: &Path, master: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    matches!((modified(native), modified(master)), (Some(n), Some(m)) if n + SIDECAR_SLACK >= m)
}

/// The JPEG quality of a photo's proxy, on ffmpeg's scale of 2 (best) to 31. Left
/// unset, ffmpeg aims at a bitrate instead, which on a 12 MP photo came to about
/// 8, blocky at Review's zoom (#80); 3 measured within sight of the source.
const PHOTO_QUALITY: &str = "3";

/// Copy the JPEG preview the camera embedded in the raw photo `master` to `out`:
/// the camera's own rendering, as a raw viewer's fast previews are. LibRaw's
/// `simple_dcraw -e` writes it beside the path it is given, so it is given a
/// link to the master in a scratch folder. False when there is none to copy,
/// such as a preview stored as a bitmap, or LibRaw missing.
fn raw_preview(master: &Path, out: &Path) -> bool {
    let (Some(name), Ok(target)) = (master.file_name(), master.canonicalize()) else {
        return false;
    };
    let Ok(scratch) = tempfile::tempdir() else {
        return false;
    };
    let link = scratch.path().join(name);
    if std::os::unix::fs::symlink(target, &link).is_err() {
        return false;
    }
    let extracted = Command::new("simple_dcraw")
        .arg("-e")
        .arg(&link)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let mut preview = link.into_os_string();
    preview.push(".thumb.jpg");
    extracted && std::fs::copy(&preview, out).is_ok()
}

/// Whether the preview embedded in the raw photo `master` is large enough to show
/// it: as long as a video's proxy or as the photo itself. LibRaw's
/// `raw-identify` reads both sizes; when it can't, the preview is tried as before.
fn raw_preview_is_enough(master: &Path) -> bool {
    let Ok(out) = Command::new("raw-identify")
        .arg("-v")
        .arg(master)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return true;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let long_side = |label: &str| {
        let line = text.lines().find_map(|l| l.trim().strip_prefix(label))?;
        let (w, h) = line.trim().split_once(" x ")?;
        Some(w.trim().parse::<u32>().ok()?.max(h.trim().parse().ok()?))
    };
    match (long_side("Thumb size:"), long_side("Image size:")) {
        (Some(preview), Some(photo)) => preview >= PROXY_SIDE.min(photo),
        _ => true,
    }
}

/// Give a built proxy its name once it is on disk, so a power cut can't leave an
/// empty file there that every later call takes for a built one, and record
/// beside it `source`, the stamp its master had when the build began, so a
/// master changed meanwhile reads as changed. `None`, and nothing published,
/// when the proxy was removed since the build began, when it had been removed
/// `began` times.
fn publish(
    tmp: &Path,
    out: &Path,
    source: Option<String>,
    began: u64,
) -> Result<Option<PathBuf>, String> {
    let save = |e: std::io::Error| format!("couldn't save proxy: {e}");
    let f = std::fs::File::open(tmp).map_err(save)?;
    crate::durable::sync_file(&f, tmp).map_err(save)?;
    let put = || {
        std::fs::rename(tmp, out).map_err(save)?;
        let stamp = proxy_source_path(out);
        match source {
            Some(source) => std::fs::write(&stamp, source).map_err(save),
            None => {
                let _ = std::fs::remove_file(&stamp);
                Ok(())
            }
        }
    };
    let Some(put) = crate::media::put_proxy_unless_removed(out, began, put) else {
        let _ = std::fs::remove_file(tmp);
        return Ok(None);
    };
    put?;
    if let Some(dir) = out.parent() {
        let _ = crate::durable::sync_dir(dir);
    }
    Ok(Some(out.to_path_buf()))
}

/// Build a clean, single-stream, webview-playable, all-intra proxy for `master` at
/// `out`, or return it if already cached. Prefers a native `.LRF`/`.LRV` as the
/// source over the master: it's already proxy-sized, and decoding 720p H.264 is a
/// fraction of the cost of decoding 4K HEVC.
fn build_proxy(master: &Path, out: &Path, began: u64) -> Result<Option<PathBuf>, String> {
    if proxy_is_current(out, master) {
        return Ok(Some(out.to_path_buf()));
    }
    // Only the master is recorded, not the camera's proxy a build reads instead:
    // reel never replaces that alone (import takes masters only, and Move takes
    // it along), and one older than its master isn't read (`shot_with`).
    let stamp = master_stamp(master);

    // Prefer a native proxy as the source: it's small and already 720p H.264, so
    // it decodes cheaply. Else fall back to the master.
    let native = native_proxy_of(master).filter(|n| shot_with(n, master));
    let source = native.as_deref().unwrap_or(master);
    if !source.is_file() {
        return Err(format!("nothing to build from: {}", source.display()));
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("couldn't make proxy dir: {e}"))?;
    }

    // Temp sibling → an interrupted build never leaves a half proxy that looks done.
    // Unique per process and call: a fixed `.partial.mp4` is derived purely from
    // the output path, so two builders of the same proxy (the UI fires parallel
    // `make_proxy` calls during review, and `make reproxy` calls `ensure_proxy` on
    // the same masters) shared one temp and each began by deleting the other's
    // in-progress file. Whoever renamed first published whatever bytes happened to
    // be in that inode — and `build_proxy` returns early on any existing output, so
    // the corrupt result stayed cached and was handed to Kdenlive as a
    // frame-for-frame stand-in for the master.
    if let Some(parent) = out.parent() {
        crate::store::sweep_stale_partials(parent);
    }
    let tmp = crate::store::temp_sibling_keep_ext(out);

    let mut cmd = Command::new("ffmpeg");
    cmd.args(FF_BASE).arg(source);
    // Map only the primary video + optional audio, dropping the MJPEG thumbnail,
    // telemetry data tracks, and timecode track that break the webview.
    cmd.args(["-map", "0:v:0", "-map", "0:a?", "-write_tmcd", "0"]);
    // A native proxy is already proxy-sized; only a master needs shrinking.
    // force_divisible_by=2 keeps both dimensions even (x264 rejects odd sizes).
    if native.is_none() {
        cmd.args([
            "-vf",
            &format!(
                "scale=w={PROXY_SIDE}:h={PROXY_SIDE}:force_original_aspect_ratio=decrease:\
                 force_divisible_by=2"
            ),
        ]);
    }
    // No `-r` and no `-vsync`: frame count and rate have to come out identical to
    // the master's, or the proxy stops being a frame-for-frame stand-in and every
    // mark placed against it in a timeline slides.
    cmd.args(INTRA);
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        // The native path re-encodes an already-compressed 720p source, so it holds
        // a tighter CRF to keep generation loss off the picture; the master path is
        // a first encode and shrinking hard anyway.
        "-crf",
        if native.is_some() { "23" } else { "28" },
        // yuv420p + AAC stay broadly decodable; faststart puts the moov up front
        // for range streaming.
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
    ]);
    let output = cmd
        .arg(&tmp)
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| format!("ffmpeg won't start: {e} (is it installed?)"))?;

    if output.status.success() && tmp.is_file() {
        publish(&tmp, out, stamp, began)
    } else {
        let _ = std::fs::remove_file(&tmp);
        // Surface ffmpeg's own reason (last stderr line) so a failure is diagnosable.
        let stderr = String::from_utf8_lossy(&output.stderr);
        match stderr.trim().lines().last().map(str::trim) {
            Some(line) if !line.is_empty() => Err(format!("ffmpeg: {line}")),
            _ => Err("ffmpeg couldn't build a proxy for this clip".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{remove_proxy, times_removed};

    /// A build that read a clip Copy again then mended, keeping its size and
    /// time, or one since deleted, publishes nothing: its stamp would match (#94).
    #[test]
    fn a_build_begun_before_its_proxy_was_removed_publishes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let master = d.path().join("jaeho/dji/DJI_0001.MP4");
        let out = proxy_path(&master, d.path());
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let built = |name: &str| {
            let tmp = out.with_file_name(name);
            std::fs::write(&tmp, name).unwrap();
            tmp
        };

        let began = times_removed(&out);
        remove_proxy(&master, d.path());
        let stale = built("stale");
        assert_eq!(publish(&stale, &out, Some("1 2".into()), began), Ok(None));
        assert!(!stale.exists() && !out.exists() && !proxy_source_path(&out).exists());

        let fresh = built("fresh");
        let began = times_removed(&out);
        assert_eq!(
            publish(&fresh, &out, Some("1 2".into()), began),
            Ok(Some(out.clone()))
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"fresh");
        assert_eq!(std::fs::read(proxy_source_path(&out)).unwrap(), b"1 2");
    }
}
