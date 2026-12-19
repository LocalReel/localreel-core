//! Shared harness support: profiles, report types, temporary fixtures, job
//! execution, table snapshots and test doubles for provider replacement.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use localreel_db::{Database, MigrationPlan, MigrationStream};
use localreel_foundation::error::{KernelError, Result};
use localreel_foundation::events::EventBus;
use localreel_jobs::jobs::{JobQueue, JobRecord, JobRegistry, JobWorker};
use localreel_kernel::media_ops::MediaOps;
use localreel_media::{
    discover_source, Media, MediaFilter, MediaJobs, MediaPageQuery, MediaService, ScanDiscovery,
    Source, StorageRegistry, WorksService,
};
use localreel_media_contract::v1::{
    DiscoveryApplyReport, DiscoveryBatch, DiscoveryCandidate, TraversalCompleteness,
};
use localreel_media_library::discovery::DiscoveryApply;
use localreel_media_library::legacy_media_scope;
use localreel_media_library::{LibraryForScanner, MediaLibrary};
use localreel_media_scanner::{MediaScanner, Scanner};
use localreel_storage_local::{FileStat, LocalStorage, MediaUri, Storage, StorageEntry};
use serde::Serialize;

/// Scenario names in execution order.
pub const SCENARIO_NAMES: &[&str] = &[
    "H0-profile",
    "H1-scan-apply-parity",
    "H2-stop-scanning",
    "H3-provider-replacement",
    "H4-library-removed",
    "H5-t02-invariants",
    "H6-legacy-migration",
    "H7-write-boundary",
];

/// Assembly profile. `--profile` selects the H0 smoke assembly; H1-H7 always
/// run and internally exercise every profile they compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    Facade,
    Candidate,
    Alt,
    NoScanner,
    NoLibrary,
}

impl Profile {
    pub const ALL: [Profile; 5] = [
        Profile::Facade,
        Profile::Candidate,
        Profile::Alt,
        Profile::NoScanner,
        Profile::NoLibrary,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "facade" => Some(Self::Facade),
            "candidate" => Some(Self::Candidate),
            "alt" => Some(Self::Alt),
            "no-scanner" => Some(Self::NoScanner),
            "no-library" => Some(Self::NoLibrary),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Facade => "facade",
            Self::Candidate => "candidate",
            Self::Alt => "alt",
            Self::NoScanner => "no-scanner",
            Self::NoLibrary => "no-library",
        }
    }
}

/// Result of one scenario.
#[derive(Debug, Clone, Serialize)]
pub struct ScenarioReport {
    pub name: String,
    pub passed: bool,
    pub assertions: usize,
    pub detail: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

/// Aggregate result printed by the CLI (and returned by [`crate::run`]).
#[derive(Debug, Clone, Serialize)]
pub struct HarnessReport {
    pub harness: &'static str,
    pub profile: Profile,
    pub passed: bool,
    pub scenarios: Vec<ScenarioReport>,
    pub counts: HarnessCounts,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HarnessCounts {
    pub scenarios: usize,
    pub passed_scenarios: usize,
    pub assertions: usize,
    pub failed_assertions: usize,
}

/// Assertion collector; a failed check is recorded and never panics.
#[derive(Default)]
pub struct Checker {
    pub assertions: usize,
    pub failures: Vec<String>,
}

impl Checker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&mut self, condition: bool, message: impl Into<String>) {
        self.assertions += 1;
        if !condition {
            self.failures.push(message.into());
        }
    }

    pub fn eq<T: PartialEq + std::fmt::Debug + ?Sized>(
        &mut self,
        left: &T,
        right: &T,
        message: &str,
    ) {
        let passed = left == right;
        self.assertions += 1;
        if !passed {
            self.failures
                .push(format!("{message}: left={left:?} right={right:?}"));
        }
    }

    pub fn finish(self, name: &str, detail: impl Into<String>) -> ScenarioReport {
        ScenarioReport {
            name: name.to_string(),
            passed: self.failures.is_empty(),
            assertions: self.assertions,
            detail: detail.into(),
            failures: self.failures,
        }
    }
}

