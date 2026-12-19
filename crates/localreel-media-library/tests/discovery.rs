//! Discovery apply, probe publication and T02 invariant tests for the library.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use localreel_db::Database;
use localreel_foundation::error::{KernelError, Result};
use localreel_media_contract::v1::{
    DiscoveryBatch, DiscoveryCandidate, Media, ProbeSnapshot, ProbeTrack, Source,
    TraversalCompleteness,
};
use localreel_media_library::discovery::{DiscoveryApply, SERIES_REV};
use localreel_media_library::legacy_media_scope;
use localreel_media_library::ports::{DerivedStatePort, InvalidationScope};
use localreel_media_library::MediaLibrary;
use localreel_storage_local::MediaUri;
use rusqlite::Connection;

struct SpyPort {
    calls: Mutex<Vec<String>>,
    in_transaction: AtomicBool,
    fail_invalidate: bool,
    fail_tracks: bool,
}

impl SpyPort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            in_transaction: AtomicBool::new(true),
            fail_invalidate: false,
            fail_tracks: false,
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            in_transaction: AtomicBool::new(true),
            fail_invalidate: true,
            fail_tracks: true,
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl DerivedStatePort for SpyPort {
    fn invalidate_media(
        &self,
        tx: &Connection,
        media_id: i64,
        scope: InvalidationScope,
    ) -> Result<()> {
        self.in_transaction
            .fetch_and(!tx.is_autocommit(), Ordering::Relaxed);
        self.calls
            .lock()
            .unwrap()
            .push(format!("invalidate:{media_id}:{scope:?}"));
        if self.fail_invalidate {
            return Err(KernelError::Media("injected invalidation failure".into()));
        }
        Ok(())
    }

    fn replace_embedded_tracks(
        &self,
        tx: &Connection,
        media_id: i64,
        probe: &ProbeSnapshot,
    ) -> Result<usize> {
        self.in_transaction
            .fetch_and(!tx.is_autocommit(), Ordering::Relaxed);
        self.calls
            .lock()
            .unwrap()
            .push(format!("tracks:{media_id}:{}", probe.tracks.len()));
        if self.fail_tracks {
            return Err(KernelError::Media("injected track failure".into()));
        }
        Ok(probe.tracks.len())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: Database,
    library: MediaLibrary,
    source: Source,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(root.join("Show")).unwrap();
    let root = root.canonicalize().unwrap();
    let db = Database::open(dir.path().join("m.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    let library = MediaLibrary::new(db.clone());
    let uri = MediaUri::Local(root.clone()).to_uri();
    let source = library.insert_source(&uri, "local").unwrap();
    Fixture {
        _dir: dir,
        db,
        library,
        source,
        root,
    }
}

fn candidate(
    root: &std::path::Path,
    relative: &str,
    size: i64,
    modified: i64,
) -> DiscoveryCandidate {
    let path = root.join(relative);
    DiscoveryCandidate {
        uri: MediaUri::Local(path.clone()).to_uri(),
        canonical_path: path.to_string_lossy().into_owned(),
        filename: path.file_name().unwrap().to_string_lossy().into_owned(),
        file_size: size,
        modified_at: modified,
    }
}

fn batch(source: &Source, candidates: Vec<DiscoveryCandidate>) -> DiscoveryBatch {
    DiscoveryBatch {
        source_id: source.id,
        source_uri: source.uri.clone(),
        candidates,
        traversal: TraversalCompleteness::Complete,
        scanner: Some("media.scanner.local@1.0.0".into()),
    }
}

fn probe(duration: Option<f64>, tracks: usize) -> ProbeSnapshot {
    ProbeSnapshot {
        duration,
        width: Some(1920),
        height: Some(1080),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate: Some(1_000_000),
        tracks: (0..tracks)
            .map(|index| ProbeTrack {
                stream_index: index as i64 + 1,
                format: Some("aac".into()),
                language: Some("eng".into()),
                title: None,
                channels: Some(2),
                is_default: index == 0,
                is_forced: false,
            })
            .collect(),
    }
}

fn fast_forward_media(db: &Database, id: i64, missing: Option<i64>) {
    db.with_write(|connection| {
        connection.execute(
            "UPDATE media SET missing_at = ?1 WHERE id = ?2",
            rusqlite::params![missing, id],
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn add_in_order_then_idempotent_replay() {
    let f = fixture();
    let batch = batch(
        &f.source,
        vec![
            candidate(&f.root, "movie.mp4", 10, 100),
            candidate(&f.root, "Show/ep01.mp4", 20, 200),
            candidate(&f.root, "Show/ep02.mkv", 30, 300),
        ],
    );
    let report = f.library.apply_discovery(batch.clone()).unwrap();
    assert_eq!(report.discovered, 3);
    assert_eq!(report.added, 3);
    assert_eq!(
        (report.updated, report.unchanged, report.missing),
        (0, 0, 0)
    );
    assert!(report.conflicts.is_empty());
    assert_eq!(report.duplicates, 0);

    // Candidate order decides new row ids; legacy fields match scan.rs.
    let rows =
        f.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, uid, filename, title, series_key, series_title, episode, is_extra,
                        series_rev, file_size, modified_at, missing_at
                 FROM media ORDER BY id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].0, 1);
    assert_eq!(rows[1].0, 2);
    assert_eq!(rows[2].0, 3);
    assert!(!rows[0].1.is_empty());
    assert_ne!(rows[0].1, rows[1].1);
    assert_eq!(rows[0].2, "movie.mp4");
    assert_eq!(rows[0].3.as_deref(), Some("movie"));
    assert_eq!(rows[0].4, None, "a file in the source root is not a show");
    assert_eq!(rows[0].5, None);
    // Root files still parse an episode/extras flag.
    assert_eq!(rows[0].8, SERIES_REV);
    assert_eq!(rows[1].2, "ep01.mp4");
    assert_eq!(rows[1].3.as_deref(), Some("ep01"));
    assert_eq!(
        rows[1].4.as_deref().map(|key| key.ends_with("/show")),
        Some(true)
    );
    assert_eq!(rows[1].5.as_deref(), Some("Show"));
    assert_eq!(rows[1].6, Some(1));
    assert_eq!(rows[1].7, 0);
    assert_eq!(rows[1].9, 20);
    assert_eq!(rows[1].10, 200);
    assert_eq!(rows[1].11, None);

    // Replay: unchanged, no duplicate rows, no missing.
    let second = f.library.apply_discovery(batch).unwrap();
    assert_eq!(second.discovered, 3);
    assert_eq!((second.added, second.updated, second.unchanged), (0, 0, 3));
    assert_eq!(second.missing, 0);
    let count: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn conflicts_and_duplicates_are_reported_not_errors() {
    let f = fixture();
    let other = f
        .library
        .insert_source(&MediaUri::Local(f.root.join("other")).to_uri(), "local")
        .unwrap();
    let foreign = candidate(&f.root, "other/foreign.mp4", 5, 50);
    let mut foreign_batch = batch(&other, vec![foreign.clone()]);
    let foreign_report = f.library.apply_discovery(foreign_batch.clone()).unwrap();
    assert_eq!(foreign_report.added, 1);
    foreign_batch.traversal = TraversalCompleteness::Complete;

    let fresh = candidate(&f.root, "movie.mp4", 10, 100);
    let report = f
        .library
        .apply_discovery(batch(
            &f.source,
            vec![
                fresh.clone(),
                foreign.clone(),
                fresh,
                candidate(&f.root, "Show/ep01.mp4", 20, 200),
            ],
        ))
        .unwrap();
    assert_eq!(
        report.discovered, 3,
        "unique candidates include the conflict"
    );
    assert_eq!(report.duplicates, 1);
    assert_eq!(report.added, 2);
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].uri, foreign.uri);
    assert_eq!(report.conflicts[0].source_id, other.id);
    assert_eq!(
        report.conflicts[0].message,
        format!("already indexed by source {}", other.id)
    );
    let foreign_owner: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT source_id FROM media WHERE uri = ?1",
                [&foreign.uri],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(foreign_owner, other.id, "the foreign row keeps its owner");
    let count: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 3);
    // The foreign source's own row must not become missing because another
    // source's batch mentioned its URI.
    f.library.apply_discovery(foreign_batch).unwrap();
    let missing: Option<i64> =
        f.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT missing_at FROM media WHERE uri = ?1",
                [&foreign.uri],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(missing, None);
}

#[test]
fn fingerprint_change_invalidates_through_the_port_in_the_same_transaction() {
    let f = fixture();
    let spy = SpyPort::new();
    let library = MediaLibrary::new(f.db.clone()).with_derived_state(spy.clone());
    let initial = batch(&f.source, vec![candidate(&f.root, "movie.mp4", 10, 100)]);
    library.apply_discovery(initial).unwrap();
    let media = library.get_media(1).unwrap().unwrap();
    let applied = library
        .apply_probe_report(&media, &probe(Some(60.0), 1))
        .unwrap();
    assert!(applied.applied);
    assert!(!applied.deferred_invalidation);
    assert_eq!(spy.calls(), vec!["tracks:1:1"]);

    // Simulate artifacts/tracks rows owned by 18c; the spy port is what clears
    // them in production, here we only prove the calls and transaction.
    f.db.with_write(|connection| {
        connection.execute(
            "UPDATE media SET thumbnail_path = 'thumb.jpg' WHERE id = 1",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let changed = batch(&f.source, vec![candidate(&f.root, "movie.mp4", 11, 101)]);
    let report = library.apply_discovery(changed).unwrap();
    assert_eq!(report.updated, 1);
    assert_eq!(report.invalidated_variants, 1);
    assert_eq!(report.invalidated_tracks, 1);
    assert!(!report.deferred_invalidation);
    assert_eq!(
        spy.calls(),
        vec![
            "tracks:1:1",
            "invalidate:1:Variants",
            "invalidate:1:EmbeddedTracks"
        ]
    );
    assert!(
        spy.in_transaction.load(Ordering::Relaxed),
        "the port ran inside the library's transaction"
    );
    let row = library.get_media(1).unwrap().unwrap();
    assert_eq!(row.file_size, 11);
    assert_eq!(row.modified_at, 101);
    assert_eq!(
        row.duration, None,
        "probe fields reset on fingerprint change"
    );
    assert_eq!(row.thumbnail_path, None);
    assert_eq!(row.missing_at, None);
}

#[test]
fn fingerprint_change_without_owner_reports_deferred_invalidation() {
    let f = fixture();
    f.library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "movie.mp4", 10, 100)],
        ))
        .unwrap();
    let report = f
        .library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "movie.mp4", 20, 200)],
        ))
        .unwrap();
    assert_eq!(report.updated, 1);
    assert_eq!(report.invalidated_variants, 0);
    assert_eq!(report.invalidated_tracks, 0);
    assert!(report.deferred_invalidation);
    let row = f.library.get_media(1).unwrap().unwrap();
    assert_eq!(row.file_size, 20);
}

