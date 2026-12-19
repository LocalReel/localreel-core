//! P2/F1: real database -> library feed rows must use the one pure playback
//! strategy, not a private copy. The assembly seam is fail-closed when absent
//! and authoritative when replaced.

use std::collections::HashMap;
use std::sync::Arc;

use localreel_db::Database;
use localreel_foundation::error::KernelError;
use localreel_media_library::{legacy_media_scope, MediaLibrary};
use localreel_media_playback::{
    playback_mode, PlaybackFacts, PlaybackMode, PlaybackStrategy, PlaybackUnavailable,
    PLAYBACK_STRATEGY_UNAVAILABLE,
};
use localreel_storage_local::MediaUri;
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

fn setup() -> (tempfile::TempDir, Database, MediaLibrary, i64) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let db = Database::open(dir.path().join("feed.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    let library = MediaLibrary::new(db.clone());
    let source = library
        .insert_source(&MediaUri::Local(root).to_uri(), "local")
        .unwrap();
    insert_matrix(&db, source.id);
    (dir, db, library, source.id)
}

fn insert_matrix(db: &Database, source_id: i64) {
    db.with_write(|connection| {
        for (filename, video, audio, _) in MATRIX {
            connection.execute(
                "INSERT INTO media (
                     uid, source_id, uri, canonical_path, filename, title, duration,
                     video_codec, audio_codec, file_size, modified_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 10.0, ?7, ?8, 1, 1, 1, 1)",
                params![
                    format!("uid-{filename}"),
                    source_id,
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
}

fn feed_modes(library: &MediaLibrary) -> Vec<(String, String)> {
    let (items, total) = library.feed(1, 100, 0).unwrap();
    assert_eq!(total, MATRIX.len() as i64);
    assert_eq!(items.len(), MATRIX.len());
    let mut modes: Vec<(String, String)> = items
        .into_iter()
        .map(|item| (item.filename, item.playback))
        .collect();
    modes.sort();
    modes
}

#[test]
fn real_feed_rows_match_the_single_pure_strategy_matrix() {
    let (_dir, _db, library, _source) = setup();
    assert_eq!(
        library.playback_strategy_provider(),
        Some("playback.strategy.builtin")
    );
    let modes = feed_modes(&library);
    let by_name: HashMap<&str, &str> = modes
        .iter()
        .map(|(name, mode)| (name.as_str(), mode.as_str()))
        .collect();

    for (filename, video, audio, expected) in MATRIX {
        let policy = playback_mode(*video, *audio, filename).as_str();
        assert_eq!(
            PlaybackFacts::new(*video, *audio, filename).mode(),
            *expected,
            "pure policy disagrees with fixture for {filename}"
        );
        assert_eq!(
            by_name.get(filename).copied(),
            Some(policy),
            "feed row disagrees with pure policy for {filename}"
        );
        assert_eq!(
            by_name.get(filename).copied(),
            Some(expected.as_str()),
            "real feed wrong mode for {filename}"
        );
    }
}

#[test]
fn missing_strategy_fails_closed_without_a_direct_fallback() {
    let (_dir, _db, library, _source) = setup();
    let library = library.with_playback_strategy(None);
    assert_eq!(library.playback_strategy_provider(), None);

    let error = library.feed(1, 100, 0).unwrap_err();
    let message = match error {
        KernelError::Media(message) => message,
        other => panic!("expected KernelError::Media, got {other:?}"),
    };
    assert!(
        message.contains(PLAYBACK_STRATEGY_UNAVAILABLE),
        "unexpected error: {message}"
    );
    assert!(
        !message.contains("direct"),
        "must not guess direct: {message}"
    );
    // Non-feed library reads keep working without a strategy provider.
    assert_eq!(library.list_media(50, 0).unwrap().len(), MATRIX.len());
}

#[test]
fn an_alternative_strategy_is_authoritative_for_feed() {
    #[derive(Debug)]
    struct AlwaysRemux;
    impl PlaybackStrategy for AlwaysRemux {
        fn provider(&self) -> &'static str {
            "playback.strategy.test-alt"
        }
        fn mode(&self, _facts: &PlaybackFacts<'_>) -> Result<PlaybackMode, PlaybackUnavailable> {
            Ok(PlaybackMode::Remux)
        }
    }

    let (_dir, _db, library, _source) = setup();
    let library = library.with_playback_strategy(Some(Arc::new(AlwaysRemux)));
    assert_eq!(
        library.playback_strategy_provider(),
        Some("playback.strategy.test-alt")
    );
    let modes = feed_modes(&library);
    assert!(modes.iter().all(|(_, mode)| mode == "remux"), "{modes:?}");
    assert_eq!(library.list_media(50, 0).unwrap().len(), MATRIX.len());
}
