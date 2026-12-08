//! Which trips an op is working on. Share, Cut and Sync run in the background, so
//! a trip could be renamed, merged away, deleted or archived under one of them:
//! a Share renamed midway uploaded the rest under the old name, leaving copies
//! under both and moves queued that could never replay, and Sync then offered to
//! delete clips that had only moved. An op that moves or removes a trip's files
//! claims the trip for itself and refuses while another op works on it; ops that
//! only read or add to a trip share it. A trip is known by its folder, so two
//! libraries' trips of one name are two trips.

use crate::config::Config;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
struct Held {
    sharing: Vec<&'static str>,
    owner: Option<&'static str>,
}

static HELD: Mutex<BTreeMap<PathBuf, Held>> = Mutex::new(BTreeMap::new());

thread_local! {
    /// The trips this thread's op has claimed, so an op that calls another (Sync
    /// calls Share, Move all calls Move) doesn't refuse itself.
    static MINE: RefCell<BTreeSet<PathBuf>> = const { RefCell::new(BTreeSet::new()) };
}

/// A claim on some trips, given back when dropped.
pub struct TripClaim {
    trips: Vec<PathBuf>,
    what: &'static str,
    owns: bool,
}

/// Claim `trips` for `what`, an op that reads or adds to them, alongside any
/// other such op; refused while an op owns one of them.
pub fn share(cfg: &Config, trips: &[&str], what: &'static str) -> Result<TripClaim, String> {
    claim(folders(cfg, trips), what, false)
}

/// Claim `trips` for `what`, an op that moves or removes their files; refused
/// while any other op works on one of them.
pub fn own(cfg: &Config, trips: &[&str], what: &'static str) -> Result<TripClaim, String> {
    claim(folders(cfg, trips), what, true)
}

/// The trips `masters` (paths in the library) belong to.
pub fn trips_of(cfg: &Config, masters: &[impl AsRef<Path>]) -> Vec<String> {
    let names: BTreeSet<String> = masters
        .iter()
        .filter_map(|m| m.as_ref().strip_prefix(&cfg.lib).ok()?.components().next())
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    names.into_iter().collect()
}

fn folders(cfg: &Config, trips: &[&str]) -> BTreeSet<PathBuf> {
    trips.iter().map(|t| cfg.lib.join(t)).collect()
}

fn claim(trips: BTreeSet<PathBuf>, what: &'static str, owns: bool) -> Result<TripClaim, String> {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let new: Vec<PathBuf> = MINE.with(|mine| {
        trips
            .into_iter()
            .filter(|t| !mine.borrow().contains(t))
            .collect()
    });
    for trip in &new {
        let Some(h) = held.get(trip) else { continue };
        let reader = if owns {
            h.sharing.first().copied()
        } else {
            None
        };
        if let Some(other) = h.owner.or(reader) {
            let name = trip.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!(
                "{name} is busy: {other} is still running there. Try again once it finishes"
            ));
        }
    }
    for trip in &new {
        let h = held.entry(trip.clone()).or_default();
        if owns {
            h.owner = Some(what);
        } else {
            h.sharing.push(what);
        }
    }
    MINE.with(|mine| mine.borrow_mut().extend(new.iter().cloned()));
    Ok(TripClaim {
        trips: new,
        what,
        owns,
    })
}

impl Drop for TripClaim {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        for trip in &self.trips {
            if let Some(h) = held.get_mut(trip) {
                if self.owns {
                    h.owner = None;
                } else if let Some(i) = h.sharing.iter().position(|w| *w == self.what) {
                    h.sharing.remove(i);
                }
                if h.owner.is_none() && h.sharing.is_empty() {
                    held.remove(trip);
                }
            }
        }
        MINE.with(|mine| {
            let mut mine = mine.borrow_mut();
            for trip in &self.trips {
                mine.remove(trip);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(lib: &str) -> Config {
        Config {
            lib: PathBuf::from(lib),
            remote: String::new(),
            user: "jaeho".into(),
            state_dir: PathBuf::new(),
            cache_dir: PathBuf::new(),
            session_gap: 0,
            dji_sd: None,
            gopro_sd: None,
            media_user: "jaeho".into(),
        }
    }

    fn elsewhere<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| s.spawn(f).join().unwrap())
    }

    #[test]
    fn an_owner_excludes_every_other_op_and_sharers_only_owners() {
        let c = cfg("/busy-test-a");
        let shared = share(&c, &["bali"], "Share").unwrap();
        assert!(elsewhere(|| share(&c, &["bali"], "Cut").is_ok()));
        let refused = elsewhere(|| own(&c, &["bali"], "Rename").err());
        assert_eq!(
            refused.as_deref(),
            Some("bali is busy: Share is still running there. Try again once it finishes")
        );
        assert!(elsewhere(|| own(&c, &["java"], "Rename").is_ok()));
        assert!(elsewhere(
            || own(&cfg("/busy-test-b"), &["bali"], "Rename").is_ok()
        ));
        drop(shared);
        assert!(
            elsewhere(|| own(&c, &["bali"], "Rename").is_ok()),
            "free once the Share is done"
        );
    }

    #[test]
    fn an_op_called_by_another_on_its_trips_passes() {
        let c = cfg("/busy-test-c");
        let _sync = share(&c, &["lombok"], "Sync").unwrap();
        let nested = own(&c, &["lombok", "flores"], "Move");
        assert!(nested.is_ok());
        assert!(elsewhere(|| share(&c, &["flores"], "Cut").is_err()));
        drop(nested);
        assert!(elsewhere(|| share(&c, &["flores"], "Cut").is_ok()));
        assert!(
            elsewhere(|| own(&c, &["lombok"], "Delete").is_err()),
            "Sync still holds it"
        );
    }
}
