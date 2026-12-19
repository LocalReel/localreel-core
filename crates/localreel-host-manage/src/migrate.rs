//! One coordinated migration plan for the single `localreel.db`.
//!
//! The infrastructure runner (`localreel_db::migrations::apply`) owns
//! `sys_migrations`; each owner supplies its own stream. Historical scope names
//! and versions are never changed:
//!
//! | order | scope    | owner                              | migrations                     |
//! |-------|----------|------------------------------------|--------------------------------|
//! | 1     | `kernel` | `persistence.jobs`                 | `localreel-jobs` 0001 (`sys_jobs`) |
//! | 2     | `media`  | `media.library` (frozen legacy scope) | `localreel-media-library` 0001..0012 (re-exported by `localreel_media::migrations`) |
//! | 3     | `plugin` | `host.plugins` (optional stores)   | `localreel-plugin` 0001..0010  |
//! | 4     | `media.processing` | `media.processing` (18c)  | `localreel-media-processing` 0001 (`media_variant_provenance`) |
//!
//! 18a kept the old `serve` order. After 18c the server's shared
//! `run_migrations` applies `kernel`+`media`+`media.processing`; `serve` also
//! applies `plugin`, while `migrate`/`doctor` still skip `plugin` (the
//! historical gap). `localreel-host-manage migrate` applies all four scopes.
//! T19/T10 unify the server entry points.
//!
//! 18b: the `media` scope (versions 1..12, names and SQL bytes unchanged) moved
//! to `localreel-media-library::legacy_media_scope`; `localreel_media::
//! migrations::list()` re-exports it, so this plan and the server keep the same
//! paths and the same 12 migrations. No version was added or renumbered.
//!
//! 18c appends the new owner scope `media.processing/1` after the historical
//! scopes (no old scope is extended or renumbered). It adds provenance for
//! `media_variants`; the `media.processing` owner writes it once and keeps
//! existing data intact.

use std::path::Path;
use std::sync::OnceLock;

use localreel_db::migrations::Migration;
use localreel_db::{Database, MigrationPlan, MigrationStream, PlanReport};

use crate::error::{HostError, Result};

/// Scope names whose version numbers are historical and must never be renamed.
pub const KERNEL_SCOPE: &str = "kernel";
pub const MEDIA_SCOPE: &str = "media";
pub const PLUGIN_SCOPE: &str = "plugin";
pub const PROCESSING_SCOPE: &str = "media.processing";

/// Interface differences left for T19/T10 (documented, not changed in 18a).
pub const INTERFACE_NOTES: &[&str] = &[
    "localreel-server `run_migrations` applies kernel+media+media.processing; `serve` applies plugin as well, while migrate/doctor still skip plugin",
    "localreel-host-manage `migrate` applies kernel+media+plugin+media.processing through localreel-db::MigrationPlan and records before/after versions",
    "T19/T10 unify the server entry points; 18a leaves localreel-server/localreel-api untouched",
    "historical scope names/versions are unchanged: kernel/1, media/1..12, plugin/1..10; 18c adds media.processing/1",
    "18b: media/1..12 moved to localreel-media-library (frozen legacy scope); localreel_media::migrations::list() re-exports it; no DDL added, existing databases re-apply 0",
    "18c: new media.processing/1 scope adds media_variant_provenance; historical kernel/plugin/media scopes and their versions are unchanged; server and host-manage both apply it",
];

fn job_migrations() -> &'static [Migration] {
    localreel_jobs::jobs::migrations()
}

fn media_migrations() -> &'static [Migration] {
    localreel_media::migrations::list()
}

fn plugin_migrations() -> &'static [Migration] {
    localreel_plugin::audit::migrations()
}

fn processing_migrations() -> &'static [Migration] {
    localreel_media_processing::migration_list()
}

fn streams() -> &'static [MigrationStream] {
    static STREAMS: OnceLock<Vec<MigrationStream>> = OnceLock::new();
    STREAMS
        .get_or_init(|| {
            vec![
                MigrationStream {
                    owner: "persistence.jobs",
                    scope: KERNEL_SCOPE,
                    migrations: job_migrations(),
                },
                MigrationStream {
                    owner: "media.library (frozen legacy media scope 1..12; 18b)",
                    scope: MEDIA_SCOPE,
                    migrations: media_migrations(),
                },
                MigrationStream {
                    owner: "host.plugins",
                    scope: PLUGIN_SCOPE,
                    migrations: plugin_migrations(),
                },
                MigrationStream {
                    owner: "media.processing (18c variant provenance)",
                    scope: PROCESSING_SCOPE,
                    migrations: processing_migrations(),
                },
            ]
        })
        .as_slice()
}

