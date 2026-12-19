//! Candidate-level 18c media harness.
//!
//! It only creates temporary SQLite databases and files. Scenarios cover the
//! pure strategy/session crates, the processing owner/provenance, FFmpeg
//! compatibility and alternative/missing providers, legacy facade parity,
//! no-library/no-FFmpeg raw access, and migration/state preservation. It does
//! not claim real package install, HTTP 503/watch gating or full product
//! acceptance (T18/T10 remain the overall gates).

use std::sync::Arc;
use std::time::Duration;

use localreel_db::Database;
use localreel_foundation::events::EventBus;
use localreel_kernel::jobs::{JobCapacity, JobQueue};
use localreel_kernel::media_ops::{FfmpegCapability, ProbeResult, ProbeStream};
use localreel_media::backends::MediaBackends;
use localreel_media::MediaService;
use localreel_media_contract::v1::{ProbeSnapshot, ProbeTrack};
use localreel_media_harness::support::{
    add_source, env, seed_state, seed_track, seed_variant, state_rows, track_rows, variant_rows,
    Checker, ScenarioReport,
};
use localreel_media_library::ports::{DerivedStatePort, InvalidationScope};
use localreel_media_library::MediaLibrary;
use localreel_media_playback::session::PlaybackSessionManager;
use localreel_media_playback::{
    PlaybackFacts, PlaybackMode, PlaybackStrategy, PlaybackStrategyRegistry, PlaybackUnavailable,
    PLAYBACK_STRATEGY_UNAVAILABLE,
};
use localreel_media_processing::{
    migration_list, MediaProcessing, MediaProcessingProvider, OperationState,
    ProcessingCapabilities, ProcessingOperation, ProcessingProviderRegistry,
    MEDIA_PROCESSING_UNAVAILABLE,
};
use localreel_storage_local::{LocalStorage, MediaUri, Storage};
use rusqlite::params;
use serde::Serialize;

pub const HARNESS_NAME: &str = "localreel-media-18c-harness/18c";
pub const SCENARIO_NAMES: &[&str] = &[
    "C01-playback-strategy-providers",
    "C02-processing-owner-provenance",
    "C03-session-lifecycle-and-reaper",
    "C04-legacy-facade-parity",
    "C05-direct-open-without-library-or-ffmpeg",
    "C06-migration-and-state-preservation",
    "C07-processing-provider-replacement",
];

#[derive(Debug, Clone, Serialize)]
pub struct HarnessCounts {
    pub scenarios: usize,
    pub passed_scenarios: usize,
    pub assertions: usize,
    pub failed_assertions: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessReport {
    pub harness: &'static str,
    pub passed: bool,
    pub scenarios: Vec<ScenarioReport>,
    pub counts: HarnessCounts,
    pub limits: Vec<String>,
}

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

fn apply_processing(db: &Database) {
    localreel_db::migrations::apply(db, "media.processing", migration_list()).unwrap();
}

fn count(db: &Database, table: &str) -> i64 {
    db.with_read(|connection| {
        Ok(
            connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })?,
        )
    })
    .unwrap()
}

fn insert_media(
    db: &Database,
    source_id: i64,
    filename: &str,
    video: Option<&str>,
    audio: Option<&str>,
    file_size: i64,
    modified_at: i64,
) -> i64 {
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media (
                 uid, source_id, uri, canonical_path, filename, title, duration,
                 video_codec, audio_codec, file_size, modified_at, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, 10.0, ?6, ?7, ?8, ?9, 1, 1)",
            params![
                format!("uid-{filename}"),
                source_id,
                format!("file:///library/{filename}"),
                format!("/library/{filename}"),
                filename,
                video,
                audio,
                file_size,
                modified_at,
            ],
        )?;
        Ok(connection.last_insert_rowid())
    })
    .unwrap()
}

fn feed_modes(library: &MediaLibrary) -> Result<Vec<(String, String)>, String> {
    let (items, total) = library
        .feed(1, 100, 0)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(total, 4, "fixture feed total");
    let mut modes: Vec<_> = items
        .into_iter()
        .map(|item| (item.filename, item.playback))
        .collect();
    modes.sort();
    Ok(modes)
}

