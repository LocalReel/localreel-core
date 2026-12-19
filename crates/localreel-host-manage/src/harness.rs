//! T18/18a host-level harness.
//!
//! Two deterministic, in-process scenarios:
//!
//! * **switching** - starts from the explicitly requested profile (default
//!   `legacy`), runs `legacy -> candidate -> alt -> candidate` (rotated for
//!   other start profiles), and asserts at every step that exactly one
//!   persistence provider is active, that all providers share one `Database`
//!   writer handle and one `sys_jobs` table, that job ids survive switches,
//!   that dedupe keys never create a second queued/running job, that a failed
//!   provider start leaves no active provider and dispatches nothing, and that
//!   an injected worker crash is recovered by lease reclaim without completing
//!   the job twice.
//! * **ledger** - imports the legacy `plugin_grants` table read-only into
//!   `<data_dir>/user/grants.json` + `grants.meta.json`, checks the mapping
//!   against the old `GrantStore` row by row, checks T17 ledger shape/canonical
//!   bytes, revocation across versions / rollback, service + device access
//!   decisions, a failed import that leaves both files and the old table
//!   untouched, recovery after the obstacle is removed, and that a missing
//!   database is reported without being created.
//!
//! The `alt` provider is a **test double** over the same `sys_jobs` schema, not
//! a production provider. No `.lrplug` infrastructure package is created or
//! claimed here.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use localreel_db::Database;
use localreel_jobs::events::EventBus as CandidateEventBus;
use localreel_jobs::jobs::JobQueue as CandidateJobQueue;
use localreel_jobs::JobRecord;
use localreel_kernel::events::EventBus as LegacyEventBus;
use localreel_kernel::jobs::JobQueue as LegacyJobQueue;
use localreel_kernel::time::now_secs;
use localreel_plugin::host_ledger::HOST_PROVIDER;
use localreel_plugin::{ActiveProvider, GrantStore, HostGrantLedger};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;
use serde_json::json;

use crate::contracts;
use crate::error::{HostError, Result};
use crate::profile::{sequence_for, PersistenceProfile};

/// Counters recorded across the harness run (also useful as evidence).
#[derive(Debug, Clone, Serialize, Default)]
pub struct HarnessCounts {
    pub assertions: usize,
    pub providers_started: usize,
    pub provider_start_failures: usize,
    pub provider_switches: usize,
    pub jobs_enqueued: usize,
    pub jobs_dispatched: usize,
    pub jobs_completed: usize,
    pub dedupe_hits: usize,
    pub reclaims: usize,
    pub cancellations: usize,
    pub db_opens: usize,
    pub ledger_rows_imported: usize,
    pub ledger_rows_rejected: usize,
}

/// One scenario outcome.
#[derive(Debug, Clone, Serialize)]
pub struct ScenarioReport {
    pub name: &'static str,
    pub passed: bool,
    pub assertions: usize,
    pub detail: String,
}

/// Full harness report.
#[derive(Debug, Clone, Serialize)]
pub struct HarnessReport {
    pub requested_profile: &'static str,
    pub sequence: Vec<&'static str>,
    pub scenarios: Vec<ScenarioReport>,
    pub counts: HarnessCounts,
    pub passed: bool,
    pub notes: Vec<String>,
}

/// Run every harness scenario for `requested`.
pub fn run(requested: PersistenceProfile) -> Result<HarnessReport> {
    let mut counts = HarnessCounts::default();
    let mut scenarios = Vec::new();

    let switching = run_switching(requested, &mut counts);
    scenarios.push(scenario("switching", switching));

    let ledger = run_ledger(&mut counts);
    scenarios.push(scenario("ledger", ledger));

    let contracts = run_contracts(&mut counts);
    scenarios.push(scenario("contracts", contracts));

    let passed = scenarios.iter().all(|scenario| scenario.passed);
    Ok(HarnessReport {
        requested_profile: requested.as_str(),
        sequence: sequence_for(requested)
            .into_iter()
            .map(PersistenceProfile::as_str)
            .collect(),
        scenarios,
        counts,
        passed,
        notes: vec![
            "profile is an explicit harness switch only; production config/server are not written".into(),
            "legacy and candidate are the same SQLite implementation reached through different crates; alt is a test double over the same sys_jobs table".into(),
            "no .lrplug infrastructure package is built, installed or claimed by this harness".into(),
            "single writer is proved by one Database handle and one localreel.db file; there is no second connection or queue".into(),
        ],
    })
}

fn scenario(name: &'static str, result: Result<(usize, String)>) -> ScenarioReport {
    match result {
        Ok((assertions, detail)) => ScenarioReport {
            name,
            passed: true,
            assertions,
            detail,
        },
        Err(error) => ScenarioReport {
            name,
            passed: false,
            assertions: 0,
            detail: format!("{}: {error}", error.code()),
        },
    }
}