#[test]
fn incomplete_traversal_upserts_but_never_marks_missing() {
    let f = fixture();
    f.library
        .apply_discovery(batch(
            &f.source,
            vec![
                candidate(&f.root, "movie.mp4", 10, 100),
                candidate(&f.root, "Show/ep01.mp4", 20, 200),
            ],
        ))
        .unwrap();
    // Entry error: one known candidate + one new, traversal incomplete.
    let mut incomplete = batch(
        &f.source,
        vec![
            candidate(&f.root, "movie.mp4", 10, 100),
            candidate(&f.root, "Show/ep02.mkv", 30, 300),
        ],
    );
    incomplete.traversal = TraversalCompleteness::Incomplete;
    let report = f.library.apply_discovery(incomplete).unwrap();
    assert_eq!(report.unchanged, 1);
    assert_eq!(report.added, 1);
    assert_eq!(report.missing, 0, "an incomplete walk cannot hide media");
    let missing_count: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM media WHERE missing_at IS NOT NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(missing_count, 0);

    // A complete empty batch (e.g. every file removed) marks all unseen rows.
    let report = f
        .library
        .apply_discovery(batch(&f.source, Vec::new()))
        .unwrap();
    assert_eq!(report.missing, 3);
    let rows: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM media WHERE missing_at IS NOT NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rows, 3);
    // Missing rows stay rows: nothing is deleted.
    let total: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(total, 3);

    // The same complete replay does not count missing a second time.
    let replay = f
        .library
        .apply_discovery(batch(&f.source, Vec::new()))
        .unwrap();
    assert_eq!(replay.missing, 0);
    // An incomplete empty batch marks nothing.
    let mut incomplete_empty = batch(&f.source, Vec::new());
    incomplete_empty.traversal = TraversalCompleteness::Incomplete;
    assert_eq!(
        f.library.apply_discovery(incomplete_empty).unwrap().missing,
        0
    );
}