/// A temporary database + library root on disk. Never touches user dirs.
pub struct Env {
    pub dir: tempfile::TempDir,
    pub db: Database,
    pub root: PathBuf,
}

/// Create a temp DB and a canonical source root containing `files`.
///
/// `with_jobs` applies the `kernel/1` scope as well (`sys_jobs`); media-only
/// scenarios skip it.
pub fn env(files: &[(&str, &[u8])], with_jobs: bool) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).expect("create root");
    for (relative, bytes) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, bytes).expect("write fixture file");
    }
    let root = root.canonicalize().expect("canonical root");
    let db = Database::open(
        dir.path().join("localreel.db").to_str().expect("db path"),
        2,
    )
    .expect("open db");
    apply_scopes(&db, with_jobs);
    Env { dir, db, root }
}

/// Apply the legacy scopes (kernel/1 optionally, then media/1..12).
pub fn apply_scopes(db: &Database, with_jobs: bool) {
    if with_jobs {
        localreel_db::migrations::apply(db, "kernel", localreel_jobs::jobs::migrations())
            .expect("apply kernel scope");
    }
    localreel_db::migrations::apply(db, "media", legacy_media_scope::list())
        .expect("apply media scope");
}

/// The unified plan equivalent used by `localreel-host-manage migrate`
/// (kernel -> media; the plugin scope is out of 18b media scope).
pub fn media_plan() -> MigrationPlan {
    static STREAMS: std::sync::OnceLock<Vec<MigrationStream>> = std::sync::OnceLock::new();
    let streams = STREAMS.get_or_init(|| {
        vec![
            MigrationStream {
                owner: "persistence.jobs",
                scope: "kernel",
                migrations: localreel_jobs::jobs::migrations(),
            },
            MigrationStream {
                owner: "media.library (frozen legacy media scope 1..12; 18b)",
                scope: "media",
                migrations: localreel_media::migrations::list(),
            },
        ]
    });
    MigrationPlan::new(streams.as_slice())
}

/// Insert (or re-use) the local source row for `root` through the library.
pub fn add_source(db: &Database, root: &Path) -> Source {
    MediaLibrary::new(db.clone())
        .insert_source(&MediaUri::Local(root.to_path_buf()).to_uri(), "local")
        .expect("insert source")
}

/// The candidate assembly: library + legacy derived-state port + scanner.
pub fn candidate(db: &Database) -> (MediaLibrary, MediaScanner) {
    let library = MediaLibrary::new(db.clone())
        .with_derived_state(Arc::new(localreel_media::MediaDerivedState));
    let scanner = MediaScanner::new(db.clone(), Arc::new(library.clone()));
    (library, scanner)
}

/// Walk a real local directory with the candidate scanner.
pub fn candidate_scan(db: &Database, source: &Source, root: &Path) -> ScanDiscovery {
    let storage = LocalStorage::new([root.to_path_buf()]).expect("local storage");
    let (_library, scanner) = candidate(db);
    scanner
        .scan_source(source, &storage, &AtomicBool::new(false))
        .expect("candidate scan")
}

/// Walk a real local directory with the legacy facade wrapper.
pub fn facade_scan(db: &Database, source: &Source) -> ScanDiscovery {
    discover_source(db, source).expect("facade scan")
}

/// `MediaJobs` for the harness (paths under a temp dir, never user dirs).
pub fn media_jobs(env: &Env, scanner: Option<Arc<dyn Scanner>>) -> MediaJobs {
    // Never invoke a real ffmpeg/ffprobe: point MediaOps at paths that do not
    // exist so any probe spawn fails deterministically (the harness only runs
    // scan/read paths; probe failure handling is exercised via a missing input).
    let no_ffmpeg = env.dir.path().join("no-such-ffmpeg");
    let no_ffprobe = env.dir.path().join("no-such-ffprobe");
    let ops = Arc::new(MediaOps::new(
        no_ffmpeg,
        no_ffprobe,
        Duration::from_secs(1),
        Duration::from_secs(1),
        Duration::from_secs(1),
    ));
    let thumbnails = env.dir.path().join("thumbnails");
    let transcodes = env.dir.path().join("transcodes");
    let _ = std::fs::create_dir_all(&thumbnails);
    let _ = std::fs::create_dir_all(&transcodes);
    MediaJobs::with_storage(
        env.db.clone(),
        ops,
        thumbnails,
        transcodes,
        Arc::new(StorageRegistry::new()),
    )
    .with_scanner(scanner)
}

