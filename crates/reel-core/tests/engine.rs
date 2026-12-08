//! Headless engine tests — the Rust port of the original script's smoke tests.

use reel_core::config::Config;
use reel_core::ledger::{Ledger, LedgerRow};
use reel_core::media::{captured_at, fileid_of, kind_of, Kind};
use reel_core::model::{ClipRef, TripState};
use reel_core::sessions::{cluster_sessions, ClipRec};
use reel_core::{list_trips, scan_card};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

fn touch(path: &Path, fill: u8, len: usize, epoch: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![fill; len]).unwrap();
    let f = File::options().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(epoch as u64))
        .unwrap();
}

fn cfg(lib: &Path, state: &Path, dji_sd: Option<PathBuf>) -> Config {
    Config {
        lib: lib.to_path_buf(),
        remote: "test:cloud".into(),
        user: "jaeho".into(),
        state_dir: state.to_path_buf(),
        cache_dir: state.join("cache"),
        session_gap: 21600,
        dji_sd,
        gopro_sd: None,
        media_user: "jaeho".into(),
    }
}

#[test]
fn only_direct_children_of_the_library_are_trips() {
    // A `.reel` two levels down can't be addressed by any op (they all join the
    // bare name onto the library), so it must not be listed as a trip.
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    touch(&lib.join("japan/.reel"), 0, 1, 1);
    touch(&lib.join("2025/japan/.reel"), 0, 1, 1);
    let c = cfg(&lib, &d.path().join("state"), None);
    let dirs = reel_core::trips::trip_dirs(&c);
    assert_eq!(dirs, vec![lib.join("japan")]);
}

#[test]
fn a_half_specified_session_window_is_an_error_not_the_whole_card() {
    use reel_core::session_window as w;
    assert_eq!(w(Some(1), Some(2)), Ok(Some((1, 2))));
    assert_eq!(w(None, None), Ok(None));
    assert!(w(Some(1), None).is_err());
    assert!(w(None, Some(2)).is_err());
}

#[test]
fn classifies_cameras() {
    assert_eq!(kind_of(Path::new("/x/DJI_0001.MP4")), Kind::Dji);
    assert_eq!(kind_of(Path::new("/x/GX010001.MP4")), Kind::Gopro);
    assert_eq!(kind_of(Path::new("/x/GL010001.LRV")), Kind::Gopro);
    assert_eq!(kind_of(Path::new("/x/IMG_1234.MOV")), Kind::Iphone);
    assert_eq!(kind_of(Path::new("/x/random.mp4")), Kind::Misc);
}

#[test]
fn fileid_is_stable_and_content_addressed() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a.mp4");
    let b = d.path().join("b.mp4");
    // > 4 MiB exercises the head+tail seek path.
    touch(&a, 0xAB, 5_000_000, 1_700_000_000);
    touch(&b, 0xCD, 5_000_000, 1_700_000_000);

    let id_a1 = fileid_of(&a).unwrap();
    let id_a2 = fileid_of(&a).unwrap();
    let id_b = fileid_of(&b).unwrap();

    assert_eq!(id_a1, id_a2, "same file must hash the same");
    assert_ne!(id_a1, id_b, "different content must differ");
    assert!(
        id_a1.starts_with("5000000-"),
        "id is prefixed with byte size"
    );
}

#[test]
fn captured_at_reads_mtime() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("DJI_0001.MP4");
    touch(&f, 1, 1000, 1_700_000_123);
    assert_eq!(captured_at(&f), 1_700_000_123);
}

#[test]
fn clusters_on_the_gap() {
    // two clips close, then one a day later → two sessions.
    let rec = |at: i64, owner: Option<&str>| ClipRec {
        at,
        bytes: 100,
        photo: false,
        owner: owner.map(|s| s.to_string()),
        discarded: false,
        proven: true,
        clip: ClipRef {
            path: format!("c{at}.mp4"),
            fileid: format!("id{at}"),
        },
    };
    let recs = vec![
        rec(1_700_000_000, None),
        rec(1_700_000_300, Some("ha-giang")),
        rec(1_700_100_000, None),
    ];
    let s = cluster_sessions(&recs, 21600);
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].captures, 2);
    assert_eq!(s[1].captures, 1);
    assert_eq!(s[0].owners, vec!["ha-giang".to_string()]);
    assert!(!s[0].imported, "only one of two clips owned");
    assert_eq!(s[0].new_captures, 1, "one clip still new");
    assert!(!s[0].strip.is_empty(), "session carries a contact strip");
}

#[test]
fn photos_cluster_with_videos_by_time() {
    // A video with a photo shot during it, plus a lone photo a day later → two
    // sessions: one video+photo, one photo-only. Photos cluster exactly like video.
    let cap = |at: i64, photo: bool, owner: Option<&str>| ClipRec {
        at,
        bytes: 100,
        photo,
        owner: owner.map(|s| s.to_string()),
        discarded: false,
        proven: true,
        clip: ClipRef {
            path: format!("c{at}.{}", if photo { "jpg" } else { "mp4" }),
            fileid: format!("id{at}"),
        },
    };
    let caps = vec![
        cap(1_700_000_000, false, None),         // video
        cap(1_700_000_200, true, Some("kyoto")), // photo, rides the same session
        cap(1_700_100_000, true, None),          // lone photo → its own session
    ];
    let s = cluster_sessions(&caps, 21600);
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].captures, 2, "video + photo in one session");
    assert_eq!(s[0].photos, 1, "one of the two is a photo");
    assert_eq!(
        s[0].owners,
        vec!["kyoto".to_string()],
        "the photo's owner surfaces"
    );
    assert_eq!(s[0].new_captures, 1, "the video is still new");
    assert_eq!(s[1].captures, 1);
    assert_eq!(s[1].photos, 1, "photo-only session");
    assert_eq!(s[1].new_captures, 1, "the lone photo is new");
    assert!(!s[1].imported);
}

#[test]
fn stitched_panorama_imports_as_a_photo_and_sweeps_source_frames() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    // A video, and — beside it — DJI's finished panorama as one wide photo. Its raw
    // source frames sit under PANORAMA/<seq>/ (the negatives we don't import); the
    // seq (0001) is embedded in both the photo name and the folder name.
    touch(
        &dcim.join("DJI_001/DJI_0001.MP4"),
        1,
        9_000_000,
        1_700_000_000,
    );
    touch(
        &dcim.join("DJI_001/DJI_20260101_0001_D.JPG"),
        2,
        6_000_000,
        1_700_000_100,
    );
    touch(
        &dcim.join("PANORAMA/001_0001/PANO_0001.JPG"),
        3,
        5_000_000,
        1_700_000_090,
    );
    touch(
        &dcim.join("PANORAMA/001_0001/PANO_0002.JPG"),
        4,
        5_000_000,
        1_700_000_091,
    );

    let c = cfg(&lib, &state, Some(dcim.clone()));

    // Survey: two captures (a video + the stitched photo). The PANORAMA/ source
    // frames are ignored — they're not importable captures.
    let card = scan_card(&c).expect("card present");
    assert_eq!(card.captures, 2, "video + stitched panorama photo");
    assert_eq!(card.photos, 1, "the panorama is one photo");
    assert_eq!(card.sessions.len(), 1);
    let sess = card.sessions[0].clone();

    // Import → the video and the one photo copy in (not the source frames), and no
    // panoramas/ folder is created.
    let r = reel_core::import_window(&c, "kyoto", sess.start, sess.end, |_| {}).unwrap();
    assert_eq!(r.copied, 2);
    assert_eq!(r.photos, 1);
    assert!(lib
        .join("kyoto/jaeho/dji/DJI_20260101_0001_D.JPG")
        .is_file());
    assert!(
        !lib.join("kyoto/jaeho/panoramas").exists(),
        "source frames not imported"
    );

    // Offline reclaim: plans the video and the photo, and sweeps the panorama's two
    // source frames too — they ride the now-cleared-safe photo's fate.
    let plan = reel_core::plan_reclaim(&c, Some((sess.start, sess.end)), true, |_| {}).unwrap();
    assert!(plan.offline);
    assert!(plan.files.iter().any(|f| f.ends_with("DJI_0001.MP4")));
    assert!(plan
        .files
        .iter()
        .any(|f| f.ends_with("DJI_20260101_0001_D.JPG")));
    assert_eq!(
        plan.files.iter().filter(|f| f.contains("PANORAMA")).count(),
        2,
        "both raw source frames swept with the stitched photo"
    );

    // Commit removes them and tidies the emptied PANORAMA/<seq>/ folder.
    reel_core::commit_reclaim(&c, &plan.files).unwrap();
    assert!(!dcim.join("PANORAMA/001_0001/PANO_0001.JPG").exists());
    assert!(
        !dcim.join("PANORAMA/001_0001").exists(),
        "emptied pano folder tidied"
    );
}

#[test]
fn source_frames_stay_until_their_stitched_photo_is_safe() {
    // Import only the video (window excludes the panorama photo). A reclaim of that
    // window must NOT touch the source frames — they ride the photo, which isn't
    // imported/safe. Losing negatives whose deliverable isn't secured is the hazard.
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    touch(
        &dcim.join("DJI_001/DJI_0001.MP4"),
        1,
        9_000_000,
        1_700_000_000,
    );
    touch(
        &dcim.join("DJI_001/DJI_20260101_0001_D.JPG"),
        2,
        6_000_000,
        1_700_050_000,
    );
    touch(
        &dcim.join("PANORAMA/001_0001/PANO_0001.JPG"),
        3,
        5_000_000,
        1_700_050_010,
    );

    let c = cfg(&lib, &state, Some(dcim.clone()));

    // Import just the video's instant — the photo (much later) stays on the card.
    reel_core::import_window(&c, "kyoto", 1_700_000_000, 1_700_000_000, |_| {}).unwrap();

    let plan =
        reel_core::plan_reclaim(&c, Some((1_700_000_000, 1_700_000_000)), true, |_| {}).unwrap();
    assert!(plan.files.iter().any(|f| f.ends_with("DJI_0001.MP4")));
    assert_eq!(
        plan.files.iter().filter(|f| f.contains("PANORAMA")).count(),
        0,
        "frames stay while their panorama photo is unimported"
    );
    assert!(dcim.join("PANORAMA/001_0001/PANO_0001.JPG").exists());
}

#[test]
fn a_cleared_panorama_cannot_vouch_for_another_with_the_same_seq() {
    // The 4-digit seq is a per-camera counter, so two different panoramas can
    // carry the same one. Clearing the first (imported) must not sweep the second's
    // source frames: its stitched photo was never imported.
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    let (a, b) = (1_700_000_100, 1_700_900_000);
    touch(
        &dcim.join("DJI_001/DJI_20260101_0039_D.JPG"),
        2,
        6_000_000,
        a,
    );
    touch(
        &dcim.join("PANORAMA/001_0039/PANO_0001.JPG"),
        3,
        5_000_000,
        a - 10,
    );
    touch(
        &dcim.join("DJI_001/DJI_20260102_0039_D.JPG"),
        4,
        6_000_000,
        b,
    );
    touch(
        &dcim.join("PANORAMA/002_0039/PANO_0001.JPG"),
        5,
        5_000_000,
        b - 10,
    );

    let c = cfg(&lib, &state, Some(dcim.clone()));
    // Import only the first panorama.
    reel_core::import_window(&c, "kyoto", a, a, |_| {}).unwrap();

    let plan = reel_core::plan_reclaim(&c, Some((a, a)), true, |_| {}).unwrap();
    let pano: Vec<_> = plan
        .files
        .iter()
        .filter(|f| f.contains("PANORAMA"))
        .collect();
    assert_eq!(
        pano.len(),
        1,
        "only the cleared panorama's frames: {pano:?}"
    );
    assert!(pano[0].contains("001_0039"));

    // Once both stitched photos are imported and cleared, both folders go.
    reel_core::import_window(&c, "kyoto", b, b, |_| {}).unwrap();
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).unwrap();
    assert_eq!(
        plan.files.iter().filter(|f| f.contains("PANORAMA")).count(),
        2
    );
}

#[test]
fn ledger_round_trips() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("imported.tsv");
    fs::write(
        &p,
        "9000000-deadbeef\tha-giang\tjaeho\tdji\tDJI_0001.MP4\t9000000\t1700000000\t2026-06-18 10:00:00\n",
    )
    .unwrap();
    let l = Ledger::load(&p);
    assert_eq!(l.trip_of("9000000-deadbeef").as_deref(), Some("ha-giang"));
    assert_eq!(l.trip_of("nope"), None);
}

#[test]
fn a_ledger_row_without_a_hash_saves_back_unchanged() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("imported.tsv");
    let proof = blake3::hash(b"clip").to_hex();
    let tsv = format!(
        "1-aa\tbali\tjaeho\tdji\tDJI_0001.MP4\t1\t1700000000\tx\n\
         2-bb\tbali\tjaeho\tdji\tDJI_0002.MP4\t2\t1700000300\tx\t{proof}\n"
    );
    fs::write(&p, &tsv).unwrap();
    let l = Ledger::load(&p);
    assert!(l.row_of("1-aa").unwrap().proof().is_none());
    assert_eq!(
        l.row_of("2-bb").unwrap().proof(),
        Some(blake3::hash(b"clip"))
    );
    l.save(&p).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), tsv);
}

#[test]
fn scans_card_into_sessions_with_owners() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    touch(&dcim.join("DJI_0001.MP4"), 1, 9_000_000, 1_700_000_000);
    touch(&dcim.join("DJI_0002.MP4"), 2, 9_000_000, 1_700_000_300);
    touch(&dcim.join("GX010001.MP4"), 3, 9_000_000, 1_700_100_000);

    let c = cfg(&lib, &state, Some(dcim.clone()));

    // Seed the ledger so session A's first clip shows an owner.
    let id = fileid_of(&dcim.join("DJI_0001.MP4")).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id}\tbali\tjaeho\tdji\tDJI_0001.MP4\t9000000\t1700000000\tx\n"),
    )
    .unwrap();

    let card = scan_card(&c).expect("a card is present");
    assert_eq!(card.captures, 3);
    assert_eq!(card.sessions.len(), 2);
    assert_eq!(card.sessions[0].captures, 2);
    assert_eq!(card.sessions[1].captures, 1);
    assert_eq!(card.sessions[0].owners, vec!["bali".to_string()]);
    assert_eq!(
        card.sessions[0].new_captures, 1,
        "one clip in session A is new"
    );
    assert!(
        !card.sessions[0].safe,
        "owner trip has no share record → not safe to clear"
    );
}

#[test]
fn lists_trips_with_state() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = lib.join("ha-giang");

    fs::create_dir_all(&trip).unwrap();
    fs::write(
        trip.join(".reel"),
        "reel project\nfrom=2026-06-18\nto=2026-06-20\n",
    )
    .unwrap();
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 1000, 1_700_000_000);
    fs::write(trip.join("marks.tsv"), "# header\nm1\ta\tb\nm2\tc\td\n").unwrap();
    touch(&trip.join("clips/DJI_0001_c01.mp4"), 1, 500, 1_700_000_000);

    let trips = list_trips(&cfg(&lib, &state, None));
    assert_eq!(trips.len(), 1);
    let t = &trips[0];
    assert_eq!(t.name, "ha-giang");
    assert_eq!(t.masters, 1);
    assert_eq!(t.marks, 2);
    assert_eq!(t.clips, 1);
    assert_eq!(t.from.as_deref(), Some("2026-06-18"));
    assert_eq!(
        t.start,
        Some(1_700_000_000),
        "range start from the master's mtime"
    );
    assert_eq!(t.end, Some(1_700_000_000));
    assert_eq!(t.state, TripState::Marked); // reviewed; the cut doesn't advance it
    assert_eq!(t.next, "edit");
    assert!(t.cover.is_some(), "a trip with masters has a cover clip");
    assert_eq!(t.mine, 1, "the lone master is yours");
    assert_eq!(t.pulled, 0);
    assert!(t.contributors.is_empty());
}

/// The cover's poster id is looked up, never recomputed: hashing ~8 MiB of the
/// cover per trip made every dashboard refresh cost ~150 ms a trip. A sentinel
/// id in the ledger can only come back if the file was not read and hashed; a
/// clip the ledger doesn't know falls back to the stat-based id.
#[test]
fn a_trips_cover_id_comes_from_the_ledger_not_a_rehash() {
    use reel_core::ledger::LedgerRow;
    use reel_core::media::quick_fileid;
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let known = lib.join("bali");
    fs::create_dir_all(&known).unwrap();
    fs::write(known.join(".reel"), "reel project\n").unwrap();
    touch(
        &known.join("jaeho/dji/DJI_0001.MP4"),
        1,
        4096,
        1_700_000_000,
    );
    Ledger::update(&c.ledger_path(), |l| {
        l.upsert(LedgerRow {
            id: "4096-sentinel-from-ledger".into(),
            trip: "bali".into(),
            person: "jaeho".into(),
            camera: "dji".into(),
            base: "DJI_0001.MP4".into(),
            bytes: "4096".into(),
            captured: "1700000000".into(),
            imported_at: "0".into(),
            blake3: String::new(),
        });
    })
    .unwrap();

    let by_hand = lib.join("hanoi");
    fs::create_dir_all(&by_hand).unwrap();
    fs::write(by_hand.join(".reel"), "reel project\n").unwrap();
    let loose = by_hand.join("jaeho/dji/DJI_0002.MP4");
    touch(&loose, 2, 4096, 1_700_000_100);

    let trips = list_trips(&c);
    let cover = |name: &str| {
        let t = trips.iter().find(|t| t.name == name).unwrap();
        t.cover.as_ref().unwrap().fileid.clone()
    };
    assert_eq!(cover("bali"), "4096-sentinel-from-ledger");
    assert_eq!(cover("hanoi"), quick_fileid(&loose));
}

/// Cutting is an export, not a stage: a trip reads the same before and after, and
/// the next step stays Edit either way. It used to flip Marked → Cut, so the card
/// kept offering `Cut →` as the thing the trip was waiting on and a cut trip
/// looked further along than an uncut one — neither of which is true now that
/// marks open in an editor directly.
#[test]
fn cutting_does_not_advance_a_trip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = make_trip(&lib, "koh-samui");
    let c = cfg(&lib, &state, None);

    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 1000, 1_700_000_000);
    fs::write(trip.join("marks.tsv"), "# header\nm1\ta\tb\n").unwrap();

    let before = &list_trips(&c)[0];
    assert_eq!(before.state, TripState::Marked);
    assert_eq!(before.next, "edit");
    assert_eq!(before.clips, 0);

    touch(&trip.join("clips/DJI_0001_c01.mp4"), 1, 500, 1_700_000_000);

    let after = &list_trips(&c)[0];
    assert_eq!(after.state, TripState::Marked, "still just a reviewed trip");
    assert_eq!(after.next, "edit");
    assert_eq!(after.clips, 1, "the clip count is where cutting shows up");
}

#[test]
fn splits_mine_from_pulled_footage() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = lib.join("ha-giang");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();

    // two masters of yours (under jaeho/), one pulled from a friend (under alice/)
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/gopro/GX010001.MP4"),
        2,
        2_000_000,
        1_700_000_300,
    );
    touch(
        &trip.join("alice/dji/DJI_0050.MP4"),
        3,
        2_000_000,
        1_700_000_600,
    );

    let trips = list_trips(&cfg(&lib, &state, None));
    let t = &trips[0];
    assert_eq!(t.masters, 3);
    assert_eq!(t.mine, 2, "two masters under jaeho/");
    assert_eq!(t.pulled, 1, "one master under alice/");
    assert_eq!(t.contributors, vec!["alice".to_string()]);
}

fn have_rclone() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn pushes_a_trip_and_marks_it_shared() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping push test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud"); // a local path is a valid rclone "remote"
    fs::create_dir_all(&state).unwrap();

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\nfrom=2026-06-18\n").unwrap();
    // two masters of mine, a proxy that must stay local, and a pulled clip that
    // isn't mine to push.
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/gopro/GX010001.MP4"),
        2,
        3_000_000,
        1_700_000_300,
    );
    touch(
        &trip.join("jaeho/gopro/GL010001.LRV"),
        3,
        40_000,
        1_700_000_300,
    );
    touch(
        &trip.join("alice/dji/DJI_0050.MP4"),
        4,
        2_000_000,
        1_700_000_600,
    );

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    let mut phases = Vec::new();
    let res = reel_core::push_trip(&c, "bali", |p| phases.push(p.phase)).expect("push ok");

    assert_eq!(res.files, 2, "only my two masters are pushed");
    assert_eq!(res.bytes, 5_000_000);
    assert_eq!(res.uploaded, 5_000_000, "first push sends every byte");
    assert!(
        phases.contains(&reel_core::PushPhase::Verify),
        "the verify leg ran"
    );

    // Trip is now recorded shared, readable by both CLI and GUI.
    assert_eq!(
        reel_core::trips::trip_meta(&trip, "share").as_deref(),
        Some("shared")
    );
    assert_eq!(list_trips(&c)[0].share, reel_core::Share::Shared);

    // The cloud holds my masters under <trip>/<me>/, but not the proxy or the
    // footage I pulled from someone else.
    assert!(cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(cloud.join("bali/jaeho/gopro/GX010001.MP4").is_file());
    assert!(
        !cloud.join("bali/jaeho/gopro/GL010001.LRV").exists(),
        "proxy excluded"
    );
    assert!(
        !cloud.join("bali/alice").exists(),
        "only my contribution is pushed"
    );

    // Re-pushing is a no-op upload: everything's already up, still shared.
    let again = reel_core::push_trip(&c, "bali", |_| {}).expect("re-push ok");
    assert_eq!(again.uploaded, 0, "nothing new to send");
    assert_eq!(again.files, 2);
}

#[test]
fn pushing_an_unknown_trip_errors() {
    let d = tempfile::tempdir().unwrap();
    let c = cfg(&d.path().join("Videos"), &d.path().join("state"), None);
    assert!(reel_core::push_trip(&c, "ghost", |_| {}).is_err());
    assert!(reel_core::push_trip(&c, "../escape", |_| {}).is_err());
}

#[test]
fn shared_owner_makes_a_card_session_safe() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    touch(&dcim.join("DJI_0001.MP4"), 1, 9_000_000, 1_700_000_000);
    let c = cfg(&lib, &state, Some(dcim.clone()));

    // The owning trip exists and is recorded shared.
    let owner = lib.join("ha-giang");
    fs::create_dir_all(&owner).unwrap();
    fs::write(owner.join(".reel"), "reel project\nshare=shared\n").unwrap();

    // Its sole clip is already imported there, from before imports hashed.
    let id = fileid_of(&dcim.join("DJI_0001.MP4")).unwrap();
    let row = format!("{id}\tha-giang\tjaeho\tdji\tDJI_0001.MP4\t9000000\t1700000000\tx");
    fs::write(c.ledger_path(), format!("{row}\n")).unwrap();

    let card = scan_card(&c).expect("a card is present");
    assert_eq!(card.sessions.len(), 1);
    let s = &card.sessions[0];
    assert_eq!(s.new_captures, 0, "already imported");
    assert!(s.in_cloud, "owner trip is shared");
    assert_eq!(s.unproven, 1);
    assert!(!s.safe, "no hash proves the copy yet → not safe to clear");

    // Once a hash proves its copy, as an import or a reclaim records one.
    let proof = blake3::hash(&fs::read(dcim.join("DJI_0001.MP4")).unwrap()).to_hex();
    fs::write(c.ledger_path(), format!("{row}\t{proof}\n")).unwrap();
    assert!(
        scan_card(&c).unwrap().sessions[0].safe,
        "owner trip is shared and the copy proven → safe to clear the card"
    );
}

#[test]
fn generates_and_caches_a_poster() {
    // Engine degrades gracefully without ffmpeg; skip rather than fail if absent.
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("ffmpeg not found; skipping poster test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let clip = d.path().join("DJI_test.mp4");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=15:duration=1",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&clip)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(made && clip.is_file(), "ffmpeg should synth a test clip");

    let c = cfg(&d.path().join("Videos"), &d.path().join("state"), None);

    let uri = reel_core::thumbs::poster_data_uri(&c, &clip, "testid-1").expect("a poster");
    assert!(uri.starts_with("data:image/jpeg;base64,"));
    assert!(uri.len() > 100, "non-trivial image payload");

    // Cached now, keyed by content id.
    assert!(
        reel_core::thumbs::poster_path(&c, "testid-1").is_file(),
        "poster cached"
    );
}

#[test]
fn imports_a_window_into_a_trip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    // Two clips inside the window; one a day later, outside it.
    touch(&dcim.join("DJI_0001.MP4"), 1, 2_000_000, 1_700_000_000);
    touch(&dcim.join("GX010001.MP4"), 2, 3_000_000, 1_700_000_300);
    touch(&dcim.join("DJI_0009.MP4"), 9, 1_000_000, 1_700_100_000);

    let c = cfg(&lib, &state, Some(dcim.clone()));

    let mut ticks = 0usize;
    let res = reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_300, |_| ticks += 1)
        .expect("import ok");

    assert_eq!(res.copied, 2, "both in-window clips copied");
    assert_eq!(res.bytes, 5_000_000);
    assert_eq!(res.skipped_here, 0);
    assert_eq!(res.skipped_other, 0);
    assert!(res.renamed.is_empty());
    assert!(ticks > 0, "progress streamed at least once");

    // Files land under <trip>/<user>/<camera>/, capture time preserved.
    let dji = lib.join("bali/jaeho/dji/DJI_0001.MP4");
    let gopro = lib.join("bali/jaeho/gopro/GX010001.MP4");
    assert!(
        dji.is_file() && gopro.is_file(),
        "clips copied into camera dirs"
    );
    assert_eq!(captured_at(&dji), 1_700_000_000, "mtime preserved on copy");
    assert!(
        !lib.join("bali/jaeho/dji/DJI_0009.MP4").exists(),
        "out-of-window clip stays on the card"
    );
    assert!(lib.join("bali/.reel").is_file(), "trip marker created");
    assert_eq!(
        names_in(dji.parent().unwrap()),
        vec!["DJI_0001.MP4"],
        "no temp left behind"
    );

    // Ledger now records both clips as bali's, each with its card bytes' hash.
    let led = Ledger::load(&c.ledger_path());
    let id = fileid_of(&dcim.join("DJI_0001.MP4")).unwrap();
    assert_eq!(led.trip_of(&id).as_deref(), Some("bali"));
    assert_eq!(
        led.row_of(&id).unwrap().proof(),
        Some(blake3::hash(&fs::read(dcim.join("DJI_0001.MP4")).unwrap()))
    );

    // Re-import is idempotent: nothing new, both already here.
    let again = reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_300, |_| {})
        .expect("re-import ok");
    assert_eq!(again.copied, 0);
    assert_eq!(again.skipped_here, 2);
}

#[test]
fn import_skips_clips_owned_by_another_trip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    touch(&dcim.join("DJI_0001.MP4"), 1, 2_000_000, 1_700_000_000);
    touch(&dcim.join("DJI_0002.MP4"), 2, 2_000_000, 1_700_000_300);
    let c = cfg(&lib, &state, Some(dcim.clone()));

    // The second clip already belongs to another trip.
    let id2 = fileid_of(&dcim.join("DJI_0002.MP4")).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id2}\tha-giang\tjaeho\tdji\tDJI_0002.MP4\t2000000\t1700000300\tx\n"),
    )
    .unwrap();

    let res = reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_300, |_| {})
        .expect("import ok");
    assert_eq!(res.copied, 1, "only the unowned clip is taken");
    assert_eq!(res.skipped_other, 1);
    assert!(lib.join("bali/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(!lib.join("bali/jaeho/dji/DJI_0002.MP4").exists());

    // The other trip's ledger row survives the rewrite.
    let led = Ledger::load(&c.ledger_path());
    assert_eq!(led.trip_of(&id2).as_deref(), Some("ha-giang"));
}

// Lay down a card master, an identical local copy under <trip>/jaeho/<cam>/, and
// (unless `cloud` is None) an identical cloud copy, plus the ledger row tying them
// together, with the hash an import records. Same fill+len everywhere →
// byte-identical, so rclone check matches.
#[allow(clippy::too_many_arguments)]
fn seed_imported(
    c: &Config,
    dcim: &Path,
    cloud: Option<&Path>,
    trip: &str,
    cam: &str,
    name: &str,
    fill: u8,
    len: usize,
    at: i64,
) {
    let card = dcim.join(name);
    touch(&card, fill, len, at);
    touch(
        &c.lib.join(trip).join("jaeho").join(cam).join(name),
        fill,
        len,
        at,
    );
    if let Some(p) = cloud {
        touch(
            &p.join(trip).join("jaeho").join(cam).join(name),
            fill,
            len,
            at,
        );
    }
    let id = fileid_of(&card).unwrap();
    let proof = blake3::hash(&fs::read(&card).unwrap()).to_hex();
    let mut row = fs::read_to_string(c.ledger_path()).unwrap_or_default();
    row.push_str(&format!(
        "{id}\t{trip}\tjaeho\t{cam}\t{name}\t{len}\t{at}\tx\t{proof}\n"
    ));
    fs::create_dir_all(c.ledger_path().parent().unwrap()).unwrap();
    fs::write(c.ledger_path(), row).unwrap();
}

#[test]
fn reclaims_verified_pooled_card_files() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping reclaim test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(lib.join("bali")).unwrap();
    fs::write(lib.join("bali/.reel"), "reel project\nshare=shared\n").unwrap();

    let mut c = cfg(&lib, &state, Some(dcim.clone()));
    c.remote = cloud.display().to_string();

    seed_imported(
        &c,
        &dcim,
        Some(&cloud),
        "bali",
        "dji",
        "DJI_0001.MP4",
        0xA1,
        2_000_000,
        1_700_000_000,
    );
    seed_imported(
        &c,
        &dcim,
        Some(&cloud),
        "bali",
        "gopro",
        "GX010001.MP4",
        0xB2,
        3_000_000,
        1_700_000_300,
    );

    let mut phases = Vec::new();
    let plan = reel_core::plan_reclaim(&c, None, false, |p| phases.push(p.phase)).expect("plan ok");
    assert_eq!(
        plan.files.len(),
        2,
        "both verified+in_cloud masters are eligible"
    );
    assert_eq!(plan.bytes, 5_000_000);
    assert_eq!(plan.trips, vec!["bali".to_string()]);
    assert_eq!(plan.not_imported, 0);
    assert_eq!(plan.missing_locally, 0);
    assert!(plan.mismatched.is_empty());
    assert!(
        phases.contains(&reel_core::WipePhase::Verify),
        "the cloud check ran"
    );

    // Card files are still here until commit — planning never deletes.
    assert!(dcim.join("DJI_0001.MP4").exists());

    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 2);
    assert_eq!(res.bytes, 5_000_000);
    assert!(!dcim.join("DJI_0001.MP4").exists(), "card freed");
    assert!(!dcim.join("GX010001.MP4").exists());
    assert!(
        lib.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "local copy kept"
    );
    assert!(
        cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "cloud copy kept"
    );
}

#[test]
fn reclaim_skips_unimported_and_mismatched() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    let c = cfg(&lib, &state, Some(dcim.clone()));

    // (1) verified+present, (2) on the card but never imported (no ledger),
    // (3) imported but the local copy is a different size. Offline skips the cloud
    // check, so we're exercising the match/verify-by-size logic alone.
    seed_imported(
        &c,
        &dcim,
        None,
        "bali",
        "dji",
        "DJI_0001.MP4",
        0xA1,
        2_000_000,
        1_700_000_000,
    );
    touch(&dcim.join("DJI_0002.MP4"), 0xC3, 1_500_000, 1_700_000_300);
    seed_imported(
        &c,
        &dcim,
        None,
        "bali",
        "dji",
        "DJI_0003.MP4",
        0xD4,
        1_000_000,
        1_700_000_600,
    );
    // shrink the local copy of #3 so its size no longer matches the card
    touch(
        &lib.join("bali/jaeho/dji/DJI_0003.MP4"),
        0xD4,
        900_000,
        1_700_000_600,
    );

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files.len(), 1, "only the matching master is eligible");
    assert!(plan.files[0].ends_with("DJI_0001.MP4"));
    assert_eq!(plan.not_imported, 1, "DJI_0002 has no ledger row");
    assert_eq!(
        plan.mismatched,
        vec![dcim.join("DJI_0003.MP4").display().to_string()],
        "DJI_0003's local copy is a different size"
    );
    assert_eq!(plan.missing_locally, 0);
    assert!(plan.offline);
}

#[test]
fn reclaim_aborts_when_master_missing_from_pool() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping reclaim-abort test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cloud).unwrap(); // cloud exists but is empty

    let mut c = cfg(&lib, &state, Some(dcim.clone()));
    c.remote = cloud.display().to_string();

    // Imported locally, but never pushed — the cloud has nothing.
    seed_imported(
        &c,
        &dcim,
        None,
        "bali",
        "dji",
        "DJI_0001.MP4",
        0xA1,
        2_000_000,
        1_700_000_000,
    );

    let plan = reel_core::plan_reclaim(&c, None, false, |_| {});
    assert!(plan.is_err(), "an unpooled master aborts the whole reclaim");
    assert!(
        dcim.join("DJI_0001.MP4").exists(),
        "nothing deleted on abort"
    );
}

#[test]
fn archives_a_pooled_trip() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping archive test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\nshare=shared\n").unwrap();

    // raw (freed): yours, a proxy beside it, and footage pulled from alice; plus a
    // contact sheet. clips/ and marks.tsv are kept.
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        0xA1,
        2_000_000,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/gopro/GX010001.MP4"),
        0xB2,
        3_000_000,
        1_700_000_300,
    );
    touch(
        &trip.join("jaeho/gopro/GL010001.LRV"),
        0xC3,
        100_000,
        1_700_000_300,
    );
    touch(
        &trip.join("alice/dji/DJI_0050.MP4"),
        0xD4,
        2_000_000,
        1_700_000_600,
    );
    touch(
        &trip.join("_sheets/contact.jpg"),
        0xE5,
        50_000,
        1_700_000_000,
    );
    touch(
        &trip.join("clips/DJI_0001_c01.mp4"),
        0xF6,
        500_000,
        1_700_000_000,
    );
    fs::write(trip.join("marks.tsv"), "# header\nm1\ta\tb\n").unwrap();

    // cloud holds every master, byte-identical (same fill+len → same hash).
    touch(
        &cloud.join("bali/jaeho/dji/DJI_0001.MP4"),
        0xA1,
        2_000_000,
        1,
    );
    touch(
        &cloud.join("bali/jaeho/gopro/GX010001.MP4"),
        0xB2,
        3_000_000,
        1,
    );
    touch(
        &cloud.join("bali/alice/dji/DJI_0050.MP4"),
        0xD4,
        2_000_000,
        1,
    );

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    let plan = reel_core::plan_archive(&c, "bali", |_| {}).expect("plan ok");
    assert_eq!(plan.masters, 3, "every master, all contributors");
    assert_eq!(
        plan.bytes, 7_150_000,
        "raw trees + proxy + sheet, not clips"
    );

    // Still all here until commit.
    assert!(trip.join("jaeho/dji/DJI_0001.MP4").exists());

    let res = reel_core::commit_archive(&c, "bali", |_| {}).expect("commit ok");
    assert_eq!(res.freed, 7_150_000);
    assert_eq!(res.masters, 3);

    // Raw trees, proxy, and sheets are gone…
    assert!(!trip.join("jaeho").exists(), "your raw freed");
    assert!(!trip.join("alice").exists(), "pulled raw freed");
    assert!(!trip.join("_sheets").exists(), "sheets freed");
    // …but the cut clips, marks, and marker stay.
    assert!(trip.join("clips/DJI_0001_c01.mp4").is_file(), "clips kept");
    assert!(trip.join("marks.tsv").is_file(), "marks kept");
    assert!(trip.join(".reel").is_file(), "trip marker kept");

    // The trip now reads Archived (no local raw, clips present).
    assert_eq!(list_trips(&c)[0].state, TripState::Archived);
}

/// Archive only ever *verifies* capture files, so it must only ever delete
/// directories that hold captures (plus the camera sidecars push excludes and its
/// own caches). `build_timeline` writes the Kdenlive project into the trip root,
/// which makes an `audio/` or `renders/` folder beside it the natural way to work
/// — and the old "everything but clips/" sweep destroyed those with no backup.
#[test]
fn archiving_never_frees_a_directory_it_could_not_verify() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());
    // Work that isn't footage, so nothing ever uploaded it.
    touch(&trip.join("audio/score.wav"), 0x11, 4096, 1_700_000_000);
    touch(
        &trip.join("renders/final_v3.mov"),
        0x22,
        8192,
        1_700_000_000,
    );
    touch(&cloud.join("bali/jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);

    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive");

    assert!(!trip.join("jaeho").exists(), "verified raw is still freed");
    assert!(
        trip.join("audio/score.wav").is_file(),
        "unverifiable work is not deleted"
    );
    assert!(
        trip.join("renders/final_v3.mov").is_file(),
        "a render that was never a master is not deleted"
    );
}

#[test]
fn archive_aborts_when_raw_not_in_pool() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping archive-abort test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cloud).unwrap(); // cloud exists but is empty

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        0xA1,
        2_000_000,
        1_700_000_000,
    );

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    assert!(
        reel_core::plan_archive(&c, "bali", |_| {}).is_err(),
        "unpooled raw can't be archived"
    );
    assert!(
        reel_core::commit_archive(&c, "bali", |_| {}).is_err(),
        "commit re-verifies and also refuses"
    );
    assert!(
        trip.join("jaeho/dji/DJI_0001.MP4").exists(),
        "nothing freed"
    );
}

