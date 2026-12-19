//! P2/F1: the legacy `localreel_media::playback::playback_mode` path and the
//! real facade feed must report the same decision for every matrix fixture.

use std::collections::HashMap;
use std::sync::Arc;

use localreel_media::playback::{playback_mode, PlaybackMode};
use localreel_media::MediaService;
use localreel_media_playback::{
    PlaybackFacts, PlaybackMode as RegistryMode, PlaybackStrategy, PlaybackStrategyRegistry,
    PlaybackUnavailable,
};
use rusqlite::params;

const MATRIX: &[(&str, Option<&str>, Option<&str>, PlaybackMode)] = &[
    (
        "direct.mp4",
        Some("h264"),
        Some("aac"),
        PlaybackMode::Direct,
    ),
    (
        "direct.webm",
        Some("vp9"),
        Some("opus"),
        PlaybackMode::Direct,
    ),
    ("remux.mkv", Some("h264"), Some("aac"), PlaybackMode::Remux),
    ("remux.mov", Some("avc"), Some("mp3"), PlaybackMode::Remux),
    ("remux.ts", Some("h264"), None, PlaybackMode::Remux),
    (
        "audio-ac3.mkv",
        Some("h264"),
        Some("ac3"),
        PlaybackMode::Transcode,
    ),
    (
        "hevc.mkv",
        Some("hevc"),
        Some("aac"),
        PlaybackMode::Transcode,
    ),
    (
        "notes.txt",
        Some("h264"),
        Some("aac"),
        PlaybackMode::Transcode,
    ),
];

#[test]
fn legacy_playback_mode_and_real_facade_feed_agree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let db_path = dir.path().join("legacy-feed.db");
    let db = localreel_kernel::db::Database::open(db_path.to_str().unwrap(), 2).unwrap();
    localreel_kernel::migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations())
        .unwrap();
    localreel_kernel::migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    let service = MediaService::new(db.clone());
    let source = service.add_source(root.to_str().unwrap()).unwrap();

    db.with_write(|connection| {
        for (filename, video, audio, _) in MATRIX {
            connection.execute(
                "INSERT INTO media (
                     uid, source_id, uri, canonical_path, filename, title, duration,
                     video_codec, audio_codec, file_size, modified_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 10.0, ?7, ?8, 1, 1, 1, 1)",
                params![
                    format!("uid-{filename}"),
                    source.id,
                    format!("file:///library/{filename}"),
                    format!("/library/{filename}"),
                    filename,
                    filename,
                    video,
                    audio,
                ],
            )?;
        }
        Ok(())
    })
    .unwrap();

    let (items, total) = service.feed(1, 100, 0).unwrap();
    assert_eq!(total, MATRIX.len() as i64);
    let feed: HashMap<&str, &str> = items
        .iter()
        .map(|item| (item.filename.as_str(), item.playback.as_str()))
        .collect();
    for (filename, video, audio, expected) in MATRIX {
        let legacy = playback_mode(*video, *audio, filename);
        assert_eq!(legacy, *expected, "legacy policy for {filename}");
        assert_eq!(
            feed.get(filename).copied(),
            Some(legacy.as_str()),
            "facade feed vs legacy playback_mode for {filename}"
        );
    }
}

#[derive(Debug)]
struct AlwaysRemuxRegistryStrategy;

impl PlaybackStrategy for AlwaysRemuxRegistryStrategy {
    fn provider(&self) -> &'static str {
        "playback.strategy.test-alt"
    }

    fn mode(&self, _facts: &PlaybackFacts<'_>) -> Result<RegistryMode, PlaybackUnavailable> {
        Ok(RegistryMode::Remux)
    }
}

#[test]
fn production_registry_selection_changes_facade_feed_and_missing_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let db = localreel_kernel::db::Database::open(
        dir.path().join("registry-feed.db").to_str().unwrap(),
        2,
    )
    .unwrap();
    localreel_kernel::migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations())
        .unwrap();
    localreel_kernel::migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    let base = MediaService::new(db.clone());
    let source = base.add_source(root.to_str().unwrap()).unwrap();
    db.with_write(|connection| {
        for (filename, video, audio, _) in MATRIX {
            connection.execute(
                "INSERT INTO media (uid, source_id, uri, canonical_path, filename, title,
                     duration, video_codec, audio_codec, file_size, modified_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, 10.0, ?6, ?7, 1, 1, 1, 1)",
                params![
                    format!("registry-{filename}"),
                    source.id,
                    format!("file:///library/{filename}"),
                    format!("/library/{filename}"),
                    filename,
                    video,
                    audio,
                ],
            )?;
        }
        Ok(())
    })
    .unwrap();

    let builtin = PlaybackStrategyRegistry::builtin();
    let (items, total) = MediaService::new(db.clone())
        .with_playback_registry(&builtin)
        .feed(1, 100, 0)
        .unwrap();
    assert_eq!(total, MATRIX.len() as i64);
    let modes: HashMap<&str, &str> = items
        .iter()
        .map(|item| (item.filename.as_str(), item.playback.as_str()))
        .collect();
    for (filename, _, _, expected) in MATRIX {
        assert_eq!(modes.get(filename).copied(), Some(expected.as_str()));
    }

    let alt = PlaybackStrategyRegistry::from_provider(Some(Arc::new(AlwaysRemuxRegistryStrategy)));
    let (items, total) = MediaService::new(db.clone())
        .with_playback_registry(&alt)
        .feed(1, 100, 0)
        .unwrap();
    assert_eq!(total, MATRIX.len() as i64);
    assert!(
        items.iter().all(|item| item.playback == "remux"),
        "the selected registry provider changes the real facade feed"
    );

    let missing = PlaybackStrategyRegistry::missing();
    let service = MediaService::new(db.clone()).with_playback_registry(&missing);
    let error = service.feed(1, 100, 0).unwrap_err();
    assert!(error.to_string().contains("playback_strategy_unavailable"));
    assert_eq!(service.media_count().unwrap(), MATRIX.len() as i64);
}
