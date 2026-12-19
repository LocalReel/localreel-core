//! `scan_runs` / `scan_issues`: the scanner's own tables and only SQL the
//! scanner crate is allowed to run against the database.
//!
//! SQL is moved verbatim from the legacy `localreel-media/src/scan.rs`:
//! `INSERT INTO scan_runs`, `INSERT INTO scan_issues` and `UPDATE scan_runs`.
//! Reads (`list_runs`/`list_issues`) keep the legacy ordering and limit clamp.
//! The scanner never reads or writes `media`, `media_fts`, `media_state`,
//! `media_variants` or `media_tracks`.

use localreel_db::Database;
use localreel_foundation::error::Result;
use localreel_foundation::time::now_secs;
use localreel_media_contract::v1::{ScanIssue, ScanRun, Source};
use rusqlite::params;

/// Counters recorded on a `scan_runs` row. Same fields as the legacy scanner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCounts {
    pub discovered: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: usize,
}

/// Start/finish/list access to the scanner's history tables.
#[derive(Clone)]
pub struct ScanStore {
    db: Database,
}

impl ScanStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// Insert a `running` run row and return its id.
    pub fn start_run(&self, source: &Source) -> Result<i64> {
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO scan_runs (source_id, source_uri, started_at, status)
                 VALUES (?1, ?2, ?3, 'running')",
                params![source.id, source.uri, now_secs()],
            )?;
            Ok(connection.last_insert_rowid())
        })
    }

    /// Write the issue rows and finalize the run in one transaction.
    pub fn finish_run(
        &self,
        run_id: i64,
        status: &str,
        counts: ScanCounts,
        issues: &[(String, String)],
    ) -> Result<()> {
        self.db.with_write(|connection| {
            let transaction = connection.transaction()?;
            for (path, message) in issues {
                transaction.execute(
                    "INSERT INTO scan_issues (run_id, source_id, path, message, created_at)
                     VALUES (?1, COALESCE((SELECT source_id FROM scan_runs WHERE id = ?1), 0), ?2, ?3, ?4)",
                    params![run_id, path, message, now_secs()],
                )?;
            }
            transaction.execute(
                "UPDATE scan_runs SET
                     finished_at = ?1, status = ?2, discovered = ?3, added = ?4,
                     updated = ?5, unchanged = ?6, removed = ?7, failed = ?8
                 WHERE id = ?9",
                params![
                    now_secs(),
                    status,
                    counts.discovered as i64,
                    counts.added as i64,
                    counts.updated as i64,
                    counts.unchanged as i64,
                    counts.removed as i64,
                    counts.failed as i64,
                    run_id
                ],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }

    /// Recent runs, newest first.
    pub fn list_runs(&self, limit: i64) -> Result<Vec<ScanRun>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, source_id, source_uri, started_at, finished_at, status,
                        discovered, added, updated, unchanged, removed, failed
                 FROM scan_runs
                 ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit.clamp(1, 200)], |row| {
                Ok(ScanRun {
                    id: row.get(0)?,
                    source_id: row.get(1)?,
                    source_uri: row.get(2)?,
                    started_at: row.get(3)?,
                    finished_at: row.get(4)?,
                    status: row.get(5)?,
                    discovered: row.get(6)?,
                    added: row.get(7)?,
                    updated: row.get(8)?,
                    unchanged: row.get(9)?,
                    removed: row.get(10)?,
                    failed: row.get(11)?,
                })
            })?;
            let mut runs = Vec::new();
            for row in rows {
                runs.push(row?);
            }
            Ok(runs)
        })
    }

    /// Recent issues, newest first.
    pub fn list_issues(&self, limit: i64) -> Result<Vec<ScanIssue>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, run_id, source_id, path, message, created_at
                 FROM scan_issues ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit.clamp(1, 200)], |row| {
                Ok(ScanIssue {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    source_id: row.get(2)?,
                    path: row.get(3)?,
                    message: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })?;
            let mut issues = Vec::new();
            for row in rows {
                issues.push(row?);
            }
            Ok(issues)
        })
    }
}