#[test]
fn archive_errs_on_empty_or_unknown_trip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let c = cfg(&lib, &d.path().join("state"), None);

    // unknown trip
    assert!(reel_core::plan_archive(&c, "ghost", |_| {}).is_err());

    // a trip with no raw left (already archived) — nothing to free, no cloud call
    let trip = lib.join("done");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();
    touch(&trip.join("clips/c01.mp4"), 1, 500, 1_700_000_000);
    assert!(reel_core::plan_archive(&c, "done", |_| {}).is_err());
}

#[test]
fn commit_reclaim_only_deletes_card_files() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    let c = cfg(&lib, &state, Some(dcim.clone()));
    seed_imported(
        &c,
        &dcim,
        None,
        "bali",
        "dji",
        "DJI_0001.MP4",
        1,
        1000,
        1_700_000_000,
    );
    let on_card = dcim.join("DJI_0001.MP4");
    // Same bytes, same name-independent size — but sitting in the library, not on
    // a card root. The location guard has to reject it on that alone.
    let off_card = lib.join("precious.mp4");
    touch(&off_card, 1, 1000, 1_700_000_000);

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files, vec![on_card.display().to_string()]);
    let res = reel_core::commit_reclaim(
        &c,
        &[
            off_card.display().to_string(),
            on_card.display().to_string(),
        ],
    )
    .expect("commit ok");
    assert_eq!(res.deleted, 1, "only the card file is removed");
    assert!(!on_card.exists(), "card file deleted");
    assert!(off_card.exists(), "a path off the card is never touched");
}

/// Plan and commit are two separate calls with a confirm dialog between them, and
/// a camera's card mounts at the same path every time. Swapping cards at the
/// dialog must not let the commit delete the *new* card's never-imported footage
/// just because it occupies a planned path.
#[test]
fn commit_reclaim_rechecks_identity_not_just_location() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();

    let c = cfg(&lib, &state, Some(dcim.clone()));
    seed_imported(
        &c,
        &dcim,
        None,
        "bali",
        "dji",
        "DJI_0001.MP4",
        1,
        1000,
        1_700_000_000,
    );
    let planned = dcim.join("DJI_0001.MP4");
    let plan = vec![planned.display().to_string()];

    // The card is swapped: same mount, same camera filename, different footage.
    touch(&planned, 9, 1000, 1_700_500_000);

    let res = reel_core::commit_reclaim(&c, &plan).expect("commit ok");
    assert_eq!(res.deleted, 0, "a different card's clip is not the plan");
    assert!(
        planned.exists(),
        "never-imported footage survives a stale plan"
    );
}

// ---- proof before wipe: the card's bytes against the local copy's ----

/// Larger than the content id's two 4 MiB samples, so a byte in the middle is
/// one the id never reads.
const PAST_THE_ID_SAMPLES: usize = 9 * 1024 * 1024;

fn flip_byte(path: &Path, at: u64) {
    use std::os::unix::fs::FileExt;
    let f = File::options().read(true).write(true).open(path).unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, at).unwrap();
    f.write_all_at(&[b[0] ^ 0xFF], at).unwrap();
}

/// The names in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The copy an import is writing in `dir`, before it is proven and takes the
/// clip's name.
fn partial_in(dir: &Path) -> PathBuf {
    let partials: Vec<String> = names_in(dir)
        .into_iter()
        .filter(|n| n.contains(".partial"))
        .collect();
    assert_eq!(partials.len(), 1, "one copy in progress: {partials:?}");
    dir.join(&partials[0])
}

#[test]
fn import_read_back_refuses_a_copy_that_differs_from_the_card() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("DJI_0001.MP4"), 0xA1, 2_000_000, 1_700_000_000);
    let c = cfg(&lib, &state, Some(dcim.clone()));

    // The last chunk is written: corrupt the copy before anything reads it back.
    let dji = lib.join("bali/jaeho/dji");
    let res = reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |p| {
        if p.checking {
            flip_byte(&partial_in(&dji), 1_000_000);
        }
    });

    assert!(
        res.is_err(),
        "a local copy that differs from the card fails the import"
    );
    assert!(
        !lib.join("bali/jaeho/dji/DJI_0001.MP4").exists(),
        "the bad copy never takes the clip's name"
    );
    assert!(
        Ledger::load(&c.ledger_path()).rows.is_empty(),
        "the bad copy is never recorded"
    );
}

#[test]
fn an_import_that_stops_partway_keeps_the_proofs_it_made() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let (one, two) = (dcim.join("DJI_0001.MP4"), dcim.join("DJI_0002.MP4"));
    touch(&one, 0xA1, 2_000_000, 1_700_000_000);
    touch(&two, 0xB2, 2_000_000, 1_700_000_300);
    let c = cfg(&lib, &state, Some(dcim.clone()));

    // DJI_0001 is copied and proven; DJI_0002's copy then fails its read-back.
    let dji = lib.join("bali/jaeho/dji");
    let res = reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_300, |p| {
        if p.file == "DJI_0002.MP4" && p.checking {
            flip_byte(&partial_in(&dji), 1_000_000);
        }
    });
    assert!(res.is_err());

    let led = Ledger::load(&c.ledger_path());
    assert_eq!(
        led.row_of(&fileid_of(&one).unwrap())
            .and_then(|r| r.proof()),
        Some(blake3::hash(&fs::read(&one).unwrap())),
        "the clip proven before the failure keeps its proof"
    );
    assert!(led.row_of(&fileid_of(&two).unwrap()).is_none());
}

#[test]
fn the_wipe_gate_catches_a_local_copy_that_changed_after_import() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(
        &dcim.join("DJI_0001.MP4"),
        0xA1,
        PAST_THE_ID_SAMPLES,
        1_700_000_000,
    );
    touch(&dcim.join("DJI_0002.MP4"), 0xB2, 2_000_000, 1_700_000_300);
    let c = cfg(&lib, &state, Some(dcim.clone()));
    reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_300, |_| {}).unwrap();

    // Same size, same content id: only the bytes in the middle changed.
    flip_byte(
        &lib.join("bali/jaeho/dji/DJI_0001.MP4"),
        PAST_THE_ID_SAMPLES as u64 / 2,
    );

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(
        plan.files,
        vec![dcim.join("DJI_0002.MP4").display().to_string()],
        "only the clip whose local copy still matches the card is planned"
    );
    let changed = vec![dcim.join("DJI_0001.MP4").display().to_string()];
    assert_eq!(plan.mismatched, changed, "the clip left behind is named");
    assert_eq!(plan.recopy, changed, "its card file can mend it");
}

/// The Matching stage's bar counts bytes, so its total must be what the hashing
/// reads: a local copy per clip, and for a row with no hash its card file too.
#[test]
fn the_reclaims_matching_bar_ends_at_the_bytes_it_hashed() {
    use reel_core::model::WipePhase;
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let dcim = d.path().join("card/DCIM");
    let c = cfg(&lib, &d.path().join("state"), Some(dcim.clone()));
    seed_imported(
        &c,
        &dcim,
        None,
        "bali",
        "dji",
        "DJI_0001.MP4",
        0xA1,
        300_000,
        1_700_000_000,
    );
    let card = dcim.join("DJI_0002.MP4");
    touch(&card, 0xB2, 500_000, 1_700_000_300);
    touch(
        &lib.join("bali/jaeho/dji/DJI_0002.MP4"),
        0xB2,
        500_000,
        1_700_000_300,
    );
    let mut rows = fs::read_to_string(c.ledger_path()).unwrap();
    rows.push_str(&format!(
        "{}\tbali\tjaeho\tdji\tDJI_0002.MP4\t500000\t1700000300\tx\n",
        fileid_of(&card).unwrap()
    ));
    fs::write(c.ledger_path(), rows).unwrap();

    let mut seen: Vec<(u64, u64, u64, u64)> = Vec::new();
    reel_core::plan_reclaim(&c, None, true, |p| {
        if matches!(p.phase, WipePhase::Match) {
            seen.push((p.done, p.total, p.bytes_done, p.bytes_total));
        }
    })
    .unwrap();
    assert!(seen.windows(2).all(|w| w[0].2 <= w[1].2), "{seen:?}");
    assert_eq!(seen.last(), Some(&(2, 2, 1_300_000, 1_300_000)));
}

#[test]
fn the_wipe_gate_refuses_a_legacy_row_until_card_and_copy_are_compared() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let c = cfg(&lib, &state, Some(dcim.clone()));

    // Rows recorded before imports hashed anything: the eight columns, no hash.
    // DJI_0001's local copy is whole; DJI_0002's differs from its card file in a
    // byte the content id never reads.
    let mut rows = String::new();
    for (name, fill, at) in [
        ("DJI_0001.MP4", 0xA1, 1_700_000_000),
        ("DJI_0002.MP4", 0xB2, 1_700_000_300),
    ] {
        let card = dcim.join(name);
        let local = lib.join("bali/jaeho/dji").join(name);
        touch(&card, fill, PAST_THE_ID_SAMPLES, at);
        touch(&local, fill, PAST_THE_ID_SAMPLES, at);
        let id = fileid_of(&card).unwrap();
        rows.push_str(&format!(
            "{id}\tbali\tjaeho\tdji\t{name}\t{PAST_THE_ID_SAMPLES}\t{at}\tx\n"
        ));
    }
    flip_byte(
        &lib.join("bali/jaeho/dji/DJI_0002.MP4"),
        PAST_THE_ID_SAMPLES as u64 / 2,
    );
    fs::write(c.ledger_path(), rows).unwrap();
    let (one, two) = (dcim.join("DJI_0001.MP4"), dcim.join("DJI_0002.MP4"));

    let res =
        reel_core::commit_reclaim(&c, &[one.display().to_string(), two.display().to_string()])
            .expect("commit ok");
    assert_eq!(res.deleted, 0, "a row with no recorded hash clears nothing");
    assert!(one.exists() && two.exists());

    // Planning compares each legacy clip's card file with its local copy whole.
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files, vec![one.display().to_string()]);
    assert_eq!(
        plan.mismatched,
        vec![two.display().to_string()],
        "DJI_0002's copy is not the card's"
    );
    assert!(
        plan.recopy.is_empty(),
        "with no hash recorded, nothing says whether the card or the copy is right"
    );

    // The match is recorded, so the gate now passes DJI_0001 and only it.
    let ledger = fs::read_to_string(c.ledger_path()).unwrap();
    let hash_of = |name: &str| {
        ledger
            .lines()
            .find(|l| l.contains(name))
            .and_then(|l| l.split('\t').nth(8))
            .map(str::to_string)
    };
    let whole = blake3::hash(&fs::read(&one).unwrap()).to_hex().to_string();
    assert_eq!(hash_of("DJI_0001.MP4"), Some(whole));
    assert_eq!(hash_of("DJI_0002.MP4"), None);
    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 1);
    assert!(!one.exists() && two.exists());
}

#[test]
fn commit_reclaim_refuses_a_local_copy_that_changed_after_the_plan() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("DJI_0001.MP4");
    touch(&card, 0xA1, PAST_THE_ID_SAMPLES, 1_700_000_000);
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |_| {}).unwrap();
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files.len(), 1);

    // The copy changes while the confirm dialog is open.
    flip_byte(
        &lib.join("bali/jaeho/dji/DJI_0001.MP4"),
        PAST_THE_ID_SAMPLES as u64 / 2,
    );
    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 0, "the plan's proof no longer holds");
    assert!(card.exists());
}

#[test]
fn commit_reclaim_refuses_a_swapped_card_whose_clip_has_a_proof_of_its_own() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("DJI_0001.MP4");
    let c = cfg(&lib, &state, Some(dcim));

    // Card 2's clip was imported into fiji earlier, and its local copy has since
    // changed. Card 1 then holds a clip at the same mount path and name.
    touch(&card, 0xB2, PAST_THE_ID_SAMPLES, 1_700_100_000);
    reel_core::import_window(&c, "fiji", 1_700_100_000, 1_700_100_000, |_| {}).unwrap();
    let card2 = fs::read(&card).unwrap();
    flip_byte(
        &lib.join("fiji/jaeho/dji/DJI_0001.MP4"),
        PAST_THE_ID_SAMPLES as u64 / 2,
    );
    touch(&card, 0xA1, PAST_THE_ID_SAMPLES, 1_700_000_000);
    reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |_| {}).unwrap();
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files, vec![card.display().to_string()]);

    // Card 2 goes back in while the dialog is open.
    fs::write(&card, &card2).unwrap();
    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 0, "card 2's clip is not the one planned");
    assert!(card.exists());
}

/// What an import from before same-name suffixes did with `card`, a clip named
/// like one already in `trip`: it copied the card's bytes over that clip's library
/// copy and added a second ledger row for the same path. Libraries imported then
/// can still hold this.
fn import_over_the_same_name(c: &Config, card: &Path, trip: &str, cam: &str) {
    let name = card.file_name().unwrap().to_str().unwrap();
    fs::copy(card, c.lib.join(trip).join("jaeho").join(cam).join(name)).unwrap();
    let bytes = fs::read(card).unwrap();
    let mut rows = fs::read_to_string(c.ledger_path()).unwrap();
    rows.push_str(&format!(
        "{}\t{trip}\tjaeho\t{cam}\t{name}\t{}\t{}\tx\t{}\n",
        fileid_of(card).unwrap(),
        bytes.len(),
        captured_at(card),
        blake3::hash(&bytes).to_hex()
    ));
    fs::write(c.ledger_path(), rows).unwrap();
}

#[test]
fn commit_reclaim_refuses_a_swapped_card_whose_clip_shares_the_planned_local_copy() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("DJI_0001.MP4");
    let c = cfg(&lib, &state, Some(dcim));

    // Two cards from one camera, each with a DJI_0001.MP4 of one size, both
    // imported into bali by a build that wrote the second over the first one's
    // local copy.
    touch(&card, 0xA1, 2_000_000, 1_700_000_000);
    reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |_| {}).unwrap();
    let card1 = fs::read(&card).unwrap();
    touch(&card, 0xB2, 2_000_000, 1_700_100_000);
    import_over_the_same_name(&c, &card, "bali", "dji");
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files, vec![card.display().to_string()]);

    // Card 1 goes back in at the dialog. Its row points at the same local copy,
    // unchanged since the plan, which holds card 2's clip, not card 1's.
    fs::write(&card, &card1).unwrap();
    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 0, "card 1's clip is not the one planned");
    assert!(card.exists());
}

/// A card holding `DJI_0001.MP4`, larger than the content id's samples, imported
/// into "bali" and then changed in the middle of its local copy.
fn imported_then_changed_locally() -> (tempfile::TempDir, Config, PathBuf, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("DJI_0001.MP4");
    touch(&card, 0xA1, PAST_THE_ID_SAMPLES, 1_700_000_000);
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |_| {}).unwrap();
    let local = lib.join("bali/jaeho/dji/DJI_0001.MP4");
    flip_byte(&local, PAST_THE_ID_SAMPLES as u64 / 2);
    (d, c, card, local)
}

#[test]
fn a_reclaim_that_can_clear_nothing_still_says_which_clips_stay_and_why() {
    let (_d, c, card, local) = imported_then_changed_locally();
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {})
        .expect("a plan that names the clip, not an error telling you to import it");
    assert!(plan.files.is_empty());
    assert_eq!(plan.mismatched, vec![card.display().to_string()]);

    fs::remove_file(&local).unwrap();
    let plan = reel_core::plan_reclaim(&c, None, false, |_| {}).expect("plan ok");
    assert!(plan.files.is_empty() && plan.mismatched.is_empty());
    assert_eq!(plan.missing_locally, 1);
}

#[test]
fn recopy_from_card_mends_a_local_copy_that_changed_after_import() {
    let (_d, c, card, local) = imported_then_changed_locally();
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");

    let mut checked = false;
    let res = reel_core::recopy_from_card(&c, &plan.recopy, |p| checked |= p.checking)
        .expect("recopy ok");
    assert_eq!((res.copied, res.left.len()), (1, 0));
    assert!(checked, "the copy is checked as an import's is");
    assert!(fs::read(&local).unwrap() == fs::read(&card).unwrap());

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files, vec![card.display().to_string()]);
}

#[test]
fn recopy_leaves_the_local_copy_when_the_card_changed_too() {
    let (_d, c, card, local) = imported_then_changed_locally();
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    // The card file no longer holds what the import recorded either: neither
    // copy is known to be the clip, so neither is replaced.
    flip_byte(&card, PAST_THE_ID_SAMPLES as u64 / 2 + 1);
    let before = fs::read(&local).unwrap();

    let res = reel_core::recopy_from_card(&c, &plan.recopy, |_| {}).expect("recopy ok");
    assert_eq!(res.copied, 0);
    assert_eq!(res.left.len(), 1, "{:?}", res.left);
    assert!(fs::read(&local).unwrap() == before);
    assert_eq!(
        names_in(local.parent().unwrap()),
        vec!["DJI_0001.MP4"],
        "no temp left behind"
    );
}

#[test]
fn recopy_refuses_a_clip_that_shares_its_local_name_with_another() {
    // Two clips named alike in two camera folders, imported by a build that put
    // them at one local path, the second over the first. Copying the first again
    // would overwrite the second.
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let (a, b) = (
        dcim.join("100MEDIA/DJI_0001.MP4"),
        dcim.join("101MEDIA/DJI_0001.MP4"),
    );
    touch(&a, 0xA1, 2_000_000, 1_700_000_000);
    touch(&b, 0xB2, 2_000_000, 1_700_000_300);
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |_| {}).unwrap();
    import_over_the_same_name(&c, &b, "bali", "dji");
    let local = lib.join("bali/jaeho/dji/DJI_0001.MP4");
    let held = fs::read(&local).unwrap();

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.mismatched.len(), 1);
    assert!(plan.recopy.is_empty());
    let res = reel_core::recopy_from_card(&c, &plan.mismatched, |_| {}).expect("recopy ok");
    assert_eq!((res.copied, res.left.len()), (0, 1));
    assert!(fs::read(&local).unwrap() == held);
}

// ---- one name, two clips: the second takes the next free -N name ----

const FIRST: i64 = 1_700_000_000;
const AFTER_REFORMAT: i64 = 1_700_100_000;

/// The card after it was cleared and reformatted: the camera's counter restarts,
/// and a different clip of the same size takes the first clip's name.
fn reformat_with_a_new_clip(card: &Path) -> Vec<u8> {
    touch(card, 0xB2, 3_000_000, AFTER_REFORMAT);
    fs::read(card).unwrap()
}

/// Where the ledger says `card`'s clip has its library copy.
fn recorded_copy(c: &Config, card: &Path) -> PathBuf {
    let ledger = Ledger::load(&c.ledger_path());
    let row = ledger
        .row_of(&fileid_of(card).unwrap())
        .expect("the clip is recorded");
    c.lib
        .join(&row.trip)
        .join(&row.person)
        .join(&row.camera)
        .join(&row.base)
}

#[test]
fn a_reformatted_card_imported_into_the_same_trip_keeps_both_clips() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();

    let second = reformat_with_a_new_clip(&card);
    let res = reel_core::import_window(&c, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {})
        .expect("import ok");
    assert_eq!(res.copied, 1);
    assert_eq!(res.renamed, vec!["GX010001-2.MP4"], "the summary names it");

    let gopro = lib.join("bali/jaeho/gopro");
    assert!(
        fs::read(gopro.join("GX010001.MP4")).unwrap() == first,
        "the first clip's library copy is untouched"
    );
    assert_eq!(names_in(&gopro), vec!["GX010001-2.MP4", "GX010001.MP4"]);
    assert_eq!(
        recorded_copy(&c, &card),
        gopro.join("GX010001-2.MP4"),
        "the ledger records the name the copy was written under"
    );
    assert!(fs::read(gopro.join("GX010001-2.MP4")).unwrap() == second);
    let ledger = Ledger::load(&c.ledger_path());
    let row = ledger.row_of(&fileid_of(&card).unwrap()).unwrap();
    assert_eq!(row.proof(), Some(blake3::hash(&second)));

    // The reclaim proves the card's clip against the copy under its new name.
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.files, vec![card.display().to_string()]);
    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 1);
    assert!(fs::read(gopro.join("GX010001.MP4")).unwrap() == first);
    assert!(fs::read(gopro.join("GX010001-2.MP4")).unwrap() == second);
}

#[test]
fn two_folders_on_one_card_with_one_clip_name_keep_both_clips() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let (a, b) = (
        dcim.join("100MEDIA/DJI_0001.MP4"),
        dcim.join("101MEDIA/DJI_0001.MP4"),
    );
    touch(&a, 0xA1, 2_000_000, FIRST);
    touch(&b, 0xB2, 2_000_000, FIRST + 300);
    let (bytes_a, bytes_b) = (fs::read(&a).unwrap(), fs::read(&b).unwrap());
    let c = cfg(&lib, &state, Some(dcim));

    let res = reel_core::import_window(&c, "bali", FIRST, FIRST + 300, |_| {}).expect("import ok");
    assert_eq!(res.copied, 2);
    let dji = lib.join("bali/jaeho/dji");
    assert_eq!(names_in(&dji), vec!["DJI_0001-2.MP4", "DJI_0001.MP4"]);
    let (copy_a, copy_b) = (recorded_copy(&c, &a), recorded_copy(&c, &b));
    assert!(
        fs::read(&copy_a).unwrap() == bytes_a,
        "{}",
        copy_a.display()
    );
    assert!(
        fs::read(&copy_b).unwrap() == bytes_b,
        "{}",
        copy_b.display()
    );

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(
        plan.files.len(),
        2,
        "both clips are proven: {:?}",
        plan.mismatched
    );
    let res = reel_core::commit_reclaim(&c, &plan.files).expect("commit ok");
    assert_eq!(res.deleted, 2);
    assert!(fs::read(&copy_a).unwrap() == bytes_a);
    assert!(fs::read(&copy_b).unwrap() == bytes_b);
}

#[test]
fn a_reimport_of_the_same_bytes_finds_its_copy_under_either_name() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reformat_with_a_new_clip(&card);
    reel_core::import_window(&c, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    let gopro = lib.join("bali/jaeho/gopro");

    // The ledger is gone, as for footage copied in before reel kept one: each card
    // finds its clip's copy and records it, whichever name it has, and copies nothing.
    fs::remove_file(c.ledger_path()).unwrap();
    let again = reel_core::import_window(&c, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {})
        .expect("re-import ok");
    assert_eq!((again.copied, again.skipped_here), (0, 1));
    assert_eq!(recorded_copy(&c, &card), gopro.join("GX010001-2.MP4"));

    touch(&card, 0xA1, 3_000_000, FIRST);
    let again = reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).expect("re-import ok");
    assert_eq!((again.copied, again.skipped_here), (0, 1));
    assert_eq!(recorded_copy(&c, &card), gopro.join("GX010001.MP4"));
    assert_eq!(
        names_in(&gopro),
        vec!["GX010001-2.MP4", "GX010001.MP4"],
        "no third copy"
    );
}

#[test]
fn copy_again_mends_a_numbered_copy_and_leaves_the_other_clip_alone() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, PAST_THE_ID_SAMPLES, FIRST);
    let first = fs::read(&card).unwrap();
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    touch(&card, 0xB2, PAST_THE_ID_SAMPLES, AFTER_REFORMAT);
    let second = fs::read(&card).unwrap();
    reel_core::import_window(&c, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    let gopro = lib.join("bali/jaeho/gopro");
    flip_byte(
        &gopro.join("GX010001-2.MP4"),
        PAST_THE_ID_SAMPLES as u64 / 2,
    );

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    assert_eq!(plan.recopy, vec![card.display().to_string()]);
    let res = reel_core::recopy_from_card(&c, &plan.recopy, |_| {}).expect("recopy ok");
    assert_eq!(res.copied, 1);
    assert!(fs::read(gopro.join("GX010001-2.MP4")).unwrap() == second);
    assert!(
        fs::read(gopro.join("GX010001.MP4")).unwrap() == first,
        "the clip that had the name first is untouched"
    );
}

#[test]
fn a_name_only_the_cloud_records_hold_is_not_reused() {
    // A clip shared and then archived before reel kept a ledger: no local file and
    // no ledger row, only the cloud baseline or the cached cloud listing knows it.
    for record in ["synced", "cloud"] {
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("Videos");
        let state = d.path().join("state");
        let dcim = d.path().join("card/DCIM");
        fs::create_dir_all(state.join(record)).unwrap();
        fs::write(
            state.join(record).join("bali.tsv"),
            "jaeho/gopro/GX010001.MP4\t3000000\n",
        )
        .unwrap();
        touch(&dcim.join("GX010001.MP4"), 0xB2, 3_000_000, FIRST);
        let c = cfg(&lib, &state, Some(dcim));

        let res = reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).expect("import ok");
        assert_eq!(res.renamed, vec!["GX010001-2.MP4"], "held by {record}");
    }
}

#[test]
fn an_imported_clip_has_the_mode_any_new_file_gets() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("DJI_0001.MP4"), 0xA1, 2_000_000, FIRST);
    let c = cfg(&lib, &state, Some(dcim));
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();

    let dji = lib.join("bali/jaeho/dji");
    File::create(dji.join("new")).unwrap();
    let mode = |name: &str| fs::metadata(dji.join(name)).unwrap().permissions().mode();
    assert_eq!(
        format!("{:o}", mode("DJI_0001.MP4")),
        format!("{:o}", mode("new"))
    );
}

#[test]
fn a_card_holding_one_clip_twice_copies_it_once() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("100MEDIA/DJI_0001.MP4"), 0xA1, 2_000_000, FIRST);
    touch(&dcim.join("101MEDIA/DJI_0001.MP4"), 0xA1, 2_000_000, FIRST);
    let c = cfg(&lib, &state, Some(dcim));

    let res = reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).expect("import ok");
    assert_eq!((res.copied, res.skipped_here), (1, 1));
    assert_eq!(names_in(&lib.join("bali/jaeho/dji")), vec!["DJI_0001.MP4"]);
}

#[test]
fn two_imports_racing_for_one_name_each_keep_their_clip() {
    // Two cards in two readers, each holding a DJI_0001.MP4, imported into one
    // trip at once. The first import has written its copy and is about to give it
    // a name when the second import names its own.
    use std::sync::mpsc;
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let (dcim_a, dcim_b) = (d.path().join("card-a/DCIM"), d.path().join("card-b/DCIM"));
    let (a, b) = (dcim_a.join("DJI_0001.MP4"), dcim_b.join("DJI_0001.MP4"));
    touch(&a, 0xA1, 2_000_000, FIRST);
    touch(&b, 0xB2, 2_000_000, FIRST);
    let (ca, cb) = (
        cfg(&lib, &state, Some(dcim_a)),
        cfg(&lib, &state, Some(dcim_b)),
    );

    let (written, wait_for_written) = mpsc::channel();
    let (named, wait_for_named) = mpsc::channel();
    let first = std::thread::spawn(move || {
        reel_core::import_window(&ca, "bali", FIRST, FIRST, |p| {
            if p.checking {
                written.send(()).unwrap();
                wait_for_named.recv().unwrap();
            }
        })
    });
    wait_for_written.recv().unwrap();
    let second = reel_core::import_window(&cb, "bali", FIRST, FIRST, |_| {});
    named.send(()).unwrap();
    let first = first.join().unwrap();

    assert_eq!(second.expect("the second import ok").copied, 1);
    assert_eq!(first.expect("the first import ok").copied, 1);
    let dji = lib.join("bali/jaeho/dji");
    assert_eq!(names_in(&dji), vec!["DJI_0001-2.MP4", "DJI_0001.MP4"]);
    assert_eq!(recorded_copy(&cb, &b), dji.join("DJI_0001.MP4"));
    assert_eq!(recorded_copy(&cb, &a), dji.join("DJI_0001-2.MP4"));
    assert!(fs::read(dji.join("DJI_0001.MP4")).unwrap() == fs::read(&b).unwrap());
    assert!(fs::read(dji.join("DJI_0001-2.MP4")).unwrap() == fs::read(&a).unwrap());
}

#[test]
fn one_clip_imported_twice_at_once_is_kept_once() {
    // As above, but both readers hold the same clip: the import that names its
    // copy second finds the first one's and keeps that.
    use std::sync::mpsc;
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let (dcim_a, dcim_b) = (d.path().join("card-a/DCIM"), d.path().join("card-b/DCIM"));
    let (a, b) = (dcim_a.join("DJI_0001.MP4"), dcim_b.join("DJI_0001.MP4"));
    touch(&a, 0xA1, 2_000_000, FIRST);
    touch(&b, 0xA1, 2_000_000, FIRST);
    let (ca, cb) = (
        cfg(&lib, &state, Some(dcim_a)),
        cfg(&lib, &state, Some(dcim_b)),
    );

    let (written, wait_for_written) = mpsc::channel();
    let (named, wait_for_named) = mpsc::channel();
    let first = std::thread::spawn(move || {
        reel_core::import_window(&ca, "bali", FIRST, FIRST, |p| {
            if p.checking {
                written.send(()).unwrap();
                wait_for_named.recv().unwrap();
            }
        })
    });
    wait_for_written.recv().unwrap();
    let second = reel_core::import_window(&cb, "bali", FIRST, FIRST, |_| {});
    named.send(()).unwrap();
    let first = first.join().unwrap();

    assert!(second.expect("the second import ok").renamed.is_empty());
    assert!(first.expect("the first import ok").renamed.is_empty());
    let dji = lib.join("bali/jaeho/dji");
    assert_eq!(names_in(&dji), vec!["DJI_0001.MP4"]);
    assert_eq!(recorded_copy(&cb, &a), dji.join("DJI_0001.MP4"));
}

#[test]
fn an_import_removes_the_copy_a_killed_import_of_the_clip_left() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("GX010001.MP4"), 0xA1, 2_000_000, FIRST);
    let gopro = lib.join("bali/jaeho/gopro");
    let abandoned = gopro.join("GX010001.MP4.partial.AbC123");
    let live = gopro.join("GX010001.MP4.partial.Live01");
    touch(&abandoned, 0xA1, 1_000_000, FIRST);
    touch(&live, 0xA1, 1_000_000, FIRST);
    let writer = File::open(&live).unwrap();
    writer.lock().unwrap();
    let c = cfg(&lib, &state, Some(dcim));

    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).expect("import ok");
    assert_eq!(
        names_in(&gopro),
        vec!["GX010001.MP4", "GX010001.MP4.partial.Live01"],
        "the copy no live import holds is gone, the one being written stays"
    );
}

#[test]
fn share_leaves_out_a_copy_an_import_never_finished() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping push test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    let gopro = trip.join("jaeho/gopro");
    touch(&gopro.join("GX010001.MP4"), 1, 2_000_000, FIRST);
    touch(
        &gopro.join("GX010002.MP4.partial.AbC123"),
        2,
        1_000_000,
        FIRST,
    );
    touch(&gopro.join("GX010003.partial"), 3, 1_000_000, FIRST);
    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    assert_eq!(
        names_in(&cloud.join("bali/jaeho/gopro")),
        vec!["GX010001.MP4"]
    );
    assert_eq!(
        reel_core::trips::trip_meta(&trip, "share").as_deref(),
        Some("shared")
    );
}

#[test]
fn share_never_pushes_a_second_clip_over_the_first_ones_cloud_copy() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping same-name share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("first share ok");

    let second = reformat_with_a_new_clip(&card);
    reel_core::import_window(&c, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("second share ok");

    let up = cloud.join("bali/jaeho/gopro");
    assert!(
        fs::read(up.join("GX010001.MP4")).unwrap() == first,
        "the first clip's cloud copy is untouched"
    );
    assert!(fs::read(up.join("GX010001-2.MP4")).unwrap() == second);
}

/// A second computer: its own library, state and card, sharing into the same cloud.
fn another_computer(d: &Path, cloud: &Path) -> (Config, PathBuf) {
    let dcim = d.join("other/card/DCIM");
    fs::create_dir_all(d.join("other/state")).unwrap();
    let mut c = cfg(
        &d.join("other/Videos"),
        &d.join("other/state"),
        Some(dcim.clone()),
    );
    c.remote = cloud.display().to_string();
    (c, dcim.join("GX010001.MP4"))
}

/// Import keeps a new clip off the names its records give other clips, but a
/// computer whose records don't know the cloud's names (another computer, or one
/// whose state folder was lost) imported a different clip under a name the cloud
/// held, and Share's `rclone copy` replaced the cloud's clip with it (#61).
#[test]
fn share_never_replaces_a_cloud_clip_its_records_dont_know() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping unknown cloud name share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(d.path().join("state")).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let mut c = cfg(
        &d.path().join("Videos"),
        &d.path().join("state"),
        Some(dcim),
    );
    c.remote = cloud.display().to_string();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("first share ok");

    let (other, other_card) = another_computer(d.path(), &cloud);
    reformat_with_a_new_clip(&other_card);
    reel_core::import_window(&other, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    let err = reel_core::push_trip(&other, "bali", |_| {}).expect_err("Share refuses");

    assert!(
        fs::read(cloud.join("bali/jaeho/gopro/GX010001.MP4")).unwrap() == first,
        "the cloud's clip is untouched"
    );
    assert!(err.contains("bali/jaeho/gopro/GX010001.MP4"), "{err}");
    // Its row records the new clip, not the cloud's: neither ours nor a stray.
    assert!(
        err.contains("another clip's only copy") && !err.contains("damaged copy"),
        "{err}"
    );
    assert_eq!(
        reel_core::trips::trip_meta(&other.lib.join("bali"), "share"),
        None,
        "the trip is not marked shared"
    );
}

/// The refusal above must not catch a clip the cloud already holds: the same card
/// imported on a second computer shares as already up, even when that copy lost
/// the card's file time, which makes `--immutable` fail the upload.
#[test]
fn share_of_a_clip_the_cloud_already_holds_from_another_computer_succeeds() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping same-clip share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (one, card) = another_computer(&d.path().join("one"), &cloud);
    let (two, card_two) = another_computer(&d.path().join("two"), &cloud);
    touch(&card, 0xA1, 3_000_000, FIRST);
    touch(&card_two, 0xA1, 3_000_000, FIRST);
    reel_core::import_window(&one, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&one, "bali", |_| {}).expect("first share ok");
    reel_core::import_window(&two, "bali", FIRST, FIRST, |_| {}).unwrap();
    File::options()
        .write(true)
        .open(two.lib.join("bali/jaeho/gopro/GX010001.MP4"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(AFTER_REFORMAT as u64))
        .unwrap();

    let r = reel_core::push_trip(&two, "bali", |_| {}).expect("second share ok");
    assert_eq!((r.files, r.uploaded), (1, 0), "nothing went up again");
}

/// An archived trip still lists its clips in the cloud, in capture order, with the
/// content ids that key their cached posters, so the dashboard can show its
/// footage with nothing coming back down (#17).
#[test]
fn an_archived_trip_lists_its_cloud_clips_in_capture_order_with_their_poster_keys() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping archived listing test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card.with_file_name("GX010002.MP4"), 0xA2, 2_000_000, FIRST);
    touch(&card, 0xA1, 2_000_000, FIRST + 60);
    reel_core::import_window(&c, "bali", FIRST, FIRST + 60, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive ok");

    let ledger = Ledger::load(&c.ledger_path());
    let id = |name: &str| {
        ledger
            .rows
            .iter()
            .find(|r| r.base == name)
            .map(|r| r.id.clone())
    };
    let want = vec![
        ("GX010002.MP4".to_string(), id("GX010002.MP4"), Some(FIRST)),
        (
            "GX010001.MP4".to_string(),
            id("GX010001.MP4"),
            Some(FIRST + 60),
        ),
    ];
    let listed = || {
        reel_core::cloud_clips(&c, "bali")
            .unwrap()
            .clips
            .into_iter()
            .map(|k| (k.item.name, k.fileid, k.captured))
            .collect::<Vec<_>>()
    };
    assert!(want.iter().all(|(_, id, _)| id.is_some()));
    assert_eq!(
        listed(),
        want,
        "from the baseline, before any cloud listing"
    );
    assert_eq!(card_in_cloud(&c, "bali"), 2);
    reel_core::sync_status(&c, "bali", true).expect("cloud listing ok");
    assert_eq!(listed(), want, "from the cached cloud listing");
    assert_eq!(card_in_cloud(&c, "bali"), 2);
}

/// The dashboard card's "N in cloud" for `trip`.
fn card_in_cloud(c: &Config, trip: &str) -> usize {
    list_trips(c)
        .into_iter()
        .find(|t| t.name == trip)
        .map(|t| t.sync.cloud_only)
        .unwrap()
}

/// One clip imported into `bali` from a card, shared and archived, on a fresh
/// computer sharing into `cloud`; `before_share` runs between import and Share.
fn archive_one_clip(d: &Path, cloud: &Path, before_share: impl FnOnce(&Config)) -> Config {
    let (c, card) = another_computer(d, cloud);
    touch(&card, 0xA1, 2_000_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    before_share(&c);
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive ok");
    c
}

/// A cloud listing taken before a Share (a Sync while the trip's cloud folder was
/// still empty) kept counting the shared clips as gone, since only a live listing
/// rewrote it: the archived trip read "0 in cloud" and listed nothing.
#[test]
fn an_archived_trip_still_lists_clips_shared_after_its_cloud_was_listed_empty() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping stale listing test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let c = archive_one_clip(d.path(), &d.path().join("cloud"), |c| {
        reel_core::sync_status(c, "bali", true).expect("listing of an empty cloud ok");
    });
    assert_eq!(reel_core::cloud_clips(&c, "bali").unwrap().clips.len(), 1);
    assert_eq!(card_in_cloud(&c, "bali"), 1);
}

/// A trip archived by the old script, or one whose state folder was lost, has no
/// baseline or cloud listing; the ledger still knows the clips archive freed.
#[test]
fn an_archived_trip_with_no_sync_records_lists_the_clips_its_ledger_knows() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping no-records test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let c = archive_one_clip(d.path(), &d.path().join("cloud"), |_| {});
    fs::remove_file(c.base_path("bali")).unwrap();
    let _ = fs::remove_file(c.cloud_cache_path("bali"));
    let clips = reel_core::cloud_clips(&c, "bali").unwrap().clips;
    assert_eq!(clips.len(), 1);
    assert!(clips[0].fileid.is_some() && clips[0].captured == Some(FIRST));
    assert_eq!(card_in_cloud(&c, "bali"), 1);
}