pub fn run() -> HarnessReport {
    let scenarios = vec![
        c01_playback_strategy_providers(),
        c02_processing_owner_provenance(),
        c03_session_lifecycle_and_reaper(),
        c04_legacy_facade_parity(),
        c05_direct_open_without_library_or_ffmpeg(),
        c06_migration_and_state_preservation(),
        c07_processing_provider_replacement(),
    ];
    let assertions: usize = scenarios.iter().map(|item| item.assertions).sum();
    let failed_assertions: usize = scenarios.iter().map(|item| item.failures.len()).sum();
    let passed_scenarios = scenarios.iter().filter(|item| item.passed).count();
    let passed = failed_assertions == 0 && passed_scenarios == scenarios.len();
    HarnessReport {
        harness: HARNESS_NAME,
        passed,
        scenarios,
        counts: HarnessCounts {
            scenarios: SCENARIO_NAMES.len(),
            passed_scenarios,
            assertions,
            failed_assertions,
        },
        limits: vec![
            "candidate/in-process only: not real .lrplug install, HTTP 503, watch gating, native package build or full T18 acceptance".into(),
            "no real ffmpeg/ffprobe is invoked; provider scenarios use the verified T08 matrix and deterministic missing/alt providers".into(),
            "These scenarios cover the in-process assembly only. Validate each packaged host separately.".into(),
        ],
    }
}

// ---------------------------------------------------------------------------
// C01: pure playback strategy + real library feed (builtin/alt/missing)
// ---------------------------------------------------------------------------

fn c01_playback_strategy_providers() -> ScenarioReport {
    let mut c = Checker::new();
    let builtin = PlaybackStrategyRegistry::builtin();
    c.eq(
        &builtin.active_provider(),
        &Some("playback.strategy.builtin"),
        "C01 builtin provider id",
    );
    let facts = [
        (
            "direct.mp4",
            Some("h264"),
            Some("aac"),
            PlaybackMode::Direct,
        ),
        ("remux.mkv", Some("h264"), Some("aac"), PlaybackMode::Remux),
        (
            "hevc.mkv",
            Some("hevc"),
            Some("aac"),
            PlaybackMode::Transcode,
        ),
        ("clip.webm", Some("vp9"), Some("opus"), PlaybackMode::Direct),
    ];
    for (filename, video, audio, expected) in facts {
        let input = PlaybackFacts::new(video, audio, filename);
        c.eq(
            &builtin.mode(&input),
            &Ok(expected),
            &format!("C01 builtin strategy mode {filename}"),
        );
    }
    let mut alt = PlaybackStrategyRegistry::from_provider(Some(Arc::new(AlwaysRemux)));
    let alt_provider = alt.active_provider();
    c.eq(
        &alt_provider,
        &Some("playback.strategy.test-alt"),
        "C01 alt provider is active",
    );
    let alt_mode = alt.mode(&PlaybackFacts::new(Some("h264"), Some("aac"), "direct.mp4"));
    c.eq(
        &alt_mode,
        &Ok(PlaybackMode::Remux),
        "C01 alt strategy is authoritative",
    );
    alt.replace(None);
    let missing_registry_error = alt
        .mode(&PlaybackFacts::new(Some("h264"), Some("aac"), "direct.mp4"))
        .unwrap_err();
    c.eq(
        &missing_registry_error.code,
        &PLAYBACK_STRATEGY_UNAVAILABLE,
        "C01 missing strategy registry fails closed",
    );

    let fixture = env(
        &[
            ("direct.mp4", b"x"),
            ("remux.mkv", b"x"),
            ("hevc.mkv", b"x"),
            ("clip.webm", b"x"),
        ],
        false,
    );
    apply_processing(&fixture.db);
    let source = add_source(&fixture.db, &fixture.root);
    for (filename, video, audio, _) in facts {
        insert_media(&fixture.db, source.id, filename, video, audio, 1, 1);
    }
    let default = MediaLibrary::new(fixture.db.clone());
    let default_modes = feed_modes(&default).unwrap_or_default();
    c.eq(
        &default_modes.len(),
        &4,
        "C01 default library feed returns all rows",
    );
    c.eq(
        &default.playback_strategy_provider(),
        &Some("playback.strategy.builtin"),
        "C01 default library installs builtin strategy",
    );
    for (filename, video, audio, expected) in facts {
        let actual = default_modes
            .iter()
            .find(|(name, _)| name == filename)
            .map(|(_, mode)| mode.as_str());
        c.eq(
            &actual,
            &Some(expected.as_str()),
            &format!("C01 db feed mode {filename}"),
        );
        c.eq(
            &localreel_media_playback::playback_mode(video, audio, filename),
            &expected,
            &format!("C01 pure matrix mode {filename}"),
        );
    }
    let alt_library =
        MediaLibrary::new(fixture.db.clone()).with_playback_strategy(Some(Arc::new(AlwaysRemux)));
    let alt_modes = feed_modes(&alt_library).unwrap_or_default();
    c.check(
        alt_modes.iter().all(|(_, mode)| mode == "remux"),
        "C01 alt library makes every feed row remux",
    );
    let missing_library = MediaLibrary::new(fixture.db.clone()).with_playback_strategy(None);
    let missing_error = feed_modes(&missing_library).unwrap_err();
    c.check(
        missing_error.contains("playback_strategy_unavailable"),
        "C01 missing library strategy returns structured fail-closed error",
    );
    c.eq(
        &missing_library.media_count().unwrap_or(-1),
        &4,
        "C01 missing strategy does not block other library reads",
    );
    c.finish(
        "C01-playback-strategy-providers",
        format!(
            "builtin_rows={} alt_rows={} alt_provider={:?} missing_error={}",
            default_modes.len(),
            alt_modes.len(),
            alt_provider,
            missing_registry_error.code
        ),
    )
}

