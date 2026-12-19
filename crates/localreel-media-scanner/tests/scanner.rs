//! Scanner behaviour tests: walk/cancel/incompleteness/failure/history, the
//! library apply contract (spy), and the `media_library_unavailable` assembly.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use localreel_db::Database;
use localreel_foundation::error::{KernelError, Result};
use localreel_media_contract::v1::{
    DiscoveryApplyReport, DiscoveryBatch, Source, TraversalCompleteness,
};
use localreel_media_library::discovery::DiscoveryApply;
use localreel_media_library::legacy_media_scope;
use localreel_media_library::{LibraryForScanner, MediaLibrary};
use localreel_media_scanner::{MediaScanner, ScanStore, Scanner};
use localreel_storage_local::{FileStat, LocalStorage, MediaUri, Storage, StorageEntry};

struct Setup {
    _dir: tempfile::TempDir,
    db: Database,
    library: MediaLibrary,
    source: Source,
    root: PathBuf,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(root.join("Show")).unwrap();
    let root = root.canonicalize().unwrap();
    let db = Database::open(dir.path().join("scan.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    let library = MediaLibrary::new(db.clone());
    let source = library
        .insert_source(&MediaUri::Local(root.clone()).to_uri(), "local")
        .unwrap();
    Setup {
        _dir: dir,
        db,
        library,
        source,
        root,
    }
}

fn scanner(setup: &Setup) -> MediaScanner {
    let library: Arc<dyn LibraryForScanner> = Arc::new(setup.library.clone());
    MediaScanner::new(setup.db.clone(), library)
}

fn local_entry(root: &Path, relative: &str, size: u64, modified: i64) -> StorageEntry {
    let path = root.join(relative);
    StorageEntry {
        uri: MediaUri::Local(path.clone()).to_uri(),
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        is_dir: false,
        size,
        modified: Some(modified),
    }
}

fn remote_entry(uri: &str, name: &str) -> StorageEntry {
    StorageEntry {
        uri: uri.to_string(),
        name: name.to_string(),
        is_dir: false,
        size: 9,
        modified: Some(1),
    }
}

enum MockStat {
    Dir,
    NotDir,
    Fail,
}

struct MockStorage {
    stat: MockStat,
    entries: Vec<Result<StorageEntry>>,
    walk_fails: bool,
    cancel_after_first: Option<Arc<AtomicBool>>,
}

impl MockStorage {
    fn dir(entries: Vec<Result<StorageEntry>>) -> Self {
        Self {
            stat: MockStat::Dir,
            entries,
            walk_fails: false,
            cancel_after_first: None,
        }
    }
}

struct WalkIter {
    inner: std::vec::IntoIter<Result<StorageEntry>>,
    cancel: Option<Arc<AtomicBool>>,
    yielded: bool,
}

impl Iterator for WalkIter {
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
        Some(item)
    }
}

impl Storage for MockStorage {
    fn stat(&self, _uri: &MediaUri) -> Result<FileStat> {
        match self.stat {
            MockStat::Dir => Ok(FileStat {
                size: 0,
                modified: Some(0),
                is_dir: true,
            }),
            MockStat::NotDir => Ok(FileStat {
                size: 0,
                modified: Some(0),
                is_dir: false,
            }),
            MockStat::Fail => Err(KernelError::Storage("root is gone".into())),
        }
    }

    fn list(&self, _uri: &MediaUri) -> Result<Vec<StorageEntry>> {
        Ok(self
            .entries
            .iter()
            .filter_map(|entry| entry.as_ref().ok().cloned())
            .collect())
    }

    fn open_range(&self, _uri: &MediaUri, _start: u64, _len: u64) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(std::io::empty()))
    }

    fn walk(
        &self,
        _root: &MediaUri,
    ) -> Result<Box<dyn Iterator<Item = Result<StorageEntry>> + Send>> {
        if self.walk_fails {
            return Err(KernelError::Storage("walk exploded".into()));
        }
        Ok(Box::new(WalkIter {
            inner: self
                .entries
                .iter()
                .map(|entry| match entry {
                    Ok(entry) => Ok(entry.clone()),
                    Err(error) => {
                        let message = error.to_string();
                        let message = message
                            .strip_prefix("storage error: ")
                            .unwrap_or(&message)
                            .to_string();
                        Err(KernelError::Storage(message))
                    }
                })
                .collect::<Vec<_>>()
                .into_iter(),
            cancel: self.cancel_after_first.clone(),
            yielded: false,
        }))
    }
}

