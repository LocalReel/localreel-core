//! 18c owner tests: tracks/variants SQL, DerivedStatePort atomic behavior and
//! fail-closed provenance for stale fingerprints.

use localreel_db::Database;
use localreel_media_contract::v1::{ProbeSnapshot, ProbeTrack};
use localreel_media_library::legacy_media_scope;
use localreel_media_library::ports::{DerivedStatePort, InvalidationScope};
use localreel_media_processing::{
    migration_list, MediaProcessing, MIGRATION_SCOPE, MIGRATION_VERSION,
};
use rusqlite::params;

fn db_with_legacy() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("processing.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO sources (id, uri, kind, enabled, created_at, updated_at)
             VALUES (1, 'file:///media', 'local', 1, 1, 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    insert_media(&db, 1, 10, 100);
    (dir, db)
}

fn apply_processing(db: &Database) {
    localreel_db::migrations::apply(db, "media.processing", migration_list()).unwrap();
}

fn insert_media(db: &Database, id: i64, file_size: i64, modified_at: i64) {
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media (
                 id, uid, source_id, uri, canonical_path, filename, title, duration,
                 video_codec, audio_codec, file_size, modified_at, created_at, updated_at
             ) VALUES (?1, ?2, 1, ?3, ?3, 'movie.mp4', 'Movie', 10.0, 'h264', 'aac', ?4, ?5, 1, 1)",
            params![
                id,
                format!("uid-{id}"),
                format!("file:///media/{id}.mp4"),
                file_size,
                modified_at
            ],
        )?;
        Ok(())
    })
    .unwrap();
}

fn counts(db: &Database) -> (i64, i64, i64) {
    db.with_read(|connection| {
        let variants =
            connection.query_row("SELECT COUNT(*) FROM media_variants", [], |r| r.get(0))?;
        let provenance =
            connection.query_row("SELECT COUNT(*) FROM media_variant_provenance", [], |r| {
                r.get(0)
            })?;
        let tracks = connection.query_row("SELECT COUNT(*) FROM media_tracks", [], |r| r.get(0))?;
        Ok((variants, provenance, tracks))
    })
    .unwrap()
}

fn probe_snapshot() -> ProbeSnapshot {
    ProbeSnapshot {
        duration: Some(42.0),
        width: Some(1920),
        height: Some(1080),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate: Some(1000),
        tracks: vec![
            ProbeTrack {
                stream_index: 2,
                format: Some("aac".into()),
                language: Some("eng".into()),
                title: Some("English".into()),
                channels: Some(2),
                is_default: false,
                is_forced: false,
            },
            ProbeTrack {
                stream_index: 3,
                format: Some("ac3".into()),
                language: Some("zho".into()),
                title: None,
                channels: Some(6),
                is_default: false,
                is_forced: false,
            },
        ],
    }
}

