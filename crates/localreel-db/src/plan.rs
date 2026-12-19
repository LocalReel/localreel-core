//! Coordinated migration plan.
//!
//! The runner in [`crate::migrations`] applies one stream. A host needs to
//! apply every owner stream in one explicit order through one writer. The
//! current server binaries disagree (`migrate`/`doctor` skip the plugin scope
//! while `serve` applies it); 18a does not change `localreel-server` or
//! `localreel-api`. Instead [`MigrationPlan`] is the shared definition used by
//! `localreel-host-manage` (and available to T19/T10 when the server entry
//! points are unified). Scope names and versions are supplied by the owners and
//! are never rewritten here.

use crate::db::Database;
use crate::error::{KernelError, Result};
use crate::migrations::{apply, Migration};

/// One owner stream: its logical owner, historical scope name and migrations.
#[derive(Debug, Clone, Copy)]
pub struct MigrationStream {
    /// Logical owner, e.g. `persistence.jobs`, `media.library`, `host.plugins`.
    pub owner: &'static str,
    /// Historical scope name recorded in `sys_migrations` (`kernel`, `media`, `plugin`).
    pub scope: &'static str,
    pub migrations: &'static [Migration],
}

/// Ordered migration plan. Order is significant and matches the old `serve`
/// order: kernel jobs -> media -> plugin.
#[derive(Debug, Clone, Copy)]
pub struct MigrationPlan {
    pub streams: &'static [MigrationStream],
}

impl MigrationPlan {
    pub const fn new(streams: &'static [MigrationStream]) -> Self {
        Self { streams }
    }

    /// Apply every stream in order on the single writer, or stop at the first
    /// failure without touching later scopes. Returns the observed version
    /// range per scope (before/after) for evidence and doctor-style reporting.
    pub fn apply(&self, db: &Database) -> Result<PlanReport> {
        let mut reports = Vec::with_capacity(self.streams.len());
        for stream in self.streams {
            let before = applied_version(db, stream.scope)?;
            apply(db, stream.scope, stream.migrations)?;
            let after = applied_version(db, stream.scope)?;
            reports.push(StreamReport {
                owner: stream.owner,
                scope: stream.scope,
                before,
                after,
            });
        }
        Ok(PlanReport { streams: reports })
    }
}

/// Convenience wrapper around [`MigrationPlan::apply`].
pub fn apply_plan(db: &Database, plan: &MigrationPlan) -> Result<PlanReport> {
    plan.apply(db)
}

/// What happened to one scope during a plan run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamReport {
    pub owner: &'static str,
    pub scope: &'static str,
    /// Highest applied version before the run (0 when the scope is new).
    pub before: i64,
    /// Highest applied version after the run.
    pub after: i64,
}

impl StreamReport {
    pub fn applied(&self) -> i64 {
        self.after - self.before
    }
}

/// Summary of a completed plan run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanReport {
    pub streams: Vec<StreamReport>,
}

impl PlanReport {
    /// Total number of migrations actually applied in this run.
    pub fn applied(&self) -> i64 {
        self.streams.iter().map(StreamReport::applied).sum()
    }
}

fn applied_version(db: &Database, scope: &str) -> Result<i64> {
    db.with_read(|connection| {
        let exists: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'sys_migrations'",
            [],
            |row| row.get(0),
        )?;
        if exists == 0 {
            return Ok(0);
        }
        let version: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM sys_migrations WHERE scope = ?1",
            [scope],
            |row| row.get(0),
        )?;
        Ok(version)
    })
}

impl From<MigrationPlanError> for KernelError {
    fn from(value: MigrationPlanError) -> Self {
        KernelError::Config(value.to_string())
    }
}

/// Small error used only when a plan itself is malformed (for example a
/// duplicate scope or a non-increasing version).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlanError(pub String);

impl std::fmt::Display for MigrationPlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MigrationPlanError {}