fn run_count(db: &Database) -> i64 {
    db.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM scan_runs", [], |r| r.get(0))?))
        .unwrap()
}

fn media_count(db: &Database) -> i64 {
    db.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?))
        .unwrap()
}

fn issue_count(db: &Database) -> i64 {
    db.with_read(|c| Ok(c.query_row("SELECT COUNT(*) FROM scan_issues", [], |r| r.get(0))?))
        .unwrap()
}

fn latest_run(db: &Database) -> (String, Option<i64>, i64, i64, i64, i64, i64) {
    db.with_read(|c| {
        Ok(c.query_row(
            "SELECT status, finished_at, discovered, added, unchanged, removed, failed
             FROM scan_runs ORDER BY id DESC LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?)
    })
    .unwrap()
}

#[test]
fn local_scan_collects_videos_through_storage_and_records_history() {
    let s = setup();
    std::fs::write(s.root.join("a.mp4"), b"aaaa").unwrap();
    std::fs::write(s.root.join("Show").join("ep01.mp4"), b"bbbbbb").unwrap();
    std::fs::write(s.root.join("notes.txt"), b"txt").unwrap();
    let storage = LocalStorage::new([s.root.clone()]).unwrap();
    let scanner = scanner(&s);
    let discovery = scanner
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.status, "completed");
    assert_eq!(discovery.discovered, 2);
    assert_eq!(discovery.added, 2);
    assert_eq!(
        (
            discovery.updated,
            discovery.unchanged,
            discovery.missing,
            discovery.failed
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(media_count(&s.db), 2);
    let (status, finished_at, discovered, added, unchanged, removed, failed) = latest_run(&s.db);
    assert_eq!(status, "completed");
    assert!(finished_at.is_some());
    assert_eq!(
        (discovered, added, unchanged, removed, failed),
        (2, 2, 0, 0, 0)
    );

    // Idempotent replay: no new rows, unchanged=2, no missing.
    let replay = scanner
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!((replay.added, replay.unchanged, replay.missing), (0, 2, 0));
    assert_eq!(media_count(&s.db), 2);

    // History read API: newest first, same shapes as the legacy scanner.
    let runs = scanner.list_scan_runs(10).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].id, replay.run_id);
    assert_eq!(runs[1].id, discovery.run_id);
    assert_eq!(runs[0].status, "completed");
    assert!(scanner.list_scan_issues(10).unwrap().is_empty());
    assert_eq!(runs[0].source_id, s.source.id);
    assert_eq!(runs[0].source_uri, s.source.uri);
}

#[test]
fn remote_entries_keep_their_uri_and_duplicates_are_deduplicated() {
    let s = setup();
    let entry = remote_entry("http://plugin.local/Show/ep01.mp4", "ep01.mp4");
    let storage = MockStorage::dir(vec![
        Ok(entry.clone()),
        Ok(entry),
        Ok(remote_entry(
            "http://plugin.local/Show/notes.txt",
            "notes.txt",
        )),
    ]);
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.discovered, 1);
    assert_eq!(discovery.added, 1);
    let row = s.library.list_media(10, 0).unwrap().pop().unwrap();
    assert_eq!(row.uri, "http://plugin.local/Show/ep01.mp4");
    assert_eq!(row.canonical_path, "http://plugin.local/Show/ep01.mp4");
    assert_eq!(row.series_title.as_deref(), Some("Show"));
    assert_eq!(row.episode, Some(1));
}