/// An archived trip renamed offline: until the rename replays, its footage is in
/// the cloud under the old name. The card, the trip's footage and the Sync panel
/// that Restore opens must count it alike, or Restore opens a panel with nothing
/// to restore.
#[test]
fn an_archived_trip_renamed_offline_offers_restore_where_it_lists_its_clips() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping renamed archive test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let c = archive_one_clip(d.path(), &d.path().join("cloud"), |_| {});
    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_z:cloud".into();
    reel_core::rename_trip(&c_off, "bali", "flores").expect("rename queued offline");

    assert_eq!(card_in_cloud(&c, "flores"), 1);
    assert_eq!(reel_core::cloud_clips(&c, "flores").unwrap().clips.len(), 1);
    for refresh in [false, true] {
        let s = reel_core::sync_status(&c, "flores", refresh).unwrap();
        assert_eq!(
            s.cloud_only.len(),
            1,
            "Sync offers it back (refresh {refresh})"
        );
    }
}

/// A baseline file left empty (a prune of a trip archived by the old script) is
/// no record of the cloud either; the ledger still knows what archive freed.
#[test]
fn an_archived_trip_with_an_empty_baseline_lists_the_clips_its_ledger_knows() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping empty baseline test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let c = archive_one_clip(d.path(), &d.path().join("cloud"), |_| {});
    fs::write(c.base_path("bali"), "").unwrap();
    let _ = fs::remove_file(c.cloud_cache_path("bali"));
    assert_eq!(reel_core::cloud_clips(&c, "bali").unwrap().clips.len(), 1);
    assert_eq!(card_in_cloud(&c, "bali"), 1);
}

/// Archive keeps a poster of each clip it frees, so the trip's footage can be
/// looked through afterwards, whether or not a view had drawn it before.
#[test]
fn archive_keeps_a_poster_of_every_clip_it_frees() {
    if !have_rclone() || !have_ffmpeg() {
        eprintln!("rclone or ffmpeg not found; skipping archive poster test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (c, card) = another_computer(d.path(), &d.path().join("cloud"));
    fs::create_dir_all(card.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x240:rate=15:duration=2")
        .args(["-pix_fmt", "yuv420p", "-f", "mp4"])
        .arg(&card)
        .status()
        .is_ok_and(|s| s.success());
    assert!(made, "ffmpeg should synth a test clip");
    File::options()
        .write(true)
        .open(&card)
        .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(FIRST as u64)))
        .unwrap();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    let id = Ledger::load(&c.ledger_path()).rows[0].id.clone();
    let poster = reel_core::thumbs::poster_path(&c, &id);
    assert!(!poster.exists(), "no view drew it");

    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive ok");
    assert!(poster.is_file(), "archive kept its poster");
}

/// rclone's output for `rclone <args>`, which must succeed.
fn rclone_out(args: &[&str]) -> Vec<u8> {
    let out = std::process::Command::new("rclone")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "rclone {args:?} failed");
    out.stdout
}

/// A cloud with no hash in common with the library (rclone's crypt, here over a
/// local folder) checks by size alone, so the upload's refusal of a different
/// clip of the same size is all that stands between it and a trip marked shared
/// without that clip.
#[test]
fn share_on_a_cloud_without_hashes_never_passes_a_refused_clip_as_shared() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping hashless cloud share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let under = d.path().join("cloud");
    fs::create_dir_all(&under).unwrap();
    let password = String::from_utf8(rclone_out(&["obscure", "reel"])).unwrap();
    let crypt = format!(
        ":crypt,remote={},password={}:",
        under.display(),
        password.trim()
    );
    let (mut one, card) = another_computer(&d.path().join("one"), &under);
    let (mut two, card_two) = another_computer(&d.path().join("two"), &under);
    one.remote = crypt.clone();
    two.remote = crypt.clone();
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    reel_core::import_window(&one, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&one, "bali", |_| {}).expect("first share ok");

    reformat_with_a_new_clip(&card_two);
    reel_core::import_window(&two, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    let err = reel_core::push_trip(&two, "bali", |_| {}).expect_err("Share refuses");

    assert!(err.contains("bali/jaeho/gopro/GX010001.MP4"), "{err}");
    assert_eq!(
        reel_core::trips::trip_meta(&two.lib.join("bali"), "share"),
        None
    );
    let up = format!("{crypt}bali/jaeho/gopro/GX010001.MP4");
    assert!(
        rclone_out(&["cat", &up]) == first,
        "the cloud's clip is untouched"
    );
}

/// Move mirrors itself in the cloud with `rclone moveto`, which replaced a
/// different file at the destination, so a computer whose records didn't know
/// the destination trip's cloud names moved its clip over another's only copy.
#[test]
fn a_move_never_replaces_a_cloud_clip_its_records_dont_know() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping unknown cloud name move test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (one, card) = another_computer(&d.path().join("one"), &cloud);
    let (two, card_two) = another_computer(&d.path().join("two"), &cloud);
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    reel_core::import_window(&one, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&one, "bali", |_| {}).expect("bali share ok");
    let second = reformat_with_a_new_clip(&card_two);
    reel_core::import_window(&two, "java", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    reel_core::push_trip(&two, "java", |_| {}).expect("java share ok");

    let master = two.lib.join("java/jaeho/gopro/GX010001.MP4");
    let r = reel_core::move_clips(&two, &[master.display().to_string()], "bali").unwrap();

    assert!(
        !r.cloud_synced,
        "the cloud move is refused and stays queued"
    );
    assert!(fs::read(cloud.join("bali/jaeho/gopro/GX010001.MP4")).unwrap() == first);
    assert!(fs::read(cloud.join("java/jaeho/gopro/GX010001.MP4")).unwrap() == second);
}

/// A clip whose bad library copy was shared, then mended by Copy again: the cloud
/// holds a bad copy that this computer shared, and the refusal says to delete it
/// rather than calling it another clip's.
#[test]
fn share_after_copy_again_says_the_cloud_copy_this_computer_shared_is_the_bad_one() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping Copy again share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    // Past both 4 MiB ends of the content id, so the damage leaves the id alone,
    // as it does in a real clip of any length.
    touch(&card, 0xA1, 10_000_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    flip_byte(&c.lib.join("bali/jaeho/gopro/GX010001.MP4"), 5_000_000);
    reel_core::push_trip(&c, "bali", |_| {}).expect("the bad copy shares");
    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).unwrap();
    reel_core::recopy_from_card(&c, &plan.recopy, |_| {}).expect("Copy again ok");

    let err = reel_core::push_trip(&c, "bali", |_| {}).expect_err("Share refuses");
    assert!(
        err.contains("this computer shared it") && err.contains("rclone deletefile"),
        "{err}"
    );
    assert!(!err.contains("another clip's only copy"), "{err}");
}

/// An older build's Move of a file two rows recorded could leave the file holding
/// one clip, under either clip's row, with the other clip's only copy in the cloud
/// (#62). When the two clips have one size, the refusal above took the cloud's
/// file for a bad copy this computer shared and said to delete it.
#[test]
fn share_never_says_to_delete_a_cloud_clip_that_isnt_the_one_your_file_holds() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping wrong-row share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("first share ok");
    let file = c.lib.join("bali/jaeho/gopro/GX010001.MP4");
    fs::write(&file, vec![0xB1; 3_000_000]).unwrap();

    let refusal = |says: &str| {
        let err = reel_core::push_trip(&c, "bali", |_| {}).expect_err("Share refuses");
        assert!(!err.contains("rclone deletefile"), "{err}");
        assert!(err.contains(says), "{err}");
        assert!(fs::read(cloud.join("bali/jaeho/gopro/GX010001.MP4")).unwrap() == first);
    };
    // The row and the cloud are the first clip; only the file differs, so the
    // file is what moves, without the row (#70).
    refusal("a damaged copy of it");
    let held = fileid_of(&file).unwrap();
    Ledger::update(&c.ledger_path(), |l| l.rows[0].id = held.clone()).unwrap();
    refusal("another clip's only copy");
}

#[test]
fn a_clip_imported_into_an_archived_trip_never_takes_an_archived_clips_name() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping archived same-name test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive ok");
    let gopro = lib.join("bali/jaeho/gopro");
    assert!(!gopro.exists(), "archiving freed the local copy");

    // The cloud now holds the only copy of the first clip, under its name.
    let second = reformat_with_a_new_clip(&card);
    reel_core::import_window(&c, "bali", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");

    let up = cloud.join("bali/jaeho/gopro");
    assert!(
        fs::read(up.join("GX010001.MP4")).unwrap() == first,
        "the archived clip's only copy is untouched"
    );
    assert!(fs::read(up.join("GX010001-2.MP4")).unwrap() == second);
    assert_eq!(names_in(&gopro), vec!["GX010001-2.MP4"]);
}

/// A trip whose clip is archived, its only copy the cloud's, and a reformatted
/// card's different clip of that name imported into `java`. Returns the first
/// clip's bytes and the second's.
fn archived_clip_and_its_namesake_in_java(c: &Config, card: &Path) -> (Vec<u8>, Vec<u8>) {
    touch(card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(card).unwrap();
    reel_core::import_window(c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(c, "bali", |_| {}).expect("share ok");
    reel_core::commit_archive(c, "bali", |_| {}).expect("archive ok");
    let second = reformat_with_a_new_clip(card);
    reel_core::import_window(c, "java", AFTER_REFORMAT, AFTER_REFORMAT, |_| {}).unwrap();
    (first, second)
}

/// Move checked only for a local file under the clip's name, so a clip moved into
/// an archived trip took the archived clip's name, and the next Share pushed it
/// over that clip's only copy.
#[test]
fn a_clip_moved_into_an_archived_trip_never_takes_an_archived_clips_name() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping archived same-name move test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    let (first, second) = archived_clip_and_its_namesake_in_java(&c, &card);

    let from_java = lib.join("java/jaeho/gopro/GX010001.MP4");
    let r = reel_core::move_clips(&c, &[from_java.display().to_string()], "bali").unwrap();
    assert_eq!(r.moved, 1);
    assert_eq!(r.renamed, vec!["GX010001-2.MP4"], "the move says so");
    let gopro = lib.join("bali/jaeho/gopro");
    assert_eq!(names_in(&gopro), vec!["GX010001-2.MP4"]);
    assert_eq!(recorded_copy(&c, &card), gopro.join("GX010001-2.MP4"));

    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    let up = cloud.join("bali/jaeho/gopro");
    assert!(
        fs::read(up.join("GX010001.MP4")).unwrap() == first,
        "the archived clip's only copy is untouched"
    );
    assert!(fs::read(up.join("GX010001-2.MP4")).unwrap() == second);
}

/// Merge goes through Move, so it had the same gap.
#[test]
fn a_trip_merged_into_an_archived_trip_never_takes_an_archived_clips_name() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping archived same-name merge test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    let (first, second) = archived_clip_and_its_namesake_in_java(&c, &card);

    let r = reel_core::merge_trips(&c, "java", "bali").unwrap();
    assert_eq!(r.renamed, vec!["GX010001-2.MP4"]);
    assert!(!lib.join("java").exists(), "the emptied trip folds away");
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    let up = cloud.join("bali/jaeho/gopro");
    assert!(
        fs::read(up.join("GX010001.MP4")).unwrap() == first,
        "the archived clip's only copy is untouched"
    );
    assert!(fs::read(up.join("GX010001-2.MP4")).unwrap() == second);
}

/// A library in the state an import from before same-name suffixes left: two
/// ledger rows on one file, which holds the second clip, while the first clip's
/// cloud copy is its only other one. Archive said "Share it first", and Share
/// pushed the second clip over it.
#[test]
fn share_refuses_a_file_two_ledger_rows_record() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping two-rows share test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let first_id = fileid_of(&card).unwrap();
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reformat_with_a_new_clip(&card);
    import_over_the_same_name(&c, &card, "bali", "gopro");

    let archive = reel_core::commit_archive(&c, "bali", |_| {}).unwrap_err();
    assert!(
        archive.contains("Don't Share") && !archive.contains("Share it first"),
        "the refusal must not send the owner to Share: {archive}"
    );
    let share = reel_core::push_trip(&c, "bali", |_| {}).unwrap_err();
    assert!(
        share.contains("bali/jaeho/gopro/GX010001.MP4") && share.contains(&first_id),
        "the refusal names the file and the clip it doesn't hold: {share}"
    );
    assert!(
        fs::read(cloud.join("bali/jaeho/gopro/GX010001.MP4")).unwrap() == first,
        "the first clip's cloud copy is untouched"
    );
}

/// That state in `bali`, Shared before the second import, with the card cleared
/// of the first clip. Returns the first clip's bytes and content id.
fn two_rows_on_one_file_in_shared_bali(c: &Config, card: &Path) -> (Vec<u8>, String) {
    touch(card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(card).unwrap();
    let first_id = fileid_of(card).unwrap();
    reel_core::import_window(c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(c, "bali", |_| {}).expect("share ok");
    reformat_with_a_new_clip(card);
    import_over_the_same_name(c, card, "bali", "gopro");
    (first, first_id)
}

/// Move carried the first ledger row on the path, the lost clip's, onto the file,
/// which leaves one row per path: Share's refusal then found nothing, and the
/// next Share pushed the second clip over the first's only copy.
#[test]
fn move_refuses_a_file_two_ledger_rows_record() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping two-rows move test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    let (first, first_id) = two_rows_on_one_file_in_shared_bali(&c, &card);

    let doubled = lib.join("bali/jaeho/gopro/GX010001.MP4");
    let err = reel_core::move_clips(&c, &[doubled.display().to_string()], "java").unwrap_err();
    assert!(
        err.contains("bali/jaeho/gopro/GX010001.MP4")
            && err.contains(&first_id)
            && err.contains("Don't Share"),
        "the refusal names the file, the clip it doesn't hold, and what to do: {err}"
    );
    assert!(doubled.is_file(), "nothing moved");
    assert!(reel_core::push_trip(&c, "bali", |_| {}).is_err());
    assert!(reel_core::push_trip(&c, "java", |_| {}).is_err());
    assert!(
        fs::read(cloud.join("bali/jaeho/gopro/GX010001.MP4")).unwrap() == first,
        "the first clip's cloud copy is untouched"
    );
}

/// The card reclaim's cloud check fails on that file too, and its refusal said
/// "Share it first".
#[test]
fn the_reclaim_does_not_send_you_to_share_a_file_two_ledger_rows_record() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping two-rows reclaim test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    let (_, first_id) = two_rows_on_one_file_in_shared_bali(&c, &card);

    let err = reel_core::plan_reclaim(&c, None, false, |_| {}).unwrap_err();
    assert!(
        err.contains(&first_id) && err.contains("Don't Share") && !err.contains("Share it first"),
        "the refusal must not send the owner to Share: {err}"
    );
    assert!(card.is_file(), "nothing deleted");
}

/// Merge goes through Move, so it had the same way around Share's refusal.
#[test]
fn merge_refuses_a_trip_with_a_file_two_ledger_rows_record() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping two-rows merge test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    let (first, first_id) = two_rows_on_one_file_in_shared_bali(&c, &card);
    let java = lib.join("java");
    touch(&java.join("jaeho/dji/DJI_0009.MP4"), 0x33, 1_000, FIRST);
    fs::write(java.join(".reel"), "reel project\n").unwrap();

    let err = reel_core::merge_trips(&c, "bali", "java").unwrap_err();
    assert!(
        err.contains(&first_id) && err.contains("Don't Share"),
        "{err}"
    );
    assert!(
        lib.join("bali/jaeho/gopro/GX010001.MP4").is_file(),
        "nothing moved"
    );
    reel_core::push_trip(&c, "java", |_| {}).expect("java has nothing doubled");
    assert!(reel_core::push_trip(&c, "bali", |_| {}).is_err());
    assert!(
        fs::read(cloud.join("bali/jaeho/gopro/GX010001.MP4")).unwrap() == first,
        "the first clip's cloud copy is untouched"
    );
}

/// The way out of that state that Share's refusal gives: delete the row of the
/// clip the file doesn't hold, then import its card again. Importing the card
/// alone skips the clip, whose content id the trip still records.
#[test]
fn the_mend_shares_refusal_gives_brings_the_lost_clip_back() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping two-rows mend test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let first_id = fileid_of(&card).unwrap();
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    let second = reformat_with_a_new_clip(&card);
    import_over_the_same_name(&c, &card, "bali", "gopro");

    let share = reel_core::push_trip(&c, "bali", |_| {}).unwrap_err();
    assert!(share.contains(&first_id) && share.contains("imported.tsv"));
    assert!(!cloud.join("bali").exists(), "nothing was pushed");

    let kept: String = fs::read_to_string(c.ledger_path())
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with(&format!("{first_id}\t")))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(c.ledger_path(), kept).unwrap();
    touch(&card, 0xA1, 3_000_000, FIRST);
    let again = reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    assert_eq!(again.renamed, vec!["GX010001-2.MP4"]);

    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok once mended");
    let up = cloud.join("bali/jaeho/gopro");
    assert!(fs::read(up.join("GX010001.MP4")).unwrap() == second);
    assert!(fs::read(up.join("GX010001-2.MP4")).unwrap() == first);
}

/// The same state when the lost clip's card was cleared, so its cloud copy is its
/// only one: move that to the next free number in the cloud (Share won't replace
/// it), copy it down beside the file under that name, give the clip's row that
/// name, then Share.
#[test]
fn the_mend_for_a_cleared_card_starts_from_the_cloud_copy() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping two-rows cloud mend test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    let card = dcim.join("GX010001.MP4");
    touch(&card, 0xA1, 3_000_000, FIRST);
    let first = fs::read(&card).unwrap();
    let first_id = fileid_of(&card).unwrap();
    let mut c = cfg(&lib, &state, Some(dcim));
    c.remote = cloud.display().to_string();
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    let plan = reel_core::plan_reclaim(&c, None, false, |_| {}).unwrap();
    assert_eq!(
        reel_core::commit_reclaim(&c, &plan.files).unwrap().deleted,
        1
    );
    let second = reformat_with_a_new_clip(&card);
    import_over_the_same_name(&c, &card, "bali", "gopro");

    let gopro = lib.join("bali/jaeho/gopro");
    let up = cloud.join("bali/jaeho/gopro");
    fs::rename(up.join("GX010001.MP4"), up.join("GX010001-2.MP4")).unwrap();
    fs::copy(up.join("GX010001-2.MP4"), gopro.join("GX010001-2.MP4")).unwrap();
    let renamed: String = fs::read_to_string(c.ledger_path())
        .unwrap()
        .lines()
        .map(|l| {
            if l.starts_with(&format!("{first_id}\t")) {
                l.replace("\tGX010001.MP4\t", "\tGX010001-2.MP4\t")
            } else {
                l.to_string()
            }
        })
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(c.ledger_path(), renamed).unwrap();

    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok once mended");
    assert!(fs::read(up.join("GX010001.MP4")).unwrap() == second);
    assert!(fs::read(up.join("GX010001-2.MP4")).unwrap() == first);
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive ok once mended");
}

// ---- review: playlist, marks, clip server ----

fn make_trip(lib: &Path, name: &str) -> PathBuf {
    let trip = lib.join(name);
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();
    trip
}

#[test]
fn playlist_flags_a_native_proxy_source() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = make_trip(&lib, "road");

    // DJI master + its native .LRF proxy (earlier), iPhone master with none (later)
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        0x11,
        2_000_000,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/dji/DJI_0001.LRF"),
        0x22,
        50_000,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/iphone/IMG_2000.MOV"),
        0x33,
        2_000_000,
        1_700_000_600,
    );

    let c = cfg(&lib, &state, None);
    let pl = reel_core::review_playlist(&c, "road").expect("playlist");
    assert_eq!(pl.clips.len(), 2);
    // The native .LRF is never played raw (its extra streams break the webview):
    // play falls back to the master, but has_proxy flags the fast remux source.
    assert!(pl.clips[0].master.ends_with("DJI_0001.MP4"));
    assert_eq!(pl.clips[0].play, pl.clips[0].master);
    assert!(!pl.clips[0].proxied, "no cached clean proxy yet");
    assert!(
        pl.clips[0].has_proxy,
        "a native .LRF is a fast build source"
    );
    // iPhone clip: no fast source at all
    assert!(pl.clips[1].master.ends_with("IMG_2000.MOV"));
    assert_eq!(pl.clips[1].play, pl.clips[1].master);
    assert!(!pl.clips[1].proxied);
    assert!(!pl.clips[1].has_proxy);
}

#[test]
fn playlist_flags_a_stub_clip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = make_trip(&lib, "road");

    // A card stub written first: a couple-hundred-byte placeholder the camera
    // left with no video (plus its equally-empty .LRF).
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        0x00,
        1_241,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/dji/DJI_0001.LRF"),
        0x00,
        1_241,
        1_700_000_000,
    );
    // A real clip afterwards.
    touch(
        &trip.join("jaeho/dji/DJI_0002.MP4"),
        0x11,
        3_000_000,
        1_700_000_600,
    );

    let c = cfg(&lib, &state, None);
    let pl = reel_core::review_playlist(&c, "road").expect("playlist");
    assert_eq!(pl.clips.len(), 2);
    assert!(pl.clips[0].master.ends_with("DJI_0001.MP4"));
    assert!(pl.clips[0].stub, "a sub-512 KiB master is a card stub");
    assert!(!pl.clips[1].stub, "a multi-MB master is real footage");
}

#[test]
fn playlist_plays_a_cached_proxy_when_present() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    touch(
        &trip.join("jaeho/iphone/IMG_3000.MOV"),
        0x33,
        2_000_000,
        1_700_000_000,
    );
    // rel_stem(<trip>/jaeho/iphone/IMG_3000.MOV) == "jaeho__iphone__IMG_3000"
    touch(
        &trip.join(".proxies/jaeho__iphone__IMG_3000.MOV.mp4"),
        0x44,
        9000,
        1_700_000_000,
    );

    let c = cfg(&lib, &d.path().join("state"), None);
    let pl = reel_core::review_playlist(&c, "trip").unwrap();
    assert_eq!(pl.clips.len(), 1, ".proxies content is not itself a clip");
    assert!(pl.clips[0]
        .play
        .ends_with(".proxies/jaeho__iphone__IMG_3000.MOV.mp4"));
    assert!(pl.clips[0].proxied, "a cached clean proxy loads directly");
    assert!(!pl.clips[0].has_proxy);
}

/// A proxy exists to be scrubbed, so it's built all-intra: every frame a keyframe,
/// which is one decode per seek instead of walking forward from the last keyframe.
/// The native-proxy path used to be a straight remux, which was cheaper but carried
/// the camera's own long GOP (~1 keyframe per 26 frames on real DJI footage) into
/// both the marking scrubber and the Kdenlive timeline this file is handed to.
///
/// Frame count and rate have to survive the re-encode untouched — a mark is stored
/// against the master's timeline, so a proxy that drifts by even a frame puts every
/// mark in the wrong place.
#[test]
fn a_proxy_is_all_intra_and_frame_for_frame() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found; skipping proxy recipe test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    fs::create_dir_all(master.parent().unwrap()).unwrap();
    // Long GOP on the way in (keyint 30), so an all-intra result can only come from
    // the recipe rather than from the source happening to be intra already.
    assert!(
        std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=15:duration=4",
                "-c:v",
                "libx264",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&master)
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        "ffmpeg should synth a long-GOP test master"
    );

    let c = cfg(&lib, &d.path().join("state"), None);
    let proxy = reel_core::ensure_proxy(&c, "trip", &master).expect("a built proxy");

    let count = |path: &std::path::Path, args: &[&str]| -> usize {
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(args)
            .arg(path)
            .output()
            .expect("ffprobe runs");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count()
    };
    let frames = |p: &std::path::Path| {
        count(
            p,
            &["-count_frames", "-show_entries", "frame=pts", "-of", "csv"],
        )
    };
    let keys = |p: &std::path::Path| {
        count(
            p,
            &[
                "-skip_frame",
                "nokey",
                "-show_entries",
                "frame=pts",
                "-of",
                "csv",
            ],
        )
    };

    let (mf, pf) = (frames(&master), frames(&proxy));
    assert_eq!(pf, mf, "the proxy carries the master's frame count exactly");
    assert!(mf > 30, "the master spans more than one GOP: {mf}");
    assert!(
        keys(&master) < mf,
        "the source really was long-GOP, so the assert below means something"
    );
    assert_eq!(keys(&proxy), pf, "every frame of the proxy is a keyframe");
}

fn have_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn clip_health_flags_brief_and_unreadable() {
    let d = tempfile::tempdir().unwrap();

    // A garbage file can't be probed → unreadable (no ffmpeg needed).
    let junk = d.path().join("junk.mp4");
    fs::write(&junk, b"not a video at all").unwrap();
    let h = reel_core::media::clip_health(&junk);
    assert!(!h.ok);
    assert_eq!(h.tag, "unreadable");

    if !have_ffmpeg() {
        eprintln!("skipping the encoded-clip half: ffmpeg not installed");
        return;
    }
    let enc = |path: &Path, dur: &str| {
        std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("testsrc=size=320x240:rate=30:duration={dur}"))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    // A sub-second clip is an accidental blip → flagged "brief".
    let brief = d.path().join("brief.mp4");
    if enc(&brief, "0.2") {
        let h = reel_core::media::clip_health(&brief);
        assert!(!h.ok, "a 0.2s clip should be flagged");
        assert_eq!(h.tag, "brief");
    }

    // A normal clip is healthy.
    let good = d.path().join("good.mp4");
    if enc(&good, "2") {
        let h = reel_core::media::clip_health(&good);
        assert!(h.ok, "a 2s clip should be playable: {}", h.reason);
    }
}

#[test]
fn ensure_proxy_remuxes_a_native_proxy() {
    if !have_ffmpeg() {
        eprintln!("skipping ensure_proxy_remuxes_a_native_proxy: ffmpeg not installed");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let cam = trip.join("jaeho/dji");
    fs::create_dir_all(&cam).unwrap();

    // a real H.264 mp4 standing in for the native .LRF proxy
    let lrf = cam.join("DJI_0001.LRF");
    let encoded = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360:rate=15:duration=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&lrf)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !encoded {
        eprintln!("skipping: this ffmpeg can't encode H.264");
        return;
    }
    // a stub master beside it — ensure_proxy must build from the LRF, not this
    touch(&cam.join("DJI_0001.MP4"), 0, 1000, 1_700_000_000);

    let c = cfg(&lib, &d.path().join("state"), None);
    let master = cam.join("DJI_0001.MP4");
    let out = reel_core::ensure_proxy(&c, "trip", &master).expect("build proxy");
    assert!(out.ends_with(".proxies/jaeho__dji__DJI_0001.MP4.mp4"));
    assert!(out.is_file());
    assert!(
        fs::metadata(&out).unwrap().len() > 1000,
        "the remuxed proxy has real content"
    );
    // idempotent: a second call returns the cache
    assert_eq!(reel_core::ensure_proxy(&c, "trip", &master).unwrap(), out);
}

#[test]
fn marks_round_trip_cut_compatibly() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let c = cfg(&lib, &d.path().join("state"), None);
    let master = trip.join("jaeho/dji/DJI_0001.MP4").display().to_string();

    let marks = vec![
        reel_core::Mark {
            master: master.clone(),
            start: 1.5,
            end: 12.0,
            label: "jump".into(),
        },
        reel_core::Mark {
            master: master.clone(),
            start: 30.25,
            end: 41.0,
            label: "hl".into(),
        },
        // a tab inside a label must be flattened so the row keeps four fields
        reel_core::Mark {
            master: master.clone(),
            start: 5.0,
            end: 6.0,
            label: "a\tb".into(),
        },
    ];
    assert_eq!(reel_core::save_marks(&c, "trip", marks).unwrap(), 3);

    // raw bytes are exactly what `reel cut` reads: master<TAB>%.3f<TAB>%.3f<TAB>label
    let raw = fs::read_to_string(trip.join("marks.tsv")).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines[0], format!("{master}\t1.500\t12.000\tjump"));
    assert_eq!(lines[1], format!("{master}\t30.250\t41.000\thl"));
    assert_eq!(lines[2], format!("{master}\t5.000\t6.000\ta b"));

    // and it parses back to the same segments
    let back = reel_core::review::read_marks(&trip);
    assert_eq!(back.len(), 3);
    assert_eq!(back[0].start, 1.5);
    assert_eq!(back[0].label, "jump");
}

#[test]
fn concurrent_marks_updates_do_not_lose_each_other() {
    // The player autosaves while a move/delete filters the same marks.tsv; a bare
    // read-then-write lets the slower side undo the other's change.
    let d = tempfile::tempdir().unwrap();
    let trip = make_trip(&d.path().join("Videos"), "trip");
    let handles: Vec<_> = (0..16)
        .map(|i| {
            let dir = trip.clone();
            std::thread::spawn(move || {
                reel_core::review::update_marks(&dir, |m| {
                    m.push(reel_core::Mark {
                        master: format!("m{i}"),
                        start: 0.0,
                        end: 1.0,
                        label: String::new(),
                    })
                })
                .unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(reel_core::review::read_marks(&trip).len(), 16);
}

#[test]
fn read_marks_skips_comments_and_tolerates_missing_label() {
    let d = tempfile::tempdir().unwrap();
    let trip = d.path().join("trip");
    fs::create_dir_all(&trip).unwrap();
    let body = "# header\n\n/m/DJI_0001.MP4\t1.000\t2.000\n/m/DJI_0002.MP4\t3.0\t4.0\twin\njunk\n";
    fs::write(trip.join("marks.tsv"), body).unwrap();

    let m = reel_core::review::read_marks(&trip);
    assert_eq!(
        m.len(),
        2,
        "comment, blank and the malformed line are skipped"
    );
    assert_eq!(m[0].master, "/m/DJI_0001.MP4");
    assert_eq!(m[0].label, "", "a missing fourth field is an empty label");
    assert_eq!(m[1].label, "win");
}

#[test]
fn finds_gopro_and_dji_native_proxies() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let gx = p.join("GX010007.MP4");
    let gl = p.join("GL010007.LRV");
    fs::write(&gx, b"m").unwrap();
    fs::write(&gl, b"p").unwrap();
    assert_eq!(reel_core::media::native_proxy_of(&gx), Some(gl));

    let dji = p.join("DJI_0042.MP4");
    let lrf = p.join("DJI_0042.LRF");
    fs::write(&dji, b"m").unwrap();
    fs::write(&lrf, b"p").unwrap();
    assert_eq!(reel_core::media::native_proxy_of(&dji), Some(lrf));

    // a master with no sibling proxy resolves to nothing
    let solo = p.join("DJI_0099.MP4");
    fs::write(&solo, b"m").unwrap();
    assert_eq!(reel_core::media::native_proxy_of(&solo), None);
}

#[test]
fn serves_byte_ranges() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path();
    let f = lib.join("clip.mp4");
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&f, &data).unwrap();
    let len = data.len() as u64;
    let roots = [lib.to_path_buf()];

    // explicit small range → exactly those bytes
    let r = reel_core::serve::serve_clip(&roots, &f, Some("bytes=0-3"));
    assert_eq!(r.status, 206);
    assert_eq!(r.send, Some((0, 3)));
    assert!(r.accept_ranges);
    assert_eq!(
        r.content_range.as_deref(),
        Some(format!("bytes 0-3/{len}").as_str())
    );

    // open-ended range streams the whole rest — no cap now (the server streams
    // from disk, so a long range costs no memory)
    let r2 = reel_core::serve::serve_clip(&roots, &f, Some("bytes=0-"));
    assert_eq!(r2.status, 206);
    assert_eq!(r2.send, Some((0, len - 1)));
    assert_eq!(
        r2.content_range.as_deref(),
        Some(format!("bytes 0-{}/{len}", len - 1).as_str())
    );

    // suffix range: the last 4 bytes
    let r3 = reel_core::serve::serve_clip(&roots, &f, Some("bytes=-4"));
    assert_eq!(r3.status, 206);
    assert_eq!(r3.send, Some((len - 4, len - 1)));
}

#[test]
fn serve_guards_scope_and_missing() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("lib");
    fs::create_dir_all(&lib).unwrap();
    let inside = lib.join("a.mp4");
    fs::write(&inside, vec![1u8, 2, 3, 4]).unwrap();
    let outside = d.path().join("secret.txt");
    fs::write(&outside, b"nope").unwrap();
    let roots = [lib.clone()];

    assert_eq!(
        reel_core::serve::serve_clip(&roots, &outside, None).status,
        403
    );
    assert_eq!(
        reel_core::serve::serve_clip(&roots, &lib.join("ghost.mp4"), None).status,
        404
    );

    // a small file with no range comes back whole (streamed 0..=len-1)
    let r = reel_core::serve::serve_clip(&roots, &inside, None);
    assert_eq!(r.status, 200);
    assert_eq!(r.send, Some((0, 3)));
    assert!(r.content_range.is_none());

    // a second root (a mounted card) is admitted too, while a file under neither
    // still 403s — the scope stays a whitelist, not "any path".
    let card = d.path().join("card");
    fs::create_dir_all(&card).unwrap();
    let on_card = card.join("DJI_0001.MP4");
    fs::write(&on_card, vec![9u8, 9, 9, 9]).unwrap();
    let multi = [lib.clone(), card.clone()];
    assert_eq!(
        reel_core::serve::serve_clip(&multi, &on_card, None).status,
        200
    );
    assert_eq!(
        reel_core::serve::serve_clip(&roots, &on_card, None).status,
        403
    );
}

#[test]
fn card_proxy_cache_is_within_clip_scope() {
    // Regression: card-preview proxies are cached under cache_dir/proxies, which
    // must be one of the clip server's allowed roots — else <video> gets a 403 and
    // the clip reads "won't play, even as a proxy" (trip proxies live under lib).
    let d = tempfile::tempdir().unwrap();
    let cfg = reel_core::Config {
        lib: d.path().join("Videos"),
        remote: "x:".into(),
        user: "me".into(),
        state_dir: d.path().join("state"),
        cache_dir: d.path().join("cache"),
        session_gap: 21600,
        dji_sd: None,
        gopro_sd: None,
        media_user: "me".into(),
    };
    let proxy = cfg.card_proxy_path("qdeadbeef");
    fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    fs::write(&proxy, vec![1u8, 2, 3, 4]).unwrap();
    let roots = cfg.clip_roots();
    assert!(roots.contains(&cfg.cache_dir.join("proxies")));
    assert_eq!(
        reel_core::serve::serve_clip(&roots, &proxy, None).status,
        200
    );
}

#[test]
fn every_strip_frame_is_a_clip_in_its_sessions_preview() {
    // A frame clicked in a session's contact strip starts the card preview at
    // that capture (#19): the UI looks the frame's path up among the preview
    // playlist's masters. Each side prints the card path itself (the strip's
    // ClipRef.path, the playlist's ReviewClip.master), so if either changed
    // how, every click would quietly fall back to the session's first clip.
    let d = tempfile::tempdir().unwrap();
    let dcim = d.path().join("card/DCIM");
    let at = 1_700_000_000;
    // Session A: six captures, of which the strip spreads four (the 1st,
    // 2nd, 4th and 6th): a clip, a photo, a clip in a subfolder and a stub.
    touch(&dcim.join("DJI_0001.MP4"), 1, 600_000, at);
    touch(&dcim.join("DJI_0002_D.JPG"), 2, 2_000, at + 60);
    touch(&dcim.join("DJI_0003.MP4"), 3, 600_000, at + 120);
    touch(&dcim.join("100MEDIA/DJI_0004.MP4"), 4, 600_000, at + 180);
    touch(&dcim.join("DJI_0005.MP4"), 5, 600_000, at + 240);
    touch(&dcim.join("DJI_0006.MP4"), 6, 1_000, at + 300);
    // Session B, a day later.
    touch(&dcim.join("DJI_0007.MP4"), 7, 600_000, at + 86_400);
    touch(&dcim.join("DJI_0008.MP4"), 8, 600_000, at + 86_460);
    let (lib, state) = (d.path().join("Videos"), d.path().join("state"));
    let c = cfg(&lib, &state, Some(dcim));

    let card = scan_card(&c).expect("a card is present");
    assert_eq!(card.sessions.len(), 2);
    assert_eq!(card.sessions[0].strip.len(), 4, "a spread, not all six");
    let mut picked = Vec::new();
    for s in &card.sessions {
        let pl = reel_core::card_playlist(&c, Some((s.start, s.end))).unwrap();
        for f in &s.strip {
            let clip = pl.clips.iter().find(|c| c.master == f.path);
            let Some(clip) = clip else {
                let masters: Vec<_> = pl.clips.iter().map(|c| &c.master).collect();
                panic!("strip frame {} is not in its preview: {masters:?}", f.path);
            };
            picked.push((clip.photo, clip.stub));
        }
    }
    assert!(picked.contains(&(true, false)), "a photo frame joins too");
    assert!(picked.contains(&(false, true)), "and a stub's frame");
}

#[test]
fn mime_forces_video_for_camera_proxies() {
    assert_eq!(
        reel_core::serve::mime_for(Path::new("/x/DJI_0001.LRF")),
        "video/mp4"
    );
    assert_eq!(
        reel_core::serve::mime_for(Path::new("/x/GL010001.LRV")),
        "video/mp4"
    );
    assert_eq!(
        reel_core::serve::mime_for(Path::new("/x/IMG_1.MOV")),
        "video/mp4"
    );
    assert_eq!(
        reel_core::serve::mime_for(Path::new("/x/poster.jpg")),
        "image/jpeg"
    );
}

