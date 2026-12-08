//! A stop token for the long jobs — sync, share, cut (#56).
//!
//! Checked at file boundaries and between trips, never mid-transfer: a stop
//! lets the file in flight finish (a running rclone gets SIGINT, which is
//! exactly "after the current file") and then unwinds with whatever landed.
//! One token for every job, so the Stop in the sync panel is the same switch
//! the share queue and cut respect.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

/// Arm the stop. Jobs notice at their next file boundary.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

/// True while a stop is armed.
pub fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Disarm. The entry point of each *user action* calls this — a sweep, a cut,
/// a share drain — so one run's Stop can never cancel the next run. Jobs that
/// run inside another job (a per-trip reconcile inside the sweep) must not.
pub fn reset_stop() {
    STOP.store(false, Ordering::SeqCst);
}

thread_local! {
    static STOPPABLE: Cell<bool> = const { Cell::new(false) };
}

/// Marks the current thread, until dropped, as running a job with a Stop button
/// (a sync, a share, a pull): only there does a stop end a cloud call mid-request
/// (#89). The token is shared, so a rename, a delete or a move, which have no
/// Stop of their own, must not be cut short by one left armed for another job.
pub struct Stoppable(bool);

impl Stoppable {
    pub fn enter() -> Self {
        Stoppable(STOPPABLE.replace(true))
    }
}

impl Drop for Stoppable {
    fn drop(&mut self) {
        STOPPABLE.set(self.0);
    }
}

/// Whether a stop applies to the job running on this thread.
pub(crate) fn stops_here() -> bool {
    STOPPABLE.get() && stopped()
}

/// Held by each unit test that arms or clears the shared token, so two of them
/// running at once can't flip it under each other.
#[cfg(test)]
pub(crate) static TOKEN_IN_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_arms_and_clears() {
        let _token = TOKEN_IN_TEST.lock().unwrap_or_else(|e| e.into_inner());
        reset_stop();
        assert!(!stopped());
        request_stop();
        assert!(stopped());
        reset_stop();
        assert!(!stopped());
    }

    #[test]
    fn a_stoppable_scope_restores_the_one_it_nests_in() {
        assert!(!STOPPABLE.get());
        {
            let _outer = Stoppable::enter();
            {
                let _inner = Stoppable::enter();
                assert!(STOPPABLE.get());
            }
            assert!(STOPPABLE.get(), "the outer job can still be stopped");
        }
        assert!(!STOPPABLE.get());
    }
}