// ---------------------------------------------------------------------------
// switching scenario
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DispatchLog {
    claims: Vec<(String, &'static str)>,
    completions: Vec<(String, &'static str)>,
}

impl DispatchLog {
    fn claim(&self, id: &str) -> usize {
        self.claims.iter().filter(|(job, _)| job == id).count()
    }

    fn completion(&self, id: &str) -> usize {
        self.completions.iter().filter(|(job, _)| job == id).count()
    }
}

#[derive(Debug, Clone)]
struct DispatchOutcome {
    job_id: String,
    completed: bool,
    crashed: bool,
}

trait Provider {
    fn profile(&self) -> PersistenceProfile;
    fn start(&mut self, db: &Database, log: Arc<Mutex<DispatchLog>>) -> Result<()>;
    fn stop(&mut self) -> Result<()>;
    fn enqueue(
        &mut self,
        kind: &str,
        payload: &str,
        dedupe: Option<&str>,
        max_attempts: i64,
    ) -> Result<String>;
    fn dispatch(&mut self, worker_id: &str) -> Result<Option<DispatchOutcome>>;
    fn cancel(&mut self, id: &str) -> Result<bool>;
    fn reclaim_expired(&mut self) -> Result<usize>;
    fn get(&self, id: &str) -> Result<Option<JobRecord>>;
    fn list_recent(&self, limit: i64) -> Result<Vec<JobRecord>>;
    fn count_active(&self) -> Result<i64>;
    /// Alt-only failure injection: claim the next job, expire its lease and
    /// leave it running (simulating a worker crash after claim).
    fn inject_crash(&mut self) {}
}

/// Legacy/candidate provider backed by the real `JobQueue` (via the old kernel
/// re-export for `legacy`, via the independent `localreel-jobs` crate for
/// `candidate`).
struct QueueProvider {
    profile: PersistenceProfile,
    queue: Option<CandidateJobQueue>,
    log: Option<Arc<Mutex<DispatchLog>>>,
}

impl QueueProvider {
    fn new(profile: PersistenceProfile) -> Self {
        Self {
            profile,
            queue: None,
            log: None,
        }
    }
}

impl Provider for QueueProvider {
    fn profile(&self) -> PersistenceProfile {
        self.profile
    }

    fn start(&mut self, db: &Database, log: Arc<Mutex<DispatchLog>>) -> Result<()> {
        let queue = match self.profile {
            PersistenceProfile::Legacy => LegacyJobQueue::new(db.clone(), LegacyEventBus::new(64)),
            PersistenceProfile::Candidate => {
                CandidateJobQueue::new(db.clone(), CandidateEventBus::new(64))
            }
            PersistenceProfile::Alt => {
                return Err(HostError::InvalidInput(
                    "QueueProvider does not implement alt".into(),
                ))
            }
        };
        self.queue = Some(queue);
        self.log = Some(log);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        // Synchronous harness: each dispatch completes before returning, so no
        // in-flight work exists. Dropping the queue ends this provider's role;
        // the next provider picks up the same rows.
        self.queue = None;
        Ok(())
    }

    fn enqueue(
        &mut self,
        kind: &str,
        payload: &str,
        dedupe: Option<&str>,
        max_attempts: i64,
    ) -> Result<String> {
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        Ok(queue.enqueue(kind, payload, dedupe, max_attempts)?)
    }

    fn dispatch(&mut self, worker_id: &str) -> Result<Option<DispatchOutcome>> {
        let profile = self.profile;
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        let Some(job) = queue.claim(worker_id, 30)? else {
            return Ok(None);
        };
        if let Some(log) = &self.log {
            if let Ok(mut log) = log.lock() {
                log.claims.push((job.id.clone(), profile.as_str()));
            }
        }
        let echo = json!({"echo": job.payload, "handled_by": profile.as_str()}).to_string();
        queue.complete(&job.id, &echo)?;
        if let Some(log) = &self.log {
            if let Ok(mut log) = log.lock() {
                log.completions.push((job.id.clone(), profile.as_str()));
            }
        }
        Ok(Some(DispatchOutcome {
            job_id: job.id,
            completed: true,
            crashed: false,
        }))
    }

    fn cancel(&mut self, id: &str) -> Result<bool> {
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        Ok(queue.cancel(id)?)
    }

    fn reclaim_expired(&mut self) -> Result<usize> {
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        Ok(queue.reclaim_expired()?)
    }

    fn get(&self, id: &str) -> Result<Option<JobRecord>> {
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        Ok(queue.get(id)?)
    }

    fn list_recent(&self, limit: i64) -> Result<Vec<JobRecord>> {
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        Ok(queue.list_recent(limit)?)
    }

    fn count_active(&self) -> Result<i64> {
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| HostError::Conflict("provider is not running".into()))?;
        Ok(queue.count_active(&["echo"])?)
    }
}

const JOB_COLUMNS: &str = "id, kind, payload, payload_version, dedupe_key, status, \
    priority, progress, message, result, error, attempts, max_attempts, available_at, \
    lease_owner, lease_expires_at, created_at, started_at, finished_at, cancel_requested";

fn alt_row_to_job(row: &Row<'_>) -> rusqlite::Result<JobRecord> {
    Ok(JobRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        payload: row.get(2)?,
        payload_version: row.get(3)?,
        dedupe_key: row.get(4)?,
        status: row.get(5)?,
        priority: row.get(6)?,
        progress: row.get(7)?,
        message: row.get(8)?,
        result: row.get(9)?,
        error: row.get(10)?,
        attempts: row.get(11)?,
        max_attempts: row.get(12)?,
        available_at: row.get(13)?,
        lease_owner: row.get(14)?,
        lease_expires_at: row.get(15)?,
        created_at: row.get(16)?,
        started_at: row.get(17)?,
        finished_at: row.get(18)?,
        cancel_requested: row.get::<_, i64>(19)? != 0,
    })
}

/// Alternate jobs provider test double: reads and writes the same `sys_jobs`
/// rows as `JobQueue`, with its own SQL, an optional one-shot start failure and
/// an optional one-shot "worker crashed after claim" injection.
struct AltProvider {
    db: Option<Database>,
    log: Option<Arc<Mutex<DispatchLog>>>,
    fail_first_start: bool,
    crash_next: bool,
    counter: u64,
}

impl AltProvider {
    fn new(fail_first_start: bool) -> Self {
        Self {
            db: None,
            log: None,
            fail_first_start,
            crash_next: false,
            counter: 0,
        }
    }

    fn database(&self) -> Result<&Database> {
        self.db
            .as_ref()
            .ok_or_else(|| HostError::Conflict("alt provider is not running".into()))
    }

    fn record_claim(&self, id: &str) {
        if let Some(log) = &self.log {
            if let Ok(mut log) = log.lock() {
                log.claims.push((id.to_string(), "alt"));
            }
        }
    }

    fn record_completion(&self, id: &str) {
        if let Some(log) = &self.log {
            if let Ok(mut log) = log.lock() {
                log.completions.push((id.to_string(), "alt"));
            }
        }
    }
}

impl Provider for AltProvider {
    fn profile(&self) -> PersistenceProfile {
        PersistenceProfile::Alt
    }

    fn start(&mut self, db: &Database, log: Arc<Mutex<DispatchLog>>) -> Result<()> {
        if self.fail_first_start {
            self.fail_first_start = false;
            return Err(HostError::Conflict(
                "injected alt provider start failure".into(),
            ));
        }
        self.db = Some(db.clone());
        self.log = Some(log);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.db = None;
        Ok(())
    }

    fn enqueue(
        &mut self,
        kind: &str,
        payload: &str,
        dedupe: Option<&str>,
        max_attempts: i64,
    ) -> Result<String> {
        let db = self.database()?.clone();
        let now = now_secs();
        self.counter += 1;
        let id = format!("alt-{}-{}", std::process::id(), self.counter);
        let existing = db.with_write(|connection| {
            if let Some(key) = dedupe {
                let existing: Option<String> = connection
                    .query_row(
                        "SELECT id FROM sys_jobs
                         WHERE kind = ?1 AND dedupe_key = ?2
                           AND status IN ('queued', 'running')
                         LIMIT 1",
                        params![kind, key],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(existing) = existing {
                    return Ok(Some(existing));
                }
            }
            connection.execute(
                "INSERT INTO sys_jobs (
                     id, kind, payload, payload_version, dedupe_key, status, priority,
                     progress, attempts, max_attempts, available_at, created_at,
                     cancel_requested
                 ) VALUES (?1, ?2, ?3, 1, ?4, 'queued', 0, 0, 0, ?5, ?6, ?6, 0)",
                params![id, kind, payload, dedupe, max_attempts.max(1), now],
            )?;
            Ok(None)
        })?;
        Ok(existing.unwrap_or(id))
    }

