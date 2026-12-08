//! Shared rclone plumbing for the shared cloud: run a subcommand with JSON-log
//! stats and stream each stats object to a callback, plus a reachability check
//! for the configured remote. Used by `push` (copy + verify) and `wipe` (the
//! pre-delete cloud check).

use crate::media::{fileid_from, CHUNK};
use serde_json::Value;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

/// Move `src` to `dst` inside the cloud (each a `remote:path` or a local path) —
/// used to mirror a local reorganize in the shared cloud so a shared trip stays
/// provably complete. `moveto` handles a single file or a whole directory and
/// creates the destination's parents; a missing source exits non-zero, which the
/// caller reads as "not synced". No stats needed — a move is quick and silent.
/// `--immutable` refuses to replace a different file at the destination, which
/// may be another clip's only copy (#61); the move then reads as not synced and
/// stays queued, and the source stays where it is.
pub fn move_path(src: &str, dst: &str) -> Result<bool, String> {
    Command::new("rclone")
        .args(["moveto", "--immutable", src, dst])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .map_err(|e| format!("couldn't run rclone: {e}"))
}

/// Delete one file from the cloud (`remote:path` or a local path) — permanent
/// delete erasing your own footage everywhere. `deletefile` removes exactly one
/// object; a missing target exits non-zero, read as "nothing removed".
pub fn delete_file(path: &str) -> Result<bool, String> {
    Command::new("rclone")
        .args(["deletefile", path])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .map_err(|e| format!("couldn't run rclone: {e}"))
}

/// Recursively remove a cloud directory. Callers MUST scope this to a single
/// person's subtree of one trip (`<remote>/<trip>/<you>`) — never a whole trip,
/// which would take other contributors' footage with it.
pub fn purge(path: &str) -> Result<bool, String> {
    Command::new("rclone")
        .args(["purge", path])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .map_err(|e| format!("couldn't run rclone: {e}"))
}

/// rclone's exit code for "directory not found" — the one failure that genuinely
/// means "nothing here yet" rather than "we couldn't find out". Everything else
/// (1 usage, 2 uncategorised, 5 temporary, 6 less-serious, 7 fatal…) is a failure
/// to *learn* the cloud's contents and must never be read as an empty listing.
const EXIT_DIR_NOT_FOUND: i32 = 3;

