//! A stop (#56) reaches every job with a Stop button running in the process,
//! and the tests in one file run in parallel threads of one process: a stop
//! beside the engine tests would end any sweep of theirs running meanwhile, so
//! the one test that stops jobs has this file, and so a process, to itself.

use reel_core::config::Config;
use std::fs::{self, File};
use std::time::{Duration, UNIX_EPOCH};

fn have_rclone() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// A stopped Sync moves nothing, reports zero, and never claims a trip shared
/// without proof; a stop ends only the jobs running when it comes (#91).
#[test]
fn an_armed_stop_keeps_a_push_from_claiming_anything() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping push test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = lib.join("bali");
    let clip = trip.join("jaeho/dji/DJI_0001.MP4");
    fs::create_dir_all(clip.parent().unwrap()).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();
    fs::write(&clip, vec![1u8; 2_000_000]).unwrap();
    File::options()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    let c = Config {
        lib: lib.clone(),
        remote: d.path().join("cloud").display().to_string(),
        user: "jaeho".into(),
        state_dir: state.clone(),
        cache_dir: state.join("cache"),
        session_gap: 21600,
        dji_sd: None,
        gopro_sd: None,
        media_user: "jaeho".into(),
    };

    // Its Share, as a sweep runs it, inside the sweep's job.
    let job = reel_core::Job::start();
    reel_core::request_stop();
    let res = reel_core::push_trip(&c, "bali", |_| {}).expect("a stop is not an error");
    drop(job);
    assert_eq!(res.files, 0, "nothing landed before the stop");
    assert_eq!(res.uploaded, 0);
    assert_ne!(
        reel_core::trips::trip_meta(&trip, "share").as_deref(),
        Some("shared"),
        "a stopped push never marks the trip shared"
    );

    // The stop ended with its job: the next Share runs.
    let res = reel_core::push_trip(&c, "bali", |_| {}).expect("re-push ok");
    assert_eq!(res.files, 1);
    assert_eq!(res.uploaded, 2_000_000);

    // Once shared, a job with a Stop button checks the cloud first; a stop that
    // cuts that check off reads as the stop it is, not as an error.
    let every_leg = reel_core::SyncActions {
        push: true,
        pull: true,
        push_deletions: true,
        restore_cloud: true,
    };
    let job = reel_core::Job::start();
    reel_core::request_stop();
    let pushed = reel_core::push_trip(&c, "bali", |_| {}).expect("a stopped Share");
    assert!(pushed.stopped);
    let synced = reel_core::reconcile(&c, "bali", every_leg, |_| {}).expect("a stopped Sync");
    assert!(synced.stopped);
    reel_core::plan_all(&c, |_| {}).expect("a stopped plan");
    drop(job);

    // A plan cancelled (its Cancel stops it) while it checks the cloud on another
    // thread. Then work with no Stop of its own, here or begun later, runs to its
    // end: an Archive's check of the cloud read the stop left armed and refused.
    let (started, stop_sent) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
    std::thread::scope(|s| {
        let plan = s.spawn(|| {
            let _plan = reel_core::Job::start();
            started.wait();
            stop_sent.wait();
            reel_core::stopped()
        });
        started.wait();
        reel_core::request_stop();
        let renamed = reel_core::rename_trip(&c, "bali", "sumatra").expect("rename");
        assert!(renamed.cloud_synced, "a rename meanwhile isn't cut short");
        stop_sent.wait();
        assert!(plan.join().unwrap(), "the plan was stopped");
    });
    let cloud = d.path().join("cloud");
    assert!(cloud.join("sumatra/jaeho/dji/DJI_0001.MP4").is_file());
    let swept = reel_core::reconcile_all(&c, |_| {}).expect("a sweep begun later");
    assert!(!swept.stopped, "runs to its end");
    reel_core::commit_archive(&c, "sumatra", |_| {}).expect("an Archive begun later");
    let deleted = reel_core::delete_trip(&c, "sumatra").expect("delete");
    assert!(deleted.cloud_ok, "and a delete");
    assert!(!cloud.join("sumatra/jaeho").exists());

    // Stop pressed in the Sync dialog, as a sweep or a plan reports its first
    // trip, ends it there: each runs as a job of its own.
    for trip in ["java", "lombok"] {
        let dir = lib.join(trip);
        fs::create_dir_all(dir.join("jaeho/dji")).unwrap();
        fs::write(dir.join(".reel"), "reel project\n").unwrap();
        fs::write(dir.join("jaeho/dji/DJI_0002.MP4"), [2; 1000]).unwrap();
    }
    let mut reached = std::collections::BTreeSet::new();
    let swept = reel_core::reconcile_all(&c, |p| {
        reached.insert(p.trip);
        reel_core::request_stop();
    })
    .expect("a stopped sweep");
    assert!(swept.stopped);
    assert_eq!(reached.len(), 1, "the sweep went no further: {reached:?}");
    let mut reached = std::collections::BTreeSet::new();
    reel_core::plan_all(&c, |p| {
        reached.insert(p.trip);
        reel_core::request_stop();
    })
    .expect("a stopped plan");
    assert_eq!(reached.len(), 1, "nor the plan: {reached:?}");
}