#[test]
fn cancel_before_and_during_the_walk_never_upserts_or_marks_missing() {
    let s = setup();
    // Seed one row that a complete scan would consider missing.
    let seeded = local_entry(&s.root, "Show/ep01.mp4", 4, 100);
    s.library
        .apply_discovery(DiscoveryBatch {
            source_id: s.source.id,
            source_uri: s.source.uri.clone(),
            candidates: vec![localreel_media_contract::v1::DiscoveryCandidate {
                uri: seeded.uri.clone(),
                canonical_path: s
                    .root
                    .join("Show")
                    .join("ep01.mp4")
                    .to_string_lossy()
                    .into_owned(),
                filename: "ep01.mp4".into(),
                file_size: 4,
                modified_at: 100,
            }],
            traversal: TraversalCompleteness::Complete,
            scanner: None,
        })
        .unwrap();

    // Canceled before the walk starts: no upsert, no missing, issue count 0.
    let storage = MockStorage::dir(vec![Ok(local_entry(&s.root, "a.mp4", 3, 10))]);
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(true))
        .unwrap();
    assert_eq!(discovery.status, "canceled");
    assert_eq!(discovery.discovered, 0);
    let (status, finished_at, discovered, added, _, removed, failed) = latest_run(&s.db);
    assert_eq!(status, "canceled");
    assert!(finished_at.is_some());
    assert_eq!((discovered, added, removed, failed), (0, 0, 0, 0));
    assert_eq!(media_count(&s.db), 1);
    assert!(s
        .library
        .get_media(1)
        .unwrap()
        .unwrap()
        .missing_at
        .is_none());

    // Canceled after the first entry: the collected candidate is reported but
    // nothing is applied and the seeded row is not marked missing.
    let cancel = Arc::new(AtomicBool::new(false));
    let storage = MockStorage {
        stat: MockStat::Dir,
        entries: vec![
            Ok(local_entry(&s.root, "a.mp4", 3, 10)),
            Ok(local_entry(&s.root, "b.mp4", 3, 10)),
        ],
        walk_fails: false,
        cancel_after_first: Some(cancel.clone()),
    };
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, cancel.as_ref())
        .unwrap();
    assert_eq!(discovery.status, "canceled");
    assert_eq!(discovery.discovered, 1);
    assert_eq!(discovery.added, 0);
    assert_eq!(media_count(&s.db), 1);
    assert!(s
        .library
        .get_media(1)
        .unwrap()
        .unwrap()
        .missing_at
        .is_none());
    let (status, _, discovered, added, _, removed, failed) = latest_run(&s.db);
    assert_eq!(status, "canceled");
    assert_eq!((discovered, added, removed, failed), (1, 0, 0, 0));

    // History says canceled; the seeded row is untouched.
    assert_eq!(
        scanner(&s).list_scan_runs(10).unwrap()[0].status,
        "canceled"
    );
}

#[test]
fn incomplete_walk_applies_seen_candidates_but_never_marks_missing() {
    let s = setup();
    // Seed two rows through a complete scan; one of them will be unseen now.
    let seeded = [
        local_entry(&s.root, "Show/ep01.mp4", 4, 100),
        local_entry(&s.root, "Show/ep02.mp4", 4, 100),
    ];
    let candidates: Vec<_> = seeded
        .iter()
        .map(|entry| localreel_media_contract::v1::DiscoveryCandidate {
            uri: entry.uri.clone(),
            canonical_path: s
                .root
                .join("Show")
                .join(&entry.name)
                .to_string_lossy()
                .into_owned(),
            filename: entry.name.clone(),
            file_size: 4,
            modified_at: 100,
        })
        .collect();
    s.library
        .apply_discovery(DiscoveryBatch {
            source_id: s.source.id,
            source_uri: s.source.uri.clone(),
            candidates,
            traversal: TraversalCompleteness::Complete,
            scanner: None,
        })
        .unwrap();
    let storage = MockStorage::dir(vec![
        Ok(seeded[0].clone()),
        Err(KernelError::Storage(
            "cannot read directory entry: denied".into(),
        )),
        Ok(local_entry(&s.root, "Show/ep03.mp4", 7, 300)),
    ]);
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.status, "completed_with_errors");
    assert_eq!(discovery.discovered, 2);
    assert_eq!(discovery.unchanged, 1);
    assert_eq!(discovery.added, 1);
    assert_eq!(
        discovery.missing, 0,
        "an incomplete traversal never marks missing"
    );
    assert_eq!(discovery.failed, 1);
    assert_eq!(media_count(&s.db), 3);
    let issues = scanner(&s).list_scan_issues(10).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].path, s.source.uri);
    assert_eq!(
        issues[0].message,
        "failed to read directory entry: storage error: cannot read directory entry: denied"
    );
    let missing: i64 =
        s.db.with_read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM media WHERE missing_at IS NOT NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(missing, 0, "the unseen ep02 row stays visible");
}