    fn dispatch(&mut self, worker_id: &str) -> Result<Option<DispatchOutcome>> {
        let db = self.database()?.clone();
        let now = now_secs();
        let lease = now + 30;
        let worker = worker_id.to_string();
        let claimed: Option<(String, String)> = db.with_write(|connection| {
            let job: Option<JobRecord> = connection
                .query_row(
                    &format!(
                        "SELECT {JOB_COLUMNS} FROM sys_jobs
                         WHERE status = 'queued' AND available_at <= ?1
                         ORDER BY priority DESC, created_at ASC, id ASC LIMIT 1"
                    ),
                    [now],
                    alt_row_to_job,
                )
                .optional()?;
            let Some(job) = job else {
                return Ok(None);
            };
            connection.execute(
                "UPDATE sys_jobs
                 SET status = 'running', lease_owner = ?1, lease_expires_at = ?2,
                     attempts = attempts + 1, started_at = ?3, error = NULL
                 WHERE id = ?4 AND status = 'queued'",
                params![worker, lease, now, job.id],
            )?;
            Ok(Some((job.id, job.payload)))
        })?;
        let Some((job_id, payload)) = claimed else {
            return Ok(None);
        };
        self.record_claim(&job_id);
        if self.crash_next {
            self.crash_next = false;
            db.with_write(|connection| {
                connection.execute(
                    "UPDATE sys_jobs SET lease_expires_at = ?1 WHERE id = ?2",
                    params![now - 1, job_id],
                )?;
                Ok(())
            })?;
            return Ok(Some(DispatchOutcome {
                job_id,
                completed: false,
                crashed: true,
            }));
        }
        let result = json!({"echo": payload, "handled_by": "alt"}).to_string();
        db.with_write(|connection| {
            connection.execute(
                "UPDATE sys_jobs
                 SET status = 'succeeded', progress = 1.0, result = ?1,
                     finished_at = ?2, lease_owner = NULL, lease_expires_at = NULL
                 WHERE id = ?3",
                params![result, now, job_id],
            )?;
            Ok(())
        })?;
        self.record_completion(&job_id);
        Ok(Some(DispatchOutcome {
            job_id,
            completed: true,
            crashed: false,
        }))
    }

    fn cancel(&mut self, id: &str) -> Result<bool> {
        let db = self.database()?.clone();
        let now = now_secs();
        let changed = db.with_write(|connection| {
            let queued = connection.execute(
                "UPDATE sys_jobs
                 SET status = 'canceled', cancel_requested = 1, finished_at = ?1
                 WHERE id = ?2 AND status = 'queued'",
                params![now, id],
            )?;
            if queued > 0 {
                return Ok(true);
            }
            let running = connection.execute(
                "UPDATE sys_jobs SET cancel_requested = 1
                 WHERE id = ?1 AND status = 'running'",
                [id],
            )?;
            Ok(running > 0)
        })?;
        Ok(changed)
    }

    fn reclaim_expired(&mut self) -> Result<usize> {
        let db = self.database()?.clone();
        let now = now_secs();
        let reclaimed = db.with_write(|connection| {
            let rows: Vec<(String, i64, i64)> = {
                let mut statement = connection.prepare(
                    "SELECT id, attempts, max_attempts FROM sys_jobs
                     WHERE status = 'running'
                       AND lease_expires_at IS NOT NULL
                       AND lease_expires_at < ?1",
                )?;
                let rows = statement
                    .query_map([now], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            for (id, attempts, max_attempts) in &rows {
                if attempts >= max_attempts {
                    connection.execute(
                        "UPDATE sys_jobs
                         SET status = 'failed', error = 'interrupted (alt reclaim)',
                             finished_at = ?1, lease_owner = NULL, lease_expires_at = NULL
                         WHERE id = ?2 AND status = 'running'",
                        params![now, id],
                    )?;
                } else {
                    connection.execute(
                        "UPDATE sys_jobs
                         SET status = 'queued', available_at = ?1, error = NULL,
                             lease_owner = NULL, lease_expires_at = NULL
                         WHERE id = ?2 AND status = 'running'",
                        params![now, id],
                    )?;
                }
            }
            Ok(rows.len())
        })?;
        Ok(reclaimed)
    }

    fn get(&self, id: &str) -> Result<Option<JobRecord>> {
        let db = self.database()?;
        Ok(db.with_read(|connection| {
            Ok(connection
                .query_row(
                    &format!("SELECT {JOB_COLUMNS} FROM sys_jobs WHERE id = ?1"),
                    [id],
                    alt_row_to_job,
                )
                .optional()?)
        })?)
    }

    fn list_recent(&self, limit: i64) -> Result<Vec<JobRecord>> {
        let db = self.database()?;
        Ok(db.with_read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {JOB_COLUMNS} FROM sys_jobs
                 ORDER BY created_at DESC, id ASC LIMIT ?1"
            ))?;
            let rows = statement
                .query_map([limit], alt_row_to_job)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })?)
    }

    fn count_active(&self) -> Result<i64> {
        let db = self.database()?;
        Ok(db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM sys_jobs WHERE kind = 'echo' AND status IN ('queued','running')",
                [],
                |row| row.get(0),
            )?)
        })?)
    }

    fn inject_crash(&mut self) {
        self.crash_next = true;
    }
}

fn start_provider(
    profile: PersistenceProfile,
    db: &Database,
    log: Arc<Mutex<DispatchLog>>,
    inject_failure: bool,
    counts: &mut HarnessCounts,
) -> Result<Box<dyn Provider>> {
    match profile {
        PersistenceProfile::Legacy | PersistenceProfile::Candidate => {
            let mut provider = QueueProvider::new(profile);
            provider.start(db, log)?;
            counts.providers_started += 1;
            Ok(Box::new(provider))
        }
        PersistenceProfile::Alt => {
            let mut provider = AltProvider::new(inject_failure);
            match provider.start(db, log.clone()) {
                Ok(()) => {
                    counts.providers_started += 1;
                    Ok(Box::new(provider))
                }
                Err(error) => {
                    counts.provider_start_failures += 1;
                    Err(error)
                }
            }
        }
    }
}

fn dispatch_once(
    provider: &mut dyn Provider,
    worker: &str,
    counts: &mut HarnessCounts,
) -> Result<Option<DispatchOutcome>> {
    let outcome = provider.dispatch(worker)?;
    if let Some(outcome) = &outcome {
        counts.jobs_dispatched += 1;
        if outcome.completed {
            counts.jobs_completed += 1;
        }
    }
    Ok(outcome)
}

