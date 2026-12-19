//! Legacy `localreel_media::scan` path — now a thin compatibility wrapper.
//!
//! 18b removed **all** SQL against `media`, `media_variants`, `media_tracks`,
//! `scan_runs` and `scan_issues` from this file. The old free functions keep
//! their signatures and route through the new components:
//!
//! * provider resolution (`storage_for_source`, the old `StorageRouter` lookup)
//!   stays here — the scanner never resolves plugins/providers;
//! * [`MediaScanner`] walks the resolved `Storage`, owns `scan_runs`/
//!   `scan_issues` and hands the discovery batch to the library;
//! * [`MediaLibrary`] owns the single discovery transaction and calls the
//!   derived-state port ([`MediaDerivedState`]) for variants/tracks
//!   invalidation.
//!
//! The legacy behaviour (stat/walk failure -> failed run + one issue, cancel
//! -> canceled run without apply, conflict -> issue, missing only on a complete
//! traversal, etc.) is implemented in `localreel-media-scanner`; the tests
//! below keep the old 8 compatibility assertions.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::storage::{LocalStorage, MediaUri, Storage, StorageRouter};
use localreel_media_library::{LibraryForScanner, MediaLibrary};
use localreel_media_scanner::MediaScanner;

use crate::derived::MediaDerivedState;
use crate::model::Source;

pub use localreel_media_contract::v1::ScanDiscovery;

/// Walk one local source and update `media` rows.
///
/// This is the "discovery" half of a scan: it fingerprints files and upserts
/// rows, but it does not run ffprobe or generate thumbnails. Those are separate
/// jobs (`probe_media`, `thumbnail`) in the next phase.
///
/// Missing files are marked with `missing_at`; rows and user state are never
/// deleted by a scan.
pub fn discover_source(db: &Database, source: &Source) -> Result<ScanDiscovery> {
    let storage = storage_for_source(source)?;
    discover_source_with_storage(db, source, &storage, &AtomicBool::new(false))
}

/// Same as [`discover_source`], but stops walking/upserting when `cancel`
/// becomes true. A canceled run is recorded as such and does not mark missing
/// rows (a partial walk would otherwise hide media).
pub fn discover_source_with_cancel(
    db: &Database,
    source: &Source,
    cancel: &AtomicBool,
) -> Result<ScanDiscovery> {
    let storage = storage_for_source(source)?;
    discover_source_with_storage(db, source, &storage, cancel)
}

/// The provider-based entry point. The media layer only sees [`Storage`], so a
/// future WebDAV/SMB source can be scanned by passing its provider here.
///
/// 18b: the old direct SQL is gone. A library with the legacy derived-state
/// port is combined with the scanner, which owns the history rows and applies
/// discovery through the library. This is the exact assembly the default
/// `MediaJobs` scanner uses.
pub fn discover_source_with_storage(
    db: &Database,
    source: &Source,
    storage: &dyn Storage,
    cancel: &AtomicBool,
) -> Result<ScanDiscovery> {
    let library = MediaLibrary::new(db.clone()).with_derived_state(Arc::new(MediaDerivedState));
    let library: Arc<dyn LibraryForScanner> = Arc::new(library);
    MediaScanner::new(db.clone(), library).scan_source(source, storage, cancel)
}

