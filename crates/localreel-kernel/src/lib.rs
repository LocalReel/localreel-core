//! Generic capabilities used by LocalReel.
//!
//! The kernel deliberately does not know what a video, source or thumbnail is.
//! It provides configuration, paths, autostart and typed media operations
//! (ffmpeg/ffprobe); the `localreel-media` crate owns the domain.
//!
//! Since T18/18a the persistence and storage infrastructure lives in separate
//! in-process candidate crates (`localreel-foundation`, `localreel-db`,
//! `localreel-jobs`, `localreel-storage-local`). The old module paths and types
//! are re-exported here unchanged, so existing callers continue to compile and
//! the database file, schema, scope names and data stay exactly as they were:
//!
//! * [`error`], [`events`], [`time`] -> `localreel-foundation`
//! * [`db`], [`migrations`] -> `localreel-db`
//! * [`jobs`] -> `localreel-jobs`
//! * [`storage`] -> `localreel-storage-local`

pub mod autostart;
pub mod config;
pub mod media_ops;
pub mod paths;

pub use localreel_db::{db, migrations};
pub use localreel_foundation::{error, events, time};
pub use localreel_jobs::jobs;
pub use localreel_storage_local::storage;

/// Kernel crate version, exposed for `/api/v1/health`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