#[test]
fn failed_runs_record_one_issue_and_leave_media_untouched() {
    let s = setup();
    // stat failure
    let storage = MockStorage {
        stat: MockStat::Fail,
        entries: Vec::new(),
        walk_fails: false,
        cancel_after_first: None,
    };
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.status, "failed");
    assert_eq!(
        (discovery.discovered, discovery.added, discovery.failed),
        (0, 0, 1)
    );
    let (status, finished_at, discovered, added, unchanged, removed, failed) = latest_run(&s.db);
    assert_eq!(status, "failed");
    assert!(finished_at.is_some());
    assert_eq!(
        (discovered, added, unchanged, removed, failed),
        (0, 0, 0, 0, 1)
    );
    assert_eq!(media_count(&s.db), 0);
    let issues = scanner(&s).list_scan_issues(10).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].path, s.source.uri);
    assert_eq!(
        issues[0].message,
        "source root is unavailable: storage error: root is gone"
    );

    // non-directory root
    let storage = MockStorage {
        stat: MockStat::NotDir,
        entries: Vec::new(),
        walk_fails: false,
        cancel_after_first: None,
    };
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.status, "failed");
    assert_eq!(
        scanner(&s).list_scan_issues(10).unwrap()[0].message,
        "source root is not a directory"
    );

    // walk failure
    let storage = MockStorage {
        stat: MockStat::Dir,
        entries: Vec::new(),
        walk_fails: true,
        cancel_after_first: None,
    };
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.status, "failed");
    assert_eq!(
        scanner(&s).list_scan_issues(10).unwrap()[0].message,
        "cannot walk source root: storage error: walk exploded"
    );
    assert_eq!(media_count(&s.db), 0);
    assert_eq!(run_count(&s.db), 3);
}

#[test]
fn source_validation_failures_happen_before_any_run_row() {
    let s = setup();
    let storage = MockStorage::dir(vec![]);
    // Unknown source id.
    let mut ghost = s.source.clone();
    ghost.id = 999;
    let error = scanner(&s)
        .scan_source(&ghost, &storage, &AtomicBool::new(false))
        .unwrap_err();
    assert!(matches!(error, KernelError::NotFound(_)), "{error:?}");
    // Source URI mismatch.
    let mut drifted = s.source.clone();
    drifted.uri = "file:///somewhere/else".into();
    let error = scanner(&s)
        .scan_source(&drifted, &storage, &AtomicBool::new(false))
        .unwrap_err();
    assert!(matches!(error, KernelError::Conflict(_)), "{error:?}");
    assert_eq!(run_count(&s.db), 0);
    assert_eq!(media_count(&s.db), 0);
}

