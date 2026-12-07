//! Fixture footage for `scripts/dev seed`: a card with two capture sessions of
//! stand-in clips (bytes, not video), the first imported into `bali` and shared
//! to the dev cloud. With `--unproven`, the hashes that import recorded are
//! dropped, as for clips imported before imports hashed. Reads its folders from
//! the environment the way the app does, and refuses to run unless every one of
//! them is inside `REEL_DEV`, which `scripts/dev` sets, so it never writes into a
//! real library, ledger, card or cloud.
//!
//! `REEL_SEED_MB` sets each clip's size (default 32); larger clips keep the
//! reclaim's Matching stage on screen long enough to see.

use reel_core::config::Config;
use reel_core::ledger::Ledger;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// Capture times: three clips a minute apart, then two the next day, which the
/// default session gap splits into two sessions.
const FIRST: u64 = 1_700_000_000;
const CLIPS: [(&str, u64, u8); 5] = [
    ("DJI_0001.MP4", FIRST, 0xA1),
    ("DJI_0002.MP4", FIRST + 60, 0xA2),
    ("DJI_0003.MP4", FIRST + 120, 0xA3),
    ("DJI_0004.MP4", FIRST + 86_400, 0xB1),
    ("DJI_0005.MP4", FIRST + 86_460, 0xB2),
];

fn main() -> Result<(), String> {
    let dev = std::env::var_os("REEL_DEV")
        .map(PathBuf::from)
        .ok_or("run this through scripts/dev seed")?;
    let unproven = std::env::args().any(|a| a == "--unproven");
    let mb: usize = std::env::var("REEL_SEED_MB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(32);
    let cfg = Config::from_env();
    let card = cfg.dji_sd.clone().ok_or("DJI_SD is not set")?;
    let places = [
        ("REEL_LIB", cfg.lib.as_path()),
        ("XDG_STATE_HOME", cfg.state_dir.as_path()),
        ("XDG_CACHE_HOME", cfg.cache_dir.as_path()),
        ("DJI_SD", card.as_path()),
        ("REEL_REMOTE", Path::new(&cfg.remote)),
    ];
    for (var, place) in places {
        if !place.starts_with(&dev) {
            return Err(format!(
                "{var} is outside REEL_DEV; run this through scripts/dev seed"
            ));
        }
    }

    eprintln!(
        "seed: writing {} clips of {mb} MiB to the card",
        CLIPS.len()
    );
    fs::create_dir_all(&card).map_err(|e| e.to_string())?;
    for (name, at, fill) in CLIPS {
        let path = card.join(name);
        fs::write(&path, vec![fill; mb << 20]).map_err(|e| e.to_string())?;
        File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(at)))
            .map_err(|e| e.to_string())?;
    }

    let (start, end) = (FIRST as i64, FIRST as i64 + 120);
    eprintln!("seed: importing the first session into bali");
    let r = reel_core::import_window(&cfg, "bali", start, end, |_| {})?;
    eprintln!("seed: sharing bali to the dev cloud");
    reel_core::push_trip(&cfg, "bali", |_| {})?;
    if unproven {
        Ledger::update(&cfg.ledger_path(), |l| {
            for row in &mut l.rows {
                row.blake3.clear();
            }
        })
        .map_err(|e| e.to_string())?;
    }
    println!(
        "seeded: {} clips of {mb} MiB on the card, {} imported into bali and shared{}",
        CLIPS.len(),
        r.copied,
        if unproven {
            ", their hashes dropped"
        } else {
            ""
        }
    );
    Ok(())
}