// ---------------------------------------------------------------------------
// C02: processing owner, tracks/variants, provenance and invalidation
// ---------------------------------------------------------------------------

fn c02_processing_owner_provenance() -> ScenarioReport {
    let mut c = Checker::new();
    let fixture = env(&[("movie.mp4", b"x")], false);
    apply_processing(&fixture.db);
    let source = add_source(&fixture.db, &fixture.root);
    let id = insert_media(
        &fixture.db,
        source.id,
        "movie.mp4",
        Some("h264"),
        Some("aac"),
        10,
        100,
    );
    let processing = MediaProcessing::new(fixture.db.clone());
    processing
        .record_variant_for_media(id, 10, 100, "transcode", "p", "first.mp4", 9)
        .unwrap();
    let first = processing.find_variant(id, "transcode", "p").unwrap();
    c.eq(
        &first.as_ref().map(|variant| variant.path.as_str()),
        &Some("first.mp4"),
        "C02 current fingerprint variant is ready",
    );
    c.eq(
        &count(&fixture.db, "media_variant_provenance"),
        &1,
        "C02 provenance recorded",
    );

    fixture
        .db
        .with_write(|connection| {
            connection.execute(
                "UPDATE media SET file_size = 11, modified_at = 101 WHERE id = ?1",
                [id],
            )?;
            Ok(())
        })
        .unwrap();
    let after_change = processing.find_variant(id, "transcode", "p").unwrap();
    c.eq(
        &after_change,
        &None,
        "C02 stale variant is not reused after fingerprint change",
    );
    processing
        .record_variant_for_media(id, 10, 100, "transcode", "p", "late.mp4", 9)
        .unwrap();
    let late_rows: i64 = fixture
        .db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM media_variants WHERE path = 'late.mp4'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    c.eq(&late_rows, &0, "C02 stale producer cannot publish");
    processing
        .record_variant_for_media(id, 11, 101, "transcode", "p", "fresh.mp4", 9)
        .unwrap();
    let fresh = processing.find_variant(id, "transcode", "p").unwrap();
    c.eq(
        &fresh.as_ref().map(|variant| variant.path.as_str()),
        &Some("fresh.mp4"),
        "C02 fresh fingerprint publishes",
    );

    let snapshot = ProbeSnapshot {
        tracks: vec![
            ProbeTrack {
                stream_index: 2,
                format: Some("aac".into()),
                language: Some("eng".into()),
                channels: Some(2),
                ..ProbeTrack::default()
            },
            ProbeTrack {
                stream_index: 3,
                format: Some("ac3".into()),
                language: Some("zho".into()),
                channels: Some(6),
                ..ProbeTrack::default()
            },
        ],
        ..ProbeSnapshot::default()
    };
    let written = processing.replace_probe_tracks(id, &snapshot).unwrap();
    c.eq(&written, &2, "C02 embedded tracks replaced");
    let tracks = processing.list_tracks(id).unwrap();
    c.eq(
        &tracks.len(),
        &2,
        "C02 embedded tracks visible through owner",
    );
    c.eq(
        &tracks[0].language.as_deref(),
        &Some("en"),
        "C02 language normalized",
    );
    c.eq(
        &tracks[0].is_default,
        &true,
        "C02 first audio is fallback default",
    );
    c.eq(
        &tracks[1].is_default,
        &false,
        "C02 second audio is not invented default",
    );
    let autocommit_error = processing
        .database()
        .with_write(|connection| {
            Ok(processing.invalidate_media(connection, id, InvalidationScope::Variants))
        })
        .unwrap()
        .unwrap_err();
    c.check(
        autocommit_error
            .to_string()
            .contains("inside the library transaction"),
        "C02 DerivedStatePort refuses autocommit",
    );
    fixture
        .db
        .with_write(|connection| {
            let tx = connection.transaction()?;
            processing.invalidate_media(&tx, id, InvalidationScope::Variants)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    c.eq(
        &count(&fixture.db, "media_variants"),
        &0,
        "C02 invalidation deletes variants",
    );
    c.eq(
        &count(&fixture.db, "media_variant_provenance"),
        &0,
        "C02 invalidation deletes provenance",
    );

    let old = env(&[], false);
    let old_source = add_source(&old.db, &old.root);
    let old_id = insert_media(
        &old.db,
        old_source.id,
        "old.mp4",
        Some("h264"),
        Some("aac"),
        10,
        100,
    );
    old.db
        .with_write(|connection| {
            connection.execute(
                "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
                 VALUES (?1, 'transcode', 'legacy', 'legacy.mp4', 4, 1, 1)",
                [old_id],
            )?;
            Ok(())
        })
        .unwrap();
    apply_processing(&old.db);
    let old_processing = MediaProcessing::new(old.db.clone());
    c.eq(
        &old_processing
            .find_variant(old_id, "transcode", "legacy")
            .unwrap(),
        &None,
        "C02 upgraded old unprovenanced variant fails closed",
    );
    c.eq(
        &count(&old.db, "media_variants"),
        &1,
        "C02 upgraded old row is preserved",
    );
    c.finish(
        "C02-processing-owner-provenance",
        format!(
            "variants_before_invalidation={} legacy_rows={} tracks={}",
            2,
            count(&old.db, "media_variants"),
            tracks.len()
        ),
    )
}

// ---------------------------------------------------------------------------
// C03: pure session lifecycle + legacy gate budget/reaper
// ---------------------------------------------------------------------------

fn c03_session_lifecycle_and_reaper() -> ScenarioReport {
    let mut c = Checker::new();
    let mut sessions = PlaybackSessionManager::new(100);
    sessions.open(7, 10);
    sessions.attach_job_with(7, "transcode", "job-1", Some("720p"), Some("v1"), 12);
    let attached = sessions.get(7).unwrap();
    c.eq(
        &attached.job_id.as_deref(),
        &Some("job-1"),
        "C03 job attached",
    );
    c.eq(
        &attached.target.as_deref(),
        &Some("720p"),
        "C03 target recorded",
    );
    c.eq(
        &attached.strategy_version.as_deref(),
        &Some("v1"),
        "C03 strategy version recorded",
    );
    sessions.touch(7, 50);
    c.eq(
        &sessions.session_count(),
        &1,
        "C03 touch reuses one session",
    );
    c.eq(
        &sessions.get(7).unwrap().job_id.as_deref(),
        &Some("job-1"),
        "C03 touch keeps job",
    );
    c.check(
        sessions.expire_idle(149).is_empty(),
        "C03 not expired before boundary",
    );
    let expired = sessions.expire_idle(150);
    c.eq(&expired.len(), &1, "C03 boundary expires idle session");
    c.eq(&expired[0].media_id, &7, "C03 expired media id");
    c.eq(&sessions.session_count(), &0, "C03 expired session removed");
    c.check(
        sessions.expire_idle(1000).is_empty(),
        "C03 idle expiry is single-shot",
    );
    sessions.open(8, 20);
    sessions.close(8);
    sessions.close(8);
    c.eq(&sessions.session_count(), &0, "C03 close is idempotent");

    let gate = localreel_media::gate::TranscodeGate::new(1, Duration::from_secs(60));
    let held = gate.admit("transcode").unwrap();
    c.eq(&gate.running(), &1, "C03 budget counts transcode");
    let unmetered = gate.admit("scan_source").unwrap();
    c.eq(&gate.running(), &1, "C03 scan is unmetered");
    drop(unmetered);
    drop(held);
    c.eq(&gate.running(), &0, "C03 admission drop releases slot");
    gate.touch(1);
    gate.attach_job(1, "transcode", "job-1");
    gate.touch(1);
    c.eq(&gate.session_count(), &1, "C03 gate reuses session");
    gate.close(1);
    c.eq(&gate.session_count(), &0, "C03 gate close removes session");

    let fixture = env(&[], true);
    let jobs = JobQueue::new(fixture.db.clone(), EventBus::new(16));
    let reaper = localreel_media::gate::TranscodeGate::new(1, Duration::from_millis(50));
    let job_id = jobs.enqueue("transcode", "{}", None, 3).unwrap();
    reaper.touch(42);
    reaper.attach_job(42, "transcode", &job_id);
    std::thread::sleep(Duration::from_millis(80));
    let report = reaper.reap_idle(&jobs);
    c.eq(&report.sessions, &1, "C03 reaper dropped one session");
    c.eq(&report.canceled, &1, "C03 reaper cancelled one job");
    c.eq(&reaper.session_count(), &0, "C03 reaped session count");
    c.eq(
        &jobs.get(&job_id).unwrap().unwrap().status,
        &localreel_kernel::jobs::status::CANCELED.to_string(),
        "C03 queued job cancelled",
    );
    c.eq(
        &reaper.reap_idle(&jobs),
        &localreel_media::ReapReport::default(),
        "C03 second reap is empty",
    );
    c.finish(
        "C03-session-lifecycle-and-reaper",
        format!(
            "idle_expired={} canceled={} status={} budget_limit={}",
            expired.len(),
            report.canceled,
            localreel_kernel::jobs::status::CANCELED,
            gate.limit()
        ),
    )
}

// ---------------------------------------------------------------------------
// C04: old API facade stays compatible through the processing owner + policy
// ---------------------------------------------------------------------------

fn c04_legacy_facade_parity() -> ScenarioReport {
    let mut c = Checker::new();
    let matrix = [
        (
            "direct.mp4",
            Some("h264"),
            Some("aac"),
            PlaybackMode::Direct,
        ),
        ("remux.mkv", Some("h264"), Some("aac"), PlaybackMode::Remux),
        (
            "hevc.mkv",
            Some("hevc"),
            Some("aac"),
            PlaybackMode::Transcode,
        ),
        ("clip.webm", Some("vp9"), Some("opus"), PlaybackMode::Direct),
    ];
    for (filename, video, audio, expected) in matrix {
        c.eq(
            &localreel_media::playback::playback_mode(video, audio, filename).as_str(),
            &expected.as_str(),
            &format!("C04 legacy adapter mode {filename}"),
        );
        c.eq(
            &localreel_media_playback::playback_mode(video, audio, filename),
            &expected,
            &format!("C04 pure mode {filename}"),
        );
    }
    let fixture = env(&[("movie.mp4", b"x")], false);
    apply_processing(&fixture.db);
    let source = add_source(&fixture.db, &fixture.root);
    let id = insert_media(
        &fixture.db,
        source.id,
        "movie.mp4",
        Some("h264"),
        Some("aac"),
        10,
        100,
    );
    let service = MediaService::new(fixture.db.clone());
    let media = service.get_media(id).unwrap().unwrap();
    service
        .record_variant_for_media(&media, "transcode", "h264_aac", "movie.mp4", 10)
        .unwrap();
    let variant = service.find_variant(id, "transcode", "h264_aac").unwrap();
    c.eq(
        &variant.as_ref().map(|variant| variant.path.as_str()),
        &Some("movie.mp4"),
        "C04 old record/find variant delegates to owner",
    );
    c.eq(
        &service.cache_stats().unwrap().transcode_count,
        &1,
        "C04 old cache stats delegates to owner",
    );
    let probe = ProbeResult {
        streams: vec![ProbeStream {
            index: 2,
            codec_type: "audio".into(),
            codec_name: Some("aac".into()),
            language: Some("eng".into()),
            is_default: true,
            ..ProbeStream::default()
        }],
        ..ProbeResult::default()
    };
    c.eq(
        &service.replace_probe_tracks(id, &probe).unwrap(),
        &1,
        "C04 old probe tracks accepted",
    );
    let tracks = service.list_tracks(id).unwrap();
    c.eq(&tracks.len(), &1, "C04 old list_tracks sees replacement");
    c.check(
        service.get_track(id, tracks[0].id).unwrap().is_some(),
        "C04 old get_track scoped read works",
    );
    c.finish(
        "C04-legacy-facade-parity",
        format!(
            "matrix_rows={} variant={} tracks={}",
            matrix.len(),
            variant.is_some(),
            tracks.len()
        ),
    )
}

// ---------------------------------------------------------------------------
// C05: no library / no FFmpeg still permits raw direct access
// ---------------------------------------------------------------------------

fn c05_direct_open_without_library_or_ffmpeg() -> ScenarioReport {
    let mut c = Checker::new();
    let payload: &[u8] = b"raw-direct-bytes-18c";
    let fixture = env(&[("direct.mp4", payload)], false);
    let path = fixture.root.join("direct.mp4");
    let raw = std::fs::read(&path).unwrap();
    c.eq(&raw, &payload.to_vec(), "C05 raw bytes unchanged");
    let storage = LocalStorage::new([fixture.root.clone()]).unwrap();
    let stat = storage.stat(&MediaUri::Local(path.clone())).unwrap();
    c.eq(
        &(stat.size as usize),
        &payload.len(),
        "C05 storage-local stat needs no DB/FFmpeg",
    );
    let missing_backends = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Missing);
    c.eq(
        &missing_backends.capabilities(),
        &ProcessingCapabilities::all_missing(),
        "C05 missing FFmpeg leaves processing unavailable",
    );
    let registry = ProcessingProviderRegistry::new(Some(Arc::new(missing_backends)));
    let error = registry.require(ProcessingOperation::Remux).unwrap_err();
    c.eq(
        &error.code,
        &MEDIA_PROCESSING_UNAVAILABLE,
        "C05 processing fail code",
    );
    c.eq(
        &std::fs::read(&path).unwrap(),
        &payload.to_vec(),
        "C05 raw access still works with missing FFmpeg",
    );
    c.check(
        std::fs::metadata(&path)
            .map(|meta| meta.len() as usize)
            .unwrap_or(0)
            == payload.len(),
        "C05 direct open does not depend on MediaService",
    );
    c.finish(
        "C05-direct-open-without-library-or-ffmpeg",
        format!(
            "raw_bytes={} stat_bytes={} processing_error={}",
            raw.len(),
            stat.size,
            error.code
        ),
    )
}

// ---------------------------------------------------------------------------
// C06: migration scope is additive; old rows/state/schema remain
// ---------------------------------------------------------------------------

fn c06_migration_and_state_preservation() -> ScenarioReport {
    let mut c = Checker::new();
    let fixture = env(&[("movie.mp4", b"x")], true);
    let source = add_source(&fixture.db, &fixture.root);
    let id = insert_media(
        &fixture.db,
        source.id,
        "movie.mp4",
        Some("h264"),
        Some("aac"),
        10,
        100,
    );
    seed_state(&fixture.db, id, 1, true, 42.0);
    seed_variant(&fixture.db, id, "transcode", "legacy", "legacy.mp4");
    seed_track(&fixture.db, id, 2, "aac");
    let media_before = localreel_media_harness::support::media_rows(&fixture.db);
    let state_before = state_rows(&fixture.db);
    let variants_before = variant_rows(&fixture.db);
    let tracks_before = track_rows(&fixture.db);
    let before_counts = (
        count(&fixture.db, "media"),
        count(&fixture.db, "media_state"),
        count(&fixture.db, "media_variants"),
        count(&fixture.db, "media_tracks"),
    );
    c.eq(
        &before_counts,
        &(1, 1, 1, 1),
        "C06 old rows exist before migration",
    );
    apply_processing(&fixture.db);
    c.eq(
        &before_counts,
        &(
            count(&fixture.db, "media"),
            count(&fixture.db, "media_state"),
            count(&fixture.db, "media_variants"),
            count(&fixture.db, "media_tracks"),
        ),
        "C06 old row counts survive migration",
    );
    c.eq(
        &media_before,
        &localreel_media_harness::support::media_rows(&fixture.db),
        "C06 media rows unchanged",
    );
    c.eq(
        &state_before,
        &state_rows(&fixture.db),
        "C06 user state unchanged",
    );
    c.eq(
        &variants_before,
        &variant_rows(&fixture.db),
        "C06 variant rows unchanged",
    );
    c.eq(
        &tracks_before,
        &track_rows(&fixture.db),
        "C06 track rows unchanged",
    );
    let media_scope_rows: i64 = fixture
        .db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM sys_migrations WHERE scope = 'media'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let processing_scope_rows: i64 = fixture
        .db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM sys_migrations WHERE scope = 'media.processing'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    c.eq(&media_scope_rows, &12, "C06 legacy media scope still 1..12");
    c.eq(
        &processing_scope_rows,
        &1,
        "C06 new media.processing/1 applied once",
    );
    let total_before_reapply = count(&fixture.db, "sys_migrations");
    apply_processing(&fixture.db);
    c.eq(
        &count(&fixture.db, "sys_migrations"),
        &total_before_reapply,
        "C06 re-applying processing scope is a no-op",
    );
    c.eq(
        &MediaProcessing::new(fixture.db.clone())
            .find_variant(id, "transcode", "legacy")
            .unwrap(),
        &None,
        "C06 pre-provenance variant fails closed after upgrade",
    );
    c.eq(
        &MediaProcessing::new(fixture.db.clone())
            .list_tracks(id)
            .unwrap()
            .len(),
        &1,
        "C06 old embedded track readable through new owner",
    );
    c.finish(
        "C06-migration-and-state-preservation",
        format!(
            "media_scope={} processing_scope={} state_rows={} variants={} tracks={}",
            media_scope_rows,
            processing_scope_rows,
            state_rows(&fixture.db).len(),
            variant_rows(&fixture.db).len(),
            track_rows(&fixture.db).len()
        ),
    )
}

// ---------------------------------------------------------------------------
// C07: FFmpeg compatibility provider vs alt/missing providers
// ---------------------------------------------------------------------------

struct ProbeOnlyAlt;

impl MediaProcessingProvider for ProbeOnlyAlt {
    fn provider(&self) -> &'static str {
        "media.processing.test-alt"
    }

    fn capabilities(&self) -> ProcessingCapabilities {
        ProcessingCapabilities {
            probe: OperationState::Available,
            ..ProcessingCapabilities::all_missing()
        }
    }
}