#[test]
fn owner_scope_is_a_new_media_processing_v1_and_does_not_change_legacy_rows() {
    assert_eq!(MIGRATION_SCOPE, "media.processing");
    assert_eq!(MIGRATION_VERSION, 1);
    let (_dir, db) = db_with_legacy();
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
             VALUES (1, 'transcode', 'legacy', 'legacy.mp4', 4, 1, 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    apply_processing(&db);
    let processing = MediaProcessing::new(db.clone());
    // The old row is preserved but unprovenanced: it must not be reused as ready.
    assert_eq!(counts(&db), (1, 0, 0));
    assert_eq!(
        processing.find_variant(1, "transcode", "legacy").unwrap(),
        None
    );
}

#[test]
fn current_fingerprint_is_reused_and_stale_fingerprint_is_fail_closed() {
    let (_dir, db) = db_with_legacy();
    apply_processing(&db);
    let processing = MediaProcessing::new(db.clone());

    processing
        .record_variant_for_media(1, 10, 100, "transcode", "p", "first.mp4", 9)
        .unwrap();
    let first = processing
        .find_variant(1, "transcode", "p")
        .unwrap()
        .unwrap();
    assert_eq!(first.path, "first.mp4");
    assert_eq!(counts(&db), (1, 1, 0));

    // The media row changes under the variant (e.g. before a rescan). The old
    // variant must not be reused even though its row is still present.
    db.with_write(|connection| {
        connection.execute(
            "UPDATE media SET file_size = 11, modified_at = 101 WHERE id = 1",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(processing.find_variant(1, "transcode", "p").unwrap(), None);

    // A late/stale producer using the old fingerprint must not publish.
    processing
        .record_variant_for_media(1, 10, 100, "transcode", "p", "stale.mp4", 9)
        .unwrap();
    assert_eq!(processing.find_variant(1, "transcode", "p").unwrap(), None);
    let stale: i64 = db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM media_variants WHERE path = 'stale.mp4'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(stale, 0);

    // The current fingerprint publishes and its fresh provenance wins.
    processing
        .record_variant_for_media(1, 11, 101, "transcode", "p", "fresh.mp4", 9)
        .unwrap();
    let fresh = processing
        .find_variant(1, "transcode", "p")
        .unwrap()
        .unwrap();
    assert_eq!(fresh.path, "fresh.mp4");
}

#[test]
fn legacy_record_helper_records_current_provenance_but_not_when_scope_is_absent() {
    let (_dir, db) = db_with_legacy();
    let legacy = MediaProcessing::new(db.clone());
    legacy
        .record_variant(1, "thumbnail", "default", "thumb.jpg", 5)
        .unwrap();
    assert_eq!(
        legacy
            .find_variant(1, "thumbnail", "default")
            .unwrap()
            .unwrap()
            .path,
        "thumb.jpg"
    );
    let legacy_variants: i64 = db
        .with_read(|connection| {
            Ok(
                connection
                    .query_row("SELECT COUNT(*) FROM media_variants", [], |row| row.get(0))?,
            )
        })
        .unwrap();
    assert_eq!(legacy_variants, 1, "legacy DB has no provenance table yet");

    apply_processing(&db);
    // Existing unprovenanced rows stay fail-closed until recorded again.
    assert_eq!(
        legacy.find_variant(1, "thumbnail", "default").unwrap(),
        None
    );
    legacy
        .record_variant(1, "thumbnail", "default", "thumb.jpg", 5)
        .unwrap();
    assert_eq!(
        legacy
            .find_variant(1, "thumbnail", "default")
            .unwrap()
            .unwrap()
            .path,
        "thumb.jpg"
    );
    assert_eq!(counts(&db), (1, 1, 0));
}

#[test]
fn invalidation_deletes_provenance_with_variants_in_the_caller_transaction() {
    let (_dir, db) = db_with_legacy();
    apply_processing(&db);
    let processing = MediaProcessing::new(db.clone());
    processing
        .record_variant_for_media(1, 10, 100, "transcode", "p", "first.mp4", 9)
        .unwrap();
    assert_eq!(counts(&db), (1, 1, 0));

    db.with_write(|connection| {
        let tx = connection.transaction()?;
        processing.invalidate_media(&tx, 1, InvalidationScope::Variants)?;
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    assert_eq!(counts(&db), (0, 0, 0));
    assert_eq!(processing.find_variant(1, "transcode", "p").unwrap(), None);
}

#[test]
fn embedded_tracks_replace_wholesale_and_invalidate_only_embedded_rows() {
    let (_dir, db) = db_with_legacy();
    apply_processing(&db);
    let processing = MediaProcessing::new(db.clone());

    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_tracks (media_id, kind, source, stream_index, path, format, language, title, channels, is_default, is_forced, created_at)
             VALUES (1, 'audio', 'sidecar', NULL, 'subs.srt', 'srt', 'en', NULL, NULL, 0, 0, 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let snapshot = probe_snapshot();
    let written = processing.replace_probe_tracks(1, &snapshot).unwrap();
    assert_eq!(written, 2);
    let tracks = processing.list_tracks(1).unwrap();
    assert_eq!(tracks.len(), 3, "one sidecar plus two embedded tracks");
    let embedded: Vec<_> = tracks
        .iter()
        .filter(|track| track.source == "embedded")
        .collect();
    assert_eq!(embedded.len(), 2);
    assert!(
        embedded[0].is_default,
        "first audio track is fallback default"
    );
    assert!(!embedded[1].is_default);
    assert_eq!(embedded[0].language.as_deref(), Some("en"));
    assert_eq!(embedded[1].language.as_deref(), Some("zh"));
    assert!(processing.get_track(1, embedded[0].id).unwrap().is_some());
    assert!(processing.get_track(2, embedded[0].id).unwrap().is_none());

    db.with_write(|connection| {
        let tx = connection.transaction()?;
        processing.invalidate_media(&tx, 1, InvalidationScope::EmbeddedTracks)?;
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    let left = processing.list_tracks(1).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].source, "sidecar");
    assert_eq!(counts(&db), (0, 0, 1));
}

#[test]
fn port_rejects_autocommit_so_invalidation_cannot_half_commit() {
    let (_dir, db) = db_with_legacy();
    let processing = MediaProcessing::new(db.clone());
    let error = db
        .with_write(|connection| {
            Ok(processing.invalidate_media(connection, 1, InvalidationScope::Variants))
        })
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("inside the library transaction"));
}