/// Build the storage provider for a source.
///
/// Local paths are the only registered provider today; a remote source is
/// rejected here with a clear message until its provider is added to
/// [`StorageRouter`]. This provider lookup stays in the compatibility layer:
/// the scanner only ever sees `&dyn Storage`.
pub fn storage_for_source(source: &Source) -> Result<StorageRouter> {
    match MediaUri::parse(&source.uri)? {
        MediaUri::Local(path) => Ok(StorageRouter::new(LocalStorage::new([path])?)),
        other => Err(KernelError::Storage(format!(
            "no storage provider registered for {} sources",
            other.kind()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations;
    use crate::service::MediaService;
    use localreel_kernel::migrations as kernel_migrations;

    fn setup() -> (tempfile::TempDir, Database, MediaService) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("scan.db");
        let db = Database::open(db_path.to_str().unwrap(), 1).unwrap();
        kernel_migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
        kernel_migrations::apply(&db, "media", migrations::list()).unwrap();
        (dir, db.clone(), MediaService::new(db))
    }

    /// A provider that serves a fixed list of entries. The files never exist on
    /// disk, which proves discovery goes through `Storage` only.
    struct MockStorage {
        entries: Vec<localreel_kernel::storage::StorageEntry>,
    }

    impl Storage for MockStorage {
        fn stat(&self, _uri: &MediaUri) -> Result<localreel_kernel::storage::FileStat> {
            Ok(localreel_kernel::storage::FileStat {
                size: 0,
                modified: Some(0),
                is_dir: true,
            })
        }

        fn list(&self, _uri: &MediaUri) -> Result<Vec<localreel_kernel::storage::StorageEntry>> {
            Ok(self.entries.clone())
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
        ) -> Result<Box<dyn Iterator<Item = Result<localreel_kernel::storage::StorageEntry>> + Send>>
        {
            let entries = self.entries.clone();
            Ok(Box::new(entries.into_iter().map(Ok)))
        }
    }

    #[test]
    fn scans_through_the_storage_provider_without_files_on_disk() {
        let (dir, db, service) = setup();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let source = service.add_source(root.to_str().unwrap()).unwrap();
        let entry =
            |name: &str, size: u64, modified: i64| localreel_kernel::storage::StorageEntry {
                uri: MediaUri::Local(root.join(name)).to_uri(),
                name: name.to_string(),
                is_dir: false,
                size,
                modified: Some(modified),
            };
        let mock = MockStorage {
            entries: vec![
                entry("episode-01.mp4", 11, 100),
                entry("episode-02.mkv", 22, 200),
                entry("notes.txt", 3, 300),
            ],
        };

        let discovery =
            discover_source_with_storage(&db, &source, &mock, &AtomicBool::new(false)).unwrap();
        assert_eq!(discovery.discovered, 2);
        assert_eq!(discovery.added, 2);
        let names: Vec<String> = db
            .with_read(|conn| {
                let mut statement = conn.prepare("SELECT filename FROM media ORDER BY filename")?;
                let rows = statement.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
            })
            .unwrap();
        assert_eq!(names, vec!["episode-01.mp4", "episode-02.mkv"]);
    }

    #[test]
    fn duplicate_candidates_are_deduplicated_and_changes_invalidate_variants() {
        let (dir, db, service) = setup();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let source = service.add_source(root.to_str().unwrap()).unwrap();
        let mut entry = localreel_kernel::storage::StorageEntry {
            uri: "http://example.test/movie.mp4".into(),
            name: "movie.mp4".into(),
            is_dir: false,
            size: 10,
            modified: Some(1),
        };
        let mock = MockStorage {
            entries: vec![entry.clone(), entry.clone()],
        };
        let result =
            discover_source_with_storage(&db, &source, &mock, &AtomicBool::new(false)).unwrap();
        assert_eq!(result.added, 1);
        let id: i64 = db
            .with_read(|conn| Ok(conn.query_row("SELECT id FROM media", [], |row| row.get(0))?))
            .unwrap();
        service
            .record_variant(id, "transcode", "default", "old.mp4", 10)
            .unwrap();
        entry.size = 20;
        discover_source_with_storage(
            &db,
            &source,
            &MockStorage {
                entries: vec![entry],
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(service
            .find_variant(id, "transcode", "default")
            .unwrap()
            .is_none());
    }

    #[test]
    fn scans_remote_entries_and_keeps_their_uri() {
        let (dir, db, service) = setup();
        let root = dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let source = service.add_source(root.to_str().unwrap()).unwrap();
        let entry = |uri: &str, name: &str| localreel_kernel::storage::StorageEntry {
            uri: uri.to_string(),
            name: name.to_string(),
            is_dir: false,
            size: 9,
            modified: Some(1),
        };
        let mock = MockStorage {
            entries: vec![
                entry("http://plugin.local/Show/ep01.mp4", "ep01.mp4"),
                entry("http://plugin.local/Show/notes.txt", "notes.txt"),
            ],
        };
        let discovery =
            discover_source_with_storage(&db, &source, &mock, &AtomicBool::new(false)).unwrap();
        assert_eq!(discovery.discovered, 1);
        let (uri, canonical): (String, String) = db
            .with_read(|conn| {
                Ok(
                    conn.query_row("SELECT uri, canonical_path FROM media", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?,
                )
            })
            .unwrap();
        assert_eq!(uri, "http://plugin.local/Show/ep01.mp4");
        assert_eq!(canonical, "http://plugin.local/Show/ep01.mp4");
    }

    #[test]
    fn discovers_files_and_marks_missing_without_deleting_state() {
        let (dir, db, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("a.mp4"), b"a").unwrap();
        std::fs::write(source_dir.join("b.mkv"), b"b").unwrap();
        std::fs::write(source_dir.join("notes.txt"), b"not media").unwrap();

        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let first = discover_source(&db, &source).unwrap();
        assert_eq!(first.discovered, 2);
        assert_eq!(first.added, 2);
        assert_eq!(first.unchanged, 0);
        assert_eq!(first.missing, 0);
        assert_eq!(first.status, "completed");

        let second = discover_source(&db, &source).unwrap();
        assert_eq!(second.unchanged, 2);
        assert_eq!(second.added, 0);

        // Add state, remove the file, rescan: row and state must survive.
        let media_id: i64 = db
            .with_read(|conn| {
                Ok(
                    conn.query_row("SELECT id FROM media WHERE filename = 'a.mp4'", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .unwrap();
        let mut state = service.get_state(1, media_id).unwrap();
        state.favorite = true;
        state.position = 12.0;
        service.save_state(&state).unwrap();

        std::fs::remove_file(source_dir.join("a.mp4")).unwrap();
        let third = discover_source(&db, &source).unwrap();
        assert_eq!(third.missing, 1);

        let (missing_at, favorite): (Option<i64>, i64) = db
            .with_read(|conn| {
                Ok(conn.query_row(
                    "SELECT m.missing_at, s.favorite
                     FROM media m JOIN media_state s ON s.media_id = m.id
                     WHERE m.filename = 'a.mp4'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap();
        assert!(missing_at.is_some());
        assert_eq!(favorite, 1);
    }

    #[test]
    fn a_complete_rescan_restores_a_readable_file_and_keeps_user_state() {
        let (dir, db, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let file = source_dir.join("episode.mp4");
        std::fs::write(&file, b"episode").unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        discover_source(&db, &source).unwrap();
        let media_id: i64 = db
            .with_read(|conn| Ok(conn.query_row("SELECT id FROM media", [], |row| row.get(0))?))
            .unwrap();
        let mut state = service.get_state(1, media_id).unwrap();
        state.favorite = true;
        state.position = 42.5;
        service.save_state(&state).unwrap();

        // A historical probe failure may have left the wrong marker. Only a
        // complete scan that actually sees the matching file may clear it.
        db.with_write(|conn| {
            conn.execute(
                "UPDATE media SET missing_at = 123 WHERE id = ?1",
                [media_id],
            )?;
            Ok(())
        })
        .unwrap();

        let discovery = discover_source(&db, &source).unwrap();
        assert_eq!(discovery.status, "completed");
        let after = service.get_media(media_id).unwrap().unwrap();
        assert!(after.missing_at.is_none());
        let state = service.get_state(1, media_id).unwrap();
        assert!(state.favorite);
        assert_eq!(state.position, 42.5);
        assert_eq!(std::fs::read(&file).unwrap(), b"episode");
    }

    #[test]
    fn missing_rows_wait_for_a_restoring_scan_before_being_probed_again() {
        let (dir, db, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let file = source_dir.join("episode.mp4");
        std::fs::write(&file, b"episode").unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        discover_source(&db, &source).unwrap();
        let media_id: i64 = db
            .with_read(|conn| Ok(conn.query_row("SELECT id FROM media", [], |row| row.get(0))?))
            .unwrap();

        std::fs::remove_file(&file).unwrap();
        discover_source(&db, &source).unwrap();
        assert!(service
            .get_media(media_id)
            .unwrap()
            .unwrap()
            .missing_at
            .is_some());
        assert!(
            service.probe_candidate_ids(source.id).unwrap().is_empty(),
            "a vanished file must not drive repeated probe work"
        );

        std::fs::write(&file, b"episode").unwrap();
        discover_source(&db, &source).unwrap();
        assert!(service
            .get_media(media_id)
            .unwrap()
            .unwrap()
            .missing_at
            .is_none());
        assert_eq!(
            service.probe_candidate_ids(source.id).unwrap(),
            vec![media_id]
        );
    }

    #[test]
    fn canceled_scan_is_recorded_without_upserting() {
        let (dir, db, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("a.mp4"), b"a").unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();

        let cancel = AtomicBool::new(true);
        let result = discover_source_with_cancel(&db, &source, &cancel).unwrap();
        assert_eq!(result.status, "canceled");
        assert_eq!(result.discovered, 0);
        let media_count: i64 = db
            .with_read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(media_count, 0);
        let run_status: String = db
            .with_read(|conn| {
                Ok(conn.query_row(
                    "SELECT status FROM scan_runs ORDER BY id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(run_status, "canceled");
    }

    #[test]
    fn hls_sources_are_deferred_not_mis_scanned() {
        let (dir, db, _service) = setup();
        let source = Source {
            id: 1,
            uri: "https://example.com/live/index.m3u8".into(),
            kind: "hls".into(),
            enabled: true,
            created_at: 0,
            updated_at: 0,
            archived_at: None,
        };
        assert!(discover_source(&db, &source).is_err());
        let _ = dir;
    }
}