#[test]
fn complete_rescan_clears_missing_and_keeps_user_state() {
    let f = fixture();
    let candidate = candidate(&f.root, "Show/ep01.mp4", 20, 200);
    f.library
        .apply_discovery(batch(&f.source, vec![candidate.clone()]))
        .unwrap();
    // Simulate the user's favorite/progress (T19 writer; not the library).
    f.db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (1, 1, 1, 1, 42.5, 100.0, 7)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    f.library
        .apply_discovery(batch(&f.source, Vec::new()))
        .unwrap();
    assert!(f
        .library
        .get_media(1)
        .unwrap()
        .unwrap()
        .missing_at
        .is_some());
    assert!(f
        .library
        .probe_candidate_ids(f.source.id)
        .unwrap()
        .is_empty());
    let report = f
        .library
        .apply_discovery(batch(&f.source, vec![candidate]))
        .unwrap();
    assert_eq!(report.unchanged, 1);
    let row = f.library.get_media(1).unwrap().unwrap();
    assert_eq!(row.missing_at, None);
    assert_eq!(row.id, 1);
    let state: (i64, f64) =
        f.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT favorite, position FROM media_state WHERE media_id = 1 AND user_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(state, (1, 42.5));
    assert_eq!(f.library.probe_candidate_ids(f.source.id).unwrap(), vec![1]);
}