#[test]
fn cut_errors_without_marks() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    make_trip(&lib, "trip"); // a real project, but no marks.tsv
    let c = cfg(&lib, &d.path().join("state"), None);
    assert!(reel_core::cut_trip(&c, "trip", |_| {}).is_err());
    // an unknown trip errors too, without touching the disk
    assert!(reel_core::cut_trip(&c, "ghost", |_| {}).is_err());
}

#[test]
fn cuts_marked_ranges_into_clips() {
    if !have_ffmpeg() {
        eprintln!("skipping cuts_marked_ranges_into_clips: ffmpeg not installed");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let cam = trip.join("jaeho/dji");
    fs::create_dir_all(&cam).unwrap();

    // A real ~3s H.264 master; -g 15 gives frequent keyframes so a stream-copy
    // cut lands close to the marks.
    let master = cam.join("DJI_0001.MP4");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=30:duration=3",
            "-c:v",
            "libx264",
            "-g",
            "15",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&master)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !made {
        eprintln!("skipping: this ffmpeg can't encode H.264");
        return;
    }

    let c = cfg(&lib, &d.path().join("state"), None);
    let m = |s: f64, e: f64, label: &str| reel_core::Mark {
        master: master.display().to_string(),
        start: s,
        end: e,
        label: label.into(),
    };
    // A labelled segment and a highlight — exercises slug naming and c-numbering.
    reel_core::save_marks(
        &c,
        "trip",
        vec![m(0.5, 1.5, "great jump"), m(1.0, 2.0, "hl")],
    )
    .unwrap();

    let r = reel_core::cut_trip(&c, "trip", |_| {}).expect("cut");
    assert_eq!((r.made, r.skipped, r.failed), (2, 0, 0));

    // labels slugify the same way the script's `tr -cs 'a-zA-Z0-9' '-'` does, and
    // the mark's file-order index becomes the c<NN> suffix.
    let clips = trip.join("clips");
    let a = clips.join("jaeho__dji__DJI_0001_c01_great-jump.mp4");
    let b = clips.join("jaeho__dji__DJI_0001_c02_hl.mp4");
    assert!(a.is_file(), "labelled cut written");
    assert!(b.is_file(), "highlight cut written");
    assert!(
        fs::metadata(&a).unwrap().len() > 1000,
        "cut has real content"
    );

    // additive + re-runnable: a second cut writes nothing new, skips both.
    let r2 = reel_core::cut_trip(&c, "trip", |_| {}).expect("re-cut");
    assert_eq!((r2.made, r2.skipped, r2.failed), (0, 2, 0));
}

/// A real `secs`-long H.264 clip at `path`, a keyframe every half second (`-g 15`
/// at 30 fps) so a stream-copy cut lands on the marks it was given. False when
/// this ffmpeg can't encode.
fn encode_test_clip(path: &Path, secs: u32) -> bool {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!("testsrc=size=320x240:rate=30:duration={secs}"))
        .args(["-c:v", "libx264", "-g", "15", "-pix_fmt", "yuv420p"])
        .arg(path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The clips in a trip's `clips/` (not the manifest beside them), sorted.
fn clip_names(trip: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(trip.join("clips"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".mp4"))
        .collect();
    v.sort();
    v
}

/// Cut leaves `clips/` matching the marks as they are now. A trimmed mark, a
/// relabelled one and a deleted earlier one (which renumbers the rest) each used
/// to leave the old clip behind while the new name read "already there", so
/// `clips/` drifted from `marks.tsv` without a word (#53).
#[test]
fn cut_follows_the_marks_it_was_made_from() {
    use std::os::unix::fs::MetadataExt;
    if !have_ffmpeg() {
        eprintln!("skipping cut_follows_the_marks_it_was_made_from: ffmpeg not installed");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    if !encode_test_clip(&master, 4) {
        eprintln!("skipping: this ffmpeg can't encode H.264");
        return;
    }
    let c = cfg(&lib, &d.path().join("state"), None);
    let mark = |s: f64, e: f64, label: &str| reel_core::Mark {
        master: master.display().to_string(),
        start: s,
        end: e,
        label: label.into(),
    };
    let clips = trip.join("clips");
    let secs = |name: &str| reel_core::media::clip_health(&clips.join(name)).duration;
    let ino = |name: &str| fs::metadata(clips.join(name)).unwrap().ino();
    let cut = || reel_core::cut_trip(&c, "trip", |_| {}).expect("cut");

    reel_core::save_marks(
        &c,
        "trip",
        vec![mark(0.5, 1.5, "jump"), mark(2.0, 3.0, "hl")],
    )
    .unwrap();
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (2, 0, 0, 0));
    let hl = ino("jaeho__dji__DJI_0001_c02_hl.mp4");
    assert!((secs("jaeho__dji__DJI_0001_c01_jump.mp4") - 1.0).abs() < 0.3);

    // Trim: the first mark grows a second. Same name as before, new range, so
    // the clip is re-cut (not skipped) and the untouched one is left alone.
    reel_core::save_marks(
        &c,
        "trip",
        vec![mark(0.5, 2.5, "jump"), mark(2.0, 3.0, "hl")],
    )
    .unwrap();
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (1, 1, 0, 0));
    assert_eq!(clip_names(&trip).len(), 2, "the trim replaced its clip");
    assert!(
        (secs("jaeho__dji__DJI_0001_c01_jump.mp4") - 2.0).abs() < 0.3,
        "the clip holds the trimmed range, not the old one"
    );
    assert_eq!(ino("jaeho__dji__DJI_0001_c02_hl.mp4"), hl);

    // Relabel: same range under a new name. The clip is renamed, not re-cut.
    reel_core::save_marks(
        &c,
        "trip",
        vec![mark(0.5, 2.5, "jump"), mark(2.0, 3.0, "highlight")],
    )
    .unwrap();
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (0, 2, 0, 0));
    assert_eq!(
        clip_names(&trip),
        [
            "jaeho__dji__DJI_0001_c01_jump.mp4",
            "jaeho__dji__DJI_0001_c02_highlight.mp4"
        ],
        "the old label's clip is gone"
    );
    assert_eq!(ino("jaeho__dji__DJI_0001_c02_highlight.mp4"), hl);

    // Delete the first mark: the second becomes c01. Its clip follows it and the
    // deleted mark's clip goes.
    reel_core::save_marks(&c, "trip", vec![mark(2.0, 3.0, "highlight")]).unwrap();
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (0, 1, 1, 0));
    assert_eq!(
        clip_names(&trip),
        ["jaeho__dji__DJI_0001_c01_highlight.mp4"]
    );
    assert_eq!(ino("jaeho__dji__DJI_0001_c01_highlight.mp4"), hl);
}

/// What Cut may remove: only clips it recorded making, only after a run with no
/// failures, and only while their master is on disk to cut them from again. A cut
/// carried in from a pruned duplicate, a file placed by hand and the finished cut
/// of a deleted master all sit in `clips/` too, and are deliverables (#11, #53).
#[test]
fn cut_removes_only_what_it_made_and_can_make_again() {
    if !have_ffmpeg() {
        eprintln!("skipping cut_removes_only_what_it_made_and_can_make_again: no ffmpeg");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let (one, two) = (
        trip.join("jaeho/dji/DJI_0001.MP4"),
        trip.join("jaeho/dji/DJI_0002.MP4"),
    );
    if !encode_test_clip(&one, 3) || !encode_test_clip(&two, 3) {
        eprintln!("skipping: this ffmpeg can't encode H.264");
        return;
    }
    let c = cfg(&lib, &d.path().join("state"), None);
    let mark = |master: &Path, label: &str| reel_core::Mark {
        master: master.display().to_string(),
        start: 0.5,
        end: 1.5,
        label: label.into(),
    };
    let ghost = trip.join("jaeho/dji/DJI_0099.MP4");
    let clips = trip.join("clips");
    let cut = || reel_core::cut_trip(&c, "trip", |_| {}).expect("cut");
    let marks = |m: Vec<reel_core::Mark>| reel_core::save_marks(&c, "trip", m).unwrap();
    let c01 = clips.join("jaeho__dji__DJI_0001_c01_jump.mp4");
    let c02 = clips.join("jaeho__dji__DJI_0002_c02_two.mp4");
    // Placed before the first cut: a cut of a present master that no mark names
    // (what a dedup prune carries over) and a file of the user's own.
    let carried = clips.join("jaeho__dji__DJI_0001_c05_extra.mp4");
    let mine = clips.join("final-edit.mp4");
    touch(&carried, 7, 100, 1);
    touch(&mine, 8, 100, 1);

    marks(vec![mark(&one, "jump"), mark(&two, "two")]);
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (2, 0, 0, 0));
    assert!(fs::metadata(&c01).unwrap().len() > 1000);

    // A mark whose master is missing fails the run, and a failed run removes
    // nothing: the second mark's clip is not wanted any more but stays for now.
    marks(vec![mark(&one, "jump"), mark(&ghost, "lost")]);
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (0, 1, 0, 1));
    assert!(c02.is_file(), "nothing is removed while a cut is failing");

    // Fixed, and the run is clean: now the clip with no mark goes, and only it.
    marks(vec![mark(&one, "jump")]);
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (0, 1, 1, 0));
    assert!(!c02.exists());
    assert!(
        carried.is_file(),
        "a carried-in cut was never Cut's to remove"
    );
    assert!(mine.is_file(), "neither was a file placed by hand");

    // A clip whose master is gone can't be made again, so it is kept.
    marks(vec![mark(&one, "jump"), mark(&two, "two")]);
    assert_eq!(cut().made, 1);
    assert!(c02.is_file());
    fs::remove_file(&two).unwrap();
    marks(vec![mark(&one, "jump")]);
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (0, 1, 0, 0));
    assert!(c02.is_file(), "the finished cut of a deleted master stays");
}

/// Cut deletes or overwrites a clip only when the file is still what it wrote.
/// The manifest names a clip but a name can't say the file under it is
/// unchanged, so a clip re-encoded or graded in place under its Cut name was
/// deleted with its mark and re-cut over when the mark was trimmed, and a file
/// the manifest never listed at a wanted name (cut before it existed, or carried
/// in by a dedup prune) was cut over without a copy kept (#53).
#[test]
fn cut_leaves_alone_what_it_cannot_prove_it_made() {
    if !have_ffmpeg() {
        eprintln!("skipping cut_leaves_alone_what_it_cannot_prove_it_made: no ffmpeg");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    if !encode_test_clip(&master, 6) {
        eprintln!("skipping: this ffmpeg can't encode H.264");
        return;
    }
    let c = cfg(&lib, &d.path().join("state"), None);
    let mark = |s: f64, e: f64, label: &str| reel_core::Mark {
        master: master.display().to_string(),
        start: s,
        end: e,
        label: label.into(),
    };
    let marks = |m: Vec<reel_core::Mark>| reel_core::save_marks(&c, "trip", m).unwrap();
    let cut = || reel_core::cut_trip(&c, "trip", |_| {}).expect("cut");
    let clips = trip.join("clips");
    let (a, b, third) = (
        clips.join("jaeho__dji__DJI_0001_c01_a.mp4"),
        clips.join("jaeho__dji__DJI_0001_c02_b.mp4"),
        clips.join("jaeho__dji__DJI_0001_c03_c.mp4"),
    );
    let graded = b"MY HAND-GRADED DELIVERABLE";
    let unlisted = vec![5u8; 4242];
    fs::create_dir_all(&clips).unwrap();
    fs::write(&third, &unlisted).unwrap();

    marks(vec![
        mark(0.5, 1.5, "a"),
        mark(2.0, 3.0, "b"),
        mark(4.0, 5.0, "c"),
    ]);
    let r = cut();
    assert_eq!(
        (r.made, r.skipped, r.kept, r.removed, r.failed),
        (2, 0, 1, 0, 0),
        "a file the manifest never listed is not cut over"
    );
    assert_eq!(fs::read(&third).unwrap(), unlisted);

    // The user regrades b in place, then trims its mark: the new range does not
    // replace their file.
    fs::write(&b, graded).unwrap();
    marks(vec![
        mark(0.5, 1.5, "a"),
        mark(2.0, 3.5, "b"),
        mark(4.0, 5.0, "c"),
    ]);
    let r = cut();
    assert_eq!((r.made, r.skipped, r.kept, r.failed), (0, 1, 2, 0));
    assert_eq!(
        fs::read(&b).unwrap(),
        graded,
        "the graded clip survives a trim"
    );

    // Deleting the marks removes none of the three: Cut made b but b is no
    // longer what it made, and it never made `third`.
    marks(vec![mark(0.5, 1.5, "a")]);
    let r = cut();
    assert_eq!((r.made, r.skipped, r.removed, r.failed), (0, 1, 0, 0));
    assert_eq!(fs::read(&b).unwrap(), graded);
    assert_eq!(fs::read(&third).unwrap(), unlisted);

    // Even a touch is an edit: with the clip's mtime moved, the same bytes are
    // no longer provably Cut's, and the mark's deletion leaves them.
    let before = fs::read(&a).unwrap();
    let f = File::options().write(true).open(&a).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    drop(f);
    marks(vec![mark(2.0, 3.0, "d")]);
    let r = cut();
    assert_eq!((r.made, r.removed, r.failed), (1, 0, 0));
    assert_eq!(fs::read(&a).unwrap(), before, "a touched clip is kept");

    // A row with no stamp (written before there were any) vouches for nothing.
    let d_clip = clips.join("jaeho__dji__DJI_0001_c01_d.mp4");
    assert!(d_clip.is_file());
    fs::write(
        clips.join(".manifest"),
        "jaeho__dji__DJI_0001_c01_d.mp4\tjaeho/dji/DJI_0001.MP4\t2.000-3.000\n",
    )
    .unwrap();
    marks(vec![mark(4.0, 5.0, "e")]);
    let r = cut();
    assert_eq!((r.made, r.removed, r.failed), (1, 0, 0));
    assert!(d_clip.is_file(), "an unstamped row can't remove its clip");
}

/// A relabelled mark's clip is renamed into place, but never over a file Cut did
/// not make; both stay, and the toast's `kept` says why the new name holds
/// someone else's file.
#[test]
fn cut_does_not_rename_a_clip_over_a_file_it_did_not_make() {
    if !have_ffmpeg() {
        eprintln!("skipping cut_does_not_rename_a_clip_over_a_file_it_did_not_make: no ffmpeg");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    if !encode_test_clip(&master, 3) {
        eprintln!("skipping: this ffmpeg can't encode H.264");
        return;
    }
    let c = cfg(&lib, &d.path().join("state"), None);
    let marks = |label: &str| {
        let m = reel_core::Mark {
            master: master.display().to_string(),
            start: 0.5,
            end: 1.5,
            label: label.into(),
        };
        reel_core::save_marks(&c, "trip", vec![m]).unwrap()
    };
    let cut = || reel_core::cut_trip(&c, "trip", |_| {}).expect("cut");
    let clips = trip.join("clips");
    let (old, new) = (
        clips.join("jaeho__dji__DJI_0001_c01_jump.mp4"),
        clips.join("jaeho__dji__DJI_0001_c01_hl.mp4"),
    );

    marks("jump");
    assert_eq!(cut().made, 1);
    let cut_bytes = fs::read(&old).unwrap();
    fs::write(&new, b"MY OWN hl").unwrap();

    marks("hl");
    let r = cut();
    assert_eq!((r.made, r.skipped, r.kept, r.removed), (0, 0, 1, 0));
    assert_eq!(fs::read(&new).unwrap(), b"MY OWN hl");
    assert_eq!(
        fs::read(&old).unwrap(),
        cut_bytes,
        "the clip the mark's range was cut into stays until its name is free"
    );

    // Their file moved out of the way: now the rename goes through.
    fs::remove_file(&new).unwrap();
    let r = cut();
    assert_eq!((r.made, r.skipped, r.kept, r.removed), (0, 1, 0, 0));
    assert_eq!(fs::read(&new).unwrap(), cut_bytes);
    assert!(!old.exists());
}

// ---- edit: hand-off to the external editor ----

/// Edit builds a timeline or it errors — it never opens something else instead.
/// The loose-file hand-off used to catch every build failure, so a trip with no
/// marks and an archived trip both quietly opened their masters or their `clips/`.
/// That's the confusing outcome: not the timeline, and not an error either. Now the
/// build's own reason is what comes back, and for archived raw it says to restore.
#[test]
fn edit_errs_rather_than_opening_loose_files() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let c = cfg(&lib, &d.path().join("state"), None);
    let trip = make_trip(&lib, "trip");

    // Masters and a finished cut — everything the fallback used to hand over — but
    // no marks, so there's no timeline and that's what you're told.
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 1000, 1_700_000_000);
    touch(&trip.join("clips/DJI_0001_c01.mp4"), 1, 500, 1_700_000_000);
    assert!(
        reel_core::open_in_editor(&c, "trip")
            .unwrap_err()
            .contains("no marks"),
        "an unreviewed trip says so instead of opening its clips"
    );

    // An archived trip: marks and clips/ survive, the raw doesn't. This is the case
    // the fallback most obscured — it opened the leftover cut, which looks enough
    // like a working edit to be worth mistaking for one. Say the raw is gone instead.
    fs::write(
        trip.join("marks.tsv"),
        "# header\njaeho/dji/DJI_0009.MP4\t1.0\t2.0\tgone\n",
    )
    .unwrap();
    let err = reel_core::open_in_editor(&c, "trip").unwrap_err();
    assert!(
        err.contains("archived or missing") && err.contains("Restore it first"),
        "archived raw names itself and says what to do: {err}"
    );

    assert!(
        reel_core::open_in_editor(&c, "../etc").is_err(),
        "a path-y name is rejected before any launch"
    );
    assert!(
        reel_core::open_in_editor(&c, "ghost")
            .unwrap_err()
            .contains("no such trip"),
        "a trip with no .reel marker is rejected"
    );
}

// ---- organize: move clips, rename, merge ----

/// A friend's footage pulled down as `person/file` (no camera level) used to have
/// its *filename* read as the camera folder, so the move built
/// `alice/CLIP.MP4/CLIP.MP4` — a directory named after the clip, with the clip
/// inside it — and wrote that shape into the baseline and the cloud.
#[test]
fn moving_a_friends_clip_with_no_camera_folder_keeps_its_shape() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let a = make_trip(&lib, "a");
    make_trip(&lib, "b");

    // two components, the shape `pull` writes for a friend with no camera level
    let master = a.join("alice/CLIP_0050.MP4");
    touch(&master, 2, 1_000_000, 1_700_000_000);

    let c = cfg(&lib, &state, None);
    let r = reel_core::move_clips(&c, &[master.display().to_string()], "b").expect("move ok");
    assert_eq!(r.moved, 1);

    assert!(!master.exists(), "gone from source");
    assert!(
        lib.join("b/alice/CLIP_0050.MP4").is_file(),
        "lands at person/file, the shape it arrived in"
    );
    assert!(
        !lib.join("b/alice/CLIP_0050.MP4/CLIP_0050.MP4").exists(),
        "the filename must never become a directory"
    );
}

/// Anything deeper than `person/camera` was truncated onto those two levels,
/// which can drop two distinct clips onto one destination path.
#[test]
fn a_deeper_subpath_survives_a_move_intact() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let a = make_trip(&lib, "a");
    make_trip(&lib, "b");

    let master = a.join("jaeho/dji/day2/DJI_0007.MP4");
    touch(&master, 3, 1_000_000, 1_700_000_000);

    let c = cfg(&lib, &state, None);
    let r = reel_core::move_clips(&c, &[master.display().to_string()], "b").expect("move ok");
    assert_eq!(r.moved, 1);
    assert!(
        lib.join("b/jaeho/dji/day2/DJI_0007.MP4").is_file(),
        "the whole subpath rides along, not just the first two levels"
    );
}

#[test]
fn moves_a_clip_between_trips() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let a = make_trip(&lib, "a");
    make_trip(&lib, "b");

    let master = a.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);

    let c = cfg(&lib, &state, None);
    // a mark keyed on the master, and a ledger row owning it for trip "a"
    fs::write(
        a.join("marks.tsv"),
        format!("{}\t1.000\t2.000\tjump\n", master.display()),
    )
    .unwrap();
    let id = fileid_of(&master).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id}\ta\tjaeho\tdji\tDJI_0001.MP4\t2000000\t1700000000\tx\n"),
    )
    .unwrap();

    let r = reel_core::move_clips(&c, &[master.display().to_string()], "b").expect("move ok");
    assert_eq!(r.moved, 1);
    assert_eq!(r.marks, 1);
    assert!(r.cloud_synced, "unshared footage needs no cloud sync");

    // file moved, provenance subpath (person/camera) preserved
    assert!(!master.exists(), "gone from source");
    assert!(
        lib.join("b/jaeho/dji/DJI_0001.MP4").is_file(),
        "under dest, same person/camera"
    );

    // ledger now points at "b"
    assert_eq!(
        Ledger::load(&c.ledger_path()).trip_of(&id).as_deref(),
        Some("b")
    );

    // mark migrated to b, repointed at the new path; a's marks emptied
    let bm = reel_core::review::read_marks(&lib.join("b"));
    assert_eq!(bm.len(), 1);
    assert!(bm[0].master.ends_with("b/jaeho/dji/DJI_0001.MP4"));
    assert_eq!(bm[0].label, "jump");
    assert!(
        reel_core::review::read_marks(&a).is_empty(),
        "source marks emptied"
    );
}

#[test]
fn move_carries_proxy_and_cut_clips() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let a = make_trip(&lib, "a");
    make_trip(&lib, "b");
    let master = a.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);
    // rel_stem(<a>/jaeho/dji/DJI_0001.MP4) == "jaeho__dji__DJI_0001"
    touch(
        &a.join(".proxies/jaeho__dji__DJI_0001.MP4.mp4"),
        2,
        9000,
        1_700_000_000,
    );
    touch(
        &a.join("clips/jaeho__dji__DJI_0001_c01_win.mp4"),
        3,
        5000,
        1_700_000_000,
    );
    // a cut clip from a DIFFERENT master must stay put
    touch(
        &a.join("clips/jaeho__dji__DJI_0002_c01.mp4"),
        4,
        5000,
        1_700_000_000,
    );

    let c = cfg(&lib, &d.path().join("state"), None);
    let r = reel_core::move_clips(&c, &[master.display().to_string()], "b").unwrap();
    assert_eq!(r.moved, 1);
    assert_eq!(r.clips, 1, "only this master's cut clip follows it");
    assert!(lib
        .join("b/.proxies/jaeho__dji__DJI_0001.MP4.mp4")
        .is_file());
    assert!(lib
        .join("b/clips/jaeho__dji__DJI_0001_c01_win.mp4")
        .is_file());
    assert!(
        a.join("clips/jaeho__dji__DJI_0002_c01.mp4").is_file(),
        "another master's clip is not swept along"
    );
}

#[test]
fn move_skips_a_clip_the_dest_already_has() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let a = make_trip(&lib, "a");
    make_trip(&lib, "b");
    let master = a.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);
    touch(
        &lib.join("b/jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );

    let c = cfg(&lib, &d.path().join("state"), None);
    let r = reel_core::move_clips(&c, &[master.display().to_string()], "b").unwrap();
    assert_eq!(r.moved, 0);
    assert_eq!(r.skipped, 1);
    assert!(
        master.is_file(),
        "source clip left in place, never clobbered"
    );
}

#[test]
fn rename_moves_dir_ledger_and_marks() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let a = lib.join("a");
    fs::create_dir_all(&a).unwrap();
    fs::write(a.join(".reel"), "reel project\nfrom=2026-06-18\n").unwrap();
    let master = a.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 1000, 1_700_000_000);
    fs::write(
        a.join("marks.tsv"),
        format!("{}\t1.000\t2.000\thl\n", master.display()),
    )
    .unwrap();

    let c = cfg(&lib, &state, None);
    let id = fileid_of(&master).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id}\ta\tjaeho\tdji\tDJI_0001.MP4\t1000\t1700000000\tx\n"),
    )
    .unwrap();

    let r = reel_core::rename_trip(&c, "a", "trip-b").expect("rename ok");
    assert_eq!(r.dest, "trip-b");
    assert!(r.cloud_synced, "unshared, so no cloud involvement");
    assert!(!a.exists(), "old dir gone");
    assert!(lib.join("trip-b/jaeho/dji/DJI_0001.MP4").is_file());
    assert_eq!(
        reel_core::trips::trip_meta(&lib.join("trip-b"), "from").as_deref(),
        Some("2026-06-18"),
        ".reel metadata carried over"
    );
    assert_eq!(
        Ledger::load(&c.ledger_path()).trip_of(&id).as_deref(),
        Some("trip-b")
    );
    let m = reel_core::review::read_marks(&lib.join("trip-b"));
    assert_eq!(m.len(), 1);
    assert!(
        m[0].master.ends_with("trip-b/jaeho/dji/DJI_0001.MP4"),
        "mark path repointed to the new dir"
    );
}

#[test]
fn rename_refuses_bad_targets() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    make_trip(&lib, "a");
    make_trip(&lib, "b");
    let c = cfg(&lib, &d.path().join("state"), None);
    assert!(
        reel_core::rename_trip(&c, "a", "b").is_err(),
        "won't clobber an existing trip — that's a merge"
    );
    assert!(
        reel_core::rename_trip(&c, "ghost", "x").is_err(),
        "no such source trip"
    );
    assert!(
        reel_core::rename_trip(&c, "a", "../escape").is_err(),
        "a path-y name is rejected"
    );
}

#[test]
fn merge_folds_source_into_dest() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let a = make_trip(&lib, "a");
    let b = make_trip(&lib, "b");
    touch(
        &a.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    touch(
        &a.join("jaeho/gopro/GX010001.MP4"),
        2,
        2_000_000,
        1_700_000_300,
    );
    touch(
        &b.join("jaeho/dji/DJI_0009.MP4"),
        3,
        2_000_000,
        1_700_000_600,
    );

    let c = cfg(&lib, &state, None);
    let id1 = fileid_of(&a.join("jaeho/dji/DJI_0001.MP4")).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id1}\ta\tjaeho\tdji\tDJI_0001.MP4\t2000000\t1700000000\tx\n"),
    )
    .unwrap();

    let r = reel_core::merge_trips(&c, "a", "b").expect("merge ok");
    assert_eq!(r.moved, 2);
    assert!(!a.exists(), "emptied source is removed");
    assert!(lib.join("b/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(lib.join("b/jaeho/gopro/GX010001.MP4").is_file());
    assert!(
        lib.join("b/jaeho/dji/DJI_0009.MP4").is_file(),
        "dest's own footage stays"
    );
    assert_eq!(
        Ledger::load(&c.ledger_path()).trip_of(&id1).as_deref(),
        Some("b")
    );
}

/// Two selected masters can carry the same `<person>/<camera>/<base>` — the same
/// camera filename in two trips is exactly what `dedup` exists to surface. They
/// resolve to one destination path, and nothing is on disk there when the plan is
/// built, so a filesystem-only collision check passes both and `fs::rename`
/// silently replaces the first with the second. The second takes the next free
/// numbered name, as an import would name it.
#[test]
fn two_sources_never_collapse_onto_one_destination_path() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    make_trip(&lib, "a");
    make_trip(&lib, "c");
    make_trip(&lib, "b");

    // Same name, same relative subdir, different bytes and different length.
    let from_a = lib.join("a/jaeho/dji/DJI_0001.MP4");
    let from_c = lib.join("c/jaeho/dji/DJI_0001.MP4");
    touch(&from_a, 1, 1_000_000, 1_700_000_000);
    touch(&from_c, 2, 2_000_000, 1_700_000_300);

    let c = cfg(&lib, &state, None);
    let r = reel_core::move_clips(
        &c,
        &[from_a.display().to_string(), from_c.display().to_string()],
        "b",
    )
    .expect("move ok");

    assert_eq!(
        r.moved, 2,
        "both clips land, the second under a numbered name"
    );
    assert_eq!(r.renamed, vec!["DJI_0001-2.MP4"]);
    let dji = lib.join("b/jaeho/dji");
    let mut held: Vec<usize> = ["DJI_0001.MP4", "DJI_0001-2.MP4"]
        .iter()
        .map(|n| fs::metadata(dji.join(n)).unwrap().len() as usize)
        .collect();
    held.sort();
    assert_eq!(
        held,
        vec![1_000_000, 2_000_000],
        "each clip's bytes survive"
    );
}

/// `masters_in` skips `clips/`, so "no masters left" is not "nothing of value
/// left": a cut whose master was deleted earlier lives only under `clips/`.
#[test]
fn merging_carries_orphan_cuts_instead_of_deleting_them() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    make_trip(&lib, "a");
    make_trip(&lib, "b");

    let master = lib.join("a/jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);
    // A finished cut whose own master is already gone — nothing links it to a
    // moving master, so `move_cut_clips` never sees it.
    let orphan = lib.join("a/clips/jaeho__dji__DJI_0009_c01_hero.mp4");
    touch(&orphan, 7, 4096, 1_700_000_100);

    let c = cfg(&lib, &state, None);
    reel_core::merge_trips(&c, "a", "b").expect("merge ok");

    let carried = lib.join("b/clips/jaeho__dji__DJI_0009_c01_hero.mp4");
    assert!(carried.is_file(), "the finished cut came along");
    assert_eq!(
        fs::read(&carried).unwrap().len(),
        4096,
        "and it's the same file, not a stub"
    );
    assert!(
        !lib.join("a").exists(),
        "the emptied source still folds away"
    );
}

/// Cut's `clips/.manifest` is bookkeeping for its own folder, not a finished cut:
/// a merge that carries the source's orphan cuts over must leave it alone (it
/// became `.manifest__a.mp4`, a phantom clip on the card) and must not count it
/// as something worth keeping the source trip for.
#[test]
fn merging_does_not_carry_the_cut_manifest() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    make_trip(&lib, "a");
    make_trip(&lib, "b");
    touch(
        &lib.join("a/jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    touch(&lib.join("a/clips/.manifest"), 5, 40, 1_700_000_100);
    touch(&lib.join("b/clips/.manifest"), 6, 40, 1_700_000_100);

    let c = cfg(&lib, &state, None);
    reel_core::merge_trips(&c, "a", "b").expect("merge ok");

    assert_eq!(
        fs::read(lib.join("b/clips/.manifest")).unwrap()[0],
        6,
        "the destination keeps its own manifest"
    );
    assert_eq!(clip_names(&lib.join("b")), Vec::<String>::new());
    assert!(
        !lib.join("a").exists(),
        "a manifest alone doesn't keep the source trip"
    );
}

#[test]
fn moving_shared_footage_offline_unshares_the_dest() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let a = lib.join("a");
    fs::create_dir_all(&a).unwrap();
    fs::write(a.join(".reel"), "reel project\nshare=shared\n").unwrap();
    make_trip(&lib, "b");
    let master = a.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);

    // A remote name that isn't configured → the cloud is unreachable, so the move
    // can't be mirrored there and the destination must not claim to be shared.
    let mut c = cfg(&lib, &state, None);
    c.remote = "reel_absent_remote:cloud".into();

    let r = reel_core::move_clips(&c, &[master.display().to_string()], "b").expect("move ok");
    assert_eq!(r.moved, 1);
    assert!(!r.cloud_synced, "the move couldn't follow into the cloud");
    assert_eq!(
        reel_core::trips::trip_meta(&lib.join("b"), "share").as_deref(),
        Some("unknown"),
        "dest share dropped rather than overstating safety"
    );
}

// ---- permanent delete + tombstones ----

#[test]
fn delete_removes_pulled_footage_locally_and_tombstones() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");

    // footage pulled from a friend, plus a cut derived from it and a mark
    let master = trip.join("alice/dji/DJI_0050.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);
    touch(
        &trip.join("clips/alice__dji__DJI_0050_c01.mp4"),
        2,
        5000,
        1_700_000_000,
    );
    fs::write(
        trip.join("marks.tsv"),
        format!("{}\t1.000\t2.000\tx\n", master.display()),
    )
    .unwrap();

    let c = cfg(&lib, &state, None);
    let id = fileid_of(&master).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id}\tbali\talice\tdji\tDJI_0050.MP4\t2000000\t1700000000\tx\n"),
    )
    .unwrap();

    let r = reel_core::delete_clips(&c, &[master.display().to_string()]).expect("delete ok");
    assert_eq!(r.deleted, 1);
    assert_eq!(r.kept_cloud, 1, "a friend's cloud copy is never removed");
    assert_eq!(r.in_cloud, 0);
    assert!(r.cloud_ok, "no cloud call was needed for pulled footage");
    assert!(!master.exists(), "local copy gone");
    assert!(
        trip.join("clips/alice__dji__DJI_0050_c01.mp4").is_file(),
        "a finished cut is kept, not swept away"
    );
    // tombstoned, ledger row dropped, dangling mark stripped
    assert!(reel_core::ledger::Tombstones::load(&c.tombstones_path()).contains(&id));
    assert_eq!(Ledger::load(&c.ledger_path()).trip_of(&id), None);
    assert!(
        reel_core::review::read_marks(&trip).is_empty(),
        "the mark that pointed at the deleted clip is gone"
    );
}

#[test]
fn delete_removes_a_stray_master_at_the_trip_root() {
    // A master dropped straight into the trip has no owner and no cloud path. It
    // must still be deletable, and must not be counted as a friend's kept copy.
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    let stray = trip.join("DJI_0777.MP4");
    touch(&stray, 1, 2_000_000, 1_700_000_000);

    let c = cfg(&lib, &state, None);
    let r = reel_core::delete_clips(&c, &[stray.display().to_string()]).expect("delete ok");
    assert_eq!(r.deleted, 1);
    assert_eq!(r.kept_cloud, 0, "a stray is nobody's cloud copy");
    assert_eq!(r.in_cloud, 0);
    assert!(r.cloud_ok, "no cloud path, so nothing to fail");
    assert!(!stray.exists());
}

#[test]
fn delete_your_footage_offline_owes_pool_cleanup() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 1, 2_000_000, 1_700_000_000);

    let mut c = cfg(&lib, &state, None);
    c.remote = "reel_absent_remote:cloud".into(); // unreachable

    let r = reel_core::delete_clips(&c, &[master.display().to_string()]).expect("delete ok");
    assert_eq!(r.deleted, 1, "still erased locally");
    assert!(!r.cloud_ok, "couldn't reach the cloud to erase your copy");
    assert_eq!(r.in_cloud, 0);
    assert!(!master.exists());
}

#[test]
fn deleted_clip_reads_discarded_on_the_card() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("DJI_0001.MP4"), 1, 9_000_000, 1_700_000_000);

    let c = cfg(&lib, &state, Some(dcim.clone()));
    // this card clip was permanently deleted earlier — tombstone its id
    let id = fileid_of(&dcim.join("DJI_0001.MP4")).unwrap();
    fs::write(c.tombstones_path(), format!("{id}\n")).unwrap();

    let card = scan_card(&c).expect("a card is present");
    assert_eq!(card.sessions.len(), 1);
    assert_eq!(
        card.sessions[0].discarded, 1,
        "a tombstoned clip counts as discarded"
    );
    assert_eq!(
        card.sessions[0].new_captures, 0,
        "and is never offered as new to import"
    );
}

#[test]
fn import_skips_a_tombstoned_clip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("DJI_0001.MP4"), 1, 2_000_000, 1_700_000_000);

    let c = cfg(&lib, &state, Some(dcim.clone()));
    let id = fileid_of(&dcim.join("DJI_0001.MP4")).unwrap();
    fs::write(c.tombstones_path(), format!("{id}\n")).unwrap();

    let res = reel_core::import_window(&c, "bali", 1_700_000_000, 1_700_000_000, |_| {})
        .expect("import ok");
    assert_eq!(res.copied, 0, "a clip you deleted is not re-imported");
    assert!(!lib.join("bali/jaeho/dji/DJI_0001.MP4").exists());
}

#[test]
fn clears_only_tombstoned_card_files() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let dcim = d.path().join("card/DCIM");
    fs::create_dir_all(&state).unwrap();
    touch(&dcim.join("DJI_0001.MP4"), 1, 2_000_000, 1_700_000_000); // deleted → trash
    touch(&dcim.join("DJI_0002.MP4"), 2, 2_000_000, 1_700_000_300); // keep

    let c = cfg(&lib, &state, Some(dcim.clone()));
    let trash = fileid_of(&dcim.join("DJI_0001.MP4")).unwrap();
    fs::write(c.tombstones_path(), format!("{trash}\n")).unwrap();

    let r = reel_core::clear_discarded(&c, None).expect("clear ok");
    assert_eq!(r.deleted, 1, "only the tombstoned card file is removed");
    assert!(!dcim.join("DJI_0001.MP4").exists(), "trash cleared");
    assert!(
        dcim.join("DJI_0002.MP4").exists(),
        "a clip that isn't trash stays on the card"
    );
}

#[test]
fn delete_trip_removes_dir_and_tombstones() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    touch(
        &trip.join("jaeho/gopro/GX010001.MP4"),
        2,
        2_000_000,
        1_700_000_300,
    );

    let c = cfg(&lib, &state, None);
    let id1 = fileid_of(&trip.join("jaeho/dji/DJI_0001.MP4")).unwrap();
    let id2 = fileid_of(&trip.join("jaeho/gopro/GX010001.MP4")).unwrap();
    fs::write(
        c.ledger_path(),
        format!(
            "{id1}\tbali\tjaeho\tdji\tDJI_0001.MP4\t2000000\t1700000000\tx\n\
             {id2}\tbali\tjaeho\tgopro\tGX010001.MP4\t2000000\t1700000300\tx\n"
        ),
    )
    .unwrap();

    let r = reel_core::delete_trip(&c, "bali").expect("delete trip ok");
    assert_eq!(r.deleted, 2);
    assert!(!trip.exists(), "local trip directory removed");
    let tombs = reel_core::ledger::Tombstones::load(&c.tombstones_path());
    assert!(
        tombs.contains(&id1) && tombs.contains(&id2),
        "every clip the trip owned is tombstoned"
    );
    let led = Ledger::load(&c.ledger_path());
    assert_eq!(led.trip_of(&id1), None);
    assert_eq!(led.trip_of(&id2), None);
}

