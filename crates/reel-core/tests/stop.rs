//! The shared stop token (#56) is one flag for the whole process, and the tests in
//! one file run in parallel threads of one process. Arming it beside the engine
//! tests made any of their rclone calls that started meanwhile return as stopped,
//! so the one test that arms it has this file, and so a process, to itself.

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

/// Armed before a job, nothing moves, the partial result reports zero, and a
/// push never claims a trip shared without proof.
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

    reel_core::request_stop();
    let res = reel_core::push_trip(&c, "bali", |_| {}).expect("a stop is not an error");
    reel_core::reset_stop();
    assert_eq!(res.files, 0, "nothing landed before the stop");
    assert_eq!(res.uploaded, 0);
    assert_ne!(
        reel_core::trips::trip_meta(&trip, "share").as_deref(),
        Some("shared"),
        "a stopped push never marks the trip shared"
    );

    // The next run starts clean — the stop is one user action's worth.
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
    reel_core::request_stop();
    let pushed = reel_core::push_trip(&c, "bali", |_| {}).expect("a stopped Share");
    assert!(pushed.stopped);
    let synced = reel_core::reconcile(&c, "bali", every_leg, |_| {}).expect("a stopped Sync");
    assert!(synced.stopped);
    reel_core::plan_all(&c, |_| {}).expect("a stopped plan");

    // A job with no Stop button of its own runs to its end with a stop armed.
    let renamed = reel_core::rename_trip(&c, "bali", "sumatra").expect("rename");
    assert!(
        renamed.cloud_synced,
        "a stop armed elsewhere doesn't cut a rename short"
    );
    let cloud = d.path().join("cloud");
    assert!(cloud.join("sumatra/jaeho/dji/DJI_0001.MP4").is_file());
    let deleted = reel_core::delete_trip(&c, "sumatra").expect("delete");
    reel_core::reset_stop();
    assert!(deleted.cloud_ok, "nor a delete");
    assert!(!cloud.join("sumatra/jaeho").exists());
}