#[test]
fn old_series_rows_are_backfilled_without_counting_as_updated() {
    let f = fixture();
    // A row created by an older parser: wrong series columns, series_rev 0.
    f.db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media (uid, source_id, uri, canonical_path, filename, title, series_key, series_title, episode, is_extra, series_rev, file_size, modified_at, created_at, updated_at)
             VALUES ('old-uid', 1, ?1, ?2, 'ep07.mp4', 'ep07', 'stale/key', 'Stale', NULL, 0, 0, 20, 200, 5, 5)",
            rusqlite::params![
                MediaUri::Local(f.root.join("Show/ep07.mp4")).to_uri(),
                f.root.join("Show/ep07.mp4").to_string_lossy(),
            ],
        )?;
        Ok(())
    })
    .unwrap();
    let report = f
        .library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "Show/ep07.mp4", 20, 200)],
        ))
        .unwrap();
    assert_eq!(report.unchanged, 1);
    let row = f.library.get_media(1).unwrap().unwrap();
    assert_eq!(row.series_title.as_deref(), Some("Show"));
    assert_eq!(
        row.series_key.as_deref().map(|key| key.ends_with("/show")),
        Some(true)
    );
    assert_eq!(row.episode, Some(7));
    let rev: i64 =
        f.db.with_read(|connection| {
            Ok(
                connection.query_row("SELECT series_rev FROM media WHERE id = 1", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(rev, SERIES_REV);
}

#[test]
fn source_snapshot_mismatch_is_rejected_without_changes() {
    let f = fixture();
    let mut wrong_uri = batch(&f.source, vec![candidate(&f.root, "movie.mp4", 10, 100)]);
    wrong_uri.source_uri = "file:///somewhere/else".into();
    let error = f.library.apply_discovery(wrong_uri).unwrap_err();
    assert!(matches!(error, KernelError::Conflict(_)), "{error:?}");
    let mut missing_source = batch(&f.source, vec![candidate(&f.root, "movie.mp4", 10, 100)]);
    missing_source.source_id = 999;
    let error = f.library.apply_discovery(missing_source).unwrap_err();
    assert!(matches!(error, KernelError::NotFound(_)), "{error:?}");
    let count: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn a_port_error_rolls_back_the_whole_batch() {
    let f = fixture();
    let spy = SpyPort::new();
    let library = MediaLibrary::new(f.db.clone()).with_derived_state(spy);
    library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "Show/ep01.mp4", 20, 200)],
        ))
        .unwrap();
    let failing = SpyPort::failing();
    let library = MediaLibrary::new(f.db.clone()).with_derived_state(failing);
    let mut changed = batch(
        &f.source,
        vec![
            candidate(&f.root, "Show/ep01.mp4", 99, 999),
            candidate(&f.root, "Show/ep02.mp4", 30, 300),
        ],
    );
    changed.traversal = TraversalCompleteness::Complete;
    let error = library.apply_discovery(changed).unwrap_err();
    assert!(matches!(error, KernelError::Media(_)), "{error:?}");
    // Neither the update nor the new insert survived the rollback.
    let row = library.get_media(1).unwrap().unwrap();
    assert_eq!((row.file_size, row.modified_at), (20, 200));
    let count: i64 =
        f.db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn probe_guard_requires_current_fingerprint_and_a_present_file() {
    let f = fixture();
    let spy = SpyPort::new();
    let library = MediaLibrary::new(f.db.clone()).with_derived_state(spy.clone());
    library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "Show/ep01.mp4", 20, 200)],
        ))
        .unwrap();
    let current = library.get_media(1).unwrap().unwrap();
    assert!(library
        .apply_probe(&current, &probe(Some(60.0), 2))
        .unwrap());
    assert_eq!(library.get_media(1).unwrap().unwrap().duration, Some(60.0));

    // A stale snapshot (old fingerprint) cannot overwrite, and does not touch
    // the embedded tracks or replace the newer probe.
    let mut stale = current.clone();
    stale.file_size = 19;
    let before = spy.calls().len();
    assert!(!library.apply_probe(&stale, &probe(Some(1.0), 5)).unwrap());
    assert_eq!(library.get_media(1).unwrap().unwrap().duration, Some(60.0));
    assert_eq!(spy.calls().len(), before, "no track replacement when stale");

    // A row marked missing by a complete scan rejects a late probe.
    library
        .apply_discovery(batch(&f.source, Vec::new()))
        .unwrap();
    assert!(library.get_media(1).unwrap().unwrap().missing_at.is_some());
    let before = spy.calls().len();
    assert!(!library.apply_probe(&current, &probe(Some(9.0), 1)).unwrap());
    let after = library.get_media(1).unwrap().unwrap();
    assert_eq!(after.duration, Some(60.0));
    assert!(after.missing_at.is_some());
    assert_eq!(spy.calls().len(), before);
    assert!(library.probe_candidate_ids(f.source.id).unwrap().is_empty());
}