#[test]
fn delete_erases_your_pool_copy() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping delete-cloud test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    touch(&master, 0xA1, 2_000_000, 1_700_000_000);
    touch(
        &cloud.join("bali/jaeho/dji/DJI_0001.MP4"),
        0xA1,
        2_000_000,
        1,
    );

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();
    let id = fileid_of(&master).unwrap();
    fs::write(
        c.ledger_path(),
        format!("{id}\tbali\tjaeho\tdji\tDJI_0001.MP4\t2000000\t1700000000\tx\n"),
    )
    .unwrap();

    let r = reel_core::delete_clips(&c, &[master.display().to_string()]).expect("delete ok");
    assert_eq!(r.deleted, 1);
    assert_eq!(r.in_cloud, 1, "your cloud copy is erased too");
    assert!(r.cloud_ok);
    assert!(!master.exists());
    assert!(
        !cloud.join("bali/jaeho/dji/DJI_0001.MP4").exists(),
        "gone from the cloud"
    );
}

#[test]
fn delete_trip_purges_only_your_pool_subtree() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping delete-trip-cloud test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    fs::write(trip.join(".reel"), "reel project\nshare=shared\n").unwrap();
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    // the cloud holds your footage AND a friend's under the same trip
    touch(&cloud.join("bali/jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);
    touch(&cloud.join("bali/alice/dji/DJI_0050.MP4"), 2, 2_000_000, 1);

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    let r = reel_core::delete_trip(&c, "bali").expect("delete trip ok");
    assert!(r.cloud_ok);
    assert!(
        !cloud.join("bali/jaeho").exists(),
        "your cloud subtree is purged"
    );
    assert!(
        cloud.join("bali/alice/dji/DJI_0050.MP4").is_file(),
        "a friend's cloud footage is left untouched"
    );
}

/// #52: an archived trip has no masters here and its whole footage in the cloud, so
/// the card said "0 clips" while the purge took the only copy. The preview names
/// it, from local records alone, and the result counts what the purge erased.
#[test]
fn deleting_an_archived_trip_reports_the_cloud_copy_it_erases() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive");
    let up = cloud.join("bali/jaeho/dji/DJI_0001.MP4");

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!(p.masters, 0, "archived: nothing raw left here");
    assert!(p.shared);
    assert_eq!((p.cloud_clips, p.cloud_bytes), (1, 2_000_000));
    assert_eq!(
        (p.only_clips, p.only_bytes),
        (1, 2_000_000),
        "the cloud copy is the only copy"
    );
    assert!(up.is_file() && trip.is_dir(), "a preview deletes nothing");

    let r = reel_core::delete_trip(&c, "bali").expect("delete trip");
    assert_eq!(r.deleted, 0);
    assert_eq!(r.in_cloud, 1, "the toast must count what the purge erased");
    assert!(r.cloud_ok);
    assert!(!up.exists(), "and it really was erased");
}

/// Two clips pushed, then the cloud listed (the Sync panel's refresh), so the
/// cached listing holds both. Returns the masters in sorted order.
fn two_pushed_and_listed(d: &Path) -> (PathBuf, Config, Vec<String>) {
    let (_lib, cloud, c, trip) = sync_env(d);
    touch(
        &trip.join("jaeho/dji/DJI_0002.MP4"),
        2,
        3_000_000,
        1_700_000_100,
    );
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    reel_core::sync_status(&c, "bali", true).expect("list the cloud");
    let masters = ["DJI_0001.MP4", "DJI_0002.MP4"]
        .map(|n| trip.join("jaeho/dji").join(n).display().to_string());
    (cloud, c, masters.to_vec())
}

/// The listing cached before an op that takes a clip out of the cloud folder
/// must not keep counting it: the delete confirm names clips that are gone from
/// this trip's folder, and its typed-name gate fires for them.
#[test]
fn delete_preview_forgets_clips_moved_out_of_the_trip() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (cloud, c, masters) = two_pushed_and_listed(d.path());
    reel_core::move_clips(&c, &masters[..1], "oslo").expect("move");
    assert!(cloud.join("oslo/jaeho/dji/DJI_0001.MP4").is_file());

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!(p.masters, 1, "one clip is still here");
    assert_eq!(
        (p.cloud_clips, p.cloud_bytes),
        (1, 3_000_000),
        "the moved clip is no longer in bali's cloud folder"
    );
    assert_eq!(p.only_clips, 0, "the clip left in bali has a copy here");
}

#[test]
fn delete_preview_forgets_clips_deleted_from_the_cloud() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (cloud, c, masters) = two_pushed_and_listed(d.path());
    let r = reel_core::delete_clips(&c, &masters[..1]).expect("delete");
    assert!(r.cloud_ok && r.in_cloud == 1);
    assert!(!cloud.join("bali/jaeho/dji/DJI_0001.MP4").exists());

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!((p.cloud_clips, p.cloud_bytes), (1, 3_000_000));
    assert_eq!(p.only_clips, 0);

    let r = reel_core::delete_trip(&c, "bali").expect("delete trip");
    assert_eq!(r.in_cloud, 1, "the toast counts what the purge erased");
    assert!(!cloud.join("bali/jaeho").exists());
}

/// A cloud delete that did not land leaves the clip up there, so the purge
/// still erases it and the preview must still name it.
#[test]
fn delete_preview_keeps_a_clip_whose_cloud_delete_did_not_land() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (cloud, c, masters) = two_pushed_and_listed(d.path());
    let mut off = c.clone();
    off.remote = "reel_absent_remote_z:cloud".into();
    let r = reel_core::delete_clips(&off, &masters[..1]).expect("delete");
    assert!(!r.cloud_ok);
    assert!(cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file());

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!(p.cloud_clips, 2, "both are still in the cloud");
    assert_eq!((p.only_clips, p.only_bytes), (1, 2_000_000));
}

fn shared_trip(d: &Path) -> (PathBuf, Config) {
    let lib = d.join("Videos");
    let state = d.join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    fs::write(trip.join(".reel"), "reel project\nshare=shared\n").unwrap();
    (trip, cfg(&lib, &state, None))
}

fn baseline(c: &Config, rows: &[(&str, u64)]) {
    let mut b = reel_core::store::FileSet::default();
    for (rel, size) in rows {
        b.insert(rel, *size);
    }
    b.save(&c.base_path("bali")).unwrap();
}

#[test]
fn delete_preview_separates_local_copies_from_the_only_cloud_copy() {
    let d = tempfile::tempdir().unwrap();
    let (trip, c) = shared_trip(d.path());
    // dji is still on this machine; gopro was archived; alice's is pulled
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);
    touch(&trip.join("alice/dji/DJI_0050.MP4"), 2, 1_000_000, 1);
    baseline(
        &c,
        &[
            ("jaeho/dji/DJI_0001.MP4", 2_000_000),
            ("jaeho/gopro/GX010001.MP4", 3_000_000),
            ("alice/dji/DJI_0050.MP4", 1_000_000),
        ],
    );

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!(p.masters, 2, "both local masters go, pulled one included");
    assert_eq!(
        (p.cloud_clips, p.cloud_bytes),
        (2, 5_000_000),
        "the purge takes your folder only, not alice's"
    );
    assert_eq!((p.only_clips, p.only_bytes), (1, 3_000_000));
}

#[test]
fn delete_preview_counts_what_only_the_cloud_listing_knows() {
    use reel_core::store::{save_cloud_cache, FileSet};
    let d = tempfile::tempdir().unwrap();
    let (trip, c) = shared_trip(d.path());
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);
    baseline(&c, &[("jaeho/dji/DJI_0001.MP4", 2_000_000)]);
    // uploaded from another machine: in the cloud, never in this baseline
    let mut listing = FileSet::default();
    listing.insert("jaeho/dji/DJI_0001.MP4", 2_000_000);
    listing.insert("jaeho/gopro/GX010009.MP4", 4_000_000);
    save_cloud_cache(&c.cloud_cache_path("bali"), 1_700_000_000, &listing).unwrap();

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!((p.cloud_clips, p.cloud_bytes), (2, 6_000_000));
    assert_eq!((p.only_clips, p.only_bytes), (1, 4_000_000));
}

#[test]
fn delete_preview_has_no_cloud_side_for_an_unshared_trip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = make_trip(&lib, "bali");
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);
    let c = cfg(&lib, &state, None);
    // a leftover baseline row must not read as a purge that will not run
    baseline(&c, &[("jaeho/dji/DJI_0001.MP4", 2_000_000)]);

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!(p.masters, 1);
    assert!(!p.shared);
    assert_eq!((p.cloud_clips, p.only_clips), (0, 0));
    assert!(reel_core::delete_trip_preview(&c, "../bali").is_err());
    assert!(reel_core::delete_trip_preview(&c, "nope").is_err());
}

#[test]
fn delete_preview_trusts_the_share_flag_when_nothing_else_is_recorded() {
    // shared before baselines existed: no B, no listing; what's here went up
    let d = tempfile::tempdir().unwrap();
    let (trip, c) = shared_trip(d.path());
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);

    let p = reel_core::delete_trip_preview(&c, "bali").expect("preview");
    assert_eq!((p.cloud_clips, p.only_clips), (1, 0));
}

// ---- pull: bring others' footage down from the cloud ----

#[test]
fn lists_pool_contributors() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping contributors test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    // trip "bali" in the cloud: your footage, plus alice's and ben's
    touch(&cloud.join("bali/jaeho/dji/DJI_0001.MP4"), 1, 2_000_000, 1);
    touch(&cloud.join("bali/alice/dji/DJI_0050.MP4"), 2, 2_000_000, 1);
    touch(
        &cloud.join("bali/alice/gopro/GX010001.MP4"),
        3,
        3_000_000,
        1,
    );
    touch(&cloud.join("bali/ben/iphone/IMG_2000.MOV"), 4, 1_000_000, 1);

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    let people = reel_core::cloud_contributors(&c, "bali").expect("contributors");
    let names: Vec<&str> = people.iter().map(|p| p.person.as_str()).collect();
    assert_eq!(names, vec!["alice", "ben"], "yours excluded, others sorted");
    assert_eq!(people[0].clips, 2, "alice's two masters");
    assert_eq!(people[0].bytes, 5_000_000);
    assert!(!people[0].pulled, "nothing pulled locally yet");
}

#[test]
fn pulls_a_person_into_a_trip() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping pull test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    touch(&cloud.join("bali/alice/dji/DJI_0050.MP4"), 2, 2_000_000, 1);
    touch(
        &cloud.join("bali/alice/gopro/GX010001.MP4"),
        3,
        3_000_000,
        1,
    );

    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();

    let r = reel_core::pull_person(&c, "bali", "alice", |_| {}).expect("pull ok");
    assert_eq!(r.files, 2);
    assert_eq!(r.bytes, 5_000_000);
    assert!(
        lib.join("bali/alice/dji/DJI_0050.MP4").is_file(),
        "pulled under <trip>/<person>/, provenance intact"
    );
    assert!(lib.join("bali/alice/gopro/GX010001.MP4").is_file());
    assert!(lib.join("bali/.reel").is_file(), "trip created locally");

    // provenance now reads it as pulled from alice
    let t = &list_trips(&c)[0];
    assert_eq!(t.pulled, 2);
    assert_eq!(t.mine, 0);
    assert_eq!(t.contributors, vec!["alice".to_string()]);

    // pulling your own footage is refused (that's a Share)
    assert!(reel_core::pull_person(&c, "bali", "jaeho", |_| {}).is_err());

    // and alice now reads as already pulled
    let people = reel_core::cloud_contributors(&c, "bali").expect("contributors");
    assert!(
        people.iter().find(|p| p.person == "alice").unwrap().pulled,
        "her footage is local now"
    );
}

// ============================ cloud sync (Phase 7) ============================

/// A `bali` trip with one 2 MB master of mine and a local-path cloud, not yet
/// pushed. Returns (lib, cloud, cfg, trip_dir).
fn sync_env(d: &Path) -> (PathBuf, PathBuf, Config, PathBuf) {
    let lib = d.join("Videos");
    let state = d.join("state");
    let cloud = d.join("cloud");
    fs::create_dir_all(&state).unwrap();
    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();
    (lib, cloud, c, trip)
}

/// A tab in a trip name shifts every field after it. Unescaped, a queued purge of
/// `bali\tarchive` reloaded as a purge of `bali` — and `reconcile` replays that
/// against an unrelated trip's cloud subtree.
#[test]
fn a_tab_in_a_name_cannot_retarget_a_queued_op() {
    use reel_core::store::{Pending, PendingOp};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("pending.tsv");

    let mut q = Pending::default();
    q.push(
        1,
        PendingOp::Purge {
            trip: "bali\tarchive".into(),
        },
    );
    q.push(
        2,
        PendingOp::Move {
            from: "src".into(),
            to: "dest\tx".into(),
            rel: "jaeho/dji/DJI_0001.MP4".into(),
            to_rel: None,
        },
    );
    q.save(&p).unwrap();

    let back = Pending::load(&p);
    assert_eq!(back.rows.len(), 2, "both ops survive the round trip");
    assert_eq!(
        back.rows[0].1,
        PendingOp::Purge {
            trip: "bali\tarchive".into()
        },
        "a purge still names the trip it was queued for"
    );
    assert_eq!(
        back.rows[1].1,
        PendingOp::Move {
            from: "src".into(),
            to: "dest\tx".into(),
            rel: "jaeho/dji/DJI_0001.MP4".into(),
            to_rel: None,
        },
        "a move's destination and rel don't slide into each other"
    );
}

#[test]
fn store_roundtrips() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("synced/bali.tsv");
    let mut f = reel_core::store::FileSet::default();
    f.insert("jaeho/dji/A.MP4", 100);
    f.insert("alice/gopro/B.MP4", 200);
    f.save(&p).unwrap();
    let back = reel_core::store::FileSet::load(&p);
    assert_eq!(back.get("jaeho/dji/A.MP4"), Some(100));
    assert_eq!(back.get("alice/gopro/B.MP4"), Some(200));

    let pend = d.path().join("pending.tsv");
    let mut q = reel_core::store::Pending::default();
    q.push(
        1,
        reel_core::store::PendingOp::Purge {
            trip: "bali".into(),
        },
    );
    q.push(
        2,
        reel_core::store::PendingOp::Move {
            from: "a".into(),
            to: "b".into(),
            rel: "jaeho/dji/A.MP4".into(),
            to_rel: None,
        },
    );
    // a duplicate op isn't queued twice
    q.push(
        3,
        reel_core::store::PendingOp::Move {
            from: "a".into(),
            to: "b".into(),
            rel: "jaeho/dji/A.MP4".into(),
            to_rel: None,
        },
    );
    q.save(&pend).unwrap();
    let back = reel_core::store::Pending::load(&pend);
    assert_eq!(back.rows.len(), 2);
    assert_eq!(back.count_for("b"), 1);
    assert_eq!(back.count_for("bali"), 1);
}

#[test]
fn sync_tier1_flags_to_share_without_network() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap();
    touch(&trip.join("jaeho/dji/DJI_0001.MP4"), 1, 1000, 1_700_000_000);
    touch(&trip.join("jaeho/dji/DJI_0002.MP4"), 2, 1000, 1_700_000_300);
    let c = cfg(&lib, &state, None);

    // no baseline yet → every master of mine is "to share", no network touched
    let s = reel_core::sync_status(&c, "bali", false).unwrap();
    assert_eq!(s.to_push.len(), 2);
    assert!(!s.in_sync);
    assert_eq!(s.last_cloud_check, None);

    // seed a baseline with one already synced → only the other is left to share
    let mut b = reel_core::store::FileSet::default();
    b.insert("jaeho/dji/DJI_0001.MP4", 1000);
    b.save(&c.base_path("bali")).unwrap();
    let s = reel_core::sync_status(&c, "bali", false).unwrap();
    assert_eq!(s.to_push.len(), 1);
    assert_eq!(s.to_push[0].name, "DJI_0002.MP4");
    // the same count rides along on the trip card, network-free
    assert_eq!(list_trips(&c)[0].sync.to_push, 1);
}

#[test]
fn push_writes_baseline_and_post_share_import_unsyncs() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping sync push test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, _pool, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");

    // share records the verified upload as the baseline
    let b = reel_core::store::FileSet::load(&c.base_path("bali"));
    assert_eq!(b.get("jaeho/dji/DJI_0001.MP4"), Some(2_000_000));
    assert_eq!(reel_core::trips_in_cloud(&c).get("bali"), Some(&true));

    // a post-share import: a new local master that isn't in the cloud
    touch(
        &trip.join("jaeho/dji/DJI_0002.MP4"),
        5,
        1_000_000,
        1_700_000_500,
    );
    assert_eq!(
        reel_core::trips_in_cloud(&c).get("bali"),
        Some(&false),
        "a post-share import is not safe to clear"
    );
    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert_eq!(s.to_push.len(), 1);
    assert_eq!(s.to_push[0].name, "DJI_0002.MP4");
    assert!(!s.in_sync);
}

#[test]
fn sync_pulls_new_pool_footage() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    // a friend drops footage straight into the cloud
    touch(
        &cloud.join("bali/alice/dji/DJI_0050.MP4"),
        7,
        1_500_000,
        1_700_000_600,
    );

    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert_eq!(s.to_pull.len(), 1);
    assert_eq!(s.to_pull[0].person, "alice");
    assert!(s.deleted_local.is_empty());

    let r = reel_core::reconcile(
        &c,
        "bali",
        reel_core::SyncActions {
            push: false,
            pull: true,
            push_deletions: false,
            restore_cloud: false,
        },
        |_| {},
    )
    .expect("reconcile");
    assert_eq!(r.pulled, 1);
    assert!(trip.join("alice/dji/DJI_0050.MP4").is_file());
    assert!(reel_core::sync_status(&c, "bali", true).unwrap().in_sync);
}

/// After an archive the cloud holds the *only* copy, and the baseline row is what
/// keeps it classified as intended-in-cloud rather than an offline-delete zombie.
/// A later push (importing one new clip, then sharing — or the topbar sweep, which
/// pushes every trip) must not clear that row while re-stating its own uploads.
#[test]
fn pushing_after_an_archive_keeps_the_archived_footage_in_the_baseline() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, _cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive");

    // New footage arrives and is shared. The archived master is still gone locally.
    touch(
        &trip.join("jaeho/dji/DJI_0002.MP4"),
        4,
        1_000_000,
        1_700_100_000,
    );
    reel_core::push_trip(&c, "bali", |_| {}).expect("second push");

    let b = reel_core::store::FileSet::load(&c.base_path("bali"));
    assert!(
        b.get("jaeho/dji/DJI_0001.MP4").is_some(),
        "the archived row survives a later push — it's the only thing keeping the \
         cloud's sole copy from reading as a completed delete"
    );
    assert!(
        b.get("jaeho/dji/DJI_0002.MP4").is_some(),
        "and the new one landed"
    );

    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(
        s.deleted_local.is_empty(),
        "archived raw still must not read as a zombie to clean"
    );
}

/// `rclone lsjson` exits non-zero for auth failures, dropped networks and
/// permission errors, not just "the path isn't there". Reading all of those as an
/// empty cloud walks every archived clip to `b_removes` — the baseline row is
/// dropped, and the next refresh offers the only remaining copy for deletion.
#[test]
fn a_failed_cloud_listing_is_an_error_not_an_empty_cloud() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive");

    // Make the listing fail the way a real outage does: readable path, unreadable
    // contents (rclone exits 6 — "less serious errors", not 3 "directory not found").
    let pooled = cloud.join("bali");
    let mut perms = fs::metadata(&pooled).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o000);
    }
    fs::set_permissions(&pooled, perms).unwrap();

    let got = reel_core::sync_status(&c, "bali", true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut back = fs::metadata(&pooled).unwrap().permissions();
        back.set_mode(0o755);
        fs::set_permissions(&pooled, back).unwrap();
    }

    assert!(
        got.is_err(),
        "a cloud we couldn't read must surface as an error, never as an empty cloud"
    );
    let b = reel_core::store::FileSet::load(&c.base_path("bali"));
    assert!(
        b.get("jaeho/dji/DJI_0001.MP4").is_some(),
        "and the failed listing must not have edited the baseline"
    );
}

#[test]
fn archive_keeps_a_trip_in_sync() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, _pool, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive");
    assert!(
        !trip.join("jaeho/dji/DJI_0001.MP4").exists(),
        "raw was freed"
    );

    // archived footage is intended-in-cloud and present → still in sync, NOT an
    // owed cleanup (the invariant: deletion is driven by intent, not local absence)
    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(
        s.deleted_local.is_empty(),
        "archived raw must not read as a zombie"
    );
    assert!(s.to_push.is_empty());
    assert!(s.in_sync);
    // ...but it IS surfaced as cloud-only (in the cloud, not on this machine)
    assert_eq!(s.cloud_only.len(), 1, "archived raw reads as cloud-only");
    let bali = list_trips(&c)
        .into_iter()
        .find(|x| x.name == "bali")
        .unwrap();
    assert_eq!(bali.sync.cloud_only, 1, "the card chip shows it too");
}

/// A friend whose cloud folder has no camera level (`person/base`, not
/// `person/camera/base`) still counts as local footage. `push`/`pull` write those
/// rels into the baseline, so a stricter reader in `sync` left them classified
/// `L✗ B✓ R✓` — cloud-only forever, sitting on disk the whole time. This was worth
/// 303 phantom clips on a real trip.
#[test]
fn a_friends_footage_with_no_camera_folder_still_reads_as_local() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    // alice uploaded straight into her folder — no camera directory
    touch(
        &cloud.join("bali/alice/CLIP_0050.MP4"),
        7,
        1_500_000,
        1_700_000_600,
    );

    let r = reel_core::reconcile(
        &c,
        "bali",
        reel_core::SyncActions {
            push: false,
            pull: true,
            push_deletions: false,
            restore_cloud: false,
        },
        |_| {},
    )
    .expect("reconcile");
    assert_eq!(r.pulled, 1);
    let local = trip.join("alice/CLIP_0050.MP4");
    assert!(local.is_file(), "it came down");

    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(
        s.cloud_only.is_empty(),
        "a clip that's on disk must never read as cloud-only: {:?}",
        s.cloud_only.iter().map(|i| &i.rel).collect::<Vec<_>>()
    );
    assert!(
        s.to_pull.is_empty(),
        "and it must not offer to pull it again"
    );
    assert!(s.in_sync);
}

/// The way back from archiving. `cloud_only` was surfaced from the start and
/// described in the model as "re-downloadable", but nothing implemented the
/// download: archive your raw to free the disk and the footage was stranded in the
/// cloud. Restore closes that, and stays opt-in so freeing disk isn't undone by a
/// stray click of Sync.
#[test]
fn archived_footage_can_be_brought_back_down() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, _pool, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive");
    let raw = trip.join("jaeho/dji/DJI_0001.MP4");
    assert!(!raw.exists(), "raw was freed");
    assert_eq!(
        reel_core::sync_status(&c, "bali", true)
            .unwrap()
            .cloud_only
            .len(),
        1
    );

    // Every other leg ticked must still leave the freed disk freed.
    let r = reel_core::reconcile(
        &c,
        "bali",
        reel_core::SyncActions {
            push: true,
            pull: true,
            push_deletions: true,
            restore_cloud: false,
        },
        |_| {},
    )
    .expect("reconcile");
    assert_eq!(r.restored, 0);
    assert!(
        !raw.exists(),
        "restore is opt-in — a plain Sync must never re-fill disk you freed"
    );

    // Ticking it brings the footage back down.
    let r = reel_core::reconcile(
        &c,
        "bali",
        reel_core::SyncActions {
            push: false,
            pull: false,
            push_deletions: false,
            restore_cloud: true,
        },
        |_| {},
    )
    .expect("reconcile");
    assert_eq!(r.restored, 1);
    assert!(raw.is_file(), "the archived master is back on this machine");
    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(s.cloud_only.is_empty(), "nothing is cloud-only any more");
    assert!(s.in_sync);
}

/// A rel is a path into the trip, so it must not be able to climb out of it. The
/// rels `reconcile` passes are engine-derived, but `restore` is reachable from the
/// command layer, where the list crosses the IPC boundary.
#[test]
fn restore_refuses_to_climb_out_of_the_trip() {
    let d = tempfile::tempdir().unwrap();
    let (_lib, _pool, c, _trip) = sync_env(d.path());
    for bad in [
        "../../.ssh/id_rsa",
        "/etc/passwd",
        "jaeho/../../escape.MP4",
        "",
    ] {
        let e =
            reel_core::restore(&c, "bali", &[bad.to_string()], |_| {}).expect_err("must refuse");
        assert!(e.contains("unsafe path"), "{bad:?} gave: {e}");
    }
}

#[test]
fn global_sync_pushes_and_pulls_every_trip() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());
    // bali has my unshared master (from sync_env), and a friend has footage in the
    // cloud that I don't have locally yet.
    touch(
        &cloud.join("bali/alice/dji/DJI_0050.MP4"),
        7,
        1_000_000,
        1_700_000_600,
    );

    let r = reel_core::reconcile_all(&c, |_| {}).expect("global sync");
    assert_eq!(r.pushed, 1, "my unshared footage was uploaded");
    assert_eq!(r.pulled, 1, "the friend's footage was pulled");
    assert!(
        cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "mine is now in the cloud"
    );
    assert!(
        trip.join("alice/dji/DJI_0050.MP4").is_file(),
        "the friend's is now local"
    );
    // a second run has nothing additive left to do
    let again = reel_core::reconcile_all(&c, |_| {}).expect("global sync again");
    assert!(again.in_sync);
}

#[test]
fn premigration_archived_reads_as_cloud_only_not_zombie() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, _pool, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    // simulate a trip shared BEFORE this feature (no baseline file) whose raw was
    // then archived (freed locally), footage still in the cloud
    std::fs::remove_file(c.base_path("bali")).ok();
    std::fs::remove_dir_all(trip.join("jaeho")).unwrap();

    // the migration seed must adopt your cloud footage into the baseline so it reads
    // as cloud-only, NOT as an offline-delete zombie to clean
    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(
        s.deleted_local.is_empty(),
        "archived-without-baseline must not read as a zombie"
    );
    assert_eq!(s.cloud_only.len(), 1, "it reads as cloud-only");
}

#[test]
fn offline_delete_surfaces_then_reconcile_cleans_zombie() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");

    // delete while the remote is unreachable
    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_x:cloud".into();
    reel_core::delete_clips(&c_off, &[master.display().to_string()]).expect("delete");
    assert!(!master.exists(), "removed locally");
    assert!(
        cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "the cloud copy survives an offline delete"
    );

    // back online, sync sees the zombie and can clear it
    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert_eq!(s.deleted_local.len(), 1);
    let r = reel_core::reconcile(
        &c,
        "bali",
        reel_core::SyncActions {
            push: false,
            pull: false,
            push_deletions: true,
            restore_cloud: false,
        },
        |_| {},
    )
    .expect("reconcile");
    assert_eq!(r.deleted, 1);
    assert!(
        !cloud.join("bali/jaeho/dji/DJI_0001.MP4").exists(),
        "the zombie is gone from the cloud"
    );
    assert!(reel_core::sync_status(&c, "bali", true).unwrap().in_sync);
}

/// A rename moves the trip's whole cloud folder, so the people it's shared with
/// keep it, friends' footage included (#87): Nextcloud keys a share to the
/// folder's file id, which a server-side move keeps (checked on the owner's
/// server). Moving only your subfolder left them a folder without your footage.
#[test]
fn rename_moves_the_trips_whole_cloud_folder() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    touch(
        &cloud.join("bali/alice/dji/DJI_0050.MP4"),
        7,
        100_000,
        1_700_000_600,
    );
    fs::create_dir_all(c.share_cache_path("bali").parent().unwrap()).unwrap();
    fs::write(c.share_cache_path("bali"), "7\talice\n").unwrap();

    let r = reel_core::rename_trip(&c, "bali", "sumatra").expect("rename");
    assert!(r.cloud_synced);
    assert!(cloud.join("sumatra/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(
        cloud.join("sumatra/alice/dji/DJI_0050.MP4").is_file(),
        "the friend's footage moves with the folder"
    );
    assert!(
        !cloud.join("bali").exists(),
        "nothing is left under the old name"
    );
    assert!(c.base_path("sumatra").exists());
    assert!(!c.base_path("bali").exists());
    assert!(
        c.share_cache_path("sumatra").is_file() && !c.share_cache_path("bali").exists(),
        "the shares the folder took along are cached under its new name"
    );
}

/// A rename onto a name the cloud already holds can't keep the folder whole: a
/// move into an existing folder merges file by file. Only your subfolder moves,
/// and what others have there stays.
#[test]
fn rename_onto_a_name_the_cloud_holds_moves_only_your_folder() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    touch(&cloud.join("bali/alice/dji/DJI_0050.MP4"), 7, 100_000, 1);
    touch(&cloud.join("sumatra/bob/dji/DJI_0090.MP4"), 8, 100_000, 1);
    fs::create_dir_all(c.share_cache_path("bali").parent().unwrap()).unwrap();
    fs::write(c.share_cache_path("bali"), "7\talice\n").unwrap();

    reel_core::rename_trip(&c, "bali", "sumatra").expect("rename");
    assert!(
        !c.share_cache_path("sumatra").exists() && !c.share_cache_path("bali").exists(),
        "the shares stayed on the old folder, so they are looked up again"
    );
    assert!(cloud.join("sumatra/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(cloud.join("sumatra/bob/dji/DJI_0090.MP4").is_file());
    assert!(cloud.join("bali/alice/dji/DJI_0050.MP4").is_file());
    assert!(!cloud.join("bali/jaeho").exists());
}

/// A cloud call cut off after the server acted (a timeout, a Stop) leaves its op
/// queued though its change landed; its source is gone, so every replay failed
/// and the op stayed queued for good. Replay now finds the change there.
#[test]
fn a_queued_op_whose_change_already_landed_leaves_the_queue() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let cloud = d.path().join("cloud");
    let mut c = cfg(&lib, &d.path().join("state"), None);
    c.remote = cloud.display().to_string();
    make_trip(&lib, "java");
    make_trip(&lib, "sumatra");
    touch(
        &cloud.join("java/jaeho/dji/DJI_0001.MP4"),
        0x11,
        1000,
        FIRST,
    );
    touch(
        &cloud.join("sumatra/jaeho/dji/DJI_0002.MP4"),
        0x12,
        1000,
        FIRST,
    );
    fs::create_dir_all(cloud.join("flores")).unwrap(); // a purge takes your folder alone
    let ops = [
        reel_core::store::PendingOp::Move {
            from: "bali".into(),
            to: "java".into(),
            rel: "jaeho/dji/DJI_0001.MP4".into(),
            to_rel: None,
        },
        reel_core::store::PendingOp::Rename {
            old: "lombok".into(),
            new: "sumatra".into(),
        },
        reel_core::store::PendingOp::Purge {
            trip: "flores".into(),
        },
    ];
    reel_core::store::Pending::update(&c.pending_path(), |p| {
        for op in ops {
            p.push(FIRST, op);
        }
    })
    .unwrap();

    reel_core::reconcile_all(&c, |_| {}).unwrap();
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path())
            .rows
            .len(),
        0,
        "each op's change is already in the cloud"
    );
    assert!(cloud.join("java/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(cloud.join("sumatra/jaeho/dji/DJI_0002.MP4").is_file());
}

/// A queued move whose source is still there didn't land: it stays queued.
#[test]
fn a_queued_move_that_failed_stays_queued() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let cloud = d.path().join("cloud");
    let mut c = cfg(&lib, &d.path().join("state"), None);
    c.remote = cloud.display().to_string();
    make_trip(&lib, "bali");
    make_trip(&lib, "java");
    // A different file already holds the destination name: --immutable refuses.
    touch(
        &cloud.join("bali/jaeho/dji/DJI_0001.MP4"),
        0x11,
        1000,
        FIRST,
    );
    touch(
        &cloud.join("java/jaeho/dji/DJI_0001.MP4"),
        0x22,
        2000,
        FIRST,
    );
    let op = reel_core::store::PendingOp::Move {
        from: "bali".into(),
        to: "java".into(),
        rel: "jaeho/dji/DJI_0001.MP4".into(),
        to_rel: None,
    };
    reel_core::store::Pending::update(&c.pending_path(), |p| p.push(FIRST, op)).unwrap();
    reel_core::reconcile_all(&c, |_| {}).unwrap();
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path())
            .rows
            .len(),
        1
    );
    assert!(cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file());
}

#[test]
fn offline_move_queues_then_reconcile_applies() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (lib, cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    let master = trip.join("jaeho/dji/DJI_0001.MP4");

    // move to a new trip while offline
    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_y:cloud".into();
    reel_core::move_clips(&c_off, &[master.display().to_string()], "java").expect("move");
    assert!(
        lib.join("java/jaeho/dji/DJI_0001.MP4").is_file(),
        "moved locally"
    );
    assert!(
        cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "the cloud copy stays at the source while offline"
    );
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path()).count_for("java"),
        1
    );

    // reconcile the destination online → the queued move replays server-side
    let r = reel_core::reconcile(&c, "java", reel_core::SyncActions::default(), |_| {})
        .expect("reconcile");
    assert_eq!(r.replayed, 1);
    assert!(
        cloud.join("java/jaeho/dji/DJI_0001.MP4").is_file(),
        "the cloud move was applied"
    );
    assert!(
        !cloud.join("bali/jaeho/dji/DJI_0001.MP4").exists(),
        "the old cloud copy is gone"
    );
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path()).count_for("java"),
        0
    );
}

/// A shared clip moved offline into a trip that already has its name takes a
/// numbered one there, and the queued cloud move replays to that name, not over
/// the other clip's.
#[test]
fn an_offline_move_onto_a_taken_name_replays_to_the_numbered_one() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (lib, cloud, c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    let java = make_trip(&lib, "java");
    touch(
        &java.join("jaeho/dji/DJI_0001.MP4"),
        2,
        1_000_000,
        1_700_000_300,
    );
    let master = trip.join("jaeho/dji/DJI_0001.MP4");

    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_n:cloud".into();
    let r = reel_core::move_clips(&c_off, &[master.display().to_string()], "java").unwrap();
    assert_eq!(r.renamed, vec!["DJI_0001-2.MP4"]);
    assert!(!r.cloud_synced);

    let s = reel_core::sync_status(&c, "java", true).expect("status");
    let to_push: Vec<&str> = s.to_push.iter().map(|f| f.rel.as_str()).collect();
    assert!(
        !to_push.contains(&"jaeho/dji/DJI_0001-2.MP4"),
        "the queued move covers the numbered copy: {to_push:?}"
    );
    let r = reel_core::reconcile(&c, "java", reel_core::SyncActions::default(), |_| {})
        .expect("reconcile");
    assert_eq!(r.replayed, 1);
    assert_eq!(
        fs::metadata(cloud.join("java/jaeho/dji/DJI_0001-2.MP4"))
            .unwrap()
            .len(),
        2_000_000,
        "the moved clip's cloud copy follows it to its numbered name"
    );
    assert!(!cloud.join("bali/jaeho/dji/DJI_0001.MP4").exists());
}

/// A build from before numbered names reads a "move" row by its first five
/// columns and would replay a move to a numbered name onto the plain one, over
/// the cloud clip the number avoids. Such a build skips a kind it doesn't know.
#[test]
fn a_queued_move_to_a_numbered_name_is_a_kind_older_builds_skip() {
    use reel_core::store::{Pending, PendingOp};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("pending.tsv");
    let renamed = PendingOp::Move {
        from: "bali".into(),
        to: "java".into(),
        rel: "jaeho/dji/DJI_0001.MP4".into(),
        to_rel: Some("jaeho/dji/DJI_0001-2.MP4".into()),
    };
    let plain = PendingOp::Move {
        from: "bali".into(),
        to: "java".into(),
        rel: "jaeho/dji/DJI_0002.MP4".into(),
        to_rel: None,
    };
    let mut q = Pending::default();
    q.push(1, renamed.clone());
    q.push(2, plain.clone());
    q.save(&p).unwrap();

    let text = fs::read_to_string(&p).unwrap();
    let kinds: Vec<&str> = text.lines().filter_map(|l| l.split('\t').nth(1)).collect();
    assert_eq!(kinds, ["move2", "move"]);
    let back: Vec<PendingOp> = Pending::load(&p)
        .rows
        .into_iter()
        .map(|(_, op)| op)
        .collect();
    assert_eq!(back, [renamed, plain]);
}

#[test]
fn offline_rename_queues_and_does_not_offer_reupload() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");

    // rename while the remote is unreachable — the cloud move can't happen now
    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_r:cloud".into();
    reel_core::rename_trip(&c_off, "bali", "flores").expect("rename");
    assert!(
        lib.join("flores/jaeho/dji/DJI_0001.MP4").is_file(),
        "renamed locally"
    );
    assert!(
        cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "the cloud copy is still under the old name"
    );
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path()).count_for("flores"),
        1,
        "the rename is queued"
    );

    // the crux: status must NOT offer to re-upload — the footage is already up,
    // under the old name; a re-upload would duplicate it and orphan "bali"
    let s = reel_core::sync_status(&c, "flores", true).expect("status");
    assert!(s.to_push.is_empty(), "a queued rename suppresses re-upload");
    assert!(!s.in_sync);
    let flores = list_trips(&c)
        .into_iter()
        .find(|x| x.name == "flores")
        .unwrap();
    assert_eq!(flores.sync.to_push, 0, "the card chip agrees, network-free");
    assert_eq!(flores.sync.pending, 1);

    // reconcile replays the rename server-side — no bytes re-uploaded
    let r = reel_core::reconcile(&c, "flores", reel_core::SyncActions::default(), |_| {})
        .expect("reconcile");
    assert_eq!(r.replayed, 1);
    assert!(
        cloud.join("flores/jaeho/dji/DJI_0001.MP4").is_file(),
        "the cloud folder moved to the new name"
    );
    assert!(
        !cloud.join("bali/jaeho").exists(),
        "the old cloud name is gone"
    );
    assert!(reel_core::sync_status(&c, "flores", true).unwrap().in_sync);
}