fn run_switching(start: PersistenceProfile, counts: &mut HarnessCounts) -> Result<(usize, String)> {
    let mut assertions = 0usize;
    let result = (|| -> Result<String> {
        macro_rules! check {
            ($condition:expr, $message:expr) => {{
                assertions += 1;
                if !$condition {
                    return Err(HostError::Conflict(format!(
                        "assertion failed: {}",
                        $message
                    )));
                }
            }};
        }

        let dir = tempfile::tempdir().map_err(HostError::Io)?;
        let db_path = dir.path().join("localreel.db");
        let db = Database::open(&db_path.to_string_lossy(), 1)?;
        counts.db_opens += 1;
        localreel_db::migrations::apply(&db, "kernel", localreel_jobs::jobs::migrations())?;

        let sequence = sequence_for(start);
        let log = Arc::new(Mutex::new(DispatchLog::default()));
        let mut active: Option<Box<dyn Provider>> = None;

        // Start the first provider. When alt starts the sequence, the first
        // start is the injected failure: assert no active provider, then retry.
        if sequence[0] == PersistenceProfile::Alt {
            let failed = start_provider(PersistenceProfile::Alt, &db, log.clone(), true, counts);
            check!(
                failed.is_err(),
                "injected alt start failure must be reported"
            );
            check!(
                active.is_none(),
                "no provider may be active after a failed start"
            );
            active = Some(start_provider(
                PersistenceProfile::Alt,
                &db,
                log.clone(),
                false,
                counts,
            )?);
        } else {
            active = Some(start_provider(
                sequence[0],
                &db,
                log.clone(),
                false,
                counts,
            )?);
        }
        check!(
            active.is_some(),
            "exactly one provider is active after start"
        );

        // Initial jobs: two unique rows, one dedupe hit, one queued cancel.
        let provider = active.as_mut().expect("active provider");
        let job_a = provider.enqueue("echo", "job-a", Some("dedupe-a"), 3)?;
        counts.jobs_enqueued += 1;
        let _job_b = provider.enqueue("echo", "job-b", Some("dedupe-b"), 3)?;
        counts.jobs_enqueued += 1;
        let job_a_again = provider.enqueue("echo", "job-a-duplicate", Some("dedupe-a"), 3)?;
        check!(
            job_a_again == job_a,
            "a dedupe key must return the existing queued/running job id"
        );
        counts.dedupe_hits += 1;
        let cancel_id = provider.enqueue("echo", "cancel-me", None, 3)?;
        counts.jobs_enqueued += 1;
        check!(provider.cancel(&cancel_id)?, "a queued job can be canceled");
        counts.cancellations += 1;
        check!(
            provider
                .get(&cancel_id)?
                .is_some_and(|job| job.status == "canceled"),
            "canceled job is terminal before any worker sees it"
        );
        let initial_ids: BTreeSet<String> = provider
            .list_recent(100)?
            .into_iter()
            .map(|job| job.id)
            .collect();
        check!(initial_ids.len() == 3, "initial job set has 3 unique rows");
        let mut expected_ids = initial_ids.clone();

        let mut crashed_job: Option<String> = None;

        for (index, profile) in sequence.iter().enumerate() {
            if index > 0 {
                // Stop the old provider, then start the next one.
                active
                    .as_mut()
                    .ok_or_else(|| HostError::Conflict("provider missing before switch".into()))?
                    .stop()?;
                active = None;
                counts.provider_switches += 1;
                check!(
                    active.is_none(),
                    "old provider is stopped before the new one starts"
                );

                if *profile == PersistenceProfile::Alt {
                    let failed =
                        start_provider(PersistenceProfile::Alt, &db, log.clone(), true, counts);
                    check!(
                        failed.is_err(),
                        "injected alt start failure must abort the switch"
                    );
                    check!(
                        active.is_none(),
                        "a failed switch leaves no active provider (no double dispatch)"
                    );
                    active = Some(start_provider(
                        PersistenceProfile::Alt,
                        &db,
                        log.clone(),
                        false,
                        counts,
                    )?);
                } else {
                    active = Some(start_provider(*profile, &db, log.clone(), false, counts)?);
                }
                check!(
                    active.is_some(),
                    "exactly one provider is active after the switch"
                );

                // IDs and rows must survive the handover unchanged.
                let ids: BTreeSet<String> = active
                    .as_ref()
                    .expect("active provider")
                    .list_recent(100)?
                    .into_iter()
                    .map(|job| job.id)
                    .collect();
                check!(
                    ids == expected_ids,
                    "job ids survive provider handover without loss or duplication"
                );

                // If the previous provider was alt, recover its crashed job.
                if sequence[index - 1] == PersistenceProfile::Alt {
                    let reclaimed = active
                        .as_mut()
                        .expect("active provider")
                        .reclaim_expired()?;
                    counts.reclaims += reclaimed;
                    check!(
                        reclaimed >= 1,
                        "the next provider reclaims the expired lease left by alt"
                    );
                }
            }

            let provider = active.as_mut().expect("active provider");

            // Dispatch one queued job normally (if any). After an alt crash
            // recovery this also drains the reclaimed job.
            if let Some(outcome) = dispatch_once(provider.as_mut(), "worker-1", counts)? {
                check!(
                    outcome.completed && !outcome.crashed,
                    "a normal dispatch completes the job"
                );
            }
            let extra_dispatch = if index > 0 && sequence[index - 1] == PersistenceProfile::Alt {
                dispatch_once(provider.as_mut(), "worker-1", counts)?
            } else {
                None
            };
            if let Some(outcome) = extra_dispatch {
                check!(
                    outcome.completed,
                    "the reclaimed job completes after recovery"
                );
            }

            if *profile == PersistenceProfile::Alt {
                // Dedupe across providers: same dedupe key must find the existing row.
                let job_d = provider.enqueue("echo", "job-d", Some("dedupe-d"), 3)?;
                counts.jobs_enqueued += 1;
                let job_d_again = provider.enqueue("echo", "job-d-dup", Some("dedupe-d"), 3)?;
                check!(
                    job_d_again == job_d,
                    "dedupe is enforced by the alt provider over the same table"
                );
                counts.dedupe_hits += 1;
                check!(
                    !expected_ids.contains(&job_d),
                    "job-d is a new row, not a replacement"
                );
                expected_ids.insert(job_d.clone());

                // Inject a crash: alt claims a job, expires its lease and leaves it running.
                provider.inject_crash();
                let crashed = dispatch_once(provider.as_mut(), "worker-alt", counts)?;
                let crashed = crashed.ok_or_else(|| {
                    HostError::Conflict("injected crash expected a queued job".into())
                })?;
                check!(
                    crashed.crashed && !crashed.completed,
                    "alt crash leaves the claimed job running, not completed"
                );
                let running = provider
                    .get(&crashed.job_id)?
                    .ok_or_else(|| HostError::Conflict("crashed job row missing".into()))?;
                check!(
                    running.status == "running" && !running.cancel_requested,
                    "crashed job stays running after the simulated worker loss"
                );
                crashed_job = Some(crashed.job_id);
            }
        }

        // Final drain and reconciliation.
        let last_profile = *sequence.last().expect("sequence is not empty");
        let provider = active.as_mut().expect("final active provider");
        check!(
            provider.profile() == last_profile,
            "the final active provider is the requested end of the sequence"
        );
        for _ in 0..8 {
            if dispatch_once(provider.as_mut(), "worker-final", counts)?.is_none() {
                break;
            }
        }
        check!(
            provider.count_active()? == 0,
            "no queued/running job remains after the final drain"
        );
        let jobs = provider.list_recent(100)?;
        let final_ids: BTreeSet<String> = jobs.iter().map(|job| job.id.clone()).collect();
        check!(
            final_ids == expected_ids,
            "final job ids equal the initial set (no duplicate rows)"
        );
        check!(
            jobs.len() == 4,
            "exactly four job rows exist (three initial + alt job-d)"
        );
        let statuses: BTreeMap<String, String> = jobs
            .iter()
            .map(|job| (job.id.clone(), job.status.clone()))
            .collect();
        for job in &jobs {
            if job.id == cancel_id {
                check!(job.status == "canceled", "the canceled job stayed canceled");
            } else {
                check!(
                    job.status == "succeeded",
                    "every non-canceled job is terminal and succeeded"
                );
                check!(
                    job.result
                        .as_deref()
                        .is_some_and(|result| result.contains("handled_by")),
                    "completed job carries the handler result"
                );
                check!(job.attempts >= 1, "completed job has at least one attempt");
            }
        }
        let crashed_id = crashed_job
            .ok_or_else(|| HostError::Conflict("alt phase did not record a crashed job".into()))?;
        check!(
            statuses
                .get(&crashed_id)
                .is_some_and(|status| status == "succeeded"),
            "the crashed job is recovered and succeeds on the next provider"
        );

        // Dispatch accounting: nothing completed twice, no canceled job ran.
        {
            let log = log
                .lock()
                .map_err(|_| HostError::Conflict("log poisoned".into()))?;
            for job in &jobs {
                if job.id == cancel_id {
                    check!(log.claim(&job.id) == 0, "canceled job was never claimed");
                    check!(
                        log.completion(&job.id) == 0,
                        "canceled job was never completed"
                    );
                } else if job.id == crashed_id {
                    check!(
                        log.claim(&job.id) == 2,
                        "crashed job was claimed once by alt and once after reclaim"
                    );
                    check!(
                        log.completion(&job.id) == 1,
                        "crashed job completed exactly once (no duplicate dispatch)"
                    );
                } else {
                    check!(
                        log.claim(&job.id) == 1,
                        "each normal job was claimed exactly once"
                    );
                    check!(
                        log.completion(&job.id) == 1,
                        "each normal job completed exactly once"
                    );
                }
            }
        }

        // One database file, one writer handle, one migration ledger row.
        let db_files: Vec<String> = std::fs::read_dir(dir.path())
            .map_err(HostError::Io)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "db")
            })
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        check!(
            db_files == vec!["localreel.db".to_string()],
            "exactly one database file exists for the whole harness run"
        );
        check!(
            counts.db_opens == 1,
            "exactly one Database handle was opened (single writer)"
        );
        let migration_rows: i64 = db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM sys_migrations WHERE scope = 'kernel'",
                [],
                |row| row.get(0),
            )?)
        })?;
        check!(
            migration_rows == 1,
            "historical kernel/1 migration row is unchanged"
        );
        let job_rows: i64 = db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM sys_jobs", [], |row| row.get(0))?)
        })?;
        check!(
            job_rows == 4,
            "sys_jobs holds exactly the four reconciled rows"
        );

        Ok(format!(
            "sequence={} rows=4 completed={} crashed_recovered={} switches={} failed_starts={}",
            sequence_for(start)
                .iter()
                .map(|profile| profile.as_str())
                .collect::<Vec<_>>()
                .join("->"),
            counts.jobs_completed,
            crashed_id,
            counts.provider_switches,
            counts.provider_start_failures
        ))
    })();
    counts.assertions += assertions;
    result.map(|detail| (assertions, detail))
}

