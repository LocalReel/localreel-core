//! SQLite persistence infrastructure for LocalReel.
//!
//! This crate is the in-process candidate for `persistence.database@1.0.0`:
//! it owns the single-writer [`db::Database`] driver, the [`migrations`] runner
//! and the `sys_migrations` ledger. `localreel-kernel` re-exports `db` and
//! `migrations` under their old paths, so existing code keeps compiling and the
//! on-disk database (`localreel.db`, schema, scope names and versions) is
//! unchanged.
//!
//! The old `KernelError`/`Result`/`now_secs` types stay authoritative in
//! `localreel-foundation`; this crate re-exports them under the old `crate::`
//! paths used by the moved modules.

pub use localreel_foundation::{error, time};

pub mod db;
pub mod migrations;
pub mod ownership;
pub mod plan;

pub use db::Database;
pub use migrations::{apply, Migration};
pub use plan::{apply_plan, MigrationPlan, MigrationStream, PlanReport};