/// A queued Move points at its destination trip by name. Rename that destination
/// and the op must follow, or it replays against a trip that no longer exists and
/// lands the clip in the cloud under the stale name — an orphan beside the real one.
#[test]
fn renaming_a_trip_retargets_a_queued_move_into_it() {
    use reel_core::store::{Pending, PendingOp};
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    make_trip(&lib, "java");
    let c = cfg(&lib, &state, None);

    // Stand in for an offline move that couldn't mirror to the cloud yet.
    Pending::update(&c.pending_path(), |p| {
        p.push(
            1,
            PendingOp::Move {
                from: "bali".into(),
                to: "java".into(),
                rel: "jaeho/dji/DJI_0001.MP4".into(),
                to_rel: None,
            },
        );
    })
    .unwrap();

    reel_core::rename_trip(&c, "java", "borneo").expect("rename");

    let back = Pending::load(&c.pending_path());
    let moves: Vec<_> = back
        .rows
        .iter()
        .filter_map(|(_, o)| match o {
            PendingOp::Move { to, .. } => Some(to.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        moves,
        vec!["borneo".to_string()],
        "the queued move now targets the trip's new name, not the vanished one"
    );
}

#[test]
fn offline_delete_trip_queues_purge_then_reconcile_all_applies() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");

    // delete the whole trip while offline — its local dir is gone, so only a
    // queued purge can clean the cloud later
    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_z:cloud".into();
    reel_core::delete_trip(&c_off, "bali").expect("delete trip");
    assert!(!lib.join("bali").exists(), "local trip removed");
    assert!(
        cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file(),
        "the cloud copy survives the offline delete"
    );
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path()).count_for("bali"),
        1
    );

    let r = reel_core::reconcile_all(&c, |_| {}).expect("reconcile_all");
    assert_eq!(r.replayed, 1);
    assert!(
        !cloud.join("bali/jaeho").exists(),
        "your cloud subtree is purged"
    );
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path()).count_for("bali"),
        0
    );
}

fn dl(trip: &str, rel: &str, local: bool, in_cloud: bool, bytes: u64) -> reel_core::model::DupLoc {
    reel_core::model::DupLoc {
        trip: trip.into(),
        rel: rel.into(),
        local,
        in_cloud,
        bytes,
    }
}

#[test]
fn dedup_scan_finds_cross_trip_dupes_and_prefers_named_trip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None); // remote "test:cloud" is unreachable → local-only scan

    let sz = 6_000_000usize;
    touch(&lib.join("party/.reel"), 0, 1, 1);
    touch(&lib.join("2026-05-26_to_06-12/.reel"), 0, 1, 1);
    // the same clip in a named trip and in a default date-range trip
    touch(
        &lib.join("party/jaeho/dji/DJI_0004.MP4"),
        0xAA,
        sz,
        1_700_000_000,
    );
    touch(
        &lib.join("2026-05-26_to_06-12/jaeho/dji/DJI_0004.MP4"),
        0xAA,
        sz,
        1_700_000_000,
    );
    // a clip that lives in only one trip must NOT be flagged
    touch(
        &lib.join("party/jaeho/dji/DJI_0009.MP4"),
        0xBB,
        1000,
        1_700_000_100,
    );

    let rep = reel_core::dedup::scan(&c).unwrap();
    assert_eq!(rep.groups.len(), 1, "one duplicate group");
    let g = &rep.groups[0];
    assert_eq!(g.copies.len(), 2);
    assert_eq!(g.bytes, sz as u64);
    assert_eq!(g.reclaimable, sz as u64, "one redundant copy's worth");
    assert_eq!(rep.total_reclaimable, sz as u64);
    assert_eq!(
        g.copies[g.suggested_keep].trip, "party",
        "the named trip is the canonical keep, not the date-range default"
    );
}

#[test]
fn dedup_prune_keeps_canonical_drops_baseline_and_never_tombstones() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let sz = 5_000_000usize;
    let rel = "jaeho/dji/DJI_0004.MP4";
    touch(&lib.join("party/.reel"), 0, 1, 1);
    touch(&lib.join("2026-05-26_to_06-12/.reel"), 0, 1, 1);
    let keep = lib.join("party").join(rel);
    let dup = lib.join("2026-05-26_to_06-12").join(rel);
    touch(&keep, 0xAA, sz, 1_700_000_000);
    touch(&dup, 0xAA, sz, 1_700_000_000);
    // the redundant trip's baseline lists the clip — pruning must drop that row
    fs::create_dir_all(state.join("synced")).unwrap();
    fs::write(
        state.join("synced/2026-05-26_to_06-12.tsv"),
        format!("{rel}\t{sz}\n"),
    )
    .unwrap();

    let res = reel_core::dedup::resolve(
        &c,
        vec![reel_core::model::DupResolution {
            keep: dl("party", rel, true, false, sz as u64),
            remove: vec![dl("2026-05-26_to_06-12", rel, true, false, sz as u64)],
        }],
        |_| {},
    )
    .unwrap();

    assert_eq!(res.removed_local, 1);
    assert_eq!(res.freed, sz as u64);
    assert!(keep.is_file(), "canonical copy kept");
    assert!(!dup.is_file(), "redundant copy pruned");
    // pruning is NOT a permanent delete: the content survives, so no tombstone
    let tombs = state.join("deleted.tsv");
    assert!(
        !tombs.exists() || fs::read_to_string(&tombs).unwrap().trim().is_empty(),
        "a prune must not tombstone the content id"
    );
    let base = fs::read_to_string(state.join("synced/2026-05-26_to_06-12.tsv")).unwrap();
    assert!(!base.contains("DJI_0004"), "baseline drops the pruned clip");
}

#[test]
fn dedup_prune_carries_the_pruned_copys_cuts_to_the_survivor() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let c = cfg(&lib, &d.path().join("state"), None);

    let sz = 5_000_000usize;
    let rel = "jaeho/dji/DJI_0004.MP4";
    touch(&lib.join("party/.reel"), 0, 1, 1);
    touch(&lib.join("dup/.reel"), 0, 1, 1);
    touch(&lib.join("party").join(rel), 0xAA, sz, 1_700_000_000);
    touch(&lib.join("dup").join(rel), 0xAA, sz, 1_700_000_000);
    // two cuts of the pruned master, one name already taken in the survivor, and
    // a cut of an unrelated master that must stay where it is
    let stem = "jaeho__dji__DJI_0004";
    touch(&lib.join(format!("dup/clips/{stem}_c01.mp4")), 1, 100, 1);
    touch(
        &lib.join(format!("dup/clips/{stem}_c02_jump.mp4")),
        2,
        100,
        1,
    );
    touch(&lib.join(format!("party/clips/{stem}_c01.mp4")), 3, 100, 1);
    touch(
        &lib.join("dup/clips/jaeho__dji__DJI_0009_c01.mp4"),
        4,
        100,
        1,
    );

    let res = reel_core::dedup::resolve(
        &c,
        vec![reel_core::model::DupResolution {
            keep: dl("party", rel, true, false, sz as u64),
            remove: vec![dl("dup", rel, true, false, sz as u64)],
        }],
        |_| {},
    )
    .unwrap();
    assert_eq!(res.removed_local, 1);

    let party = lib.join("party/clips");
    assert_eq!(
        fs::read(party.join(format!("{stem}_c01.mp4"))).unwrap()[0],
        3
    );
    assert!(party.join(format!("{stem}_c02_jump.mp4")).is_file());
    assert_eq!(
        fs::read(party.join(format!("{stem}_c01__dup.mp4"))).unwrap()[0],
        1,
        "a taken name keeps both cuts"
    );
    assert!(!lib.join(format!("dup/clips/{stem}_c01.mp4")).exists());
    assert!(lib.join("dup/clips/jaeho__dji__DJI_0009_c01.mp4").is_file());
}

#[test]
fn dedup_prune_wont_delete_when_canonical_unverifiable() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None); // remote unreachable → the cloud copy can't be confirmed

    let rel = "jaeho/dji/DJI_0004.MP4";
    touch(&lib.join("party/.reel"), 0, 1, 1);
    let only_local = lib.join("party").join(rel);
    touch(&only_local, 0xAA, 4_000_000, 1_700_000_000);

    // keep is cloud-only while offline → the survivor is unverifiable, so nothing
    // may be deleted.
    let res = reel_core::dedup::resolve(
        &c,
        vec![reel_core::model::DupResolution {
            keep: dl("some-cloud-trip", rel, false, true, 4_000_000),
            remove: vec![dl("party", rel, true, false, 4_000_000)],
        }],
        |_| {},
    )
    .unwrap();

    assert_eq!(res.removed_local, 0);
    assert_eq!(res.skipped, 1);
    assert!(
        only_local.is_file(),
        "the only reachable copy is left intact"
    );
}

#[test]
fn dedup_prune_skips_name_size_collision_with_different_content() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let sz = 4_000_000usize;
    let rel = "jaeho/dji/DJI_0004.MP4";
    touch(&lib.join("party/.reel"), 0, 1, 1);
    touch(&lib.join("grad/.reel"), 0, 1, 1);
    let keep = lib.join("party").join(rel);
    let other = lib.join("grad").join(rel);
    touch(&keep, 0xAA, sz, 1_700_000_000); // same name + size…
    touch(&other, 0xBB, sz, 1_700_000_000); // …but different content

    let res = reel_core::dedup::resolve(
        &c,
        vec![reel_core::model::DupResolution {
            keep: dl("party", rel, true, false, sz as u64),
            remove: vec![dl("grad", rel, true, false, sz as u64)],
        }],
        |_| {},
    )
    .unwrap();

    assert_eq!(
        res.removed_local, 0,
        "content differs → not a real duplicate"
    );
    assert_eq!(res.skipped, 1);
    assert!(other.is_file(), "the differing file is kept");
}

// A permanent delete of *pulled* footage must not undo itself on the next sync.
// The owner's cloud copy legitimately stays up there, so the clip has to keep its
// baseline row: drop it and the compare reads `L✗ B✗ R✓` for someone else's
// footage, which classifies as "to pull" — and `reconcile_all` (the topbar Sync)
// pulls without asking, silently re-downloading what you just deleted.
#[test]
fn deleting_pulled_footage_does_not_offer_to_pull_it_back() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, trip) = sync_env(d.path());

    // a friend's clip: in the cloud, and pulled down locally
    let master = trip.join("alice/dji/DJI_0050.MP4");
    touch(&master, 7, 1_000_000, 1_700_000_100);
    touch(
        &cloud.join("bali/alice/dji/DJI_0050.MP4"),
        7,
        1_000_000,
        1_700_000_100,
    );
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    // a live refresh backfills alice's clip into the baseline (present both sides)
    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(s.in_sync, "starts in sync");

    let r = reel_core::delete_clips(&c, &[master.display().to_string()]).expect("delete");
    assert_eq!(r.kept_cloud, 1, "a friend's cloud copy is never removed");
    assert!(!master.exists(), "local copy gone");
    assert!(
        cloud.join("bali/alice/dji/DJI_0050.MP4").is_file(),
        "her cloud copy survives"
    );

    let s = reel_core::sync_status(&c, "bali", true).expect("status");
    assert!(
        s.to_pull.is_empty(),
        "a permanently-deleted pulled clip must not come back as 'to pull'"
    );
    assert_eq!(
        s.cloud_only.len(),
        1,
        "it reads as cloud-only — in the cloud, not on this machine"
    );
}

// Dedup prunes your redundant copies, but a duplicate under someone else's
// `person/` folder is their contribution: the local copy goes, their cloud copy
// stays (the rule `remove::delete_clips` already follows). Its baseline row must
// survive too, or the next sync would offer to pull the clip back.
#[test]
fn dedup_prune_never_removes_a_friends_pool_copy() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string(); // a reachable cloud, so a delete would land

    let sz = 3_000_000usize;
    let rel = "alice/dji/DJI_0050.MP4";
    make_trip(&lib, "party");
    make_trip(&lib, "bali");
    let keep = lib.join("party").join(rel);
    let dup = lib.join("bali").join(rel);
    touch(&keep, 0xBB, sz, 1_700_000_000);
    touch(&dup, 0xBB, sz, 1_700_000_000);
    // her copy really is up in the cloud
    let in_cloud = cloud.join("bali").join(rel);
    touch(&in_cloud, 0xBB, sz, 1_700_000_000);
    fs::create_dir_all(state.join("synced")).unwrap();
    fs::write(state.join("synced/bali.tsv"), format!("{rel}\t{sz}\n")).unwrap();

    let res = reel_core::dedup::resolve(
        &c,
        vec![reel_core::model::DupResolution {
            keep: dl("party", rel, true, false, sz as u64),
            // the redundant copy is local AND in the cloud, under alice's folder
            remove: vec![dl("bali", rel, true, true, sz as u64)],
        }],
        |_| {},
    )
    .unwrap();

    assert_eq!(res.removed_local, 1, "the redundant local copy is pruned");
    assert_eq!(res.removed_cloud, 0, "her cloud copy is never deleted");
    assert_eq!(res.kept_cloud, 1, "and it's reported as kept");
    assert!(
        in_cloud.is_file(),
        "her actual cloud bytes survive the prune"
    );
    assert!(!dup.is_file(), "local duplicate gone");
    assert!(keep.is_file(), "canonical kept");
    let base = fs::read_to_string(state.join("synced/bali.tsv")).unwrap();
    assert!(
        base.contains("DJI_0050"),
        "a friend's in_cloud clip keeps its baseline row, so sync won't re-pull it"
    );
}

// Every Tauri command runs on its own blocking thread with no coordination, so a
// background sweep and a user action read-modify-write the same state files at the
// same time. The atomic write stops a *torn* file but not a lost update: both load,
// both mutate, the last save wins. A dropped baseline row self-heals on the next
// refresh — a dropped tombstone lets deleted footage re-import, and a dropped
// ledger row loses an import. This is the guard for that.
#[test]
fn concurrent_state_updates_dont_lose_rows() {
    use reel_core::ledger::{Ledger, LedgerRow, Tombstones};

    let d = tempfile::tempdir().unwrap();
    let state = d.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let c = cfg(&d.path().join("Videos"), &state, None);

    const N: usize = 24;
    std::thread::scope(|s| {
        for i in 0..N {
            let c = &c;
            s.spawn(move || {
                let id = format!("id-{i:03}");
                Tombstones::update(&c.tombstones_path(), |t| t.insert(&id)).unwrap();
                Ledger::update(&c.ledger_path(), |l| {
                    l.upsert(LedgerRow {
                        id: id.clone(),
                        trip: "bali".into(),
                        person: "jaeho".into(),
                        camera: "dji".into(),
                        base: format!("DJI_{i:04}.MP4"),
                        bytes: "1".into(),
                        captured: "0".into(),
                        imported_at: "0".into(),
                        blake3: String::new(),
                    })
                })
                .unwrap();
            });
        }
    });

    let tombs = Tombstones::load(&c.tombstones_path());
    let lost_tombs: Vec<String> = (0..N)
        .map(|i| format!("id-{i:03}"))
        .filter(|id| !tombs.contains(id))
        .collect();
    assert!(
        lost_tombs.is_empty(),
        "{} of {N} concurrent tombstones were lost: {lost_tombs:?}",
        lost_tombs.len()
    );

    let ledger = Ledger::load(&c.ledger_path());
    let lost_rows: Vec<String> = (0..N)
        .map(|i| format!("id-{i:03}"))
        .filter(|id| ledger.trip_of(id).is_none())
        .collect();
    assert!(
        lost_rows.is_empty(),
        "{} of {N} concurrent ledger rows were lost: {lost_rows:?}",
        lost_rows.len()
    );
}

// ---- stills: a grabbed frame is an ordinary capture ----

/// The ffmpeg decode is skipped when the frame already exists (the grab is
/// idempotent per millisecond), which lets the rest of the contract — ledger row,
/// filmstrip ordering, discovery as a capture — be tested without a real video.
#[test]
fn a_grabbed_still_joins_the_trip_as_a_capture() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("lib");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let master = lib.join("DOHA/jaeho/DJI/DJI_0030_D.MP4");
    touch(&master, 0xAB, 5_000_000, 1_700_000_000);
    // stand in for the ffmpeg output at exactly the path grab_still derives
    let still = lib.join("DOHA/jaeho/DJI/DJI_0030_D_t12480.jpg");
    touch(&still, 0x11, 4096, 1);

    let r = reel_core::grab_still(&c, &master, 12.48).unwrap();
    assert_eq!(r.name, "DJI_0030_D_t12480.jpg");
    assert_eq!(r.path, still.to_string_lossy());

    // ledgered under the master's own trip/person/camera, so it's tracked like an import
    let row = Ledger::load(&c.ledger_path()).row_of(&r.fileid).cloned();
    let row = row.expect("a still must be recorded on the ledger");
    assert_eq!(
        (row.trip.as_str(), row.person.as_str(), row.camera.as_str()),
        ("DOHA", "jaeho", "DJI")
    );

    // mtime = the moment in the footage, so masters_in sorts it right after its source
    assert_eq!(captured_at(&still), 1_700_000_012);
    let found = reel_core::media::masters_in(&lib.join("DOHA"));
    assert_eq!(
        found,
        vec![master.clone(), still.clone()],
        "the still must be discovered as a capture, ordered after its source"
    );

    // a repeat grab of the same frame is the same file, not a second picture
    let again = reel_core::grab_still(&c, &master, 12.4801).unwrap();
    assert_eq!(again.path, r.path);
    assert_eq!(reel_core::media::masters_in(&lib.join("DOHA")).len(), 2);
}

#[test]
fn a_still_is_refused_outside_the_library() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("lib");
    let state = d.path().join("state");
    fs::create_dir_all(&lib).unwrap();
    let c = cfg(&lib, &state, None);

    let outside = d.path().join("elsewhere/DJI_0001.MP4");
    touch(&outside, 0xAB, 1000, 1_700_000_000);
    let err = reel_core::grab_still(&c, &outside, 1.0).unwrap_err();
    assert!(err.contains("isn't in the library"), "got: {err}");
}

// ---- archived is an intent, not an inference ----

/// The case the old "no masters + some clips" guess could never see: freeing a
/// trip you never cut. That read as `Empty` — indistinguishable from a trip with
/// nothing in it — which, now that archived trips are filed off the dashboard,
/// would quietly lose the trip instead of just mislabelling it.
#[test]
fn an_archive_with_no_cut_clips_still_reads_as_archived() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\narchived=1\n").unwrap();

    assert_eq!(list_trips(&c)[0].state, TripState::Archived);
}

/// A library archived before the marker existed must not read as `Empty` after the
/// upgrade — the old inference stays as a fallback.
#[test]
fn a_trip_archived_before_the_marker_still_reads_as_archived() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\n").unwrap(); // no archived= line
    touch(&trip.join("clips/DJI_0001_c01.mp4"), 7, 2000, 1_700_000_000);

    assert_eq!(list_trips(&c)[0].state, TripState::Archived);
}