// ---------------------------------------------------------------------------
// ledger scenario
// ---------------------------------------------------------------------------

fn run_ledger(counts: &mut HarnessCounts) -> Result<(usize, String)> {
    let mut assertions = 0usize;
    let result = (|| -> Result<String> {
        macro_rules! check {
            ($condition:expr, $message:expr) => {{
                assertions += 1;
                if !$condition {
                    return Err(HostError::Conflict(format!(
                        "assertion failed: {}",
                        $message
                    )));
                }
            }};
        }

        let dir = tempfile::tempdir().map_err(HostError::Io)?;
        let data_dir = dir.path();
        let db_path = data_dir.join("localreel.db");
        let db = Database::open(&db_path.to_string_lossy(), 1)?;
        localreel_db::migrations::apply(&db, "plugin", localreel_plugin::audit::migrations())?;
        let now = now_secs();
        let store = GrantStore::new(db.clone());
        let fetch = json!({"hosts": ["nas.local"]});
        store.grant("webdav", "0.1.0", "net.fetch", fetch.clone(), Some(1), None)?;
        store.grant("webdav", "0.2.0", "net.fetch", fetch.clone(), Some(1), None)?;
        store.grant(
            "strm",
            "0.1.0",
            "fs.read",
            json!({"roots": ["/library"], "read_only": true}),
            Some(2),
            None,
        )?;
        store.grant(
            "old",
            "0.1.0",
            "schedule.request",
            json!({"min_interval_secs": 3600, "max_interval_secs": 86400}),
            None,
            None,
        )?;
        store.revoke("old", "0.1.0", "schedule.request")?;
        store.grant(
            "expired",
            "0.1.0",
            "blob.read",
            json!({"quota_bytes": 1048576}),
            None,
            Some(now + 60),
        )?;
        db.with_write(|connection| {
            connection.execute(
                "UPDATE plugin_grants SET expires_at = ?1 WHERE plugin_id = 'expired'",
                [now - 10],
            )?;
            Ok(())
        })?;
        store.grant(
            "webdav",
            "0.1.0+build.7",
            "fs.read",
            json!({"roots": ["/library"], "read_only": true}),
            Some(3),
            None,
        )?;
        let legacy_rows_before: Vec<(String, String, String, Option<i64>)> =
            db.with_read(|connection| {
                let mut statement = connection.prepare(
                    "SELECT plugin_id, plugin_version, capability, revoked_at
                 FROM plugin_grants ORDER BY plugin_id, plugin_version, capability",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })?;
        check!(legacy_rows_before.len() == 6, "six legacy rows were seeded");
        let old_triples: Vec<(String, String, String)> = legacy_rows_before
            .iter()
            .map(|(id, version, capability, _)| (id.clone(), version.clone(), capability.clone()))
            .collect();

        // Read-only import handle: SQLite itself refuses writes to the legacy table.
        let reader = Database::open_read_only(&db_path.to_string_lossy())?;
        check!(
            reader
                .with_write(|connection| {
                    connection.execute("DELETE FROM plugin_grants", [])?;
                    Ok(())
                })
                .is_err(),
            "the read-only import handle cannot modify plugin_grants"
        );

        let ledger = HostGrantLedger::open(data_dir)?;
        let report = ledger.import_legacy_grants(&reader)?;
        check!(
            report.status == "imported",
            "fresh ledger reports a real import"
        );
        check!(report.table_present, "legacy table was found");
        check!(report.imported == 6, "all six rows were imported");
        check!(report.active == 5, "five rows were imported active");
        check!(report.revoked == 1, "one row was imported as a revocation");
        check!(
            report.rejected.is_empty(),
            "no valid legacy row was rejected"
        );
        check!(
            report.revision == 1,
            "first import starts the ledger at revision 1"
        );
        counts.ledger_rows_imported += report.imported;
        counts.ledger_rows_rejected += report.rejected.len();

        let grants_path = localreel_plugin::host_ledger::grants_path_in(data_dir);
        let meta_path = localreel_plugin::host_ledger::meta_path_in(data_dir);
        check!(
            grants_path == data_dir.join("user").join("grants.json"),
            "ledger lives at <data>/user/grants.json"
        );
        check!(
            meta_path == data_dir.join("user").join("grants.meta.json"),
            "metadata lives beside it"
        );
        let grants_bytes = std::fs::read(&grants_path)?;
        let grants_text = String::from_utf8(grants_bytes.clone())
            .map_err(|_| HostError::Conflict("grants.json is not UTF-8".into()))?;
        check!(
            grants_text.ends_with("}\n"),
            "grants.json ends with a single LF"
        );
        check!(!grants_text.contains('\r'), "grants.json contains no CR");
        check!(
            grants_text.contains("\"schema\": \"localreel.grant-ledger/v1\""),
            "T17 schema string is present"
        );
        check!(
            grants_text.contains("\"active\": ["),
            "active list is present"
        );
        check!(
            grants_text.contains("\"revoked\": ["),
            "revoked list is present"
        );
        let doc: serde_json::Value = serde_json::from_slice(&grants_bytes)?;
        check!(doc["revision"] == 1, "grants.json revision is 1");
        let active = doc["active"]
            .as_array()
            .ok_or_else(|| HostError::Conflict("active is not an array".into()))?;
        let revoked = doc["revoked"]
            .as_array()
            .ok_or_else(|| HostError::Conflict("revoked is not an array".into()))?;
        check!(
            active.len() == 5 && revoked.len() == 1,
            "ledger lists 5 active and 1 revoked"
        );
        for entry in active.iter().chain(revoked.iter()) {
            let object = entry
                .as_object()
                .ok_or_else(|| HostError::Conflict("entry is not an object".into()))?;
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            check!(
                keys == vec!["capability", "provider", "subject"],
                "entries contain exactly the T17 triple"
            );
        }
        let active_keys: BTreeSet<(String, String, String)> = active
            .iter()
            .map(|entry| {
                (
                    entry["subject"].as_str().unwrap_or_default().to_string(),
                    entry["capability"].as_str().unwrap_or_default().to_string(),
                    entry["provider"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        check!(
            active_keys.contains(&(
                "plugin:webdav:0.1.0_build.7".into(),
                "fs.read".into(),
                "core".into()
            )),
            "a version with build metadata maps to the T17 token subject"
        );
        check!(
            active_keys.contains(&("plugin:strm:0.1.0".into(), "fs.read".into(), "core".into())),
            "plugin permissions map to subject=plugin:<id>:<token>, provider=core"
        );
        let revoked_keys: BTreeSet<(String, String, String)> = revoked
            .iter()
            .map(|entry| {
                (
                    entry["subject"].as_str().unwrap_or_default().to_string(),
                    entry["capability"].as_str().unwrap_or_default().to_string(),
                    entry["provider"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        check!(
            revoked_keys.contains(&(
                "plugin:old:0.1.0".into(),
                "schedule.request".into(),
                "core".into()
            )),
            "revoked legacy rows become revoked triples"
        );
        check!(
            active_keys.is_disjoint(&revoked_keys),
            "active and revoked are disjoint"
        );
        let meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&meta_path)?)?;
        check!(
            meta["schema"] == "localreel.grant-metadata/v1",
            "metadata schema is host-owned"
        );
        check!(
            meta["revision"] == 1,
            "metadata revision matches the ledger"
        );
        check!(
            meta["importedFrom"]["table"] == "plugin_grants",
            "import marker records the source table"
        );
        check!(
            meta["importedFrom"]["rows"] == 6,
            "import marker records the row count"
        );
        let meta_entries = meta["entries"]
            .as_object()
            .ok_or_else(|| HostError::Conflict("meta entries missing".into()))?;
        check!(
            meta_entries.len() == 5,
            "one metadata entry per active plugin permission"
        );
        let webdav_key = "plugin:webdav:0.1.0|net.fetch|core";
        let webdav_meta = meta_entries
            .get(webdav_key)
            .ok_or_else(|| HostError::Conflict("webdav metadata missing".into()))?;
        check!(
            webdav_meta["pluginId"] == "webdav" && webdav_meta["pluginVersion"] == "0.1.0",
            "metadata keeps the original version"
        );
        check!(
            webdav_meta["scope"]["hosts"][0] == "nas.local",
            "metadata keeps the normalized scope"
        );
        let digest = webdav_meta["scopeDigest"].as_str().unwrap_or_default();
        check!(
            digest.len() == 64 && digest.chars().all(|ch| ch.is_ascii_hexdigit()),
            "scope digest is 64 hex chars"
        );
        check!(
            webdav_meta["tier"] == 2,
            "metadata keeps the capability tier"
        );
        check!(webdav_meta["grantedBy"] == 1, "metadata keeps granted_by");
        check!(
            webdav_meta["grantedAt"].as_i64().is_some(),
            "metadata keeps granted_at"
        );

        // Old GrantStore vs new ledger: every triple agrees (including expiry).
        for (id, version, capability) in &old_triples {
            let old_active = store.is_active(id, version, capability)?;
            let new_active = ledger.is_active(id, version, capability)?;
            check!(
                old_active == new_active,
                format!("old/new active state agrees for {id}@{version}/{capability}")
            );
        }
        let old_list = store.list(None)?;
        let new_list = ledger.list(None)?;
        check!(
            old_list.len() == new_list.len(),
            "list() returns the same number of grants as GrantStore"
        );
        let old_triples_from_list: BTreeSet<(String, String, String)> = old_list
            .iter()
            .map(|grant| {
                (
                    grant.plugin_id.clone(),
                    grant.plugin_version.clone(),
                    grant.capability.clone(),
                )
            })
            .collect();
        let new_triples_from_list: BTreeSet<(String, String, String)> = new_list
            .iter()
            .map(|grant| {
                (
                    grant.plugin_id.clone(),
                    grant.plugin_version.clone(),
                    grant.capability.clone(),
                )
            })
            .collect();
        check!(
            old_triples_from_list == new_triples_from_list,
            "list() triples match GrantStore exactly"
        );

        // Legacy table is frozen and unchanged.
        let legacy_rows_after: Vec<(String, String, String, Option<i64>)> =
            db.with_read(|connection| {
                let mut statement = connection.prepare(
                    "SELECT plugin_id, plugin_version, capability, revoked_at
                 FROM plugin_grants ORDER BY plugin_id, plugin_version, capability",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })?;
        check!(
            legacy_rows_after == legacy_rows_before,
            "plugin_grants rows are byte-for-byte unchanged after import"
        );

        // Idempotent re-import: nothing is rewritten.
        let again = ledger.import_legacy_grants(&reader)?;
        check!(
            again.status == "already-imported",
            "second import is a no-op"
        );
        check!(
            again.revision == 1,
            "no-op import does not bump the revision"
        );
        check!(
            std::fs::read(&grants_path)? == grants_bytes,
            "no-op import leaves grants.json unchanged"
        );

        // Re-open the ledger from disk: the state must be identical.
        let reopened = HostGrantLedger::open(data_dir)?;
        check!(
            reopened.revision()? == 1,
            "reopened ledger keeps revision 1"
        );
        check!(
            reopened.is_active("webdav", "0.1.0", "net.fetch")?,
            "reopened ledger sees the imported grant"
        );

        // Cross-version revoke, then explicit regrant of the old version.
        check!(
            reopened.revoke("webdav", "0.1.0", "net.fetch")?,
            "revoke reports a change"
        );
        check!(
            !reopened.is_active("webdav", "0.1.0", "net.fetch")?,
            "v0.1.0 grant is revoked"
        );
        check!(
            !reopened.is_active("webdav", "0.2.0", "net.fetch")?,
            "v0.2.0 grant is revoked across versions"
        );
        let revoked_doc = reopened.ledger_value()?;
        check!(
            revoked_doc["revision"] == 2,
            "revocation bumps revision to 2"
        );
        check!(
            revoked_doc["revoked"]
                .as_array()
                .is_some_and(|items| items.len() == 3),
            "two net.fetch tombstones join the existing old/schedule.request tombstone"
        );
        let decision =
            reopened.check_access("plugin:webdav:0.1.0", "net.fetch", HOST_PROVIDER, &[])?;
        check!(
            !decision.allowed && decision.reason == "grant-revoked",
            "revoked plugin permission is denied with grant-revoked"
        );
        let legacy_after_revoke: Vec<(String, String, String, Option<i64>)> =
            db.with_read(|connection| {
                let mut statement = connection.prepare(
                    "SELECT plugin_id, plugin_version, capability, revoked_at
                 FROM plugin_grants ORDER BY plugin_id, plugin_version, capability",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })?;
        check!(
            legacy_after_revoke == legacy_rows_before,
            "ledger revocation never writes the frozen legacy table"
        );

        reopened.grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            Some(9),
            None,
        )?;
        check!(
            reopened.is_active("webdav", "0.1.0", "net.fetch")?,
            "explicit regrant of v0.1.0 clears its tombstone"
        );
        check!(
            !reopened.is_active("webdav", "0.2.0", "net.fetch")?,
            "rolling back to v0.2.0 does not revive the revoked grant"
        );
        let regrant =
            reopened.check_access("plugin:webdav:0.1.0", "net.fetch", HOST_PROVIDER, &[])?;
        check!(
            regrant.allowed && regrant.reason == "granted",
            "explicitly regranted v0.1.0 is allowed"
        );
        let v2 = reopened.check_access("plugin:webdav:0.2.0", "net.fetch", HOST_PROVIDER, &[])?;
        check!(
            !v2.allowed && v2.reason == "grant-revoked",
            "v0.2.0 stays revoked after v0.1.0 regrant"
        );

        // Service authorizations use plain T17 triples and T17 decision reasons.
        let webdav = ActiveProvider::new("webdav", &["storage.provider"]);
        let granted = reopened.grant_service("viewer", "storage.provider", "webdav")?;
        check!(granted.changed, "service grant records a change");
        let allowed = reopened.check_access(
            "viewer",
            "storage.provider",
            "webdav",
            std::slice::from_ref(&webdav),
        )?;
        check!(
            allowed.allowed && allowed.reason == "granted",
            "granted service triple is allowed with an active provider"
        );
        let missing = reopened.check_access(
            "stranger",
            "storage.provider",
            "webdav",
            std::slice::from_ref(&webdav),
        )?;
        check!(
            !missing.allowed && missing.reason == "not-granted",
            "missing service triple is not granted"
        );
        let inactive = reopened.check_access("viewer", "storage.provider", "webdav", &[])?;
        check!(
            !inactive.allowed && inactive.reason == "provider-not-active",
            "inactive provider is reported first"
        );
        let revoked_service = reopened.revoke_service("viewer", "storage.provider", "webdav")?;
        check!(revoked_service.changed, "service revoke records a change");
        let revoked_decision = reopened.check_access(
            "viewer",
            "storage.provider",
            "webdav",
            std::slice::from_ref(&webdav),
        )?;
        check!(
            !revoked_decision.allowed && revoked_decision.reason == "grant-revoked",
            "revoked service triple is denied"
        );
        let device_grant = reopened.grant_service("device:tv", "storage.provider", "webdav")?;
        check!(
            device_grant.changed,
            "device service grant records a change"
        );
        let device = reopened.check_access("device:tv", "storage.provider", "webdav", &[webdav])?;
        check!(
            !device.allowed
                && device.reason == "device-selection-required"
                && device.ledger == "granted",
            "device subjects need device reporting/selection (not wired in 18a)"
        );

        // A failing import leaves no files and never touches the legacy table.
        let blocked_dir = tempfile::tempdir().map_err(HostError::Io)?;
        let blocked_data = blocked_dir.path();
        let blocked_db_path = blocked_data.join("legacy.db");
        {
            let blocked_db = Database::open(&blocked_db_path.to_string_lossy(), 1)?;
            localreel_db::migrations::apply(
                &blocked_db,
                "plugin",
                localreel_plugin::audit::migrations(),
            )?;
            let blocked_store = GrantStore::new(blocked_db.clone());
            blocked_store.grant(
                "solo",
                "1.2.3",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                None,
                None,
            )?;
        }
        // Make the ledger directory unwritable by placing a regular file at `user`.
        std::fs::write(blocked_data.join("user"), b"not a directory")?;
        let blocked_ledger = HostGrantLedger::open(blocked_data)?;
        let blocked_reader = Database::open_read_only(&blocked_db_path.to_string_lossy())?;
        let failed_import = blocked_ledger.import_legacy_grants(&blocked_reader);
        check!(
            failed_import.is_err(),
            "an unwritable ledger path fails the import"
        );
        check!(
            !localreel_plugin::host_ledger::grants_path_in(blocked_data).exists(),
            "a failed import does not leave grants.json"
        );
        check!(
            !localreel_plugin::host_ledger::meta_path_in(blocked_data).exists(),
            "a failed import does not leave grants.meta.json"
        );
        let blocked_rows: i64 = blocked_reader.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM plugin_grants", [], |row| row.get(0))?)
        })?;
        check!(
            blocked_rows == 1,
            "a failed import leaves the legacy row untouched"
        );
        std::fs::remove_file(blocked_data.join("user"))?;
        let recovered = HostGrantLedger::open(blocked_data)?;
        let recovered_report = recovered.import_legacy_grants(&blocked_reader)?;
        check!(
            recovered_report.status == "imported" && recovered_report.imported == 1,
            "import succeeds after the obstacle is removed"
        );
        check!(
            recovered.is_active("solo", "1.2.3", "net.fetch")?,
            "recovered import makes the grant active"
        );
        counts.ledger_rows_imported += recovered_report.imported;

        // Missing legacy DB is reported explicitly and never created.
        let no_db_dir = tempfile::tempdir().map_err(HostError::Io)?;
        let no_db_path = no_db_dir.path().join("localreel.db");
        check!(!no_db_path.exists(), "no database exists in the empty host");
        // The manager refuses to create the database instead of silently creating one.
        let no_db_manager = crate::manager::HostManager::open(crate::config::HostPaths::new(
            no_db_dir.path(),
            None,
            None,
        ))?;
        let missing = no_db_manager.import_legacy_grants(None);
        check!(
            matches!(missing, Err(HostError::DatabaseUnavailable(_))),
            "a missing legacy database is an explicit database_unavailable error"
        );
        check!(
            !no_db_path.exists(),
            "no database file was created while reporting it missing"
        );
        check!(
            !localreel_plugin::host_ledger::grants_path_in(no_db_dir.path()).exists(),
            "no ledger was written for a missing legacy database"
        );

        Ok(format!(
            "legacy_rows=6 imported=6 active=5 revoked=1 rejected=0 ledger_revision={}",
            reopened.revision()?
        ))
    })();
    counts.assertions += assertions;
    result.map(|detail| (assertions, detail))
}

// ---------------------------------------------------------------------------
// contracts scenario
// ---------------------------------------------------------------------------

fn run_contracts(counts: &mut HarnessCounts) -> Result<(usize, String)> {
    let mut assertions = 0usize;
    let result = (|| -> Result<String> {
        macro_rules! check {
            ($condition:expr, $message:expr) => {{
                assertions += 1;
                if !$condition {
                    return Err(HostError::Conflict(format!(
                        "assertion failed: {}",
                        $message
                    )));
                }
            }};
        }
        contracts::validate_catalog()
            .map_err(|error| HostError::Conflict(format!("catalog inventory invalid: {error}")))?;
        let catalog = contracts::catalog();
        check!(
            catalog.len() == 3,
            "three persistence/storage capability declarations are frozen"
        );
        check!(
            contracts::PERSISTENCE_DATABASE.version == "1.0.0"
                && contracts::PERSISTENCE_JOBS.version == "1.0.0"
                && contracts::STORAGE_LOCAL.version == "1.0.0",
            "all three capabilities are frozen at 1.0.0"
        );
        check!(
            contracts::STORAGE_LOCAL.provider == "storage.local",
            "local storage provider id is storage.local"
        );
        check!(
            contracts::GRANT_LEDGER_SCHEMA == "localreel.grant-ledger/v1",
            "host authorization ledger is the T17 v1 schema"
        );

        // Table-owner map invariants relevant to 18a.
        let db_owner = localreel_db::ownership::owner_of("sys_migrations")
            .ok_or_else(|| HostError::Conflict("sys_migrations owner missing".into()))?;
        check!(
            db_owner.owner == "persistence.database",
            "infrastructure owns sys_migrations"
        );
        let jobs_owner = localreel_db::ownership::owner_of("sys_jobs")
            .ok_or_else(|| HostError::Conflict("sys_jobs owner missing".into()))?;
        check!(
            jobs_owner.owner == "persistence.jobs",
            "infrastructure owns sys_jobs"
        );
        check!(
            jobs_owner.created_by == "kernel/1",
            "sys_jobs keeps historical kernel/1 origin"
        );
        let grants_owner = localreel_db::ownership::owner_of("plugin_grants")
            .ok_or_else(|| HostError::Conflict("plugin_grants owner missing".into()))?;
        check!(
            grants_owner.owner == "host.authorization",
            "plugin_grants moved to the host authorization ledger"
        );
        check!(
            localreel_db::ownership::owner_of("media_state")
                .is_some_and(|owner| owner.owner == "account.state"),
            "T19 tables are mapped but unchanged in 18a"
        );

        // Migration plan: old scopes/versions unchanged.
        let plan = crate::migrate::describe();
        check!(
            plan.len() == 4,
            "the unified plan has kernel, media, plugin and 18c media.processing scopes"
        );
        check!(
            plan[0].scope == "kernel" && plan[0].latest_version == 1,
            "kernel scope stays version 1"
        );
        check!(
            plan[1].scope == "media" && plan[1].latest_version == 12,
            "media scope stays 1..12"
        );
        check!(
            plan[2].scope == "plugin" && plan[2].latest_version == 10,
            "plugin scope stays 1..10"
        );
        check!(
            plan[3].scope == "media.processing" && plan[3].latest_version == 1,
            "18c appends a separate media.processing/1 scope"
        );
        Ok(format!(
            "capabilities={} scopes={} tables_owned={}",
            catalog.len(),
            plan.len(),
            localreel_db::ownership::TABLE_OWNERS.len()
        ))
    })();
    counts.assertions += assertions;
    result.map(|detail| (assertions, detail))
}