#[test]
fn a_probe_port_error_rolls_back_the_media_update() {
    let f = fixture();
    f.library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "Show/ep01.mp4", 20, 200)],
        ))
        .unwrap();
    let failing = SpyPort::failing();
    let library = MediaLibrary::new(f.db.clone()).with_derived_state(failing);
    let current = library.get_media(1).unwrap().unwrap();
    let error = library
        .apply_probe_report(&current, &probe(Some(60.0), 1))
        .unwrap_err();
    assert!(matches!(error, KernelError::Media(_)), "{error:?}");
    let row = library.get_media(1).unwrap().unwrap();
    assert_eq!(
        row.duration, None,
        "the guarded media update rolled back too"
    );
}

#[test]
fn probe_without_a_derived_owner_updates_media_and_defers_tracks() {
    let f = fixture();
    f.library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "Show/ep01.mp4", 20, 200)],
        ))
        .unwrap();
    let current = f.library.get_media(1).unwrap().unwrap();
    let report = f
        .library
        .apply_probe_report(&current, &probe(Some(60.0), 3))
        .unwrap();
    assert!(report.applied);
    assert_eq!(report.tracks_written, 0);
    assert!(report.deferred_invalidation);
    assert_eq!(
        f.library.get_media(1).unwrap().unwrap().duration,
        Some(60.0)
    );
}

#[test]
fn missing_candidates_are_ignored_by_probe_and_can_come_back() {
    let f = fixture();
    let c = candidate(&f.root, "Show/ep01.mp4", 20, 200);
    f.library
        .apply_discovery(batch(&f.source, vec![c.clone()]))
        .unwrap();
    let row = f.library.get_media(1).unwrap().unwrap();
    assert_eq!(f.library.probe_candidate_ids(f.source.id).unwrap(), vec![1]);
    fast_forward_media(&f.db, 1, Some(123));
    assert!(f
        .library
        .probe_candidate_ids(f.source.id)
        .unwrap()
        .is_empty());
    f.library
        .apply_discovery(batch(&f.source, vec![c]))
        .unwrap();
    assert_eq!(row.id, 1);
    assert_eq!(f.library.probe_candidate_ids(f.source.id).unwrap(), vec![1]);
}

#[test]
fn media_with_remote_uri_keeps_its_uri_as_canonical_path() {
    let f = fixture();
    let remote = DiscoveryCandidate {
        uri: "http://plugin.local/Show/ep01.mp4".into(),
        canonical_path: "http://plugin.local/Show/ep01.mp4".into(),
        filename: "ep01.mp4".into(),
        file_size: 9,
        modified_at: 1,
    };
    let report = f
        .library
        .apply_discovery(batch(&f.source, vec![remote]))
        .unwrap();
    assert_eq!(report.added, 1);
    let row = f.library.get_media(1).unwrap().unwrap();
    assert_eq!(row.uri, "http://plugin.local/Show/ep01.mp4");
    assert_eq!(row.canonical_path, "http://plugin.local/Show/ep01.mp4");
    assert_eq!(row.series_title.as_deref(), Some("Show"));
    assert_eq!(row.episode, Some(1));
}

#[test]
fn apply_reports_media_dto_shape_unchanged() {
    let f = fixture();
    f.library
        .apply_discovery(batch(
            &f.source,
            vec![candidate(&f.root, "movie.mp4", 10, 100)],
        ))
        .unwrap();
    let media: Media = f.library.get_media(1).unwrap().unwrap();
    let value = serde_json::to_value(&media).unwrap();
    assert_eq!(value.as_object().unwrap().len(), 23);
    assert_eq!(value["series_id"], serde_json::Value::Null);
}
