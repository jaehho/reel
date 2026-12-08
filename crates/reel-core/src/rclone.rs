//! Shared rclone plumbing for the shared cloud: run a subcommand with JSON-log
//! stats and stream each stats object to a callback, plus a reachability check
//! for the configured remote. Used by `push` (copy + verify) and `wipe` (the
//! pre-delete cloud check).

use crate::media::{fileid_from, CHUNK};
use serde_json::Value;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Flags for a quick cloud call: a move, a delete, a listing or a ranged read.
/// rclone retries a request that times out, 10 times by default, so on its own
/// timeouts (1 min to connect, 5 min without data) a server that stopped
/// answering held a call, and the trip it works on, for up to 50 minutes (#89).
/// These give up within about a minute. Uploads and downloads keep rclone's
/// defaults, since a slow link can stall longer between chunks.
const QUICK_FLAGS: &[&str] = &[
    "--contimeout",
    "15s",
    "--timeout",
    "30s",
    "--low-level-retries",
    "2",
];

/// How often a quick call looks for a stop while rclone runs.
const STOP_POLL: Duration = Duration::from_millis(100);

/// Run `rclone <args>` as a quick cloud call, its output captured. Inside a job
/// with a Stop button a stop ends it at once, rather than when the server
/// answers, and gives `None`: a move or a delete it cut off may or may not have
/// happened in the cloud, which the next replay finds out.
fn quick(args: &[&str]) -> Result<Option<Output>, String> {
    if crate::cancel::stops_here() {
        return Ok(None);
    }
    let mut child = Command::new("rclone")
        .args(args)
        .args(QUICK_FLAGS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run rclone: {e}"))?;
    // Drained on threads: a listing outgrows a pipe's buffer, and rclone would
    // then wait on us while we wait on it.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let status = loop {
        let waited = child
            .try_wait()
            .map_err(|e| format!("rclone wait failed: {e}"));
        if waited.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(status) = waited? {
            break Some(status);
        }
        if crate::cancel::stops_here() {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(STOP_POLL);
    };
    let (stdout, stderr) = (
        stdout.join().unwrap_or_default(),
        stderr.join().unwrap_or_default(),
    );
    Ok(status.map(|status| Output {
        status,
        stdout,
        stderr,
    }))
}

/// Whether a quick call ran to a zero exit; false when it failed or was stopped.
fn quick_ok(args: &[&str]) -> Result<bool, String> {
    Ok(quick(args)?.is_some_and(|out| out.status.success()))
}

/// Move `src` to `dst` inside the cloud (each a `remote:path` or a local path) —
/// used to mirror a local reorganize in the shared cloud so a shared trip stays
/// provably complete. `moveto` handles a single file or a whole directory and
/// creates the destination's parents; a missing source exits non-zero, which the
/// caller reads as "not synced". No stats needed — a move is quick and silent.
/// `--immutable` refuses to replace a different file at the destination, which
/// may be another clip's only copy (#61); the move then reads as not synced and
/// stays queued, and the source stays where it is.
pub fn move_path(src: &str, dst: &str) -> Result<bool, String> {
    quick_ok(&["moveto", "--immutable", src, dst])
}

/// Delete one file from the cloud (`remote:path` or a local path) — permanent
/// delete erasing your own footage everywhere. `deletefile` removes exactly one
/// object; a missing target exits non-zero, read as "nothing removed".
pub fn delete_file(path: &str) -> Result<bool, String> {
    quick_ok(&["deletefile", path])
}

/// Recursively remove a cloud directory. Callers MUST scope this to a single
/// person's subtree of one trip (`<remote>/<trip>/<you>`) — never a whole trip,
/// which would take other contributors' footage with it.
pub fn purge(path: &str) -> Result<bool, String> {
    quick_ok(&["purge", path])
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
    let out = quick(&["lsjson", "-R", "--files-only", path])?
        .ok_or_else(|| format!("stopped before the cloud at {path} was listed"))?;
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

/// Whether the cloud file or folder `path` is there: false only when rclone says
/// it isn't, an error when rclone couldn't find out.
/// The names of the folders directly in a cloud folder; none when it isn't there.
pub fn dirs(path: &str) -> Result<Vec<String>, String> {
    let out = quick(&["lsjson", "--dirs-only", path])?
        .ok_or_else(|| format!("stopped before the cloud at {path} was listed"))?;
    if out.status.code() == Some(EXIT_DIR_NOT_FOUND) {
        return Ok(Vec::new());
    }
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "couldn't list the cloud at {path} — {}",
            why.lines().last().unwrap_or("").trim()
        ));
    }
    let entries: Vec<Value> = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("couldn't read the cloud's listing of {path}: {e}"))?;
    Ok(entries
        .iter()
        .filter_map(|e| e["Name"].as_str().map(str::to_string))
        .collect())
}

pub fn exists(path: &str) -> Result<bool, String> {
    let out = quick(&["lsjson", "--stat", path])?
        .ok_or_else(|| format!("stopped before the cloud at {path} was checked"))?;
    if out.status.success() {
        return Ok(true);
    }
    if out.status.code() == Some(EXIT_DIR_NOT_FOUND) {
        return Ok(false);
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = why.lines().last().unwrap_or("").trim();
    Err(format!(
        "couldn't look for {path} in the cloud{}{}",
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
    let (offset, count_s) = (offset.to_string(), count.to_string());
    let out = quick(&["cat", "--offset", &offset, "--count", &count_s, path]).ok()??;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    /// A server that takes connections and never answers, as a hung Nextcloud.
    fn hung_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().collect();
            drop(held);
        });
        format!(":webdav,url='http://127.0.0.1:{port}',vendor=other:x")
    }

    /// Inside a job with a Stop button, a stop ends a call the server never
    /// answers at once, not after rclone's timeouts and retries (#89).
    #[test]
    fn a_stop_ends_a_hung_cloud_call() {
        if Command::new("rclone").arg("version").output().is_err() {
            return;
        }
        let remote = hung_server();
        let _token = crate::cancel::TOKEN_IN_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _stoppable = crate::cancel::Stoppable::enter();
        crate::cancel::reset_stop();
        let stopper = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            crate::cancel::request_stop();
        });
        let started = Instant::now();
        let listed = lsjson(&remote);
        stopper.join().unwrap();
        crate::cancel::reset_stop();
        assert!(listed.is_err(), "a stopped listing is no listing");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }
}