/// A stale marker must not strand a trip whose footage is back: `restore` clears
/// it, but the state ignores it while masters exist either way.
#[test]
fn footage_on_disk_overrides_a_stale_archived_marker() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\narchived=1\n").unwrap();
    touch(
        &trip.join("jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );

    let t = &list_trips(&c)[0];
    assert_eq!(t.state, TripState::Imported, "raw is back — not archived");
}

/// An archived trip kept its cover and dates: the ledger remembers every capture
/// and the poster cache is keyed by content id *outside* the trip, so freeing the
/// disk shouldn't blank the card as though the footage never existed.
#[test]
fn an_archived_trip_keeps_its_cover_and_dates() {
    use reel_core::ledger::LedgerRow;
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let c = cfg(&lib, &state, None);

    let trip = lib.join("bali");
    fs::create_dir_all(&trip).unwrap();
    fs::write(trip.join(".reel"), "reel project\narchived=1\n").unwrap();

    // what the ledger still knows about footage that's no longer on disk
    Ledger::update(&c.ledger_path(), |l| {
        for (i, at) in [1_700_000_900i64, 1_700_000_100, 1_700_000_500]
            .into_iter()
            .enumerate()
        {
            l.upsert(LedgerRow {
                id: format!("id-{i}"),
                trip: "bali".into(),
                person: "jaeho".into(),
                camera: "dji".into(),
                base: format!("DJI_000{i}.MP4"),
                bytes: "2000000".into(),
                captured: at.to_string(),
                imported_at: "0".into(),
                blake3: String::new(),
            });
        }
    })
    .unwrap();

    let t = &list_trips(&c)[0];
    assert_eq!(t.state, TripState::Archived);
    assert_eq!(
        t.cover.as_ref().map(|x| x.fileid.as_str()),
        Some("id-1"),
        "cover is the earliest capture, by the id its poster is cached under"
    );
    assert_eq!(
        t.start,
        Some(1_700_000_100),
        "trip still knows when it began"
    );
    assert_eq!(t.end, Some(1_700_000_900), "and when it ended");
}

// ---- kdenlive timeline: every mark on one editable project ----

/// The arithmetic the whole export rests on. Seconds in `marks.tsv` become frame
/// numbers in MLT, and MLT's `out` is *inclusive* — so a naive `end - start`
/// loses a frame on every segment, and a naive `fps = 30` misplaces every mark on
/// footage that isn't 30 fps. Both are silent failures: the timeline still opens,
/// it's just wrong. Rate here is 24000/1001, which is what every DJI master in
/// this library actually reports.
#[test]
fn a_marks_seconds_become_inclusive_frames_at_the_masters_real_rate() {
    use reel_core::timeline::segment_of;
    let fps = 24000.0 / 1001.0; // 23.976…
    let m = Path::new("/lib/party/jaeho/dji/DJI_0004.MP4");
    let s = segment_of(m, "hl", 70.920, 80.920, fps, 30_000);

    assert_eq!(
        (s.in_f, s.out_f),
        (1700, 1939),
        "start/end land on the frames the player was showing"
    );
    assert_eq!(
        s.frames(),
        240,
        "inclusive out: a 10s mark is 240 frames at 23.976, not 239"
    );
}

/// A mark can outlive its source — the trip's raw was replaced by a shorter
/// re-encode, or the mark was written against a file the camera never finished.
/// Clamping keeps the segment inside the media; extrapolating past it produces a
/// project Kdenlive opens with a red "invalid duration" clip.
#[test]
fn a_mark_past_the_end_of_its_master_is_clamped_not_extrapolated() {
    use reel_core::timeline::segment_of;
    let m = Path::new("/lib/t/p/c.MP4");
    let s = segment_of(m, "", 1.0, 999.0, 30.0, 100); // source is frames 0..99
    assert_eq!(s.out_f, 99, "never past the last frame");
    assert!(s.in_f <= s.out_f, "and never inverted");

    // A zero-width mark is still a clip, not a zero-frame hole in the playlist.
    let z = segment_of(m, "", 5.0, 5.0, 30.0, 1000);
    assert_eq!(z.frames(), 1);
}

/// `marks.tsv` is in whatever order the player last wrote it. A timeline that
/// jumps around in time reads as a bug even when every segment is correct, so the
/// export re-sorts by when the footage was shot.
#[test]
fn the_timeline_runs_in_capture_order_not_file_order() {
    use reel_core::model::Mark;
    use reel_core::timeline::order_marks;
    use std::collections::HashMap;

    let mk = |p: &str, start: f64| Mark {
        master: p.to_string(),
        start,
        end: start + 5.0,
        label: "hl".into(),
    };
    // written newest-first, and the middle clip has two marks out of order
    let mut marks = vec![
        mk("/lib/t/late.MP4", 1.0),
        mk("/lib/t/mid.MP4", 40.0),
        mk("/lib/t/mid.MP4", 10.0),
        mk("/lib/t/early.MP4", 1.0),
    ];
    let captured: HashMap<PathBuf, i64> = [
        (PathBuf::from("/lib/t/early.MP4"), 1_700_000_000),
        (PathBuf::from("/lib/t/mid.MP4"), 1_700_000_500),
        (PathBuf::from("/lib/t/late.MP4"), 1_700_000_900),
    ]
    .into_iter()
    .collect();

    order_marks(&mut marks, &captured);
    let order: Vec<(&str, f64)> = marks
        .iter()
        .map(|m| (m.master.rsplit('/').next().unwrap(), m.start))
        .collect();
    assert_eq!(
        order,
        vec![
            ("early.MP4", 1.0),
            ("mid.MP4", 10.0),
            ("mid.MP4", 40.0),
            ("late.MP4", 1.0)
        ],
        "by capture time, then by position within the clip"
    );
}

/// A trip mixes formats for real — 4K drone at 23.976 next to a 30 fps phone clip.
/// One project has one profile, so it goes to whichever format most of the
/// *timeline* is in.
#[test]
fn the_project_profile_follows_the_majority_of_the_marked_footage() {
    use reel_core::timeline::{choose_profile, Profile};
    let drone = Profile {
        width: 3840,
        height: 2160,
        fps_num: 24000,
        fps_den: 1001,
        sar_num: 1,
        sar_den: 1,
    };
    let phone = Profile {
        width: 1280,
        height: 720,
        fps_num: 30,
        fps_den: 1,
        sar_num: 1,
        sar_den: 1,
    };
    let picked = choose_profile(&[phone.clone(), drone.clone(), drone.clone()]);
    assert_eq!(picked, drone, "two drone marks outvote one phone mark");
    assert_eq!(picked.describe(), "3840×2160 · 23.98 fps");

    // Portrait drone footage is in this library too; a hardcoded 16:9 would squash it.
    let portrait = Profile {
        width: 1080,
        height: 1920,
        ..drone.clone()
    };
    assert_eq!(portrait.dar(), (9, 16), "display aspect follows the pixels");

    // Nothing probed at all still yields a usable project rather than a panic.
    assert_eq!(choose_profile(&[]), Profile::default());
}

/// The regression that makes the whole approach worth it. A bin clip must span the
/// **whole master**, not the span of its marks — Kdenlive won't let you drag an
/// edge past the end of the media, so a clip capped at the last mark is a clip
/// whose edges only move inward. That is precisely the limitation of the cut files
/// this export exists to avoid, and it renders identically either way, so nothing
/// but reading the XML catches it.
#[test]
fn a_bin_clip_spans_its_whole_master_so_edges_stay_draggable() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let m = PathBuf::from("/lib/party/jaeho/dji/DJI_0004.MP4");
    let fps = 24000.0 / 1001.0;
    // a real one: 2228-frame master, mark covering frames 1700..1939
    let seg = segment_of(&m, "hl", 70.920, 80.920, fps, 2228);
    let src = Source {
        master: m.clone(),
        name: "DJI_0004.MP4".into(),
        length_f: 2228,
        has_audio: true,
        proxy: None,
    };
    let xml = timeline_xml(
        "reel: party",
        Path::new("/lib/party"),
        &Profile::default(),
        None,
        &[src],
        &[seg],
    );

    assert!(
        xml.contains(r#"<entry producer="bin2" in="0" out="2227"/>"#),
        "the bin clip must reach the end of the media, not the end of the mark"
    );
    assert!(
        xml.contains(r#"<property name="length">2228</property>"#),
        "and the producer must declare the master's real length"
    );
    // while the timeline segment stays exactly where the mark was
    assert!(
        xml.contains(r#"in="1700" out="1939""#),
        "mark placement unchanged"
    );
}

/// Labels are user text and this library really does hold masters with spaces in
/// their names. An unescaped `&` in a label is a file no XML parser will open —
/// the timeline would simply fail to load, with the label as the only clue.
#[test]
fn labels_and_filenames_survive_the_xml_and_json_layers() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let m = PathBuf::from("/lib/t/jack/26-06-20 14-36-45 4297.mov");
    let seg = segment_of(&m, r#"Tyler & "Jack" <best>"#, 1.0, 3.0, 30.0, 900);
    let src = Source {
        master: m.clone(),
        name: "26-06-20 14-36-45 4297.mov".into(),
        length_f: 900,
        has_audio: true,
        proxy: None,
    };
    let xml = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        &[src],
        &[seg],
    );

    // no raw markup escaped into the document
    assert!(
        !xml.contains("& \""),
        "a raw ampersand would break the parse"
    );
    assert!(xml.contains("Tyler &amp;"), "ampersand escaped for XML");
    assert!(xml.contains("&lt;best&gt;"), "angle brackets escaped");
    // The guide rides inside a JSON string inside an XML text node, so BOTH layers
    // apply and in that order: JSON turns `"` into `\"`, then XML turns the quote
    // itself into `&quot;`, leaving `\&quot;`. Unescaping the XML hands a parser
    // back valid JSON. Kdenlive's own files look exactly like this.
    assert!(
        xml.contains(r#"\&quot;Jack\&quot;"#),
        "quotes escaped for JSON first, then for XML"
    );
    assert!(
        xml.contains(r#"&quot;comment&quot;"#),
        "the JSON structure itself is XML-escaped, as Kdenlive writes it"
    );
    // the space in the path is fine unescaped, but must be present and intact
    assert!(xml.contains("26-06-20 14-36-45 4297.mov"));
}

/// A silent master (a still grabbed with `s`, or a clip whose audio track the
/// camera never wrote) must leave a **gap** on the audio track, not be skipped.
/// Skipping slides every later audio clip earlier, and the whole track drifts out
/// of sync with the picture — a failure you'd hear but never see in the XML.
#[test]
fn a_silent_source_leaves_a_gap_rather_than_desyncing_the_audio_track() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let quiet = PathBuf::from("/lib/t/p/quiet.MP4");
    let loud = PathBuf::from("/lib/t/p/loud.MP4");
    let segs = vec![
        segment_of(&quiet, "", 0.0, 2.0, 30.0, 900), // 60 frames, no audio
        segment_of(&loud, "", 0.0, 1.0, 30.0, 900),  // 30 frames, with audio
    ];
    let sources = vec![
        Source {
            master: quiet,
            name: "quiet.MP4".into(),
            length_f: 900,
            has_audio: false,
            proxy: None,
        },
        Source {
            master: loud,
            name: "loud.MP4".into(),
            length_f: 900,
            has_audio: true,
            proxy: None,
        },
    ];
    let xml = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        &sources,
        &segs,
    );

    assert!(
        xml.contains(r#"<blank length="60"/>"#),
        "the silent clip holds its 60 frames open on the audio track"
    );
    assert!(
        !xml.contains(r#"producer="a2""#),
        "and no audio producer is emitted for a source that has none"
    );
    assert!(
        xml.contains(r#"producer="a3""#),
        "while the source that does have audio still gets its clip"
    );
}

/// Kdenlive 23.08+ opens a *sequence*: a tractor keyed by UUID, tagged
/// `producer_type=17`, listed in the bin and pointed at by `activetimeline`. The
/// older flat layout is perfectly valid MLT — `melt` renders it without a
/// complaint — but Kdenlive hangs on load rather than opening it. So `melt` is not
/// an acceptance test for this file, and these are the markers that distinguish
/// "renders" from "opens".
#[test]
fn the_project_is_a_sequence_which_is_what_kdenlive_actually_opens() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let m = PathBuf::from("/lib/t/p/c.MP4");
    let seg = segment_of(&m, "sunset", 1.0, 3.0, 30.0, 900);
    let src = Source {
        master: m.clone(),
        name: "c.MP4".into(),
        length_f: 900,
        has_audio: true,
        proxy: None,
    };
    let xml = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        &[src],
        &[seg],
    );

    assert!(xml.contains(r#"<property name="kdenlive:producer_type">17</property>"#));
    assert!(xml.contains(r#"<property name="kdenlive:docproperties.version">1.1</property>"#));
    // the sequence uuid has to be the same string in all three places or Kdenlive
    // opens a project whose active timeline points at nothing
    let uuid = xml
        .split(r#"<property name="kdenlive:uuid">"#)
        .nth(1)
        .and_then(|s| s.split('<').next())
        .expect("a sequence uuid")
        .to_string();
    assert!(
        uuid.starts_with('{') && uuid.ends_with('}') && uuid.len() == 38,
        "got {uuid}"
    );
    assert!(
        xml.contains(&format!(r#"<tractor id="{uuid}""#)),
        "sequence element"
    );
    assert!(
        xml.contains(&format!(
            r#"<property name="kdenlive:docproperties.activetimeline">{uuid}</property>"#
        )),
        "activetimeline points at the sequence"
    );
    assert!(
        xml.contains(&format!(r#"<entry producer="{uuid}""#)),
        "sequence is a bin item"
    );
    assert!(
        xml.contains(&format!(r#"<track producer="{uuid}""#)),
        "project tractor plays it"
    );

    // Guides belong to the SEQUENCE. `docproperties.guides` is a legacy upgrade
    // target: writing there loses every guide silently, which is the whole
    // user-visible point of the export.
    assert!(
        xml.contains(
            r#"kdenlive:sequenceproperties.guides">[{&quot;comment&quot;:&quot;sunset&quot;"#
        ),
        "guides ride on the sequence, XML-escaped"
    );
    assert!(
        !xml.contains("docproperties.guides"),
        "never the legacy location"
    );
}

/// UUIDs are derived from a stable seed, not randomised or clock-based, so
/// rebuilding a trip's timeline is byte-identical. Re-running `edit` shouldn't
/// rewrite the project into something a diff calls "changed everywhere".
#[test]
fn rebuilding_the_same_timeline_produces_the_same_file() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let m = PathBuf::from("/lib/t/p/c.MP4");
    let seg = segment_of(&m, "hl", 1.0, 3.0, 30.0, 900);
    let src = Source {
        master: m.clone(),
        name: "c.MP4".into(),
        length_f: 900,
        has_audio: true,
        proxy: None,
    };
    let once = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        std::slice::from_ref(&src),
        std::slice::from_ref(&seg),
    );
    let twice = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        &[src],
        &[seg],
    );
    assert_eq!(once, twice);
    // and a different trip is genuinely a different project
    let other = timeline_xml(
        "reel: other",
        Path::new("/lib/o"),
        &Profile::default(),
        None,
        &[],
        &[],
    );
    assert_ne!(once, other);
}

/// `kdenlive:docproperties.profile` wants a profile *identifier* (`atsc_1080p_2398`),
/// not a human description — and there is no stock profile for most of what these
/// cameras shoot (3840x2160 or 1080x1920 at 24000/1001). An unresolvable name makes
/// Kdenlive block on a "choose a profile" modal at load: offscreen that looks like a
/// hang, in the GUI it's a dialog standing between you and your project.
///
/// The reason this is a test and not a comment: the failure is *conditional*. A
/// bogus name is harmless at 30/1, because Kdenlive quietly matches a stock profile,
/// and fatal at 24000/1001. Every synthetic 30 fps fixture passed while every real
/// trip in this library — all DJI, all 24000/1001 — would have hung.
#[test]
fn the_project_never_claims_a_profile_name_kdenlive_cannot_resolve() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let m = PathBuf::from("/lib/party/jaeho/dji/DJI_0004.MP4");
    let drone = Profile {
        width: 3840,
        height: 2160,
        fps_num: 24000,
        fps_den: 1001,
        sar_num: 1,
        sar_den: 1,
    };
    let seg = segment_of(&m, "hl", 1.0, 3.0, drone.fps(), 5000);
    let src = Source {
        master: m,
        name: "DJI_0004.MP4".into(),
        length_f: 5000,
        has_audio: true,
        proxy: None,
    };
    let xml = timeline_xml(
        "reel: party",
        Path::new("/lib/party"),
        &drone,
        None,
        &[src],
        &[seg],
    );

    assert!(
        !xml.contains("docproperties.profile"),
        "never write a profile identifier that may not resolve"
    );
    // The <profile> element is what actually states the format, and must carry the
    // real fractional rate rather than a rounded one.
    assert!(
        xml.contains(r#"frame_rate_num="24000" frame_rate_den="1001""#),
        "the real rate, unrounded"
    );
    assert!(xml.contains(r#"width="3840" height="2160""#));
}

/// `Profile` has no interlace field, so `atsc_1080i_60` and `atsc_1080p_30` are
/// equal on every field it compares (1920x1080 @ 30/1) and the name tie-break put
/// `i` first. The project this module writes is always `progressive="1"`, and
/// `kdenlive:docproperties.profile` is what Kdenlive actually resolves the project
/// from — so the commonest format in the library was being stamped 1080i.
#[test]
fn the_project_profile_is_never_an_interlaced_stock_name() {
    use reel_core::timeline::{stock_profile_name, Profile};
    if !Path::new("/usr/share/mlt-7/profiles").is_dir()
        && !Path::new("/usr/share/mlt/profiles").is_dir()
    {
        eprintln!("no stock MLT profiles installed; skipping");
        return;
    }
    // The three stock geometries where a progressive/interlaced pair collides.
    for (fps_num, fps_den) in [(30, 1), (30000, 1001), (25, 1)] {
        let want = Profile {
            width: 1920,
            height: 1080,
            fps_num,
            fps_den,
            sar_num: 1,
            sar_den: 1,
        };
        let got = stock_profile_name(&want);
        if let Some(name) = &got {
            assert!(
                !name.contains("1080i"),
                "{fps_num}/{fps_den} resolved to the interlaced profile {name:?}"
            );
        }
    }
}

/// Portrait phone footage stores a landscape coded frame plus a rotation datum;
/// ignoring it built a landscape project around an upright clip.
#[test]
fn rotation_metadata_orients_the_frame() {
    use reel_core::timeline::oriented_dims;
    // no rotation, and full turns, leave it landscape
    assert_eq!(oriented_dims(1920, 1080, 0), (1920, 1080));
    assert_eq!(oriented_dims(1920, 1080, 180), (1920, 1080));
    assert_eq!(oriented_dims(1920, 1080, -180), (1920, 1080));
    // a quarter turn either way is portrait
    assert_eq!(oriented_dims(1920, 1080, 90), (1080, 1920));
    assert_eq!(oriented_dims(1920, 1080, -90), (1080, 1920));
    assert_eq!(oriented_dims(1920, 1080, 270), (1080, 1920));
}

/// `kdenlive:docproperties.profile` must name a profile Kdenlive can resolve, so
/// the name is looked up in MLT's profile set rather than invented. The matching
/// rule is exact — a profile that agrees on size but not frame rate would conform
/// the footage and change its duration, which is not a near-miss worth taking.
#[test]
fn the_profile_id_is_an_exact_match_or_nothing() {
    use reel_core::timeline::{match_profile, Profile};
    let drone = Profile {
        width: 3840,
        height: 2160,
        fps_num: 24000,
        fps_den: 1001,
        sar_num: 1,
        sar_den: 1,
    };
    let candidates = vec![
        ("uhd_2160p_2398".to_string(), drone.clone()),
        (
            "uhd_2160p_30".to_string(),
            Profile {
                fps_num: 30,
                fps_den: 1,
                ..drone.clone()
            },
        ),
        (
            "atsc_1080p_2398".to_string(),
            Profile {
                width: 1920,
                height: 1080,
                ..drone.clone()
            },
        ),
    ];
    assert_eq!(
        match_profile(&candidates, &drone).as_deref(),
        Some("uhd_2160p_2398")
    );

    // Portrait drone footage at 23.98 matches no stock profile. `None` is the right
    // answer: the caller then tells the user to set it, rather than emitting a name
    // that hangs Kdenlive on a modal or letting it default to PAL in silence.
    let portrait = Profile {
        width: 1080,
        height: 1920,
        ..drone.clone()
    };
    assert_eq!(match_profile(&candidates, &portrait), None);

    // Same size, different rate is NOT a match.
    let same_size_other_rate = Profile {
        fps_num: 25,
        fps_den: 1,
        ..drone
    };
    assert_eq!(match_profile(&candidates, &same_size_other_rate), None);
}

/// Kdenlive **segfaults** on load if `kdenlive:proxy` names a file that isn't
/// there — measured, reproducibly, and it happens whether `resource` points at the
/// proxy or the master. Proxies are a cache (`<trip>/.proxies/`, swept by archive,
/// deletable by hand), so the only safe rule is: never write the property unless
/// the file was present when the project was built. `build_timeline` sets
/// `Source.proxy` from an `is_file()` check; this pins the emitter to it.
#[test]
fn a_proxy_is_only_referenced_when_it_actually_exists() {
    use reel_core::timeline::{segment_of, timeline_xml, Profile, Source};
    let m = PathBuf::from("/lib/t/jaeho/dji/clip.MP4");
    let seg = segment_of(&m, "hl", 1.0, 3.0, 30.0, 900);
    let bare = Source {
        master: m.clone(),
        name: "clip.MP4".into(),
        length_f: 900,
        has_audio: true,
        proxy: None,
    };
    let xml = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        std::slice::from_ref(&bare),
        std::slice::from_ref(&seg),
    );
    assert!(
        !xml.contains("kdenlive:proxy"),
        "no proxy property without a proxy"
    );
    assert!(
        !xml.contains("kdenlive:originalurl"),
        "and no originalurl either"
    );
    assert!(
        xml.contains(r#"name="resource">/lib/t/jaeho/dji/clip.MP4"#),
        "resource is the master"
    );
    assert!(
        xml.contains(r#"kdenlive:docproperties.enableproxy">0"#),
        "proxies off when there are none"
    );

    // With one: resource swaps to the proxy, the master rides in originalurl so
    // Kdenlive renders full quality from it, and proxying is switched on.
    let proxied = Source {
        proxy: Some(PathBuf::from("/lib/t/.proxies/jaeho__dji__clip.mp4")),
        ..bare
    };
    let xml = timeline_xml(
        "reel: t",
        Path::new("/lib/t"),
        &Profile::default(),
        None,
        &[proxied],
        &[seg],
    );
    assert!(xml.contains(r#"name="resource">/lib/t/.proxies/jaeho__dji__clip.mp4"#));
    assert!(xml.contains(r#"kdenlive:originalurl">/lib/t/jaeho/dji/clip.MP4"#));
    assert!(xml.contains(r#"kdenlive:docproperties.enableproxy">1"#));
}

/// Kdenlive refuses a fractional frame rate on non-standard geometry — portrait
/// drone footage at 1080x1920 @ 23.98 — with a modal on *every* open, and no custom
/// profile avoids it (tested in Kdenlive's own file format, in its own profile
/// directory, under several names). So when nothing standard matches, the rate is
/// rounded to the nearest whole number and every frame position is computed against
/// that, keeping clips in step with each other.
///
/// Footage that *does* match a stock profile must be left exactly alone — 4K
/// landscape at 23.98 is `uhd_2160p_2398` and conforming it would be a pointless
/// loss of precision.
#[test]
fn only_footage_kdenlive_cannot_open_gets_its_rate_conformed() {
    use reel_core::timeline::{conform, Profile};

    // Portrait at 23.98: no stock profile, fractional rate → rounded to 24.
    let portrait = Profile {
        width: 1080,
        height: 1920,
        fps_num: 24000,
        fps_den: 1001,
        sar_num: 1,
        sar_den: 1,
    };
    let (got, id, conformed) = conform(&portrait);
    assert!(
        conformed,
        "portrait 23.98 has to be conformed or it won't open"
    );
    assert_eq!(
        (got.fps_num, got.fps_den),
        (24, 1),
        "nearest whole rate, not 25 or 30"
    );
    assert_eq!(
        (got.width, got.height),
        (1080, 1920),
        "geometry is never touched"
    );
    assert!(
        id.is_none(),
        "still no stock profile — but an integer rate opens clean"
    );

    // 4K landscape at 23.98 IS stock. Leave it exactly as shot.
    let uhd = Profile {
        width: 3840,
        height: 2160,
        ..portrait.clone()
    };
    let (got, id, conformed) = conform(&uhd);
    assert!(
        !conformed,
        "never conform footage Kdenlive already understands"
    );
    assert_eq!(
        (got.fps_num, got.fps_den),
        (24000, 1001),
        "left frame-exact"
    );
    assert_eq!(id.as_deref(), Some("uhd_2160p_2398"));

    // An integer rate on odd geometry is already fine — Kdenlive invents a profile.
    let odd = Profile {
        width: 640,
        height: 480,
        fps_num: 30,
        fps_den: 1,
        sar_num: 1,
        sar_den: 1,
    };
    let (got, _, conformed) = conform(&odd);
    assert!(!conformed);
    assert_eq!(got.fps(), 30.0);
}

/// The review's watched set lives beside marks.tsv (#55): it counts on the card,
/// and a trip fully on screen with no marks stops asking for Review.
#[test]
fn a_fully_watched_unmarked_trip_is_reviewed_not_imported() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = make_trip(&lib, "kyoto");
    let a = trip.join("jaeho/dji/DJI_0001.MP4");
    let b = trip.join("jaeho/dji/DJI_0002.MP4");
    touch(&a, 1, 1000, 1_700_000_000);
    touch(&b, 1, 1000, 1_700_000_010);
    let c = cfg(&lib, &state, None);

    let t = &list_trips(&c)[0];
    assert_eq!(t.state, TripState::Imported);
    assert_eq!(t.next, "review");
    assert_eq!(t.watched, 0);

    // one clip on screen — the review is still in progress
    reel_core::save_review_state(&c, "kyoto", None, vec![a.display().to_string()]).unwrap();
    let t = &list_trips(&c)[0];
    assert_eq!(t.state, TripState::Imported);
    assert_eq!(t.watched, 1);

    // both on screen and none marked: done (#55), no more "Review →"
    reel_core::save_review_state(
        &c,
        "kyoto",
        Some(b.display().to_string()),
        vec![a.display().to_string(), b.display().to_string()],
    )
    .unwrap();
    let t = &list_trips(&c)[0];
    assert_eq!(t.state, TripState::Reviewed);
    assert_eq!(t.next, "done");
    assert_eq!(t.watched, 2);

    // marks put it back in the editing lane — Marked outranks Reviewed
    fs::write(trip.join("marks.tsv"), "m1\t0.000\t1.000\thl\n").unwrap();
    let t = &list_trips(&c)[0];
    assert_eq!(t.state, TripState::Marked);
}

/// reviewed.tsv round-trips through the playlist (#55): resume point and watched
/// set come back on the next open, and a missing file means start from the top.
#[test]
fn review_state_round_trips_and_resumes_the_last_clip() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let trip = make_trip(&lib, "kyoto");
    let a = trip.join("jaeho/dji/DJI_0001.MP4");
    touch(&a, 1, 1000, 1_700_000_000);
    let c = cfg(&lib, &state, None);

    let master = a.display().to_string();
    reel_core::save_review_state(&c, "kyoto", Some(master.clone()), vec![master.clone()]).unwrap();
    let pl = reel_core::review_playlist(&c, "kyoto").unwrap();
    assert_eq!(pl.last.as_deref(), Some(master.as_str()));
    assert_eq!(pl.watched, vec![master]);
    // a repeated watched row is one entry, not two
    reel_core::save_review_state(
        &c,
        "kyoto",
        None,
        vec![a.display().to_string(), a.display().to_string()],
    )
    .unwrap();
    assert_eq!(
        reel_core::review_playlist(&c, "kyoto")
            .unwrap()
            .watched
            .len(),
        1
    );
    // no reviewed.tsv → resume at the first clip
    fs::remove_file(trip.join("reviewed.tsv")).unwrap();
    let pl = reel_core::review_playlist(&c, "kyoto").unwrap();
    assert_eq!(pl.last, None);
    assert!(pl.watched.is_empty());
}

/// Move carries a shared clip's size in the cloud into the trip it joins, from
/// the source trip's cached listing or its baseline. It took the local file's
/// size instead, so a local change made after the Share read as in sync from the
/// cached listing, and only a refresh found it (#68).
fn a_moved_clip_keeps_its_cloud_size(only_the_listing_knows: bool) {
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card, 0xA1, 2_000_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    if only_the_listing_knows {
        reel_core::sync_status(&c, "bali", true).expect("bali listed");
        fs::write(c.base_path("bali"), "").unwrap();
    }
    make_trip(&c.lib, "java");
    fs::create_dir_all(cloud.join("java")).unwrap();
    reel_core::sync_status(&c, "java", true).expect("java's empty cloud listed");
    let copy = recorded_copy(&c, &card);
    File::options()
        .write(true)
        .open(&copy)
        .and_then(|f| f.set_len(1_500_000))
        .unwrap();

    let r = reel_core::move_clips(&c, &[copy.display().to_string()], "java").unwrap();
    assert_eq!(r.moved, 1);
    for refresh in [false, true] {
        let s = reel_core::sync_status(&c, "java", refresh).unwrap();
        let counts = (s.to_push.len(), s.to_pull.len(), s.conflicts.len());
        assert_eq!(
            counts,
            (0, 0, 1),
            "the changed copy is a conflict (refresh {refresh})"
        );
    }
}

#[test]
fn a_moved_clip_keeps_the_cloud_size_its_trips_baseline_has() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping moved size test");
        return;
    }
    a_moved_clip_keeps_its_cloud_size(false);
}

#[test]
fn a_moved_clip_keeps_the_cloud_size_its_trips_listing_has() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping moved size test");
        return;
    }
    a_moved_clip_keeps_its_cloud_size(true);
}

/// A Share's note in the cached listing waits for a listing in flight and lands
/// after it, whether the trip was listed before or not. Saved over the note, the
/// listing put the shared clips back to "gone" until the next one; with no listing
/// before, the note found nothing to edit (#69).
#[test]
fn a_share_noted_during_a_cloud_listing_lands_after_it() {
    use reel_core::store::{
        listing_guard, load_cloud_cache, note_in_cloud_cache, save_cloud_cache, FileSet,
    };
    for listed_before in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bali.cloud");
        let mut listed = FileSet::default();
        listed.insert("jaeho/dji/A.MP4", 10);
        if listed_before {
            save_cloud_cache(&p, 1, &listed).unwrap();
        }
        let fetching = listing_guard(&[&p]);
        let share = {
            let p = p.clone();
            std::thread::spawn(move || note_in_cloud_cache(&p, &[("jaeho/dji/C.MP4".into(), 30)]))
        };
        std::thread::sleep(Duration::from_millis(200)); // the Share's note is waiting
        save_cloud_cache(&p, 2, &listed).unwrap(); // the listing, which missed C, lands
        drop(fetching);
        share.join().unwrap();
        let saved = load_cloud_cache(&p);
        assert_eq!(
            saved.files.get("jaeho/dji/C.MP4"),
            Some(30),
            "listed before: {listed_before}"
        );
        assert_eq!(saved.files.get("jaeho/dji/A.MP4"), Some(10));
    }
}

/// Whether `op` finishes within `limit` while `cache` is held as a listing holds it.
fn finishes_while_listed(
    cache: &Path,
    limit: Duration,
    op: impl FnOnce() + Send + 'static,
) -> bool {
    let listing = reel_core::store::listing_guard(&[cache]);
    let (done, finished) = std::sync::mpsc::channel();
    let op = std::thread::spawn(move || {
        op();
        let _ = done.send(());
    });
    let in_time = finished.recv_timeout(limit).is_ok();
    drop(listing);
    op.join().unwrap();
    in_time
}

/// A trip's listing, rename and delete each wait while its cached listing is
/// held, so none lands under a listing in flight (#69); another trip's listing,
/// which an offline cloud can stretch to minutes, holds none of them up.
#[test]
fn a_trips_cache_ops_wait_on_its_own_listing_and_no_other() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping listing lock test");
        return;
    }
    // Held up, an op can't finish however long it waits; free, it finishes in
    // well under this even on a loaded machine.
    let (held_up, free) = (Duration::from_millis(300), Duration::from_secs(20));
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, _) = another_computer(d.path(), &cloud);
    for trip in ["bali", "java"] {
        make_trip(&c.lib, trip);
        fs::create_dir_all(cloud.join(trip)).unwrap();
    }
    let (bali, java, lombok) = (
        c.cloud_cache_path("bali"),
        c.cloud_cache_path("java"),
        c.cloud_cache_path("lombok"),
    );
    let op = |f: fn(&Config)| {
        let c = c.clone();
        move || f(&c)
    };
    let list_bali = op(|c| {
        reel_core::sync_status(c, "bali", true).expect("bali listed");
    });
    assert!(!finishes_while_listed(&bali, held_up, list_bali.clone()));
    assert!(finishes_while_listed(&java, free, list_bali));
    let rename = op(|c| {
        reel_core::rename_trip(c, "java", "lombok").expect("renamed");
    });
    assert!(!finishes_while_listed(&lombok, held_up, rename));
    let delete = op(|c| {
        reel_core::delete_trip(c, "lombok").expect("deleted");
    });
    assert!(!finishes_while_listed(&lombok, held_up, delete));
}

/// Duplicates prunes your copy that is also in the cloud; when the cloud delete
/// fails, the cached listing keeps the clip, so the trip's status still offers to
/// clean it up instead of losing sight of it until the next refresh (#75).
#[test]
fn a_pruned_copy_whose_cloud_delete_failed_stays_in_the_cached_listing() {
    use std::os::unix::fs::PermissionsExt;
    if !have_rclone() {
        eprintln!("rclone not found; skipping dedup cache test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let state = d.path().join("state");
    let cloud = d.path().join("cloud");
    fs::create_dir_all(&state).unwrap();
    let mut c = cfg(&lib, &state, None);
    c.remote = cloud.display().to_string();
    let (sz, rel) = (3_000_000usize, "jaeho/dji/DJI_0050.MP4");
    make_trip(&lib, "party");
    make_trip(&lib, "bali");
    touch(&lib.join("party").join(rel), 0xBB, sz, FIRST);
    touch(&lib.join("bali").join(rel), 0xBB, sz, FIRST);
    let in_cloud = cloud.join("bali").join(rel);
    touch(&in_cloud, 0xBB, sz, FIRST);
    let mut listed = reel_core::store::FileSet::default();
    listed.insert(rel, sz as u64);
    reel_core::store::save_cloud_cache(&c.cloud_cache_path("bali"), FIRST, &listed).unwrap();
    reel_core::store::FileSet::update(&c.base_path("bali"), |b| b.insert(rel, sz as u64)).unwrap();
    // The cloud refuses the delete.
    let locked = in_cloud.parent().unwrap();
    fs::set_permissions(locked, fs::Permissions::from_mode(0o555)).unwrap();

    let res = reel_core::dedup::resolve(
        &c,
        vec![reel_core::model::DupResolution {
            keep: dl("party", rel, true, false, sz as u64),
            remove: vec![dl("bali", rel, true, true, sz as u64)],
        }],
        |_| {},
    )
    .unwrap();
    fs::set_permissions(locked, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(res.removed_local, 1);
    assert!(
        !res.cloud_ok && in_cloud.is_file(),
        "the cloud kept its copy"
    );
    let s = reel_core::sync_status(&c, "bali", false).unwrap();
    let offered: Vec<&str> = s.deleted_local.iter().map(|i| i.rel.as_str()).collect();
    assert_eq!(offered, [rel], "the next Sync offers to delete it");
}

/// WebKitGTK decodes no HEIF or raw photo, so Review showed a HEIC as "won't
/// load" (#73). Its proxy is a JPEG ffmpeg makes, whole even when the HEIC is a
/// phone's grid of tiles; a photo the webview shows needs none.
#[test]
fn a_heic_photo_gets_a_jpeg_proxy_and_a_jpeg_needs_none() {
    let heif_enc = std::process::Command::new("heif-enc")
        .arg("--version")
        .output()
        .is_ok();
    if !have_ffmpeg() || !heif_enc {
        eprintln!("ffmpeg or heif-enc not found; skipping photo proxy test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let dir = lib.join("trip/jaeho/phone");
    fs::create_dir_all(&dir).unwrap();
    fs::write(lib.join("trip/.reel"), "").unwrap();
    let png = d.path().join("src.png");
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=1024x768:rate=1:duration=1")
        .args(["-frames:v", "1"])
        .arg(&png)
        .status()
        .is_ok_and(|s| s.success());
    let heic = dir.join("IMG_0001.HEIC");
    let tiled = std::process::Command::new("heif-enc")
        .args(["--cut-tiles", "512", "-o"])
        .arg(&heic)
        .arg(&png)
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(made && tiled, "a tiled HEIC to show");
    let jpeg = dir.join("IMG_0002.JPG");
    fs::copy(&png, &jpeg).unwrap();

    let c = cfg(&lib, &d.path().join("state"), None);
    let proxy = reel_core::ensure_proxy(&c, "trip", &heic).expect("a photo proxy");
    assert_eq!(proxy.extension().unwrap(), "jpg");
    let size = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,width,height",
        ])
        .args(["-of", "csv=p=0"])
        .arg(&proxy)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&size.stdout).trim(),
        "mjpeg,1024,768"
    );
    let listed = reel_core::review_playlist(&c, "trip").unwrap().clips;
    let shown = listed.iter().find(|k| k.name == "IMG_0001.HEIC").unwrap();
    assert_eq!(
        shown.play,
        proxy.display().to_string(),
        "Review shows the proxy"
    );
    assert_eq!(reel_core::ensure_proxy(&c, "trip", &jpeg).unwrap(), jpeg);
}

fn lavfi_video(out: &Path, source: &str) {
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", source])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(out)
        .status()
        .unwrap();
    assert!(made.success());
}

fn set_mtime(path: &Path, at: std::time::SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(at))
        .unwrap();
}

/// A master replaced by another file that kept an older time (`cp -p`, `rsync
/// -a`, a re-pull) or one dated ahead of the clock went on playing the proxy
/// and showing the poster of the clip it replaced, as long as the proxy was the
/// newer file (#82). The size and time recorded with each proxy catch both.
#[test]
fn a_master_replaced_by_an_older_dated_file_drops_its_proxy_and_poster() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found; skipping replaced master test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let c = cfg(&lib, &d.path().join("state"), None);
    let master = trip.join("jaeho/dji/DJI_0001.MP4");
    lavfi_video(&master, "testsrc=size=160x120:rate=15:duration=1");
    let id = fileid_of(&master).unwrap();
    Ledger::update(&c.ledger_path(), |l| {
        l.upsert(LedgerRow {
            id: id.clone(),
            trip: "trip".into(),
            person: "jaeho".into(),
            camera: "dji".into(),
            base: "DJI_0001.MP4".into(),
            bytes: fs::metadata(&master).unwrap().len().to_string(),
            captured: FIRST.to_string(),
            imported_at: "0".into(),
            blake3: String::new(),
        });
    })
    .unwrap();
    let proxy = reel_core::ensure_proxy(&c, "trip", &master).expect("a proxy");
    let clip = || {
        reel_core::review_playlist(&c, "trip")
            .unwrap()
            .clips
            .remove(0)
    };
    let cover = || list_trips(&c)[0].cover.as_ref().unwrap().fileid.clone();
    assert!(clip().proxied);
    assert_eq!(clip().fileid, id, "the ledger's id keys its poster");
    assert_eq!(cover(), id, "and the trip card's");

    // Each half of the stamp counts: the time alone, to the nanosecond…
    let built = fs::metadata(&master).unwrap().modified().unwrap();
    set_mtime(&master, built + Duration::from_nanos(1));
    assert!(!clip().proxied, "a time a nanosecond off");
    set_mtime(&master, built);
    assert!(clip().proxied);
    // …and the size alone.
    let len = fs::metadata(&master).unwrap().len();
    let resize = |to: u64| {
        File::options()
            .write(true)
            .open(&master)
            .unwrap()
            .set_len(to)
            .unwrap();
        set_mtime(&master, built);
    };
    resize(len + 1);
    assert!(!clip().proxied, "a size a byte off");
    resize(len);
    assert!(clip().proxied);

    // Another clip copied over it with its older time kept.
    let other = d.path().join("other.MP4");
    lavfi_video(&other, "testsrc2=size=200x150:rate=15:duration=2");
    fs::copy(&other, &master).unwrap();
    set_mtime(&master, UNIX_EPOCH + Duration::from_secs(FIRST as u64));
    assert!(
        fs::metadata(&proxy).unwrap().modified().unwrap()
            > fs::metadata(&master).unwrap().modified().unwrap()
    );
    assert!(!clip().proxied, "the replaced clip's proxy isn't played");
    assert_ne!(clip().fileid, id, "nor is its poster shown");
    assert_ne!(cover(), id, "on the trip card either");
    reel_core::ensure_proxy(&c, "trip", &master).expect("made again");
    assert!(clip().proxied);

    // And again with a file dated ahead of the clock, which any proxy is older than.
    lavfi_video(&other, "testsrc=size=240x180:rate=15:duration=1");
    fs::copy(&other, &master).unwrap();
    set_mtime(
        &master,
        std::time::SystemTime::now() + Duration::from_secs(8 * 3600),
    );
    assert!(!clip().proxied);
    reel_core::ensure_proxy(&c, "trip", &master).expect("made again");
    assert!(clip().proxied, "and kept once made from it");
}

/// Proxies made before their masters' stamps were kept stay in use while they
/// are no older than their masters, so an update doesn't remake every proxy;
/// a raw photo's is made again, since it was ffmpeg's dark rendering (#85).
#[test]
fn a_proxy_made_before_stamps_were_kept_stays_unless_it_is_a_raw_photos() {
    use reel_core::media::{proxy_is_current, proxy_path};
    let d = tempfile::tempdir().unwrap();
    let trip = make_trip(&d.path().join("Videos"), "trip");
    let video = trip.join("jaeho/dji/DJI_0001.MP4");
    let dng = trip.join("jaeho/drone/DJI_0002.DNG");
    for m in [&video, &dng] {
        touch(m, 1, 1000, FIRST);
        touch(&proxy_path(m, &trip), 2, 100, FIRST + 60);
    }
    assert!(proxy_is_current(&proxy_path(&video, &trip), &video));
    assert!(!proxy_is_current(&proxy_path(&dng, &trip), &dng));
}

/// Two clips whose names differ only in extension had one proxy between them,
/// so a look at either made it again from that one (#93). Each now has its own,
/// and one cached under the shared name goes to the clip its stamp names.
#[test]
fn clips_differing_only_in_extension_keep_proxies_of_their_own() {
    use reel_core::media::{proxy_path, proxy_source_path};
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found; skipping shared proxy name test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let c = cfg(&lib, &d.path().join("state"), None);
    let mp4 = trip.join("jaeho/cam/C0001.MP4");
    let mov = trip.join("jaeho/cam/C0001.MOV");
    lavfi_video(&mp4, "testsrc=size=160x120:rate=15:duration=1");
    lavfi_video(&mov, "testsrc2=size=160x120:rate=15:duration=1");
    let made_from = |m: &Path| {
        let meta = fs::metadata(m).unwrap();
        let since = meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
        format!("{} {}", meta.len(), since.as_nanos())
    };
    let legacy = trip.join(".proxies/jaeho__cam__C0001.mp4");
    touch(&legacy, 7, 100, FIRST);
    fs::write(proxy_source_path(&legacy), made_from(&mov)).unwrap();

    let of_mp4 = reel_core::ensure_proxy(&c, "trip", &mp4).expect("the MP4's");
    assert_eq!(of_mp4, proxy_path(&mp4, &trip));
    assert!(legacy.is_file(), "the MP4 leaves the MOV's proxy alone");
    let of_mov = reel_core::ensure_proxy(&c, "trip", &mov).expect("the MOV's");
    assert_ne!(of_mov, of_mp4);
    assert_eq!(
        fs::read(&of_mov).unwrap(),
        [7; 100],
        "taken over, not made again"
    );
    assert!(!legacy.exists() && !proxy_source_path(&legacy).exists());

    // One made before stamps were kept goes to no clip that shares its name…
    set_mtime(&mp4, UNIX_EPOCH + Duration::from_secs(FIRST as u64));
    let twin = trip.join(".proxies/jaeho__cam__C0001.mp4");
    touch(&twin, 9, 100, FIRST + 60);
    fs::remove_file(&of_mp4).unwrap();
    let remade = reel_core::ensure_proxy(&c, "trip", &mp4).expect("the MP4's, again");
    assert_ne!(
        fs::read(&remade).unwrap(),
        [9; 100],
        "made again, not taken"
    );
    assert!(twin.is_file());

    // …and to the only clip of its name.
    let lone = trip.join("jaeho/cam/C0002.MP4");
    lavfi_video(&lone, "testsrc=size=160x120:rate=15:duration=1");
    set_mtime(&lone, UNIX_EPOCH + Duration::from_secs(FIRST as u64));
    let unstamped = trip.join(".proxies/jaeho__cam__C0002.mp4");
    touch(&unstamped, 8, 100, FIRST + 60);
    let left = proxy_source_path(&proxy_path(&lone, &trip));
    fs::write(&left, "100 0").unwrap(); // a stamp left with no proxy
    let of_lone = reel_core::ensure_proxy(&c, "trip", &lone).expect("the lone clip's");
    assert_eq!(fs::read(&of_lone).unwrap(), [8; 100], "taken over too");
    assert!(!left.exists(), "without the stamp left there");
    let clips = reel_core::review_playlist(&c, "trip").unwrap().clips;
    assert!(clips.iter().all(|c| c.proxied), "each plays its own");
}

/// A photo's JPEG proxy moves with it and goes when it is deleted, and never takes
/// the name of a Live Photo's video proxy beside it: delete and Move knew only
/// video proxies, so a deleted HEIC removed its MOV's proxy and left its own.
#[test]
fn a_photos_proxy_moves_and_goes_with_it_and_spares_its_live_videos() {
    use reel_core::media::{proxy_path, proxy_source_path};
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let c = cfg(&lib, &d.path().join("state"), None);
    let (bali, java) = (make_trip(&lib, "bali"), make_trip(&lib, "java"));
    let (moved, gone, live) = (
        bali.join("jaeho/phone/IMG_0001.HEIC"),
        bali.join("jaeho/phone/IMG_0002.HEIC"),
        bali.join("jaeho/phone/IMG_0002.MOV"),
    );
    for (i, m) in [&moved, &gone, &live].into_iter().enumerate() {
        touch(m, i as u8, 1000, FIRST);
        touch(&proxy_path(m, &bali), 0xC0 + i as u8, 100, FIRST);
        fs::write(proxy_source_path(&proxy_path(m, &bali)), "1000 0").unwrap();
    }
    assert_ne!(proxy_path(&gone, &bali), proxy_path(&live, &bali));

    let r = reel_core::move_clips(&c, &[moved.display().to_string()], "java").unwrap();
    assert_eq!(r.moved, 1);
    let there = java.join("jaeho/phone/IMG_0001.HEIC");
    assert!(
        proxy_path(&there, &java).is_file(),
        "the proxy moved with it"
    );
    assert!(
        proxy_source_path(&proxy_path(&there, &java)).is_file(),
        "and its stamp"
    );
    assert!(!proxy_path(&moved, &bali).exists());

    reel_core::delete_clips(&c, &[gone.display().to_string()]).expect("delete ok");
    assert!(!proxy_path(&gone, &bali).exists(), "its proxy went with it");
    assert!(
        !proxy_source_path(&proxy_path(&gone, &bali)).exists(),
        "and its stamp"
    );
    assert!(
        proxy_path(&live, &bali).is_file(),
        "the Live Photo's video kept its own"
    );
}

/// A friend's clip, pulled from the cloud, has no ledger row on this computer, so
/// once archived its tile had no poster to show and no capture time (#66).
/// Archive now keeps both for it, under the id Review gave its poster.
#[test]
fn an_archived_friends_clip_keeps_its_poster_and_capture_time() {
    if !have_rclone() || !have_ffmpeg() {
        eprintln!("rclone or ffmpeg not found; skipping friend's poster test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card, 0xA1, 2_000_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    // A clip of Mina's, as a Pull leaves it: in the trip, the cloud and the baseline.
    let rel = "mina/dji/DJI_0009.MP4";
    let theirs = c.lib.join("bali").join(rel);
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x240:rate=15:duration=2")
        .args(["-pix_fmt", "yuv420p", "-f", "mp4"])
        .arg(&theirs)
        .status()
        .is_ok_and(|s| s.success());
    assert!(made, "ffmpeg should synth a test clip");
    let shot = FIRST + 600;
    File::options()
        .write(true)
        .open(&theirs)
        .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(shot as u64)))
        .unwrap();
    let up = cloud.join("bali").join(rel);
    fs::create_dir_all(up.parent().unwrap()).unwrap();
    fs::copy(&theirs, &up).unwrap();
    let size = fs::metadata(&theirs).unwrap().len();
    reel_core::store::FileSet::update(&c.base_path("bali"), |b| b.insert(rel, size)).unwrap();

    // A proxy Review built is no clip to keep a poster of.
    touch(
        &c.lib.join("bali/.proxies/mina__dji__DJI_0009.MP4.mp4"),
        0xC0,
        1000,
        FIRST,
    );
    let reviewed = reel_core::review_playlist(&c, "bali").unwrap();
    let shown_as = reviewed
        .clips
        .iter()
        .find(|k| k.master == theirs.display().to_string())
        .map(|k| k.fileid.clone())
        .expect("Review shows Mina's clip");

    let mut posters = 0;
    reel_core::commit_archive(&c, "bali", |p| {
        if p.phase == reel_core::model::ArchivePhase::Posters {
            posters = p.total;
        }
    })
    .expect("archive ok");
    assert_eq!(posters, 2, "a poster each for your clip and Mina's");
    // A second archive, refused for a photo not yet shared, finds nothing of
    // Mina's on disk, and keeps what the first recorded of her clip.
    touch(
        &c.lib.join("bali/jaeho/phone/IMG_0001.JPG"),
        0xD0,
        1000,
        FIRST,
    );
    let _ = reel_core::commit_archive(&c, "bali", |_| {});
    let clips = reel_core::cloud_clips(&c, "bali").unwrap().clips;
    let kept = clips
        .iter()
        .find(|k| k.item.rel == rel)
        .expect("Mina's clip is listed");
    assert_eq!(kept.captured, Some(shot));
    assert_eq!(
        kept.fileid.as_deref(),
        Some(shown_as.as_str()),
        "under Review's id"
    );
    assert!(
        reel_core::thumbs::poster_path(&c, &shown_as).is_file(),
        "its poster was kept"
    );
    // The record is no footage of the trip's, so it doesn't keep a merge's source
    // from folding away once your clip, brought back, and the photo still here
    // have moved (Mina's stays hers in the cloud).
    reel_core::restore(&c, "bali", &["jaeho/gopro/GX010001.MP4".into()], |_| {})
        .expect("restore ok");
    make_trip(&c.lib, "java");
    reel_core::merge_trips(&c, "bali", "java").expect("merge ok");
    assert!(!c.lib.join("bali").exists(), "bali folded into java");
}

/// A trip deleted or renamed while a listing of it is in flight (a Sync panel
/// closed mid-check, a Sync of every trip cancelled) keeps no baseline or cached
/// listing under the name it left: the listing, finishing after, wrote both back,
/// so a deleted trip's rows outlived its purge and a trip made later under the
/// name took them over (#77, #78).
fn a_listing_in_flight_writes_nothing_under_a_name_its_trip_left(rename: bool) {
    if !have_rclone() {
        eprintln!("rclone not found; skipping gone-trip listing test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, _) = another_computer(d.path(), &cloud);
    let (rel, sz) = ("jaeho/dji/DJI_0050.MP4", 3_000usize);
    let bali = make_trip(&c.lib, "bali");
    fs::write(bali.join(".reel"), "reel project\nshare=shared\n").unwrap();
    touch(&bali.join(rel), 0xBB, sz, FIRST);
    touch(&cloud.join("bali").join(rel), 0xBB, sz, FIRST);
    reel_core::store::FileSet::update(&c.base_path("bali"), |b| b.insert(rel, sz as u64)).unwrap();
    let cache = c.cloud_cache_path("bali");

    let listing = reel_core::store::listing_guard(&[&cache]);
    let status = {
        let c = c.clone();
        std::thread::spawn(move || reel_core::sync_status(&c, "bali", true).map(|_| ()))
    };
    // The status has read the trip and waits on the listing.
    std::thread::sleep(Duration::from_millis(300));
    let op = {
        let c = c.clone();
        std::thread::spawn(move || {
            if rename {
                reel_core::rename_trip(&c, "bali", "java").map(|_| ())
            } else {
                reel_core::delete_trip(&c, "bali").map(|_| ())
            }
        })
    };
    // The op has moved or removed the folder and baseline, and waits on the listing.
    let waited = std::time::Instant::now();
    while c.base_path("bali").exists() && waited.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(listing);
    let _ = status.join().unwrap();
    op.join().unwrap().expect("the op went through");

    assert!(
        !c.base_path("bali").exists(),
        "no baseline under the old name"
    );
    assert!(!cache.exists(), "no cached listing under the old name");
    // Nor a listing begun after the folder went, as a Sync of every trip does
    // from the trip list it took first.
    let _ = reel_core::sync_status(&c, "bali", true);
    assert!(!c.base_path("bali").exists() && !cache.exists());
    if rename {
        let base = reel_core::store::FileSet::load(&c.base_path("java"));
        assert_eq!(base.get(rel), Some(sz as u64), "the baseline went with it");
    }
}

#[test]
fn a_listing_in_flight_writes_nothing_for_a_deleted_trip() {
    a_listing_in_flight_writes_nothing_under_a_name_its_trip_left(false);
}

#[test]
fn a_listing_in_flight_writes_nothing_under_a_renamed_trips_old_name() {
    a_listing_in_flight_writes_nothing_under_a_name_its_trip_left(true);
}

/// Copy again puts the card's bytes back with the clip's own time, so the proxy
/// made from the damaged copy stayed and Review went on playing it (#79).
#[test]
fn copy_again_drops_the_proxy_made_from_the_copy_it_mends() {
    let (_d, c, _card, local) = imported_then_changed_locally();
    let proxy = reel_core::media::proxy_path(&local, &c.lib.join("bali"));
    fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    fs::write(&proxy, [0x44; 9000]).unwrap();
    assert!(reel_core::review_playlist(&c, "bali").unwrap().clips[0].proxied);

    let plan = reel_core::plan_reclaim(&c, None, true, |_| {}).expect("plan ok");
    let res = reel_core::recopy_from_card(&c, &plan.recopy, |_| {}).expect("recopy ok");
    assert_eq!(res.copied, 1);
    assert!(!proxy.exists(), "the damaged copy's proxy went");
    assert!(!reel_core::review_playlist(&c, "bali").unwrap().clips[0].proxied);
}

/// A master replaced at its path outside reel by a newer file (an edit saved over
/// it, a plain copy) is newer than the proxy made from its predecessor, which
/// Review then neither plays nor hands out as built (#79).
#[test]
fn a_proxy_older_than_its_master_is_made_again() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found; skipping stale proxy test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    // A DNG stands in as a TIFF: ffmpeg reads both, and neither shows as is.
    let dng = trip.join("jaeho/drone/DJI_0001.DNG");
    fs::create_dir_all(dng.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x240:rate=1:duration=1")
        .args(["-frames:v", "1", "-f", "image2", "-c:v", "tiff"])
        .arg(&dng)
        .status()
        .unwrap();
    assert!(made.success());
    let proxy = reel_core::media::proxy_path(&dng, &trip);
    touch(&proxy, 0x44, 9000, FIRST);
    let c = cfg(&lib, &d.path().join("state"), None);
    assert!(
        !reel_core::review_playlist(&c, "trip").unwrap().clips[0].proxied,
        "the older proxy isn't played"
    );

    let built = reel_core::ensure_proxy(&c, "trip", &dng).expect("a photo proxy");
    assert_eq!(built, proxy);
    assert_eq!(fs::read(&proxy).unwrap()[..2], [0xFF, 0xD8], "made again");
    assert!(reel_core::review_playlist(&c, "trip").unwrap().clips[0].proxied);

    let video = trip.join("jaeho/dji/DJI_0002.MP4");
    fs::create_dir_all(video.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=160x120:rate=15:duration=1")
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(made.success());
    // The camera's own proxy beside it is the replaced clip's, older by far.
    let lrf = video.with_extension("LRF");
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=64x48:rate=15:duration=1")
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "mp4"])
        .arg(&lrf)
        .status()
        .unwrap();
    assert!(made.success());
    File::options()
        .write(true)
        .open(&lrf)
        .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(FIRST as u64)))
        .unwrap();
    let proxy = reel_core::media::proxy_path(&video, &trip);
    touch(&proxy, 0x44, 9000, FIRST);
    reel_core::ensure_proxy(&c, "trip", &video).expect("a video proxy");
    let width = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=width",
            "-of",
            "csv=p=0",
        ])
        .arg(&proxy)
        .output()
        .unwrap();
    assert_ne!(
        String::from_utf8_lossy(&width.stdout).trim(),
        "64",
        "made again, from the master and not the replaced clip's proxy"
    );

    // A master dated ahead of the clock keeps the proxy made from it.
    let ahead = std::time::SystemTime::now() + Duration::from_secs(8 * 3600);
    File::options()
        .write(true)
        .open(&dng)
        .and_then(|f| f.set_modified(ahead))
        .unwrap();
    reel_core::ensure_proxy(&c, "trip", &dng).expect("a photo proxy");
    let photo = reel_core::review_playlist(&c, "trip").unwrap();
    assert!(
        photo.clips.iter().all(|clip| clip.proxied),
        "both play their proxies"
    );
}

enum Tiff {
    Byte(Vec<u8>),
    Ascii(&'static str),
    Short(Vec<u16>),
    Long(Vec<u32>),
}

/// One TIFF directory whose values too long to sit in an entry follow it,
/// for a directory written at byte `at`.
fn tiff_ifd(mut entries: Vec<(u16, Tiff)>, at: u32) -> Vec<u8> {
    entries.sort_by_key(|e| e.0);
    let size = 2 + entries.len() as u32 * 12 + 4;
    let mut head = (entries.len() as u16).to_le_bytes().to_vec();
    let mut data = Vec::new();
    for (tag, value) in entries {
        let (kind, count, mut bytes): (u16, usize, Vec<u8>) = match value {
            Tiff::Byte(b) => (1, b.len(), b),
            Tiff::Ascii(a) => (2, a.len() + 1, [a.as_bytes(), &[0]].concat()),
            Tiff::Short(v) => (3, v.len(), v.iter().flat_map(|x| x.to_le_bytes()).collect()),
            Tiff::Long(v) => (4, v.len(), v.iter().flat_map(|x| x.to_le_bytes()).collect()),
        };
        head.extend(tag.to_le_bytes());
        head.extend(kind.to_le_bytes());
        head.extend((count as u32).to_le_bytes());
        if bytes.len() <= 4 {
            bytes.resize(4, 0);
            head.extend(bytes);
        } else {
            head.extend((at + size + data.len() as u32).to_le_bytes());
            data.extend(bytes);
            data.resize(data.len().next_multiple_of(2), 0);
        }
    }
    head.extend(0u32.to_le_bytes());
    head.extend(data);
    head
}

/// A DNG as small as LibRaw and ffmpeg still read: its first directory is the
/// camera's JPEG preview, where DJI and most cameras keep it, and its one
/// SubIFD a blank 16-bit Bayer image of `photo`'s size, in one strip or, as
/// DJI's drones write it, one tile, which ffmpeg can't read.
fn tiny_dng(out: &Path, preview: &Path, photo: (u32, u32), tiled: bool) {
    use Tiff::*;
    let jpeg = fs::read(preview).unwrap();
    let (pw, ph) = image_size(preview);
    let raw = vec![0u8; (photo.0 * photo.1 * 2) as usize];
    let jpeg_at = 8;
    let raw_at = jpeg_at + jpeg.len().next_multiple_of(2) as u32;
    let first_at = raw_at + raw.len() as u32;
    let first = |sub_at: u32| {
        let entries = vec![
            (254, Long(vec![1])),
            (256, Long(vec![pw])),
            (257, Long(vec![ph])),
            (258, Short(vec![8, 8, 8])),
            (259, Short(vec![7])),
            (262, Short(vec![6])),
            (273, Long(vec![jpeg_at])),
            (277, Short(vec![3])),
            (278, Long(vec![ph])),
            (279, Long(vec![jpeg.len() as u32])),
            (330, Long(vec![sub_at])),
            (50706, Byte(vec![1, 4, 0, 0])),
            (50708, Ascii("Reel Fixture")),
        ];
        tiff_ifd(entries, first_at)
    };
    let sub_at = first_at + first(0).len() as u32;
    let mut sub = vec![
        (254, Long(vec![0])),
        (256, Long(vec![photo.0])),
        (257, Long(vec![photo.1])),
        (258, Short(vec![16])),
        (259, Short(vec![1])),
        (262, Short(vec![32803])),
        (277, Short(vec![1])),
        (33421, Short(vec![2, 2])),
        (33422, Byte(vec![0, 1, 1, 2])),
    ];
    let (offset, length) = (raw_at, raw.len() as u32);
    sub.extend(if tiled {
        vec![
            (322, Long(vec![photo.0])),
            (323, Long(vec![photo.1])),
            (324, Long(vec![offset])),
            (325, Long(vec![length])),
        ]
    } else {
        vec![
            (273, Long(vec![offset])),
            (278, Long(vec![photo.1])),
            (279, Long(vec![length])),
        ]
    });
    let mut file = b"II*\0".to_vec();
    file.extend(first_at.to_le_bytes());
    file.extend(&jpeg);
    file.resize(raw_at as usize, 0);
    file.extend(raw);
    file.extend(first(sub_at));
    file.extend(tiff_ifd(sub, sub_at));
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    fs::write(out, file).unwrap();
}

fn image_size(image: &Path) -> (u32, u32) {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=width,height"])
        .args(["-of", "csv=p=0"])
        .arg(image)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let (w, h) = text.trim().split_once(',').expect("an image");
    (w.parse().unwrap(), h.parse().unwrap())
}

/// A DNG shows its camera's preview, unless that is only a thumbnail, shorter
/// than a video's proxy and than the photo; then ffmpeg's rendering of the raw,
/// and the thumbnail after all when ffmpeg can't read it (#85).
#[test]
fn a_dng_shows_its_cameras_preview_unless_that_is_a_thumbnail() {
    let libraw = std::process::Command::new("raw-identify").output().is_ok();
    if !have_ffmpeg() || !libraw {
        eprintln!("ffmpeg or LibRaw not found; skipping DNG preview test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let trip = make_trip(&lib, "trip");
    let c = cfg(&lib, &d.path().join("state"), None);
    let preview = |w: u32, h: u32| {
        let out = d.path().join(format!("preview-{w}.jpg"));
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc=size={w}x{h}:rate=1"))
            .args(["-frames:v", "1"])
            .arg(&out)
            .status()
            .unwrap();
        assert!(made.success());
        out
    };
    let shown = |name: &str, preview: &Path, photo: (u32, u32), tiled: bool| {
        let dng = trip.join("jaeho/drone").join(name);
        tiny_dng(&dng, preview, photo, tiled);
        image_size(&reel_core::ensure_proxy(&c, "trip", &dng).expect("a photo proxy"))
    };

    let (large, small) = (preview(800, 600), preview(160, 120));
    assert_eq!(
        shown("DJI_0001.DNG", &large, (1024, 768), false),
        (800, 600),
        "a preview as long as a video's proxy, though shorter than its photo"
    );
    assert_eq!(
        shown("DJI_0002.DNG", &small, (64, 48), false),
        (160, 120),
        "a preview longer than its photo"
    );
    assert_eq!(
        shown("DJI_0003.DNG", &small, (800, 600), false),
        (800, 600),
        "a thumbnail gives way to ffmpeg's rendering"
    );
    assert_eq!(
        shown("DJI_0004.DNG", &small, (800, 608), true),
        (160, 120),
        "unless ffmpeg can't read the raw"
    );
}

/// Share tells your file from the cloud's by content id, made from a file's first
/// and last 4 MiB. The cloud's is read in two ranged reads, the second only for a
/// file past 4 MiB, so the sizes here are an empty file, the head read alone, the
/// two reads overlapping by all but a byte and by half, and the two apart (#81).
#[test]
fn a_cloud_files_content_id_is_the_one_its_local_copy_has() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping cloud content id test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    // Bytes that never repeat at a shift a misplaced read could land on.
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let body: Vec<u8> = (0..PAST_THE_ID_SAMPLES)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    for size in [0, 3 << 20, (4 << 20) + 1, 6 << 20, PAST_THE_ID_SAMPLES] {
        let path = d.path().join(format!("DJI_{size}.MP4"));
        fs::write(&path, &body[..size]).unwrap();
        assert_eq!(
            reel_core::rclone::fileid_at(&path.display().to_string()),
            Some(fileid_of(&path).unwrap()),
            "{size} bytes"
        );
    }
    // The recipe itself: every ledger row records ids made by it, so one changed
    // by a byte would leave each clip unknown to its own records.
    let path = d.path().join(format!("DJI_{PAST_THE_ID_SAMPLES}.MP4"));
    assert_eq!(
        fileid_of(&path).unwrap(),
        "9437184-210fdd43054cf2e41604e6441f2bd7d92bcf41f3"
    );
}

/// A claim on `trip` held by another thread, as a background op holds one, given
/// back by the time this is dropped.
struct ClaimedElsewhere {
    release: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ClaimedElsewhere {
    fn drop(&mut self) {
        self.release.take();
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

fn claimed_elsewhere(c: &Config, trip: &str, owns: bool, what: &'static str) -> ClaimedElsewhere {
    let (c, trip) = (c.clone(), trip.to_string());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (ready, is_ready) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let claim = if owns {
            reel_core::busy::own(&c, &[&trip], what)
        } else {
            reel_core::busy::share(&c, &[&trip], what)
        };
        ready.send(claim.is_ok()).unwrap();
        let _ = released.recv();
    });
    assert!(is_ready.recv().unwrap(), "claimed");
    ClaimedElsewhere {
        release: Some(release),
        thread: Some(thread),
    }
}

fn assert_busy(results: &[Result<(), String>], with: &str) {
    for (i, r) in results.iter().enumerate() {
        let e = r.as_ref().err().map_or("went through", String::as_str);
        assert!(
            e.starts_with(&format!("bali is busy: {with} is still running")),
            "op {i}: {e}"
        );
    }
}

/// Share, Cut and Sync run in the background, and renaming, merging away,
/// deleting, archiving or moving clips of a trip under one of them left copies
/// under two names and moves queued for good (found by a stress run, #86). Each
/// now refuses while another op works on the trip, and an op that only reads or
/// adds to a trip refuses only while one of those owns it.
#[test]
fn ops_that_move_a_trips_files_refuse_while_another_op_works_on_it() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let c = cfg(&lib, &d.path().join("state"), None);
    let bali = make_trip(&lib, "bali");
    make_trip(&lib, "java");
    let clip = bali.join("jaeho/dji/DJI_0001.MP4");
    touch(&clip, 0x11, 1000, FIRST);
    let clips = [clip.display().to_string()];
    let loc = |trip: &str| reel_core::model::DupLoc {
        trip: trip.into(),
        rel: "jaeho/dji/DJI_0001.MP4".into(),
        local: true,
        in_cloud: false,
        bytes: 1000,
    };
    let pruning_bali = || {
        let r = reel_core::model::DupResolution {
            keep: loc("java"),
            remove: vec![loc("bali")],
        };
        reel_core::dedup::resolve(&c, vec![r], |_| {}).map(|_| ())
    };

    let sharing = claimed_elsewhere(&c, "bali", false, "Share");
    assert_busy(
        &[
            reel_core::rename_trip(&c, "bali", "lombok").map(|_| ()),
            reel_core::merge_trips(&c, "bali", "java").map(|_| ()),
            reel_core::delete_trip(&c, "bali").map(|_| ()),
            reel_core::move_clips(&c, &clips, "java").map(|_| ()),
            reel_core::delete_clips(&c, &clips).map(|_| ()),
            reel_core::commit_archive(&c, "bali", |_| {}).map(|_| ()),
            pruning_bali(),
        ],
        "Share",
    );
    assert!(
        clip.is_file() && !lib.join("lombok").exists(),
        "nothing moved"
    );
    let keeping_bali = reel_core::model::DupResolution {
        keep: loc("bali"),
        remove: vec![],
    };
    let kept = reel_core::dedup::resolve(&c, vec![keeping_bali], |_| {});
    assert!(
        kept.is_ok(),
        "the trip a duplicate is kept in is only read: {kept:?}"
    );
    drop(sharing);

    let renaming = claimed_elsewhere(&c, "bali", true, "Rename");
    assert_busy(
        &[
            reel_core::push_trip(&c, "bali", |_| {}).map(|_| ()),
            reel_core::cut_trip(&c, "bali", |_| {}).map(|_| ()),
            reel_core::reconcile(&c, "bali", Default::default(), |_| {}).map(|_| ()),
            reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).map(|_| ()),
            reel_core::pull_person(&c, "bali", "mina", |_| {}).map(|_| ()),
            reel_core::restore(&c, "bali", &[], |_| {}).map(|_| ()),
        ],
        "Rename",
    );
    drop(renaming);
    reel_core::rename_trip(&c, "bali", "lombok").expect("free once the Rename is done");
}

/// Copy again owns the trip of each clip it mends.
#[test]
fn copy_again_refuses_while_another_op_works_on_the_clips_trip() {
    let (_d, c, card, local) = imported_then_changed_locally();
    let sharing = claimed_elsewhere(&c, "bali", false, "Share");
    let r = reel_core::recopy_from_card(&c, &[card.display().to_string()], |_| {}).map(|_| ());
    assert_busy(&[r], "Share");
    drop(sharing);
    let r = reel_core::recopy_from_card(&c, &[card.display().to_string()], |_| {}).unwrap();
    assert_eq!(
        r.copied,
        1,
        "mended once the Share is done: {}",
        local.display()
    );
}

/// A queued cloud op replayed while a trip it names was being renamed moved files
/// out from under the rename, which then retargeted the op to a name it could
/// never replay from. A sync now leaves the op queued while either trip is busy.
#[test]
fn a_queued_cloud_op_waits_while_a_trip_it_names_is_busy() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping queued op claim test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let cloud = d.path().join("cloud");
    let mut c = cfg(&lib, &d.path().join("state"), None);
    c.remote = cloud.display().to_string();
    make_trip(&lib, "bali");
    make_trip(&lib, "java");
    let up = cloud.join("bali/jaeho/dji/DJI_0001.MP4");
    touch(&up, 0x11, 1000, FIRST);
    let op = reel_core::store::PendingOp::Move {
        from: "bali".into(),
        to: "java".into(),
        rel: "jaeho/dji/DJI_0001.MP4".into(),
        to_rel: None,
    };
    reel_core::store::Pending::update(&c.pending_path(), |p| p.push(FIRST, op)).unwrap();
    let queued = || {
        reel_core::store::Pending::load(&c.pending_path())
            .rows
            .len()
    };

    let renaming = claimed_elsewhere(&c, "bali", true, "Rename");
    let _ = reel_core::reconcile(&c, "java", Default::default(), |_| {});
    assert_eq!(queued(), 1, "a trip's own sync");
    let _ = reel_core::reconcile_all(&c, |_| {});
    assert_eq!(queued(), 1, "a sync of every trip");
    assert!(up.is_file(), "nothing moved in the cloud");
    drop(renaming);
    reel_core::reconcile_all(&c, |_| {}).unwrap();
    assert_eq!(queued(), 0, "replayed once the Rename is done");
    assert!(cloud.join("java/jaeho/dji/DJI_0001.MP4").is_file());
}

/// Sync of every trip lists the trips first, and a trip deleted or renamed before
/// the sweep reached it was made again by a Pull of a friend's clips from the
/// cloud under its name. Sync now refuses a trip that isn't there.
#[test]
fn a_sync_of_a_trip_that_is_gone_makes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let cloud = d.path().join("cloud");
    let mut c = cfg(&lib, &d.path().join("state"), None);
    c.remote = cloud.display().to_string();
    fs::create_dir_all(&lib).unwrap();
    touch(&cloud.join("gone/mina/dji/DJI_0001.MP4"), 0x22, 1000, FIRST);
    let acts = reel_core::model::SyncActions {
        pull: true,
        ..Default::default()
    };
    let e = reel_core::reconcile(&c, "gone", acts, |_| {}).unwrap_err();
    assert_eq!(e, "no such trip: gone");
    assert!(!lib.join("gone").exists());
}

/// Move all removed the emptied source trip but left its baseline and cached
/// listing under a name no trip had, for a trip made later under it to take over
/// (found by a stress run, #84).
#[test]
fn move_all_drops_the_baseline_and_listing_of_the_trip_it_empties() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping Move all records test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card, 0xA1, 2_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reel_core::sync_status(&c, "bali", true).expect("listing ok");
    assert!(c.base_path("bali").is_file() && c.cloud_cache_path("bali").is_file());

    reel_core::merge_trips(&c, "bali", "java").expect("Move all ok");
    assert!(!c.lib.join("bali").exists());
    assert!(!c.base_path("bali").exists(), "baseline left behind");
    assert!(
        !c.cloud_cache_path("bali").exists(),
        "cached listing left behind"
    );
    assert!(reel_core::sync_status(&c, "java", true).unwrap().in_sync);
}

/// Move all carried only the clips that were here, and removed the source trip
/// with its archived clips still in the cloud under the old name, where no trip
/// showed them or offered to bring them back (#83). It refuses instead.
#[test]
fn move_all_refuses_while_your_clips_of_the_trip_are_only_in_the_cloud() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping Move all archived test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card, 0xA1, 2_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reel_core::commit_archive(&c, "bali", |_| {}).expect("archive ok");
    let later = card.with_file_name("GX010002.MP4");
    touch(&later, 0xA2, 2_000, FIRST + 60);
    reel_core::import_window(&c, "bali", FIRST + 60, FIRST + 60, |_| {}).unwrap();
    let here = c.lib.join("bali/jaeho/gopro/GX010002.MP4");
    assert!(here.is_file());

    let e = reel_core::merge_trips(&c, "bali", "java").unwrap_err();
    assert!(e.contains("1 of your clips only in the cloud"), "{e}");
    assert!(
        here.is_file() && !c.lib.join("java").exists(),
        "nothing moved"
    );
}

/// Delete and rename returned early when the ledger couldn't be written, before
/// they dropped or moved the trip's baseline and cached listing, leaving them
/// under a name no trip had (#84).
#[test]
fn a_trips_records_follow_its_folder_even_when_the_ledger_cant_be_written() {
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let c = cfg(&lib, &d.path().join("state"), None);
    for trip in ["bali", "java"] {
        touch(
            &make_trip(&lib, trip).join("jaeho/dji/DJI_0001.MP4"),
            0x11,
            1000,
            FIRST,
        );
        for p in [c.base_path(trip), c.cloud_cache_path(trip)] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "").unwrap();
        }
    }
    fs::create_dir_all(c.ledger_path()).unwrap();

    let e = reel_core::rename_trip(&c, "bali", "lombok").unwrap_err();
    assert!(e.contains("couldn't update the ledger"), "{e}");
    assert!(c.base_path("lombok").is_file() && c.cloud_cache_path("lombok").is_file());
    assert!(!c.base_path("bali").exists() && !c.cloud_cache_path("bali").exists());

    let e = reel_core::delete_trip(&c, "java").unwrap_err();
    assert!(e.contains("couldn't update the ledger"), "{e}");
    assert!(!c.base_path("java").exists() && !c.cloud_cache_path("java").exists());
}

/// A clip moved out of a trip offline stays in the trip's baseline and cloud
/// until the move replays, and read as one of the trip's clips freed here, still
/// in the cloud: Move all refused for it, and bringing it back would have made a
/// second copy.
#[test]
fn a_clip_moved_out_offline_is_not_counted_freed_in_the_trip_it_left() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping offline move out test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cloud = d.path().join("cloud");
    let (c, card) = another_computer(d.path(), &cloud);
    touch(&card, 0xA1, 2_000, FIRST);
    touch(
        &card.with_file_name("GX010002.MP4"),
        0xA2,
        2_000,
        FIRST + 60,
    );
    reel_core::import_window(&c, "bali", FIRST, FIRST + 60, |_| {}).unwrap();
    reel_core::push_trip(&c, "bali", |_| {}).expect("share ok");
    reel_core::sync_status(&c, "bali", true).expect("listing ok");
    let mut c_off = c.clone();
    c_off.remote = "reel_absent_remote_z:cloud".into();
    let moved = c.lib.join("bali/jaeho/gopro/GX010001.MP4");
    let r = reel_core::move_clips(&c_off, &[moved.display().to_string()], "java").unwrap();
    assert!(!r.cloud_synced, "the cloud move is queued");

    assert!(reel_core::cloud_clips(&c, "bali").unwrap().clips.is_empty());
    reel_core::merge_trips(&c_off, "bali", "java").expect("Move all ok");
    assert!(c.lib.join("java/jaeho/gopro/GX010002.MP4").is_file());
}

