//! Persistent job infrastructure for LocalReel.
//!
//! This crate is the in-process candidate for `persistence.jobs@1.0.0`: the
//! [`jobs::JobQueue`], worker, registry, capacity and `sys_jobs` table. The
//! migration keeps the historical scope `kernel` and version 1 so existing
//! databases are never re-run. `localreel-kernel` re-exports [`jobs`] under its
//! old path.
//!
//! The old `crate::error` / `crate::events` / `crate::time` / `crate::db` /
//! `crate::migrations` paths used by the moved module resolve through these
//! re-exports; the types themselves stay defined in `localreel-foundation` and
//! `localreel-db`.

pub use localreel_db::{db, migrations};
pub use localreel_foundation::{error, events, time};

pub mod jobs;

pub use jobs::{
    migrations, Admission, JobCapacity, JobContext, JobHandler, JobOutcome, JobQueue, JobRecord,
    JobRegistry, JobWorker, WAITING_FOR_SLOT,
};
