//! reel-core — the engine behind the reel GUI.
//!
//! Pure Rust, no GUI dependency, so it's unit-tested headlessly. Ports the
//! footage logic from the original `reel` script: card/session survey, the
//! content-id dedup ledger, trip discovery and state, and poster thumbnails.
//! Mutating phases (import, cut, cloud sync, wipe) land here too as they're built.
#![allow(dead_code)]

pub mod archive;
pub mod busy;
pub mod cancel;
pub mod cards;
pub mod config;
pub mod cut;
pub mod dedup;
mod durable;
pub mod edit;
pub mod idcache;
pub mod import;
pub mod ledger;
pub mod log;
pub mod media;
pub mod model;
pub mod organize;
pub mod proxy;
pub mod pull;
pub mod push;
pub mod rclone;
pub mod remove;
pub mod restore;
pub mod reveal;
pub mod review;
pub mod serve;
pub mod sessions;
pub mod share;
pub mod still;
pub mod store;
pub mod sync;
pub mod thumbs;
pub mod timeline;
pub mod trips;
pub mod wipe;

pub use archive::{commit_archive, plan_archive};
pub use cancel::{request_stop, reset_stop, stopped};
pub use cards::{scan_card, session_window};
pub use config::Config;
pub use cut::cut_trip;
pub use dedup::{resolve as resolve_dupes, scan as scan_dupes};
pub use edit::open_in_editor;
pub use import::import_window;
pub use model::{
    ArchivePhase, ArchivePlan, ArchiveProgress, ArchiveResult, CardInfo, ClipHealth, ClipRef,
    CloudClip, CloudClips, Contributor, CutProgress, CutResult, DeletePreview, DeleteResult,
    DupCopy, DupGroup, DupLoc, DupProgress, DupReport, DupResolution, DupResolveResult,
    ImportProgress, ImportResult, Mark, MoveResult, Playlist, PullProgress, PullResult, PushPhase,
    PushProgress, PushResult, ReclaimPlan, ReclaimResult, RecopyResult, RestoreResult, ReviewClip,
    Session, Share, Sharee, StillResult, SyncActions, SyncBrief, SyncItem, SyncPhase, SyncPlan,
    SyncPlanFailure, SyncPlanTrip, SyncProgress, SyncResult, TimelineResult, Trip, TripShare,
    TripState, TripSync, WipePhase, WipeProgress,
};
pub use organize::{merge_trips, move_clips, rename_trip};
pub use proxy::{ensure_card_proxy, ensure_proxy};
pub use pull::{cloud_contributors, pull_person};
pub use push::push_trip;
pub use remove::{clear_discarded, delete_clips, delete_trip, delete_trip_preview};
pub use restore::restore;
pub use reveal::reveal_path;
pub use review::{card_playlist, review_playlist, save_marks, save_review_state};
pub use share::{
    add_share, known_sharees, list_shares, remove_share, search_sharees, sharing_available,
};
pub use still::grab_still;
pub use sync::{cloud_clips, plan_all, reconcile, reconcile_all, sync_status, trips_in_cloud};
pub use timeline::build_timeline;
pub use trips::list_trips;
pub use wipe::{commit_reclaim, plan_reclaim, recopy_from_card};