#[test]
fn conflicts_become_issues_with_legacy_message_and_failed_count() {
    let s = setup();
    let foreign_root = s.root.join("other");
    std::fs::create_dir_all(&foreign_root).unwrap();
    let foreign = s
        .library
        .insert_source(&MediaUri::Local(foreign_root).to_uri(), "local")
        .unwrap();
    let foreign_uri = "http://plugin.local/Show/ep01.mp4".to_string();
    s.library
        .apply_discovery(DiscoveryBatch {
            source_id: foreign.id,
            source_uri: foreign.uri.clone(),
            candidates: vec![localreel_media_contract::v1::DiscoveryCandidate {
                uri: foreign_uri.clone(),
                canonical_path: foreign_uri.clone(),
                filename: "ep01.mp4".into(),
                file_size: 9,
                modified_at: 1,
            }],
            traversal: TraversalCompleteness::Complete,
            scanner: None,
        })
        .unwrap();
    let storage = MockStorage::dir(vec![Ok(remote_entry(&foreign_uri, "ep01.mp4"))]);
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.status, "completed_with_errors");
    assert_eq!(discovery.discovered, 1);
    assert_eq!(discovery.added, 0);
    assert_eq!(discovery.failed, 1);
    assert_eq!(
        media_count(&s.db),
        1,
        "no duplicate row for the conflicted uri"
    );
    let issues = scanner(&s).list_scan_issues(10).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].path, foreign_uri);
    assert_eq!(
        issues[0].message,
        format!("already indexed by source {}", foreign.id)
    );
    let owner: i64 =
        s.db.with_read(|c| {
            Ok(c.query_row(
                "SELECT source_id FROM media WHERE uri = ?1",
                [&foreign_uri],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(owner, foreign.id);
}

#[test]
fn apply_error_propagates_and_leaves_the_run_running_like_the_legacy_scanner() {
    let s = setup();
    struct FailingLibrary {
        source: Source,
    }
    impl DiscoveryApply for FailingLibrary {
        fn apply_discovery(&self, _batch: DiscoveryBatch) -> Result<DiscoveryApplyReport> {
            Err(KernelError::Media("apply exploded".into()))
        }
    }
    impl LibraryForScanner for FailingLibrary {
        fn get_source(&self, id: i64) -> Result<Option<Source>> {
            Ok((id == self.source.id).then(|| self.source.clone()))
        }
        fn probe_candidate_ids(&self, _source_id: i64) -> Result<Vec<i64>> {
            Ok(Vec::new())
        }
    }
    let library = Arc::new(FailingLibrary {
        source: s.source.clone(),
    });
    let scanner = MediaScanner::new(s.db.clone(), library);
    let storage = MockStorage::dir(vec![Ok(local_entry(&s.root, "a.mp4", 3, 10))]);
    let error = scanner
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap_err();
    assert!(matches!(error, KernelError::Media(_)), "{error:?}");
    assert_eq!(media_count(&s.db), 0);
    let (status, finished_at) =
        s.db.with_read(|c| {
            Ok(c.query_row(
                "SELECT status, finished_at FROM scan_runs ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(status, "running");
    assert_eq!(finished_at, None);
    assert_eq!(issue_count(&s.db), 0);
}

#[test]
fn spy_library_proves_the_scanner_only_sends_a_batch_and_never_writes_media() {
    let s = setup();
    struct SpyLibrary {
        inner: MediaLibrary,
        batches: Mutex<Vec<DiscoveryBatch>>,
    }
    impl DiscoveryApply for SpyLibrary {
        fn apply_discovery(&self, batch: DiscoveryBatch) -> Result<DiscoveryApplyReport> {
            self.batches.lock().unwrap().push(batch.clone());
            self.inner.apply_discovery(batch)
        }
    }
    impl LibraryForScanner for SpyLibrary {
        fn get_source(&self, id: i64) -> Result<Option<Source>> {
            self.inner.get_source(id)
        }
        fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>> {
            self.inner.probe_candidate_ids(source_id)
        }
    }
    let spy = Arc::new(SpyLibrary {
        inner: s.library.clone(),
        batches: Mutex::new(Vec::new()),
    });
    let scanner = MediaScanner::new(s.db.clone(), spy.clone());
    let storage = MockStorage::dir(vec![
        Ok(local_entry(&s.root, "movie.mp4", 3, 10)),
        Ok(local_entry(&s.root, "Show/ep01.mp4", 4, 20)),
    ]);
    let discovery = scanner
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.added, 2);
    let batches = spy.batches.lock().unwrap();
    assert_eq!(batches.len(), 1, "one batch per scan");
    let batch = &batches[0];
    assert_eq!(batch.source_id, s.source.id);
    assert_eq!(batch.source_uri, s.source.uri);
    assert_eq!(batch.traversal, TraversalCompleteness::Complete);
    assert_eq!(batch.candidates.len(), 2);
    assert_eq!(batch.candidates[0].filename, "movie.mp4");
    assert_eq!(batch.candidates[1].filename, "ep01.mp4");
    assert_eq!(batch.scanner.as_deref(), Some("media.scanner.local@1.0.0"));
    // The spy only forwards; the media rows exist because the library wrote them.
    assert_eq!(media_count(&s.db), 2);
}

#[test]
fn assemble_reports_media_library_unavailable_without_any_write() {
    let s = setup();
    let error = MediaScanner::assemble(s.db.clone(), None).unwrap_err();
    assert_eq!(error.code, "media_library_unavailable");
    assert!(error.to_string().contains("media_library_unavailable"));
    assert_eq!(run_count(&s.db), 0);
    assert_eq!(media_count(&s.db), 0);
    // With a library the assembly succeeds and behaves normally.
    let library: Arc<dyn LibraryForScanner> = Arc::new(s.library.clone());
    let assembled = MediaScanner::assemble(s.db.clone(), Some(library)).unwrap();
    let storage = MockStorage::dir(vec![Ok(local_entry(&s.root, "a.mp4", 3, 10))]);
    let discovery = assembled
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.added, 1);
}

#[test]
fn scan_gates_probe_work_by_leaving_missing_rows_out_of_candidates() {
    let s = setup();
    let storage = MockStorage::dir(vec![Ok(local_entry(&s.root, "Show/ep01.mp4", 4, 100))]);
    scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(s.library.probe_candidate_ids(s.source.id).unwrap(), vec![1]);
    // Remove the file: a complete empty scan marks it missing.
    let empty = MockStorage::dir(Vec::new());
    let discovery = scanner(&s)
        .scan_source(&s.source, &empty, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.missing, 1);
    assert!(s
        .library
        .probe_candidate_ids(s.source.id)
        .unwrap()
        .is_empty());
    // Restore: the row becomes a probe candidate again, with the same id.
    let discovery = scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.unchanged, 1);
    assert_eq!(s.library.probe_candidate_ids(s.source.id).unwrap(), vec![1]);
}

#[test]
fn history_is_readable_through_the_store_without_a_running_scanner() {
    let s = setup();
    let store = ScanStore::new(s.db.clone());
    let run_id = store.start_run(&s.source).unwrap();
    store
        .finish_run(
            run_id,
            "completed_with_errors",
            localreel_media_scanner::ScanCounts {
                discovered: 2,
                added: 2,
                failed: 1,
                ..Default::default()
            },
            &[("file:///bad.mp4".into(), "invalid media uri: bad".into())],
        )
        .unwrap();
    // No scanner instance exists; history is still readable (T19/stop-scanning).
    let runs = store.list_runs(10).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "completed_with_errors");
    assert_eq!(runs[0].added, 2);
    assert_eq!(runs[0].failed, 1);
    let issues = store.list_issues(10).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].run_id, run_id);
    assert_eq!(issues[0].source_id, s.source.id);
    assert_eq!(issues[0].path, "file:///bad.mp4");
    assert_eq!(store.list_runs(1).unwrap().len(), 1);
    assert_eq!(
        store.list_runs(0).unwrap().len(),
        1,
        "limit is clamped to >=1"
    );
}

#[test]
fn scanner_trait_object_delegates_to_the_same_behaviour() {
    let s = setup();
    std::fs::write(s.root.join("a.mp4"), b"aaaa").unwrap();
    let storage = LocalStorage::new([s.root.clone()]).unwrap();
    let scanner = scanner(&s);
    let dynamic: &dyn Scanner = &scanner;
    let discovery = dynamic
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(discovery.added, 1);
    assert_eq!(dynamic.list_scan_runs(5).unwrap().len(), 1);
    assert!(dynamic.list_scan_issues(5).unwrap().is_empty());
}

fn table_rows(db: &Database, table: &str) -> i64 {
    db.with_read(|connection| {
        Ok(
            connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })?,
        )
    })
    .unwrap()
}

