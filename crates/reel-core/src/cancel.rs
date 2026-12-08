//! Stop for the jobs with a Stop button: the Sync sweep and its plan (#56).
//!
//! Each such job runs under a token of its own, held by its thread from
//! [`Job::start`] until the job ends. Stop ends the jobs running when it is
//! pressed, and nothing else (#91): a job that starts later begins unstopped,
//! and work with no Stop button (a Share drain, Cut, Archive, the card
//! reclaim) holds no token, so no stop reaches it. A stop is noticed at file
//! boundaries and between trips (a running rclone transfer gets SIGINT, which
//! finishes the file in flight) and at once in a single cloud call (#89).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// The tokens of the jobs running now, for [`request_stop`] to reach.
static RUNNING: Mutex<Vec<Weak<AtomicBool>>> = Mutex::new(Vec::new());

thread_local! {
    static CURRENT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// The current thread's part in a job with a Stop button, until dropped.
pub struct Job {
    outer: Option<Arc<AtomicBool>>,
}

impl Job {
    /// Run this thread's work as a job Stop can end, until the returned value is
    /// dropped. Inside another job (a trip's sync inside the sweep) it is part
    /// of that job and shares its token.
    pub fn start() -> Job {
        let outer = CURRENT.with(|c| c.borrow().clone());
        let token = outer.clone().unwrap_or_else(|| {
            let token = Arc::new(AtomicBool::new(false));
            let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
            running.retain(|t| t.strong_count() > 0);
            running.push(Arc::downgrade(&token));
            token
        });
        CURRENT.with(|c| *c.borrow_mut() = Some(token));
        Job { outer }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = self.outer.take());
    }
}

/// Stop every job running now.
pub fn request_stop() {
    let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    for token in running.iter().filter_map(Weak::upgrade) {
        token.store(true, Ordering::SeqCst);
    }
}

/// Whether the job this thread is part of was stopped; never outside a job.
pub fn stopped() -> bool {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|t| t.load(Ordering::SeqCst))
    })
}

/// Held by each unit test that stops jobs, since a stop reaches every job
/// running in the process, other tests' included.
#[cfg(test)]
pub(crate) static STOPS_IN_TEST: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_ends_the_jobs_running_and_no_later_one() {
        let _stops = STOPS_IN_TEST.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!stopped(), "outside a job");
        {
            let _job = Job::start();
            assert!(!stopped());
            request_stop();
            assert!(stopped());
            {
                let _inner = Job::start();
                assert!(stopped(), "a job inside a stopped one is stopped");
            }
            assert!(stopped(), "and the outer one stays so");
        }
        assert!(!stopped(), "outside a job again");
        let _later = Job::start();
        assert!(!stopped(), "a job started after the stop runs");
    }

    #[test]
    fn a_stop_reaches_a_job_on_another_thread_but_not_work_outside_one() {
        let _stops = STOPS_IN_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let (started, stop_sent) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        std::thread::scope(|s| {
            let job = s.spawn(|| {
                let _job = Job::start();
                started.wait();
                stop_sent.wait();
                stopped()
            });
            started.wait();
            request_stop();
            assert!(!stopped(), "this thread runs no job");
            stop_sent.wait();
            assert!(job.join().unwrap(), "the job was stopped");
        });
    }
}