/// Result of one job execution through a real `JobWorker`.
pub struct JobRun {
    pub job: JobRecord,
    pub jobs: Vec<JobRecord>,
    pub kinds: Vec<String>,
    pub deduped_same_id: bool,
    pub active_before_run: i64,
}

/// Enqueue one job (optionally twice with the same dedupe key) and run it with a
/// single worker until it reaches a terminal status (or the timeout expires).
pub fn run_job(
    db: &Database,
    jobs: &MediaJobs,
    kind: &str,
    payload: &serde_json::Value,
    dedupe: Option<&str>,
    enqueue_twice: bool,
) -> JobRun {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async move {
        let queue = JobQueue::new(db.clone(), EventBus::new(16));
        let mut registry = JobRegistry::new();
        jobs.register(&mut registry);
        let kinds = registry.kinds();
        let registry = Arc::new(registry);
        let payload = payload.to_string();
        let first = queue
            .enqueue(kind, &payload, dedupe, 3)
            .expect("enqueue job");
        let deduped_same_id = if enqueue_twice {
            let second = queue
                .enqueue(kind, &payload, dedupe, 3)
                .expect("enqueue duplicate job");
            second == first
        } else {
            true
        };
        let active_before_run = queue.count_active(&[kind]).unwrap_or(-1);
        let worker = JobWorker::new(
            queue.clone(),
            registry,
            "media-harness",
            Duration::from_secs(30),
            Duration::from_millis(5),
        );
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = worker.spawn_with_shutdown(shutdown.clone());
        let mut job = queue.get(&first).expect("get job").expect("job row");
        for _ in 0..1500 {
            if matches!(job.status.as_str(), "completed" | "failed" | "canceled") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            job = queue.get(&first).expect("get job").expect("job row");
        }
        shutdown.store(true, Ordering::Relaxed);
        let _ = handle.await;
        let jobs = queue.list_recent(100).unwrap_or_default();
        JobRun {
            job,
            jobs,
            kinds,
            deduped_same_id,
            active_before_run,
        }
    })
}

/// Run the `scan_source` job for `source_id` (SDK-visible payload shape).
pub fn run_scan_job(env: &Env, jobs: &MediaJobs, source_id: i64, enqueue_twice: bool) -> JobRun {
    let payload = serde_json::json!({ "source_id": source_id });
    run_job(
        &env.db,
        jobs,
        "scan_source",
        &payload,
        Some(&format!("scan:{source_id}")),
        enqueue_twice,
    )
}

pub fn jobs_of_kind(jobs: &[JobRecord], kind: &str) -> Vec<JobRecord> {
    jobs.iter()
        .filter(|job| job.kind == kind)
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Row snapshots (SQL reads only; tests write seeds with SQL where a 18c/T19
// owner row is simulated)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct MediaRow {
    pub id: i64,
    pub uid: String,
    pub source_id: i64,
    pub uri: String,
    pub canonical_path: String,
    pub filename: String,
    pub title: Option<String>,
    pub duration: Option<f64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub file_size: i64,
    pub modified_at: i64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate: Option<i64>,
    pub thumbnail_path: Option<String>,
    pub missing_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub series_key: Option<String>,
    pub series_title: Option<String>,
    pub episode: Option<i64>,
    pub is_extra: i64,
    pub series_rev: i64,
}

pub fn media_rows(db: &Database) -> Vec<MediaRow> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT id, uid, source_id, uri, canonical_path, filename, title, duration,
                    width, height, file_size, modified_at, video_codec, audio_codec,
                    bitrate, thumbnail_path, missing_at, created_at, updated_at,
                    series_key, series_title, episode, is_extra, series_rev
             FROM media ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(MediaRow {
                id: row.get(0)?,
                uid: row.get(1)?,
                source_id: row.get(2)?,
                uri: row.get(3)?,
                canonical_path: row.get(4)?,
                filename: row.get(5)?,
                title: row.get(6)?,
                duration: row.get(7)?,
                width: row.get(8)?,
                height: row.get(9)?,
                file_size: row.get(10)?,
                modified_at: row.get(11)?,
                video_codec: row.get(12)?,
                audio_codec: row.get(13)?,
                bitrate: row.get(14)?,
                thumbnail_path: row.get(15)?,
                missing_at: row.get(16)?,
                created_at: row.get(17)?,
                updated_at: row.get(18)?,
                series_key: row.get(19)?,
                series_title: row.get(20)?,
                episode: row.get(21)?,
                is_extra: row.get(22)?,
                series_rev: row.get(23)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("media rows")
}

pub type SourceRow = (i64, String, String, i64, i64, i64, Option<i64>);

pub fn source_rows(db: &Database) -> Vec<SourceRow> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at FROM sources ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("source rows")
}

pub type StateRow = (i64, i64, i64, i64, f64, f64, i64);

pub fn state_rows(db: &Database) -> Vec<StateRow> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT media_id, user_id, liked, favorite, position, duration, updated_at
             FROM media_state ORDER BY media_id, user_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("state rows")
}