/// Static sanity check for a plan: scopes must be unique and each owner's
/// versions must be strictly increasing starting at 1. The runner itself still
/// enforces gaps at apply time.
pub fn validate_plan(plan: &MigrationPlan) -> Result<()> {
    let mut scopes = std::collections::BTreeSet::new();
    for stream in plan.streams {
        if !scopes.insert(stream.scope) {
            return Err(MigrationPlanError(format!(
                "duplicate migration scope '{}'",
                stream.scope
            ))
            .into());
        }
        for (expected, migration) in (1i64..).zip(stream.migrations.iter()) {
            if migration.version != expected {
                return Err(MigrationPlanError(format!(
                    "migration gap in scope '{}': expected {expected}, found {} ({})",
                    stream.scope, migration.version, migration.name
                ))
                .into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::Migration;
    use tempfile::tempdir;

    static STREAM_A: &[Migration] = &[Migration {
        version: 1,
        name: "a1",
        sql: "CREATE TABLE a_one (id INTEGER PRIMARY KEY);",
    }];
    static STREAM_B: &[Migration] = &[
        Migration {
            version: 1,
            name: "b1",
            sql: "CREATE TABLE b_one (id INTEGER PRIMARY KEY);",
        },
        Migration {
            version: 2,
            name: "b2",
            sql: "ALTER TABLE b_one ADD COLUMN note TEXT;",
        },
    ];
    static STREAMS: &[MigrationStream] = &[
        MigrationStream {
            owner: "owner.a",
            scope: "alpha",
            migrations: STREAM_A,
        },
        MigrationStream {
            owner: "owner.b",
            scope: "beta",
            migrations: STREAM_B,
        },
    ];

    #[test]
    fn plan_applies_in_order_and_is_idempotent() {
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("plan.db").to_str().unwrap(), 1).unwrap();
        let plan = MigrationPlan::new(STREAMS);
        validate_plan(&plan).unwrap();
        let first = plan.apply(&db).unwrap();
        assert_eq!(first.applied(), 3);
        assert_eq!(first.streams[0].after, 1);
        assert_eq!(first.streams[1].after, 2);
        let second = plan.apply(&db).unwrap();
        assert_eq!(second.applied(), 0);
        assert_eq!(second.streams[0].before, 1);
        assert_eq!(second.streams[1].before, 2);
        let rows: i64 = db
            .with_read(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM sys_migrations", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(rows, 3);
    }

    #[test]
    fn plan_stops_at_first_failing_scope() {
        static BAD: &[Migration] = &[Migration {
            version: 1,
            name: "bad",
            sql: "CREATE TABLE broken (id INTEGER PRIMARY KEY); SELECT * FROM missing_table;",
        }];
        static BAD_STREAMS: &[MigrationStream] = &[
            MigrationStream {
                owner: "owner.a",
                scope: "alpha",
                migrations: STREAM_A,
            },
            MigrationStream {
                owner: "owner.bad",
                scope: "bad",
                migrations: BAD,
            },
            MigrationStream {
                owner: "owner.c",
                scope: "gamma",
                migrations: STREAM_A,
            },
        ];
        let dir = tempdir().unwrap();
        let db = Database::open(dir.path().join("plan.db").to_str().unwrap(), 1).unwrap();
        assert!(MigrationPlan::new(BAD_STREAMS).apply(&db).is_err());
        // alpha ran; gamma never ran; the bad scope rolled back.
        assert_eq!(applied_version(&db, "alpha").unwrap(), 1);
        assert_eq!(applied_version(&db, "gamma").unwrap(), 0);
        assert_eq!(applied_version(&db, "bad").unwrap(), 0);
    }

    #[test]
    fn validate_rejects_gaps_and_duplicate_scopes() {
        static GAP: &[Migration] = &[Migration {
            version: 2,
            name: "gap",
            sql: "CREATE TABLE never (id INTEGER);",
        }];
        static GAP_STREAMS: &[MigrationStream] = &[MigrationStream {
            owner: "owner.gap",
            scope: "gap",
            migrations: GAP,
        }];
        assert!(validate_plan(&MigrationPlan::new(GAP_STREAMS)).is_err());
        static DUP_STREAMS: &[MigrationStream] = &[
            MigrationStream {
                owner: "a",
                scope: "same",
                migrations: STREAM_A,
            },
            MigrationStream {
                owner: "b",
                scope: "same",
                migrations: STREAM_A,
            },
        ];
        assert!(validate_plan(&MigrationPlan::new(DUP_STREAMS)).is_err());
    }
}