#[test]
fn runtime_snapshot_shows_only_library_and_scanner_tables_change() {
    let s = setup();
    std::fs::write(s.root.join("a.mp4"), b"aaaa").unwrap();
    let sources_before: Vec<(i64, String, String)> =
        s.db.with_read(|c| {
            let mut statement = c.prepare("SELECT id, uri, kind FROM sources ORDER BY id")?;
            let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();
    for table in [
        "media",
        "media_fts",
        "media_state",
        "media_variants",
        "media_tracks",
        "scan_runs",
        "scan_issues",
    ] {
        assert_eq!(table_rows(&s.db, table), 0, "{table} must start empty");
    }
    let storage = LocalStorage::new([s.root.clone()]).unwrap();
    scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();

    // Library owns `media` (+ FTS triggers); scanner owns `scan_runs`.
    assert_eq!(table_rows(&s.db, "media"), 1);
    assert_eq!(table_rows(&s.db, "media_fts"), 1);
    assert_eq!(table_rows(&s.db, "scan_runs"), 1);
    assert_eq!(table_rows(&s.db, "scan_issues"), 0);
    // The scanner never wrote the other owners' tables.
    for table in ["media_state", "media_variants", "media_tracks"] {
        assert_eq!(table_rows(&s.db, table), 0, "{table} must stay untouched");
    }
    let sources_after: Vec<(i64, String, String)> =
        s.db.with_read(|c| {
            let mut statement = c.prepare("SELECT id, uri, kind FROM sources ORDER BY id")?;
            let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(sources_before, sources_after);
    let media_before: (i64, String, i64, i64, Option<i64>) =
        s.db.with_read(|c| {
            Ok(c.query_row(
                "SELECT id, uid, file_size, modified_at, missing_at FROM media WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?)
        })
        .unwrap();

    // Re-scan: the media row is identical (no duplicate/no spurious update),
    // only scan history grows.
    scanner(&s)
        .scan_source(&s.source, &storage, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(table_rows(&s.db, "media"), 1);
    assert_eq!(table_rows(&s.db, "scan_runs"), 2);
    let media_after: (i64, String, i64, i64, Option<i64>) =
        s.db.with_read(|c| {
            Ok(c.query_row(
                "SELECT id, uid, file_size, modified_at, missing_at FROM media WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?)
        })
        .unwrap();
    assert_eq!(media_before, media_after);
}