pub fn variant_rows(db: &Database) -> Vec<(i64, i64, String, String, String, i64)> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT id, media_id, kind, preset, path, size FROM media_variants ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("variant rows")
}

pub fn track_rows(db: &Database) -> Vec<(i64, i64, String, String, Option<i64>, String)> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT id, media_id, kind, source, stream_index, COALESCE(format, '')
             FROM media_tracks ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("track rows")
}

pub fn metadata_rows(db: &Database) -> Vec<(i64, String, String, Option<String>)> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT media_id, provider, provider_id, title FROM media_metadata ORDER BY media_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("metadata rows")
}

pub type ScanRunRow = (
    i64,
    i64,
    String,
    Option<i64>,
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
);

pub fn scan_run_rows(db: &Database) -> Vec<ScanRunRow> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT id, source_id, source_uri, finished_at, status, discovered, added,
                    updated, unchanged, removed, failed
             FROM scan_runs ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("scan run rows")
}

pub fn scan_issue_rows(db: &Database) -> Vec<(i64, i64, i64, String, String)> {
    db.with_read(|connection| {
        let mut statement = connection
            .prepare("SELECT id, run_id, source_id, path, message FROM scan_issues ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("scan issue rows")
}

pub fn migration_rows(db: &Database) -> Vec<(String, i64, String)> {
    db.with_read(|connection| {
        let mut statement = connection
            .prepare("SELECT scope, version, name FROM sys_migrations ORDER BY scope, version")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("migration rows")
}

pub fn schema_rows(db: &Database) -> Vec<(String, String, String)> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT type, name, COALESCE(sql, '') FROM sqlite_master
             WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .expect("schema rows")
}

pub fn table_counts(db: &Database) -> BTreeMap<&'static str, i64> {
    const TABLES: &[&str] = &[
        "sources",
        "media",
        "media_fts",
        "media_state",
        "media_variants",
        "media_tracks",
        "media_metadata",
        "scan_runs",
        "scan_issues",
        "sys_jobs",
    ];
    let mut counts = BTreeMap::new();
    for table in TABLES {
        let count: i64 = db
            .with_read(|connection| {
                Ok(
                    connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .unwrap_or(-1);
        counts.insert(*table, count);
    }
    counts
}

/// Insert a `media_state` row directly (simulates the T19 owner; the library
/// and scanner never write this table).
pub fn seed_state(db: &Database, media_id: i64, user_id: i64, favorite: bool, position: f64) {
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (?1, ?2, 0, ?3, ?4, 100.0, 50)
             ON CONFLICT(media_id, user_id) DO UPDATE SET favorite = excluded.favorite, position = excluded.position",
            rusqlite::params![media_id, user_id, i64::from(favorite), position],
        )?;
        Ok(())
    })
    .expect("seed state");
}

/// Insert a `media_variants` row directly (simulates the 18c owner).
pub fn seed_variant(db: &Database, media_id: i64, kind: &str, preset: &str, path: &str) {
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, 10, 1, 1)",
            rusqlite::params![media_id, kind, preset, path],
        )?;
        Ok(())
    })
    .expect("seed variant");
}