/// List every file under a cloud path as rclone JSON objects (`Path`, `Size`, …),
/// recursively. Used to survey who has footage in a trip's cloud.
///
/// A path that isn't there yet reads as an empty listing; **every other failure is
/// an error**. This distinction is load-bearing rather than pedantic: `sync`
/// classifies a clip that is intended (baseline) and absent locally but missing
/// from the cloud as a completed delete, and drops it from the baseline. An
/// archived trip's masters are exactly that shape, and their only copy is the
/// cloud one — so an auth failure, a dropped network, or a rate limit silently
/// reported as "empty" would walk them to a permanent delete. `remote_ok` can't
/// cover this: it only reads the local rclone config and passes while offline.
pub fn lsjson(path: &str) -> Result<Vec<Value>, String> {
    let out = Command::new("rclone")
        .args(["lsjson", "-R", "--files-only", path])
        .output()
        .map_err(|e| format!("couldn't run rclone: {e}"))?;
    if !out.status.success() {
        if out.status.code() == Some(EXIT_DIR_NOT_FOUND) {
            return Ok(Vec::new()); // nothing in the cloud for this path yet
        }
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.lines().last().unwrap_or("").trim();
        return Err(format!(
            "couldn't list the cloud at {path}{}{}",
            if why.is_empty() { "" } else { " — " },
            why
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("couldn't read cloud listing: {e}"))
}

/// Whether the cloud folder `path` is there: false only when rclone says it
/// isn't, an error when rclone couldn't find out.
pub fn folder_exists(path: &str) -> Result<bool, String> {
    let out = Command::new("rclone")
        .args(["lsjson", "--stat", path])
        .output()
        .map_err(|e| format!("couldn't run rclone: {e}"))?;
    if out.status.success() {
        return Ok(true);
    }
    if out.status.code() == Some(EXIT_DIR_NOT_FOUND) {
        return Ok(false);
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = why.lines().last().unwrap_or("").trim();
    Err(format!(
        "couldn't look for the cloud folder {path}{}{}",
        if why.is_empty() { "" } else { " — " },
        why
    ))
}

/// The content id (`media::fileid_of`'s) of the cloud file at `path`, from two
/// ranged reads of at most 4 MiB each, never the whole file. `None` when it can't
/// be listed or read.
pub fn fileid_at(path: &str) -> Option<String> {
    let size = lsjson(path).ok()?.first()?["Size"].as_u64()?;
    let n = CHUNK.min(size);
    let head = cat_range(path, 0, n)?;
    let tail = if size > CHUNK {
        cat_range(path, size - n, n)?
    } else {
        head.clone()
    };
    Some(fileid_from(size, &head, &tail))
}

/// `count` bytes of the cloud file at `path` from `offset`; `None` unless all of
/// them came back.
fn cat_range(path: &str, offset: u64, count: u64) -> Option<Vec<u8>> {
    let out = Command::new("rclone")
        .args([
            "cat",
            "--offset",
            &offset.to_string(),
            "--count",
            &count.to_string(),
            path,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    (out.status.success() && out.stdout.len() as u64 == count).then_some(out.stdout)
}

/// rclone reads `name:path` as a configured remote and a plain path as local.
/// Returns the remote name when there is one; `None` for a local-path cloud (what
/// the tests use), which is always reachable.
pub fn remote_name(remote: &str) -> Option<&str> {
    let (head, _) = remote.split_once(':')?;
    if head.is_empty() || head.contains('/') {
        None // a path like `/cloud` or `./cloud`, not a remote
    } else {
        Some(head)
    }
}

/// Fail early, with a clear message, if the configured remote isn't set up —
/// better than letting rclone reach a typo'd destination.
pub fn remote_ok(remote: &str) -> Result<(), String> {
    let Some(name) = remote_name(remote) else {
        return Ok(()); // local-path cloud
    };
    let out = Command::new("rclone")
        .arg("listremotes")
        .output()
        .map_err(|e| format!("rclone isn't available: {e}"))?;
    let want = format!("{name}:");
    if String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim() == want)
    {
        Ok(())
    } else {
        Err(format!(
            "rclone remote '{name}:' isn't configured — set REEL_REMOTE or run `rclone config`"
        ))
    }
}

/// Run `rclone <args…>` with JSON-log stats appended, calling `on_stats` with each
/// stats object as it streams on stderr. Returns whether rclone exited zero and
/// no stop was involved. The caller passes the subcommand and its operands; the
/// stats flags are added here.
///
/// A stop request (#56) becomes SIGINT to rclone: its own graceful shutdown
/// finishes the file in flight and starts no new one — exactly "between files".
/// The log is drained to EOF afterwards, so the closing stats writes don't hit
/// a broken pipe before that file has landed.
pub fn stream<I, S>(args: I, on_stats: impl FnMut(&Value)) -> Result<bool, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    stream_logged(args, on_stats, |_| {})
}

/// [`stream`], also calling `on_record` with every log record that carries no
/// stats, such as the per-file errors.
pub fn stream_logged<I, S>(
    args: I,
    mut on_stats: impl FnMut(&Value),
    mut on_record: impl FnMut(&Value),
) -> Result<bool, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if crate::cancel::stopped() {
        return Ok(false);
    }
    let mut child = Command::new("rclone")
        .args(args)
        .args([
            "--use-json-log",
            "--stats",
            "500ms",
            "--stats-log-level",
            "NOTICE",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run rclone: {e}"))?;
    let mut stopping = false;

    // Each stderr line is a JSON log record; the ones carrying a `stats` object
    // drive progress.
    if let Some(err) = child.stderr.take() {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if v.get("stats").is_none() {
                    on_record(&v);
                } else {
                    on_stats(&v);
                    if !stopping && crate::cancel::stopped() {
                        stopping = true;
                        unsafe {
                            libc::kill(child.id() as libc::pid_t, libc::SIGINT);
                        }
                    }
                }
            }
        }
    }
    let ok = child
        .wait()
        .map(|s| s.success())
        .map_err(|e| format!("rclone wait failed: {e}"))?;
    Ok(ok && !stopping)
}