/// With the trip's baseline and cached listing lost, nothing but the ledger
/// recorded its archived clip, and Move all went through and left it in the
/// cloud under the old name.
#[test]
fn move_all_counts_archived_clips_only_the_ledger_records() {
    if !have_rclone() {
        eprintln!("rclone not found; skipping lost records test");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let c = archive_one_clip(d.path(), &d.path().join("cloud"), |_| {});
    let _ = fs::remove_file(c.base_path("bali"));
    let _ = fs::remove_file(c.cloud_cache_path("bali"));
    let card = d.path().join("other/card/DCIM/GX010002.MP4");
    touch(&card, 0xA2, 2_000, FIRST + 60);
    reel_core::import_window(&c, "bali", FIRST + 60, FIRST + 60, |_| {}).unwrap();

    let e = reel_core::merge_trips(&c, "bali", "java").unwrap_err();
    assert!(e.contains("1 of your clips only in the cloud"), "{e}");
}

/// Delete drops the trip's cached listing under the lock a listing holds across
/// its fetch, so it waits out a listing in flight. The ledger and tombstones are
/// written before that wait, so a quit during it doesn't lose them.
#[test]
fn delete_records_the_ledger_and_tombstones_before_it_waits_on_a_listing() {
    let d = tempfile::tempdir().unwrap();
    let card = d.path().join("card/DCIM");
    let c = cfg(
        &d.path().join("Videos"),
        &d.path().join("state"),
        Some(card.clone()),
    );
    touch(&card.join("DJI_0001.MP4"), 0xA1, 2_000, FIRST);
    reel_core::import_window(&c, "bali", FIRST, FIRST, |_| {}).unwrap();
    let cache = c.cloud_cache_path("bali");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, "").unwrap();

    let listing = reel_core::store::listing_guard(&[&cache]);
    let deleting = {
        let c = c.clone();
        std::thread::spawn(move || reel_core::delete_trip(&c, "bali").map(|_| ()))
    };
    let mut recorded = false;
    for _ in 0..200 {
        let ledger = Ledger::load(&c.ledger_path());
        if ledger.rows.is_empty() && c.tombstones_path().is_file() {
            recorded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(cache.is_file(), "still waiting on the listing");
    drop(listing);
    deleting.join().unwrap().expect("delete ok");
    assert!(
        recorded,
        "the ledger and tombstones were written before the wait"
    );
    assert!(!cache.exists());
}

/// A trip shared and listed against the right cloud, with one clip freed here
/// and only in the cloud. Returns the config, the trip and the baseline and
/// cached listing as files, to compare after an op under a wrong cloud.
fn shared_with_a_freed_clip(d: &Path) -> (Config, PathBuf, Vec<u8>, Vec<u8>) {
    let (_lib, cloud, c, trip) = sync_env(d);
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    touch(
        &cloud.join("bali/jaeho/gopro/GX010001.MP4"),
        9,
        3_000_000,
        1,
    );
    let mut b = reel_core::store::FileSet::load(&c.base_path("bali"));
    b.insert("jaeho/gopro/GX010001.MP4", 3_000_000);
    b.save(&c.base_path("bali")).unwrap();
    reel_core::sync_status(&c, "bali", true).expect("list the right cloud");
    let base = fs::read(c.base_path("bali")).unwrap();
    assert!(String::from_utf8_lossy(&base).contains("GX010001"));
    let cache = fs::read(c.cloud_cache_path("bali")).unwrap();
    (c, trip, base, cache)
}

fn every_leg() -> reel_core::SyncActions {
    reel_core::SyncActions {
        push: true,
        pull: true,
        push_deletions: true,
        restore_cloud: true,
    }
}

/// A cloud folder that isn't there at all is `REEL_REMOTE` naming the wrong
/// place, not a cloud that lost every clip: read as empty, a sync forgot the
/// cloud copy of every freed clip, and Share uploaded into a new folder.
#[test]
fn a_cloud_folder_that_isnt_there_is_refused_once_trips_were_shared() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (mut c, trip, base, cache) = shared_with_a_freed_clip(d.path());
    let wrong = d.path().join("Reels");
    c.remote = wrong.display().to_string();

    let err = reel_core::sync_status(&c, "bali", true).expect_err("a refresh");
    assert!(err.contains("holds none of your footage"), "{err}");
    let err = reel_core::reconcile(&c, "bali", every_leg(), |_| {}).expect_err("a sync");
    assert!(err.contains("holds none of the trips"), "{err}");
    assert!(
        reel_core::reconcile_all(&c, |_| {}).is_err(),
        "a sync of every trip"
    );
    assert!(reel_core::plan_all(&c, |_| {}).is_err(), "its plan");
    touch(
        &trip.join("jaeho/dji/DJI_0002.MP4"),
        2,
        1_000_000,
        1_700_000_100,
    );
    assert!(reel_core::push_trip(&c, "bali", |_| {}).is_err(), "a Share");
    // A trip never shared can't make the folder either while others were shared:
    // its first Share would hide the mistake from every other trip.
    let fresh = make_trip(&c.lib, "aaa");
    touch(&fresh.join("jaeho/dji/DJI_0100.MP4"), 3, 1_000_000, 1);
    assert!(
        reel_core::push_trip(&c, "aaa", |_| {}).is_err(),
        "a first Share"
    );
    let r = reel_core::rename_trip(&c, "bali", "sumatra").expect("a rename is local first");
    assert!(!r.cloud_synced, "its cloud move waits in the queue");

    assert!(
        !wrong.exists(),
        "nothing made a folder under the wrong name"
    );
    assert_eq!(
        fs::read(c.base_path("sumatra")).unwrap(),
        base,
        "the baseline keeps the freed clip"
    );
    assert_eq!(
        fs::read(c.cloud_cache_path("sumatra")).unwrap(),
        cache,
        "the cached listing stands"
    );
}

/// In a cloud folder that holds the other trips, one trip's folder emptied of
/// your footage, all but the folders a failed move leaves, is refused on its
/// own: its folder holds none of the footage this computer last saw there.
#[test]
fn a_trip_folder_emptied_of_your_footage_is_refused_on_its_own() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (c, _trip, base, cache) = shared_with_a_freed_clip(d.path());
    let java = make_trip(&c.lib, "java");
    touch(&java.join("jaeho/dji/DJI_0100.MP4"), 3, 1_000_000, 1);
    reel_core::push_trip(&c, "java", |_| {}).expect("another trip shared");
    let wrong = d.path().join("cloud");
    fs::remove_dir_all(wrong.join("bali/jaeho")).unwrap();
    fs::create_dir_all(wrong.join("bali/jaeho/dji")).unwrap();

    let err = reel_core::reconcile(&c, "bali", every_leg(), |_| {}).expect_err("a sync");
    assert!(err.contains("holds none of your footage"), "{err}");
    assert!(reel_core::push_trip(&c, "bali", |_| {}).is_err(), "a Share");
    let plan = reel_core::plan_all(&c, |_| {}).expect("the plan runs");
    assert!(
        plan.failed
            .iter()
            .any(|f| f.trip == "bali" && f.why.contains("holds none")),
        "and says why it skipped the trip, not that the cloud was unreachable"
    );
    assert!(
        !wrong.join("bali/jaeho/dji/DJI_0001.MP4").exists(),
        "nothing uploaded"
    );
    assert_eq!(fs::read(c.base_path("bali")).unwrap(), base);
    assert_eq!(fs::read(c.cloud_cache_path("bali")).unwrap(), cache);
}

/// A folder under the wrong name that holds other things, as the remote's own
/// root would, takes no first Share while trips were shared elsewhere.
#[test]
fn a_wrong_cloud_folder_holding_none_of_the_shared_trips_takes_no_first_share() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (lib, _cloud, mut c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    let wrong = d.path().join("Reels");
    touch(&wrong.join("notes/todo.txt"), 1, 10, 1);
    c.remote = wrong.display().to_string();
    let fresh = make_trip(&lib, "java");
    touch(&fresh.join("jaeho/dji/DJI_0100.MP4"), 3, 1_000_000, 1);
    let err = reel_core::push_trip(&c, "java", |_| {}).expect_err("a first Share");
    assert!(err.contains("holds none of the trips"), "{err}");
    assert!(!wrong.join("java").exists());

    // Nor one that holds a folder named like a shared trip, with none of your
    // footage in it (#95)…
    touch(&wrong.join("bali/bob/dji/DJI_0900.MP4"), 4, 1_000, 1);
    let err = reel_core::push_trip(&c, "java", |_| {}).expect_err("a first Share");
    assert!(err.contains("holds none of the trips"), "{err}");
    assert!(!wrong.join("java").exists());

    // …or only a trip known by its share flag, as a friend's trip shared with
    // you lands at the top of your cloud, while your trips aren't there.
    fs::remove_dir_all(wrong.join("bali")).unwrap();
    let flagged = make_trip(&lib, "lombok");
    fs::write(flagged.join(".reel"), "reel project\nshare=shared\n").unwrap();
    touch(&wrong.join("lombok/bob/dji/DJI_0901.MP4"), 5, 1_000, 1);
    let err = reel_core::push_trip(&c, "java", |_| {}).expect_err("a first Share");
    assert!(err.contains("holds none of the trips"), "{err}");
    assert!(!wrong.join("java").exists());
}

/// A trip deleted offline owes a purge of its cloud folder. Replayed under a
/// wrong cloud folder, existing or not, the purge found nothing to purge there
/// and left the queue, so the footage stayed in the real cloud unrecorded.
#[test]
fn a_queued_purge_waits_while_the_cloud_folder_is_wrong() {
    if !have_rclone() {
        return;
    }
    for wrong_exists in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let (_lib, cloud, mut c, _trip) = sync_env(d.path());
        reel_core::push_trip(&c, "bali", |_| {}).expect("push");
        let real = c.remote.clone();
        c.remote = "nosuch:cloud".into();
        assert!(!reel_core::delete_trip(&c, "bali").expect("delete").cloud_ok);
        let wrong = d.path().join("Reels");
        if wrong_exists {
            touch(&wrong.join("notes/todo.txt"), 1, 10, 1);
        }
        c.remote = wrong.display().to_string();
        let _ = reel_core::reconcile_all(&c, |_| {});
        let queued = reel_core::store::Pending::load(&c.pending_path())
            .rows
            .len();
        assert_eq!(
            queued, 1,
            "the purge waits (wrong folder exists: {wrong_exists})"
        );

        c.remote = real;
        reel_core::reconcile_all(&c, |_| {}).expect("the right cloud");
        assert!(reel_core::store::Pending::load(&c.pending_path())
            .rows
            .is_empty());
        assert!(!cloud.join("bali/jaeho").exists(), "and purges there");
    }
}

/// A Move made offline leaves its clip's baseline row in the source trip until
/// it replays. Once the replay emptied the source's cloud folder of your
/// footage, that row read as footage the cloud had lost, and the source trip
/// was refused for good.
#[test]
fn a_queued_move_that_empties_its_source_leaves_the_source_syncable() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (lib, cloud, mut c, trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    make_trip(&lib, "java");
    let real = c.remote.clone();
    c.remote = "nosuch:cloud".into();
    let clip = trip.join("jaeho/dji/DJI_0001.MP4");
    let moved = reel_core::move_clips(&c, &[clip.display().to_string()], "java").expect("move");
    assert!(!moved.cloud_synced);
    c.remote = real;

    let swept = reel_core::reconcile_all(&c, |_| {}).expect("sweep");
    assert!(swept.failed.is_empty(), "{:?}", swept.failed);
    assert!(cloud.join("java/jaeho/dji/DJI_0001.MP4").is_file());
    assert!(reel_core::sync_status(&c, "bali", true).is_ok());
    let base = |t: &str| reel_core::store::FileSet::load(&c.base_path(t));
    assert!(
        !base("bali").contains("jaeho/dji/DJI_0001.MP4"),
        "its row left with it"
    );
    assert!(base("java").contains("jaeho/dji/DJI_0001.MP4"));
}

/// A friend may take all of their footage away from a trip that holds none of
/// yours; that is theirs to do, not a wrong cloud folder. Renamed, such a trip
/// takes its cloud folder along, as a shared one does.
#[test]
fn a_trip_of_friends_footage_alone_syncs_after_they_take_it_away_and_after_a_rename() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let lib = d.path().join("Videos");
    let cloud = d.path().join("cloud");
    let mut c = cfg(&lib, &d.path().join("state"), None);
    c.remote = cloud.display().to_string();
    make_trip(&lib, "bali");
    touch(&cloud.join("bali/alice/dji/DJI_0050.MP4"), 7, 100_000, 1);
    touch(&cloud.join("bali/bob/dji/DJI_0051.MP4"), 8, 100_000, 1);
    reel_core::pull_person(&c, "bali", "alice", |_| {}).expect("pull");

    let r = reel_core::rename_trip(&c, "bali", "sumatra").expect("rename");
    assert!(r.cloud_synced);
    assert!(cloud.join("sumatra/bob/dji/DJI_0051.MP4").is_file());
    let s = reel_core::sync_status(&c, "sumatra", true).expect("synced after the rename");
    assert_eq!(s.to_pull.len(), 1, "bob's clip, still offered");

    fs::remove_dir_all(cloud.join("sumatra/alice")).unwrap();
    let s = reel_core::sync_status(&c, "sumatra", true).expect("synced after alice left");
    assert_eq!(
        s.deleted_upstream.len(),
        1,
        "alice's clip, removed upstream"
    );
}

/// A deleted trip's purge that failed online left nothing queued: the trip was
/// gone here, so no later sync could find your footage still in the cloud.
#[test]
fn a_deleted_trips_purge_that_fails_online_stays_queued() {
    use std::os::unix::fs::PermissionsExt;
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    let locked = |mode| fs::set_permissions(cloud.join("bali"), fs::Permissions::from_mode(mode));
    locked(0o555).unwrap();
    let r = reel_core::delete_trip(&c, "bali");
    locked(0o755).unwrap();
    assert!(
        !r.expect("deleted here").cloud_ok,
        "the cloud refused the purge"
    );
    assert_eq!(
        reel_core::store::Pending::load(&c.pending_path())
            .rows
            .len(),
        1
    );

    reel_core::reconcile_all(&c, |_| {}).expect("sync");
    assert!(reel_core::store::Pending::load(&c.pending_path())
        .rows
        .is_empty());
    assert!(
        !cloud.join("bali/jaeho").exists(),
        "purged on the next sync"
    );
}

/// A trip shared before baselines were kept has only its share flag to say its
/// footage is in the cloud. Without the check its first refresh under a wrong
/// cloud wrote an empty baseline, which then read its archived clips as
/// leftovers to delete once the cloud was right again.
#[test]
fn a_trip_shared_before_baselines_were_kept_is_refused_too() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, mut c, trip) = sync_env(d.path());
    fs::write(trip.join(".reel"), "reel project\nshare=shared\n").unwrap();
    touch(
        &cloud.join("bali/jaeho/dji/DJI_0001.MP4"),
        1,
        2_000_000,
        1_700_000_000,
    );
    c.remote = d.path().join("Reels").display().to_string();

    assert!(reel_core::sync_status(&c, "bali", true).is_err());
    assert!(reel_core::push_trip(&c, "bali", |_| {}).is_err());
    assert!(
        !c.base_path("bali").exists(),
        "no empty baseline was written"
    );
}

/// A trip's cloud folder emptied on purpose: emptying its baseline says so, and
/// Sync and Share go on from an empty cloud.
#[test]
fn an_emptied_baseline_lets_a_trip_start_over_in_an_empty_cloud() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, _trip) = sync_env(d.path());
    reel_core::push_trip(&c, "bali", |_| {}).expect("push");
    fs::remove_dir_all(cloud.join("bali")).unwrap();
    assert!(reel_core::push_trip(&c, "bali", |_| {}).is_err());
    fs::write(c.base_path("bali"), "").unwrap();
    let s = reel_core::sync_status(&c, "bali", true).expect("an empty cloud");
    assert_eq!(s.to_push.len(), 1);
    reel_core::push_trip(&c, "bali", |_| {}).expect("shared again");
    assert!(cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file());
}

/// Before a trip's first Share its cloud root may well not exist yet: that's a
/// new cloud, and the first Share makes it.
#[test]
fn a_missing_cloud_root_is_a_new_cloud_before_the_first_share() {
    if !have_rclone() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (_lib, cloud, c, _trip) = sync_env(d.path());
    assert!(!cloud.exists());
    let s = reel_core::sync_status(&c, "bali", true).expect("an empty cloud");
    assert_eq!(s.to_push.len(), 1);
    reel_core::push_trip(&c, "bali", |_| {}).expect("the first share makes the root");
    assert!(cloud.join("bali/jaeho/dji/DJI_0001.MP4").is_file());
}