/// Insert an embedded `media_tracks` row directly (simulates the 18c owner).
pub fn seed_track(db: &Database, media_id: i64, stream_index: i64, format: &str) {
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_tracks (media_id, kind, source, stream_index, path, format, language, title, channels, is_default, is_forced, created_at)
             VALUES (?1, 'audio', 'embedded', ?2, NULL, ?3, 'en', NULL, 2, 1, 0, 1)",
            rusqlite::params![media_id, stream_index, format],
        )?;
        Ok(())
    })
    .expect("seed track");
}

/// Read state through the legacy facade (same surface the API uses).
pub fn read_page(db: &Database, filter: MediaFilter) -> (Vec<Media>, i64) {
    MediaService::new(db.clone())
        .list_media_page(MediaPageQuery {
            user_id: 1,
            limit: 50,
            offset: 0,
            source_id: None,
            query: None,
            filter,
            include_archived_sources: false,
            folder: None,
        })
        .expect("list media page")
}

pub fn works_service(db: &Database) -> WorksService {
    WorksService::new(db.clone())
}

// ---------------------------------------------------------------------------
// Test doubles: mock storage, spy library, spy scanner
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub enum MockEntry {
    Entry(StorageEntry),
    Error(String),
}

pub struct MockStorage {
    pub stat_dir: bool,
    pub stat_fails: bool,
    pub entries: Vec<MockEntry>,
    pub walk_fails: bool,
    pub cancel_after_first: Option<Arc<AtomicBool>>,
}

impl MockStorage {
    pub fn new(entries: Vec<MockEntry>) -> Self {
        Self {
            stat_dir: true,
            stat_fails: false,
            entries,
            walk_fails: false,
            cancel_after_first: None,
        }
    }
}

struct MockWalk {
    inner: std::vec::IntoIter<MockEntry>,
    cancel: Option<Arc<AtomicBool>>,
    yielded: bool,
}

impl Iterator for MockWalk {
    type Item = Result<StorageEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.inner.next()?;
        if self.yielded {
            if let Some(cancel) = &self.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
        } else {
            self.yielded = true;
        }
        Some(match item {
            MockEntry::Entry(entry) => Ok(entry),
            MockEntry::Error(message) => {
                let message = message
                    .strip_prefix("storage error: ")
                    .unwrap_or(&message)
                    .to_string();
                Err(KernelError::Storage(message))
            }
        })
    }
}

impl Storage for MockStorage {
    fn stat(&self, _uri: &MediaUri) -> Result<FileStat> {
        if self.stat_fails {
            return Err(KernelError::Storage("root is gone".into()));
        }
        Ok(FileStat {
            size: 0,
            modified: Some(0),
            is_dir: self.stat_dir,
        })
    }

    fn list(&self, _uri: &MediaUri) -> Result<Vec<StorageEntry>> {
        Ok(self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                MockEntry::Entry(entry) => Some(entry.clone()),
                MockEntry::Error(_) => None,
            })
            .collect())
    }

    fn open_range(
        &self,
        _uri: &MediaUri,
        _start: u64,
        _len: u64,
    ) -> Result<Box<dyn std::io::Read + Send>> {
        Ok(Box::new(std::io::empty()))
    }

    fn walk(
        &self,
        _root: &MediaUri,
    ) -> Result<Box<dyn Iterator<Item = Result<StorageEntry>> + Send>> {
        if self.walk_fails {
            return Err(KernelError::Storage("walk exploded".into()));
        }
        Ok(Box::new(MockWalk {
            inner: self.entries.clone().into_iter(),
            cancel: self.cancel_after_first.clone(),
            yielded: false,
        }))
    }
}

/// Wraps a real [`MediaLibrary`], counts `apply_discovery` calls and forwards
/// everything to the library (the library remains the only writer of `media`).
pub struct SpyLibrary {
    pub inner: MediaLibrary,
    pub batches: Mutex<Vec<DiscoveryBatch>>,
    pub get_source_calls: AtomicUsize,
}

impl SpyLibrary {
    pub fn new(inner: MediaLibrary) -> Self {
        Self {
            inner,
            batches: Mutex::new(Vec::new()),
            get_source_calls: AtomicUsize::new(0),
        }
    }