/// The unified plan, in old `serve` order.
pub fn plan() -> MigrationPlan {
    MigrationPlan::new(streams())
}

/// Static description for evidence / `migrate --dry-run`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MigrationScopeView {
    pub order: usize,
    pub scope: &'static str,
    pub owner: &'static str,
    pub versions: usize,
    pub latest_version: i64,
    pub last_name: &'static str,
}

pub fn describe() -> Vec<MigrationScopeView> {
    streams()
        .iter()
        .enumerate()
        .map(|(index, stream)| MigrationScopeView {
            order: index + 1,
            scope: stream.scope,
            owner: stream.owner,
            versions: stream.migrations.len(),
            latest_version: stream
                .migrations
                .last()
                .map(|migration| migration.version)
                .unwrap_or(0),
            last_name: stream
                .migrations
                .last()
                .map(|migration| migration.name)
                .unwrap_or(""),
        })
        .collect()
}

/// Apply the unified plan to a database, or open/create one at `path`.
pub fn apply(db: &Database) -> Result<PlanReport> {
    let plan = plan();
    localreel_db::plan::validate_plan(&plan)?;
    Ok(plan.apply(db)?)
}

/// Open (creating the parent directory if needed) and migrate a database.
pub fn open_and_apply(path: &Path) -> Result<(PlanReport, String)> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            HostError::InvalidInput(format!(
                "cannot create database directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let path_text = path.to_string_lossy().into_owned();
    let db = Database::open(&path_text, 2)?;
    let report = apply(&db)?;
    Ok((report, path_text))
}

/// Live migration status for one scope (static plan + applied version read from
/// `sys_migrations`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct MigrationStatusView {
    pub order: usize,
    pub scope: &'static str,
    pub owner: &'static str,
    pub versions: usize,
    pub latest_version: i64,
    pub last_name: &'static str,
    pub applied_version: i64,
    /// True when every migration of this scope is recorded as applied.
    pub applied: bool,
}

/// Read-only migration status for a database path (no writes, no creation).
///
/// The database is opened read-only; a missing file is reported as
/// `database_unavailable` instead of being created. The plan still comes from
/// [`describe`]; `applied_version` is `MAX(version)` per scope in
/// `sys_migrations` (0 when the table does not exist yet).
pub fn status(path: &Path) -> Result<Vec<MigrationStatusView>> {
    if !path.is_file() {
        return Err(HostError::DatabaseUnavailable(format!(
            "database {} does not exist; status is read-only and never creates it",
            path.display()
        )));
    }
    let path_text = path.to_string_lossy().into_owned();
    let db = Database::open_read_only(&path_text).map_err(|error| {
        HostError::DatabaseUnavailable(format!("cannot open {} read-only: {error}", path.display()))
    })?;
    let has_table = db.with_read(|connection| {
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'sys_migrations'",
            [],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    })?;
    let mut views = Vec::new();
    for (index, stream) in streams().iter().enumerate() {
        let applied_version = if has_table {
            db.with_read(|connection| {
                let version: i64 = connection.query_row(
                    "SELECT COALESCE(MAX(version), 0) FROM sys_migrations WHERE scope = ?1",
                    [stream.scope],
                    |row| row.get(0),
                )?;
                Ok(version)
            })?
        } else {
            0
        };
        let latest_version = stream
            .migrations
            .last()
            .map(|migration| migration.version)
            .unwrap_or(0);
        views.push(MigrationStatusView {
            order: index + 1,
            scope: stream.scope,
            owner: stream.owner,
            versions: stream.migrations.len(),
            latest_version,
            last_name: stream
                .migrations
                .last()
                .map(|migration| migration.name)
                .unwrap_or(""),
            applied_version,
            applied: applied_version >= latest_version,
        });
    }
    Ok(views)
}
