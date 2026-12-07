//! Poster-frame thumbnails, generated with ffmpeg and cached by content id, so a
//! clip is decoded once — and a clip on a card shares its poster with the same
//! clip after import, since the id is content-addressed.

use crate::config::Config;
use crate::media::is_photo;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one poster's ffmpegs may run, all attempts together. A poster is one
/// frame; an ffmpeg still running after this is stuck (a hung read, a decoder spinning), and archive
/// waits on each poster before it frees anything, in a dialog that can't be
/// dismissed meanwhile (#67).
const POSTER_LIMIT: Duration = Duration::from_secs(30);

/// Run `cmd` to its end, or kill it once it has run for `limit`. Whether it ran
/// to its end and succeeded.
fn finished_within(cmd: &mut Command, limit: Duration) -> bool {
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                // Reaped apart: a process stuck in a kernel read dies only once
                // the read returns, and the caller shouldn't wait for that.
                let _ = child.kill();
                std::thread::spawn(move || child.wait());
                return false;
            }
        }
    }
}

/// Cache path for a clip's poster, keyed by its stable content id.
pub fn poster_path(cfg: &Config, fileid: &str) -> PathBuf {
    cfg.cache_dir.join("thumbs").join(format!("{fileid}.jpg"))
}

fn nonempty_file(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Extract one representative frame from `clip` as a JPEG, cached at
/// `poster_path`. Returns the cached path, or `None` if ffmpeg is missing or
/// fails (the UI then shows a placeholder — never an error).
pub fn ensure_poster(cfg: &Config, clip: &Path, fileid: &str) -> Option<PathBuf> {
    let out = poster_path(cfg, fileid);
    if nonempty_file(&out) {
        return Some(out);
    }
    // An archived clip has no file left; only the cache could answer for it.
    if !clip.is_file() {
        return None;
    }
    std::fs::create_dir_all(out.parent()?).ok()?;

    // A still image (a panorama photo) is a single frame: an input `-ss` — even 0s
    // — seeks past it and writes nothing, so grab it directly. Every photo kind
    // the importer accepts is a still, not just the three common ones. For video,
    // seek ~1s in to skip black leader frames, falling back to the very start.
    let attempts: &[Option<&str>] = if is_photo(clip) {
        &[None]
    } else {
        &[Some("1"), Some("0")]
    };
    // Written through a unique temp sibling, like every other media writer here.
    // Straight-to-cache was the one exception, and the validity gate is only
    // "non-empty": a run interrupted mid-write (quit, suspend, crash) left a
    // truncated JPEG that the early return above then served forever, since the
    // cache key is a content id that never changes. Two concurrent `thumb` calls
    // for one fileid — the UI runs three at a time plus an unqueued fourth from the
    // player — could also interleave on a single output path.
    let deadline = Instant::now() + POSTER_LIMIT;
    for seek in attempts {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let tmp = crate::store::temp_sibling_keep_ext(&out);
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-loglevel", "error"]);
        if let Some(s) = seek {
            cmd.args(["-ss", s]);
        }
        cmd.arg("-i")
            .arg(clip)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=512:-2",
                "-pix_fmt",
                "yuvj420p",
                "-q:v",
                "3",
            ])
            .arg(&tmp)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if finished_within(&mut cmd, left)
            && nonempty_file(&tmp)
            && std::fs::rename(&tmp, &out).is_ok()
        {
            return Some(out);
        }
        let _ = std::fs::remove_file(&tmp);
    }
    None
}

/// A poster as a `data:image/jpeg;base64,…` URI the webview can show inline.
pub fn poster_data_uri(cfg: &Config, clip: &Path, fileid: &str) -> Option<String> {
    let p = ensure_poster(cfg, clip, fileid)?;
    let bytes = std::fs::read(&p).ok()?;
    Some(format!("data:image/jpeg;base64,{}", base64(&bytes)))
}

/// Minimal standard base64 (no line breaks) — a tiny need not worth a dep.
fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let b1 = c.first().copied().unwrap_or(0);
        let b2 = c.get(1).copied().unwrap_or(0);
        let b3 = c.get(2).copied().unwrap_or(0);
        let n = ((b1 as u32) << 16) | ((b2 as u32) << 8) | (b3 as u32);
        s.push(T[((n >> 18) & 63) as usize] as char);
        s.push(T[((n >> 12) & 63) as usize] as char);
        s.push(if c.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn a_stuck_command_is_stopped_at_its_limit() {
        let started = Instant::now();
        let stuck = finished_within(Command::new("sleep").arg("10"), Duration::from_millis(200));
        assert!(!stuck && started.elapsed() < Duration::from_secs(2));
        assert!(finished_within(
            &mut Command::new("true"),
            Duration::from_secs(5)
        ));
        assert!(!finished_within(
            &mut Command::new("false"),
            Duration::from_secs(5)
        ));
    }
}