    pub fn apply_calls(&self) -> usize {
        self.batches.lock().unwrap().len()
    }
}

impl DiscoveryApply for SpyLibrary {
    fn apply_discovery(&self, batch: DiscoveryBatch) -> Result<DiscoveryApplyReport> {
        self.batches.lock().unwrap().push(batch.clone());
        self.inner.apply_discovery(batch)
    }
}

impl LibraryForScanner for SpyLibrary {
    fn get_source(&self, id: i64) -> Result<Option<Source>> {
        self.get_source_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get_source(id)
    }

    fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>> {
        self.inner.probe_candidate_ids(source_id)
    }
}

/// Wraps another scanner, counting `scan_source` calls (alt provider).
pub struct SpyScanner {
    pub inner: Arc<dyn Scanner>,
    pub scan_calls: AtomicUsize,
}

impl SpyScanner {
    pub fn new(inner: Arc<dyn Scanner>) -> Self {
        Self {
            inner,
            scan_calls: AtomicUsize::new(0),
        }
    }
}

impl Scanner for SpyScanner {
    fn scan_source(
        &self,
        source: &Source,
        storage: &dyn Storage,
        cancel: &AtomicBool,
    ) -> Result<ScanDiscovery> {
        self.scan_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.scan_source(source, storage, cancel)
    }

    fn list_scan_runs(&self, limit: i64) -> Result<Vec<localreel_media_contract::v1::ScanRun>> {
        self.inner.list_scan_runs(limit)
    }

    fn list_scan_issues(&self, limit: i64) -> Result<Vec<localreel_media_contract::v1::ScanIssue>> {
        self.inner.list_scan_issues(limit)
    }
}

/// Candidate scanner wired through a `SpyLibrary` (alt provider that still
/// applies through the library's `DiscoveryApply`).
pub fn spy_candidate(db: &Database, library: MediaLibrary) -> (Arc<SpyLibrary>, MediaScanner) {
    let spy = Arc::new(SpyLibrary::new(library));
    let scanner = MediaScanner::new(db.clone(), spy.clone());
    (spy, scanner)
}

/// A `DiscoveryCandidate` for a real file on disk (URI + canonical path).
pub fn candidate_for(root: &Path, relative: &str, size: i64, modified: i64) -> DiscoveryCandidate {
    let path = root.join(relative);
    DiscoveryCandidate {
        uri: MediaUri::Local(path.clone()).to_uri(),
        canonical_path: path.to_string_lossy().into_owned(),
        filename: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        file_size: size,
        modified_at: modified,
    }
}

/// Ids of media rows keyed by filename (deterministic order for H1/H3).
pub fn id_by_filename(db: &Database) -> BTreeMap<String, i64> {
    media_rows(db)
        .into_iter()
        .map(|row| (row.filename, row.id))
        .collect()
}

/// Simulate a source with the raw library `apply_discovery` (no scan history).
pub fn apply_batch(
    db: &Database,
    source: &Source,
    candidates: Vec<DiscoveryCandidate>,
) -> DiscoveryApplyReport {
    let library = MediaLibrary::new(db.clone())
        .with_derived_state(Arc::new(localreel_media::MediaDerivedState));
    library
        .apply_discovery(DiscoveryBatch {
            source_id: source.id,
            source_uri: source.uri.clone(),
            candidates,
            traversal: TraversalCompleteness::Complete,
            scanner: Some("media.scanner.local@1.0.0".into()),
        })
        .expect("apply discovery")
}

/// Read a file through `localreel-storage-local` (the T03 direct read path).
pub fn storage_read_bytes(root: &Path, relative: &str) -> Vec<u8> {
    let storage = LocalStorage::new([root.to_path_buf()]).expect("local storage");
    let uri = MediaUri::Local(root.join(relative));
    let mut reader = storage
        .open_range(&uri, 0, 1024 * 1024)
        .expect("open range");
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes).expect("read bytes");
    bytes
}

/// Read a file's raw bytes with std (T03 baseline comparison).
pub fn raw_bytes(root: &Path, relative: &str) -> Vec<u8> {
    std::fs::read(root.join(relative)).expect("read fixture bytes")
}