fn c07_processing_provider_replacement() -> ScenarioReport {
    let mut c = Checker::new();
    let full = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full);
    c.eq(
        &full.provider(),
        &"media.processing.ffmpeg",
        "C07 FFmpeg compatibility provider id",
    );
    let full_caps = full.capabilities();
    c.eq(
        &full_caps.probe,
        &OperationState::Available,
        "C07 full probe available",
    );
    c.eq(
        &full_caps.remux,
        &OperationState::Available,
        "C07 full remux available",
    );
    c.eq(
        &full_caps.audio_transcode,
        &OperationState::Unknown,
        "C07 unread encoders stay unknown",
    );
    c.eq(
        &full_caps.burn_in,
        &OperationState::Missing,
        "C07 burn-in remains missing for FFmpeg adapter",
    );
    c.eq(
        &full.require(ProcessingOperation::Remux),
        &Ok(()),
        "C07 FFmpeg provider permits verified remux",
    );
    let missing = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Missing);
    let registry = ProcessingProviderRegistry::new(Some(Arc::new(missing)));
    let missing_error = registry.require(ProcessingOperation::Remux).unwrap_err();
    c.eq(
        &missing_error.code,
        &MEDIA_PROCESSING_UNAVAILABLE,
        "C07 missing provider structured error",
    );
    let mut registry = ProcessingProviderRegistry::new(Some(Arc::new(ProbeOnlyAlt)));
    c.eq(
        &registry.active_provider(),
        &Some("media.processing.test-alt"),
        "C07 alt provider becomes the only active provider",
    );
    c.eq(
        &registry.require(ProcessingOperation::Probe),
        &Ok(()),
        "C07 alt supports probe",
    );
    c.check(
        registry.require(ProcessingOperation::Remux).is_err(),
        "C07 alt does not inherit FFmpeg capabilities",
    );
    registry.replace(None);
    c.eq(
        &registry.active_provider(),
        &None,
        "C07 replacing with missing drops the old provider",
    );
    c.eq(
        &registry
            .require(ProcessingOperation::Probe)
            .unwrap_err()
            .code,
        &MEDIA_PROCESSING_UNAVAILABLE,
        "C07 missing registry fails closed",
    );
    c.finish(
        "C07-processing-provider-replacement",
        format!(
            "ffmpeg={} alt={} missing_code={}",
            full.provider(),
            "media.processing.test-alt",
            missing_error.code
        ),
    )
}
