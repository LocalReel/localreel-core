//! T05/05a playback negotiation: legacy no-body regression and the negotiated
//! path (T04 decision + T08 backend capabilities/targets).
//!
//! The old clients (Web/Android) send no body at all. Those requests must keep
//! producing exactly the old JSON, status codes, job payloads and dedupe keys.
//! A non-empty JSON body opts into negotiation: `decide_playback` maps the
//! client's declared capabilities and the server's confirmed backends onto a
//! plan; the route maps that plan onto the existing modes and queues at most
//! one T08 `transcode` job per target.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use localreel_api::state::AppStateParts;
use localreel_api::{router, AppState};
use localreel_kernel::config::Config;
use localreel_kernel::db::Database;
use localreel_kernel::events::EventBus;
use localreel_kernel::jobs::JobQueue;
use localreel_kernel::media_ops::{
    FakeCapabilityProvider, FfmpegCapability, HwAccel, FAKE_TONE_MAP_FILTER_TABLE,
};
use localreel_kernel::migrations;
use localreel_media::backends::MediaBackends;
use localreel_media::playback::{BackendState, PlaybackTarget};
use localreel_media::MediaService;
use serde_json::{json, Value};
use tower::ServiceExt;

// --- capability fixtures ---------------------------------------------------

/// Full fake install: libx264/libx265, aac/libmp3lame, HLS packaging, tone map
/// filters and a hardware encoder in the fake table.
fn full_backends() -> MediaBackends {
    MediaBackends::from_capabilities(FakeCapabilityProvider::full().capabilities())
}

/// Full install whose encoder table lacks libmp3lame (mp3 target unavailable).
const ENCODERS_NO_MP3: &str = "\
 V....D libx264              H.264 (codec h264)\n \
 V....D libx265              HEVC (codec hevc)\n \
 A....D aac                  AAC (Advanced Audio Coding)\n";

/// Full install with audio encoders only: remux and audio targets work, but
/// there is no confirmed video encoder.
const ENCODERS_AUDIO_ONLY: &str = "\
 A....D aac                  AAC (Advanced Audio Coding)\n \
 A....D libmp3lame           libmp3lame MP3 (codec mp3)\n";

fn backends_from_table(encoders: &str) -> MediaBackends {
    MediaBackends::from_capabilities(
        FakeCapabilityProvider::with_encoder_table(encoders, FAKE_TONE_MAP_FILTER_TABLE)
            .capabilities(),
    )
}

// --- app state / fixtures --------------------------------------------------

fn test_state(dir: &Path, backends: MediaBackends) -> Arc<AppState> {
    let db = Database::open(dir.join("api.db").to_str().unwrap(), 1).unwrap();
    migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
    migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    migrations::apply(&db, "plugin", localreel_plugin::audit::migrations()).unwrap();
    let events = EventBus::new(16);
    let jobs = JobQueue::new(db.clone(), events.clone());
    let mut config = Config::default();
    config.set_data_dir(dir.to_path_buf());
    // The shipped default: no sign-in on loopback. The route under test is a
    // viewer action, so tests do not need a session.
    config.auth.require_sign_in = false;
    let plugins = Arc::new(localreel_plugin::PluginHost::with_options(
        db.clone(),
        dir.join("plugins"),
        Duration::from_secs(5),
    ));
    AppState::new(AppStateParts {
        config,
        db: db.clone(),
        events,
        jobs,
        media: MediaService::new(db.clone()),
        accounts: localreel_media::AccountService::new(db.clone()),
        transcodes: Arc::new(localreel_media::TranscodeGate::new(
            2,
            Duration::from_secs(900),
        )),
        plugins,
        config_source: None,
        metadata_provider: None,
        ffmpeg_capability: backends.ffmpeg_capability,
        hwaccel: HwAccel::None,
        media_backends: backends,
        processing: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn seed_media_with_uri(
    state: &AppState,
    dir: &Path,
    uid: &str,
    filename: &str,
    uri: &str,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
    width: Option<i32>,
    height: Option<i32>,
    bitrate: Option<i64>,
    duration: Option<f64>,
    tracks: &[(i64, &str, &str, bool)],
) -> i64 {
    let library = dir.join("library").join(uid);
    std::fs::create_dir_all(&library).unwrap();
    let source = state.media.add_source(library.to_str().unwrap()).unwrap();
    let now = localreel_kernel::time::now_secs();
    state
        .db
        .with_write(|connection| {
            connection.execute(
                "INSERT INTO media (uid, source_id, uri, canonical_path, filename,
                     duration, width, height, file_size, modified_at,
                     video_codec, audio_codec, bitrate, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, 0, 0, ?8, ?9, ?10, ?11, ?11)",
                (
                    uid,
                    source.id,
                    uri,
                    filename,
                    duration,
                    width,
                    height,
                    video_codec,
                    audio_codec,
                    bitrate,
                    now,
                ),
            )?;
            let media_id = connection.last_insert_rowid();
            for (stream_index, codec, language, is_default) in tracks {
                connection.execute(
                    "INSERT INTO media_tracks (media_id, kind, source, stream_index,
                         format, language, is_default, is_forced, created_at)
                     VALUES (?1, 'audio', 'embedded', ?2, ?3, ?4, ?5, 0, ?6)",
                    (
                        media_id,
                        stream_index,
                        codec,
                        language,
                        i64::from(*is_default),
                        now,
                    ),
                )?;
            }
            Ok(media_id)
        })
        .unwrap()
}

/// Seed the J03 profile row: HEVC/AAC MKV, 1920x1080, 8 Mbps total, one
/// default AAC audio stream. The legacy schema has no HDR/bit-depth fields;
/// the route's documented legacy policy describes this row as SDR/8-bit.
fn seed_j03(state: &AppState, dir: &Path) -> i64 {
    seed_media_with_uri(
        state,
        dir,
        "j03",
        "j03.mkv",
        &dir.join("library")
            .join("j03")
            .join("j03.mkv")
            .to_string_lossy(),
        Some("hevc"),
        Some("aac"),
        Some(1920),
        Some(1080),
        Some(8_000_000),
        Some(60.0),
        &[(1, "aac", "en", true)],
    )
}

fn seed_h264_mkv(state: &AppState, dir: &Path) -> i64 {
    seed_media_with_uri(
        state,
        dir,
        "h264mkv",
        "remux.mkv",
        &dir.join("library")
            .join("h264mkv")
            .join("remux.mkv")
            .to_string_lossy(),
        Some("h264"),
        Some("aac"),
        Some(1920),
        Some(1080),
        Some(8_000_000),
        Some(60.0),
        &[(1, "aac", "en", true)],
    )
}

fn seed_h264_mp4(state: &AppState, dir: &Path) -> i64 {
    seed_media_with_uri(
        state,
        dir,
        "h264mp4",
        "direct.mp4",
        &dir.join("library")
            .join("h264mp4")
            .join("direct.mp4")
            .to_string_lossy(),
        Some("h264"),
        Some("aac"),
        Some(1920),
        Some(1080),
        Some(8_000_000),
        Some(60.0),
        &[(1, "aac", "en", true)],
    )
}

/// Direct-playable MP4 with a default (stream 1) and a second (stream 2) track.
fn seed_two_track_mp4(state: &AppState, dir: &Path) -> (i64, i64, i64) {
    let media_id = seed_media_with_uri(
        state,
        dir,
        "twotrack",
        "two.mp4",
        &dir.join("library")
            .join("twotrack")
            .join("two.mp4")
            .to_string_lossy(),
        Some("h264"),
        Some("aac"),
        Some(1920),
        Some(1080),
        Some(8_000_000),
        Some(60.0),
        &[(1, "aac", "ja", true), (2, "aac", "en", false)],
    );
    let tracks = state.media.list_tracks(media_id).unwrap();
    assert_eq!(tracks.len(), 2);
    (media_id, tracks[0].id, tracks[1].id)
}

fn seed_hls(state: &AppState, dir: &Path) -> i64 {
    seed_media_with_uri(
        state,
        dir,
        "hls",
        "index.m3u8",
        "https://example.com/hls/index.m3u8",
        Some("h264"),
        Some("aac"),
        Some(1280),
        Some(720),
        None,
        Some(60.0),
        &[(1, "aac", "en", true)],
    )
}

// --- HTTP helpers ----------------------------------------------------------

async fn post_raw(
    state: &Arc<AppState>,
    media_id: i64,
    query: &str,
    raw_body: Option<&str>,
) -> (StatusCode, Value) {
    let app = router(state.clone());
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/media/{media_id}/playback{query}"))
        .header("host", "127.0.0.1:3001");
    let body = match raw_body {
        Some(raw) => {
            builder = builder.header("content-type", "application/json");
            Body::from(raw.to_string())
        }
        None => Body::empty(),
    };
    let response = app.oneshot(builder.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn post_body(
    state: &Arc<AppState>,
    media_id: i64,
    query: &str,
    body: &Value,
) -> (StatusCode, Value) {
    post_raw(state, media_id, query, Some(&body.to_string())).await
}

fn jobs(state: &AppState) -> Vec<localreel_kernel::jobs::JobRecord> {
    state.jobs.list_recent(50).unwrap()
}

fn job_payload(job: &localreel_kernel::jobs::JobRecord) -> Value {
    serde_json::from_str(&job.payload).unwrap()
}

/// Drive a `transcode` job to a terminal failure the way the worker does.
///
/// The playback routes enqueue with `max_attempts = 2`, so the first failure
/// schedules a retry (with backoff) and only the second failure is terminal.
/// `failed_attempt` only remembers a terminal `failed` row, so tests must
/// claim/fail twice instead of assuming one failure sticks.
async fn fail_transcode_job_terminally(state: &AppState, job_id: &str) {
    for attempt in 1..=2 {
        let claimed = loop {
            if let Some(job) = state.jobs.claim("test-worker", 60).unwrap() {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        assert_eq!(claimed.id, job_id, "attempt {attempt}");
        state.jobs.fail(job_id, "ffmpeg exploded").unwrap();
        if attempt == 1 {
            // The queued retry has `available_at = now + 2s`; wait it out.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

// --- capability JSON -------------------------------------------------------

/// The wire shape of T04's `ClientPlaybackCapabilities` (serde tag/content).
fn full_capabilities() -> Value {
    json!({
        "containers": {"state": "supported", "values": ["mp4", "mkv"]},
        "video_codecs": {"state": "supported", "values": ["h264", "hevc"]},
        "audio_codecs": {"state": "supported", "values": ["aac", "mp3"]},
        "hdr": {"state": "supported", "values": ["sdr"]},
        "max_width": {"state": "known", "value": 3840},
        "max_height": {"state": "known", "value": 2160},
        "max_bit_depth": {"state": "known", "value": 10},
        "max_bitrate_bps": {"state": "unlimited"},
        "embedded_subtitles": "supported",
        "sidecar_subtitles": "supported",
        "hls": "supported"
    })
}

/// Every dimension explicitly `unknown` (never empty / unsupported).
fn unknown_capabilities() -> Value {
    json!({
        "containers": {"state": "unknown"},
        "video_codecs": {"state": "unknown"},
        "audio_codecs": {"state": "unknown"},
        "hdr": {"state": "unknown"},
        "max_width": {"state": "unknown"},
        "max_height": {"state": "unknown"},
        "max_bit_depth": {"state": "unknown"},
        "max_bitrate_bps": {"state": "unknown"},
        "embedded_subtitles": "unknown",
        "sidecar_subtitles": "unknown",
        "hls": "unknown"
    })
}

fn negotiation_body(capabilities: Value) -> Value {
    json!({ "version": 1, "capabilities": capabilities })
}

fn negotiation_body_with(capabilities: Value, preferences: Value, network: Value) -> Value {
    json!({
        "version": 1,
        "capabilities": capabilities,
        "preferences": preferences,
        "network": network
    })
}

/// The `PlaybackTarget` T04 emits for an mp4 target with the given streams.
fn expected_target(
    video: Option<&str>,
    audio: Option<&str>,
    bitrate: Option<u64>,
    hardware_acceleration: bool,
) -> PlaybackTarget {
    PlaybackTarget {
        container: Some("mp4".to_string()),
        video_codec: video.map(str::to_string),
        audio_codec: audio.map(str::to_string),
        audio_stream: None,
        video_bitrate_bps: bitrate,
        max_width: None,
        max_height: None,
        max_bit_depth: None,
        hdr: None,
        hardware_acceleration,
    }
}

/// Whether the full fake capability table confirms a hardware encoder; used
/// so target assertions stay platform-independent.
fn full_fake_hw() -> bool {
    full_backends().hardware_acceleration == BackendState::Available
}

fn expected_dedupe_key(
    state: &AppState,
    media_id: i64,
    target: &PlaybackTarget,
    audio_stream: Option<usize>,
) -> (String, String) {
    let media = state.media.get_media(media_id).unwrap().unwrap();
    let variant_key = localreel_media::negotiated_variant_key(target, audio_stream);
    let dedupe_key = format!(
        "transcode:{}:{}:{}:{variant_key}",
        media.id, media.file_size, media.modified_at
    );
    (variant_key, dedupe_key)
}

// ===========================================================================
// Legacy path (no body): byte/field-identical to the pre-negotiation route
// ===========================================================================

#[tokio::test]
async fn legacy_no_body_direct_is_field_identical() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mp4(&state, dir.path());

    let (status, body) = post_raw(&state, media_id, "", None).await;

    assert_eq!(status, StatusCode::OK);
    // Exactly the old two-field direct answer: no `decision`, no `code`,
    // `job_id` or `message`.
    assert_eq!(
        body,
        json!({
            "mode": "direct",
            "url": format!("/api/v1/media/{media_id}/stream")
        })
    );
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn legacy_no_body_remux_keeps_the_legacy_preset_and_payload() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mkv(&state, dir.path());

    let (status, body) = post_raw(&state, media_id, "", None).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        body,
        json!({
            "mode": "preparing",
            "job_id": body["job_id"],
            "message": "transcode started"
        })
    );
    assert_eq!(body.as_object().unwrap().len(), 3, "no decision field");
    let job_id = body["job_id"].as_str().unwrap();
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, job_id);
    assert_eq!(listed[0].kind, "transcode");
    assert_eq!(
        job_payload(&listed[0]),
        json!({
            "media_id": media_id,
            "preset": "remux_h264",
            "audio_stream": null
        })
    );
    let dedupe = listed[0].dedupe_key.as_deref().unwrap();
    assert_eq!(
        dedupe,
        format!("transcode:{media_id}:0:0:remux_h264"),
        "the legacy variant key must stay unchanged"
    );
}

#[tokio::test]
async fn legacy_no_body_transcode_keeps_the_legacy_preset() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let (status, body) = post_raw(&state, media_id, "", None).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["mode"], "preparing");
    assert!(body.get("decision").is_none());
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    assert_eq!(
        job_payload(&listed[0]),
        json!({
            "media_id": media_id,
            "preset": "h264_aac",
            "audio_stream": null
        })
    );
    assert_eq!(
        listed[0].dedupe_key.as_deref().unwrap(),
        format!("transcode:{media_id}:0:0:h264_aac")
    );
}

#[tokio::test]
async fn legacy_no_body_failed_attempt_is_remembered_and_retry_requeues() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let (status, first) = post_raw(&state, media_id, "", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let first_job = first["job_id"].as_str().unwrap().to_string();

    fail_transcode_job_terminally(&state, &first_job).await;

    let (status, polled) = post_raw(&state, media_id, "", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        polled,
        json!({
            "mode": "failed",
            "code": "prepare_failed",
            "message": "this file could not be prepared"
        })
    );
    assert_eq!(jobs(&state).len(), 1, "a failed attempt is not requeued");

    let (status, retried) = post_raw(&state, media_id, "?retry=true", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let second_job = retried["job_id"].as_str().unwrap();
    assert_ne!(second_job, first_job);
    assert_eq!(jobs(&state).len(), 2);
}

#[tokio::test]
async fn legacy_no_body_hls_format_still_packages_hls() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_hls(&state, dir.path());

    let (status, body) = post_raw(&state, media_id, "?format=hls", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["mode"], "preparing");
    assert_eq!(body["message"], "hls packaging started");
    assert!(body.get("decision").is_none());
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, "hls_package");
    assert_eq!(job_payload(&listed[0]), json!({ "media_id": media_id }));

    // Once registered and present on disk, the old HLS path answers ready.
    let hls_dir = state.config.media.hls_dir.clone();
    std::fs::create_dir_all(&hls_dir).unwrap();
    std::fs::write(hls_dir.join("index.m3u8"), b"#EXTM3U\n").unwrap();
    state
        .media
        .record_variant(media_id, "hls", "default", "index.m3u8", 8)
        .unwrap();
    let (status, body) = post_raw(&state, media_id, "?format=hls", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "mode": "ready", "url": "/hls/index.m3u8" }));
}

#[tokio::test]
async fn legacy_no_body_hls_source_is_direct_with_the_source_url() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_hls(&state, dir.path());

    let (status, body) = post_raw(&state, media_id, "", None).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "mode": "direct",
            "url": "https://example.com/hls/index.m3u8"
        })
    );
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn legacy_no_body_missing_media_keeps_the_old_404_shape() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    state
        .db
        .with_write(|connection| {
            connection.execute("UPDATE media SET missing_at = 1 WHERE id = ?1", [media_id])?;
            Ok(())
        })
        .unwrap();

    let (status, body) = post_raw(&state, media_id, "", None).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({
            "mode": "failed",
            "code": "media_missing",
            "message": "media file is missing"
        })
    );
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn legacy_no_body_unknown_track_is_still_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let (media_id, default_track, other) = seed_two_track_mp4(&state, dir.path());

    let (status, _) = post_raw(&state, media_id, "?audio=999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Selecting the default track keeps direct play; another track forces the
    // old transcode with the track in the legacy key and payload.
    let (status, body) = post_raw(&state, media_id, &format!("?audio={default_track}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "direct");
    assert!(body.get("decision").is_none());

    let (status, body) = post_raw(&state, media_id, &format!("?audio={other}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["mode"], "preparing");
    assert!(body.get("decision").is_none());
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["audio_stream"], 2);
    assert_eq!(payload["preset"], "h264_aac");
    assert!(listed[0]
        .dedupe_key
        .as_deref()
        .is_some_and(|key| key.ends_with("h264_aac_a2")));
}

// ===========================================================================
// Negotiation body validation and legacy fallbacks
// ===========================================================================

#[tokio::test]
async fn empty_bodies_and_an_empty_json_object_take_the_legacy_path() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mp4(&state, dir.path());

    // The old clients send no body; the pre-T05 tests sent `{}` as a
    // placeholder. Both must keep the untouched legacy answer without
    // `decision` (legacy wins for `{}`).
    for raw in ["", "   \n\t", "{}", " { } "] {
        let (status, body) = post_raw(&state, media_id, "", Some(raw)).await;
        assert_eq!(status, StatusCode::OK, "body {raw:?}");
        assert_eq!(
            body,
            json!({
                "mode": "direct",
                "url": format!("/api/v1/media/{media_id}/stream")
            }),
            "body {raw:?}"
        );
    }
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn invalid_negotiation_bodies_are_bad_requests() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let caps = full_capabilities();
    let cases: Vec<(&str, String)> = vec![
        ("malformed json", "{not json".to_string()),
        ("non-object json", "[]".to_string()),
        ("json null", "null".to_string()),
        (
            "version 2",
            json!({"version": 2, "capabilities": caps}).to_string(),
        ),
        (
            "version wrong type",
            json!({"version": "1", "capabilities": caps}).to_string(),
        ),
        ("missing version", json!({"capabilities": caps}).to_string()),
        (
            "preferences without version or capabilities",
            json!({"preferences": {"allow_direct": false}}).to_string(),
        ),
        (
            "unknown field without version or capabilities",
            json!({"bogus": true}).to_string(),
        ),
        ("missing capabilities", json!({"version": 1}).to_string()),
        (
            "null capabilities",
            json!({"version": 1, "capabilities": null}).to_string(),
        ),
        (
            "empty capabilities object",
            json!({"version": 1, "capabilities": {}}).to_string(),
        ),
        (
            "capability of the wrong shape",
            json!({"version": 1, "capabilities": {"containers": []}}).to_string(),
        ),
        (
            "unknown top-level field",
            json!({"version": 1, "capabilities": caps, "bogus": true}).to_string(),
        ),
        (
            "unknown preference field",
            json!({
                "version": 1,
                "capabilities": caps,
                "preferences": {"bogus": true}
            })
            .to_string(),
        ),
        (
            "unknown network field",
            json!({
                "version": 1,
                "capabilities": caps,
                "network": {"bogus": 1}
            })
            .to_string(),
        ),
        (
            "bad degrade acceptance",
            json!({
                "version": 1,
                "capabilities": caps,
                "preferences": {"degrade_acceptance": "sometimes"}
            })
            .to_string(),
        ),
    ];

    for (name, raw) in cases {
        let (status, body) = post_raw(&state, media_id, "", Some(&raw)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(body["error"]["code"], "bad_request", "{name}: {body}");
    }
    assert!(jobs(&state).is_empty(), "no invalid request may queue work");
}

#[tokio::test]
async fn capabilities_unknown_inner_fields_are_ignored_for_forward_compatibility() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mp4(&state, dir.path());

    let mut caps = full_capabilities();
    caps["future_dimension"] = json!({"state": "unknown"});
    caps["containers"]["future_extra"] = json!(true);

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "direct");
    assert_eq!(body["decision"]["action"], "direct");
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn negotiation_with_missing_media_keeps_the_old_404_shape() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    state
        .db
        .with_write(|connection| {
            connection.execute("UPDATE media SET missing_at = 1 WHERE id = ?1", [media_id])?;
            Ok(())
        })
        .unwrap();

    let (status, body) =
        post_body(&state, media_id, "", &negotiation_body(full_capabilities())).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({
            "mode": "failed",
            "code": "media_missing",
            "message": "media file is missing"
        }),
        "a gone file has nothing to negotiate; old 404 shape is preserved"
    );
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn format_hls_keeps_the_legacy_hls_path_even_with_a_body() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_hls(&state, dir.path());

    // Valid body + format=hls: the old HLS job path wins; the negotiation body
    // is validated but not applied, so the response keeps the old shape.
    let (status, body) = post_body(
        &state,
        media_id,
        "?format=hls",
        &negotiation_body(full_capabilities()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["mode"], "preparing");
    assert_eq!(body["message"], "hls packaging started");
    assert!(body.get("decision").is_none());
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, "hls_package");
    assert_eq!(job_payload(&listed[0]), json!({ "media_id": media_id }));

    // A malformed body is still a 400, even on the HLS path.
    let (status, _) = post_raw(&state, media_id, "?format=hls", Some("{not json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(jobs(&state).len(), 1, "the rejected request queues nothing");
}

#[tokio::test]
async fn negotiated_hls_source_passthrough_is_direct_with_the_source_url() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_hls(&state, dir.path());

    let (status, body) =
        post_body(&state, media_id, "", &negotiation_body(full_capabilities())).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "direct");
    assert_eq!(body["url"], "https://example.com/hls/index.m3u8");
    assert_eq!(body["decision"]["status"], "executable");
    assert_eq!(body["decision"]["action"], "direct");
    assert_eq!(body["decision"]["reasons"], json!(["hls_passthrough"]));
    assert!(jobs(&state).is_empty());
}

// ===========================================================================
// J03: the six client/network profiles against the same HEVC/AAC MKV
// ===========================================================================

#[tokio::test]
async fn j03_full_support_is_direct() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let (status, body) =
        post_body(&state, media_id, "", &negotiation_body(full_capabilities())).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "mode": "direct",
            "url": format!("/api/v1/media/{media_id}/stream"),
            "decision": {
                "status": "executable",
                "action": "direct",
                "target": null,
                "legacy_preset": null,
                "reasons": ["direct_compatible"],
                "unknowns": [],
                "constraints": [],
                "requires_authorization": false,
                "requires_new_job": false,
                "subtitle": "none",
                "subtitle_stream": null
            }
        })
    );
    assert!(jobs(&state).is_empty(), "direct play queues no job");
}

#[tokio::test]
async fn j03_only_container_missing_is_remux_with_a_copy_video_target() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["mode"], "preparing");
    let job_id = body["job_id"].as_str().unwrap();
    let decision = &body["decision"];
    assert_eq!(decision["status"], "executable");
    assert_eq!(decision["action"], "remux");
    assert_eq!(decision["legacy_preset"], "remux_h264");
    assert_eq!(decision["requires_new_job"], true);
    assert_eq!(
        decision["reasons"],
        json!([
            "container_unsupported_by_client",
            "remux_required_for_container"
        ])
    );

    // The target copies both streams: no video (or audio) encoder is involved.
    let target = expected_target(Some("copy"), Some("copy"), None, false);
    assert_eq!(decision["target"], serde_json::to_value(&target).unwrap());

    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, job_id);
    assert_eq!(listed[0].kind, "transcode");
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["media_id"], media_id);
    assert_eq!(payload["preset"], "remux_h264");
    assert_eq!(payload["audio_stream"], Value::Null);
    assert_eq!(payload["target"], decision["target"]);

    let (variant_key, dedupe_key) = expected_dedupe_key(&state, media_id, &target, None);
    assert!(variant_key.starts_with("neg1_mp4_v-copy_a-copy_"));
    assert!(
        !variant_key.starts_with("remux_h264"),
        "old key space untouched"
    );
    assert_eq!(listed[0].dedupe_key.as_deref(), Some(dedupe_key.as_str()));
}

#[tokio::test]
async fn j03_missing_audio_is_audio_transcode_only_with_mp3_and_copy_video() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["audio_codecs"] = json!({"state": "supported", "values": ["mp3"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    let decision = &body["decision"];
    assert_eq!(decision["status"], "executable");
    assert_eq!(decision["action"], "audio_transcode_only");
    assert_eq!(decision["legacy_preset"], Value::Null);
    assert_eq!(decision["requires_new_job"], true);
    assert_eq!(
        decision["reasons"],
        json!([
            "audio_codec_unsupported_by_client",
            "audio_transcode_required"
        ])
    );

    let target = expected_target(Some("copy"), Some("mp3"), None, false);
    assert_eq!(decision["target"], serde_json::to_value(&target).unwrap());

    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["media_id"], media_id);
    assert!(
        payload.get("preset").is_none(),
        "no legacy preset fits an mp3-only audio target; target carries the plan"
    );
    assert_eq!(payload["audio_stream"], Value::Null);
    assert_eq!(payload["target"], decision["target"]);
    let (variant_key, _) = expected_dedupe_key(&state, media_id, &target, None);
    assert!(variant_key.starts_with("neg1_mp4_v-copy_a-mp3_"));
    assert_eq!(
        listed[0].dedupe_key.as_deref().unwrap(),
        format!("transcode:{media_id}:0:0:{variant_key}")
    );
}

#[tokio::test]
async fn j03_missing_video_is_video_transcode_to_h264() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["video_codecs"] = json!({"state": "supported", "values": ["h264"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    let decision = &body["decision"];
    assert_eq!(decision["status"], "executable");
    assert_eq!(decision["action"], "video_transcode");
    assert_eq!(decision["legacy_preset"], "h264_aac");
    assert_eq!(decision["requires_new_job"], true);
    assert_eq!(
        decision["reasons"],
        json!([
            "video_codec_unsupported_by_client",
            "video_transcode_required"
        ])
    );

    let target = expected_target(Some("h264"), Some("copy"), None, full_fake_hw());
    assert_eq!(decision["target"], serde_json::to_value(&target).unwrap());

    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["preset"], "h264_aac");
    assert_eq!(payload["target"], decision["target"]);
    let (variant_key, _) = expected_dedupe_key(&state, media_id, &target, None);
    assert!(variant_key.starts_with("neg1_mp4_v-h264_a-copy_"));
}

#[tokio::test]
async fn j03_low_bandwidth_degrades_to_a_1_400_000_bps_target() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let body = negotiation_body_with(
        full_capabilities(),
        json!({}),
        json!({"bandwidth_bps": 2_000_000}),
    );
    let (status, response) = post_body(&state, media_id, "", &body).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    let decision = &response["decision"];
    assert_eq!(decision["status"], "executable");
    assert_eq!(decision["action"], "degrade");
    assert_eq!(decision["legacy_preset"], "h264_aac");
    assert_eq!(decision["requires_new_job"], true);
    assert_eq!(
        decision["constraints"],
        json!([{"kind": "max_video_bitrate", "value": {"max_bps": 1_400_000}}])
    );
    assert_eq!(
        decision["reasons"],
        json!(["bitrate_cap_from_bandwidth", "video_transcode_required"])
    );

    let target = expected_target(Some("h264"), Some("copy"), Some(1_400_000), full_fake_hw());
    assert_eq!(decision["target"], serde_json::to_value(&target).unwrap());

    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["target"]["video_bitrate_bps"], 1_400_000);
    assert_eq!(payload["target"]["video_codec"], "h264");
    assert_eq!(payload["target"]["audio_codec"], "copy");
    assert_eq!(payload["preset"], "h264_aac");
    let (variant_key, _) = expected_dedupe_key(&state, media_id, &target, None);
    assert!(variant_key.contains("_vb-1400000_"));
    assert_eq!(
        listed[0].dedupe_key.as_deref().unwrap(),
        format!("transcode:{media_id}:0:0:{variant_key}")
    );
}

#[tokio::test]
async fn j03_unknown_capabilities_need_authorization_then_trial_direct() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    // First pass: everything unknown -> needs authorization, no job.
    let (status, body) = post_body(
        &state,
        media_id,
        "",
        &negotiation_body(unknown_capabilities()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "failed modes keep the old HTTP 200");
    assert_eq!(body["mode"], "failed");
    assert_eq!(body["code"], "authorization_required");
    assert!(body.get("job_id").is_none());
    assert_eq!(
        body["decision"],
        json!({
            "status": "needs_authorization",
            "action": "direct",
            "target": null,
            "legacy_preset": null,
            "reasons": [
                "client_audio_codec_unknown",
                "client_bit_depth_limit_unknown",
                "client_bitrate_limit_unknown",
                "client_container_unknown",
                "client_resolution_limit_unknown",
                "client_video_codec_unknown",
                "try_original_requires_authorization"
            ],
            "unknowns": [
                "client_audio_codec",
                "client_bit_depth_limit",
                "client_bitrate_limit",
                "client_container",
                "client_resolution_limit",
                "client_video_codec"
            ],
            "constraints": [],
            "requires_authorization": true,
            "requires_new_job": false,
            "subtitle": "none",
            "subtitle_stream": null
        })
    );
    assert!(jobs(&state).is_empty(), "authorization never queues work");

    // The user authorizes trying the original: same body + allow flag -> direct.
    let retry = negotiation_body_with(
        unknown_capabilities(),
        json!({"allow_try_original_on_unknown": true}),
        json!({}),
    );
    let (status, body) = post_body(&state, media_id, "", &retry).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "direct");
    assert_eq!(body["url"], format!("/api/v1/media/{media_id}/stream"));
    assert_eq!(body["decision"]["status"], "executable");
    assert_eq!(body["decision"]["action"], "direct");
    assert_eq!(body["decision"]["requires_authorization"], false);
    assert_eq!(body["decision"]["requires_new_job"], false);
    assert_eq!(
        body["decision"]["reasons"],
        json!([
            "client_audio_codec_unknown",
            "client_bit_depth_limit_unknown",
            "client_bitrate_limit_unknown",
            "client_container_unknown",
            "client_resolution_limit_unknown",
            "client_video_codec_unknown",
            "try_original_authorized"
        ])
    );
    assert_eq!(
        body["decision"]["unknowns"],
        json!([
            "client_audio_codec",
            "client_bit_depth_limit",
            "client_bitrate_limit",
            "client_container",
            "client_resolution_limit",
            "client_video_codec"
        ])
    );
    assert!(jobs(&state).is_empty(), "trying the original queues no job");
}

// ===========================================================================
// Environment: reuse, no duplicate jobs, accurate requires_new_job
// ===========================================================================

#[tokio::test]
async fn repeated_negotiated_request_reuses_the_pending_job() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
    let body = negotiation_body(caps);

    let (status, first) = post_body(&state, media_id, "", &body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(first["decision"]["requires_new_job"], true);
    let job_id = first["job_id"].as_str().unwrap().to_string();

    let (status, second) = post_body(&state, media_id, "", &body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "reusing an in-flight job is not a 202"
    );
    assert_eq!(second["mode"], "preparing");
    assert_eq!(second["job_id"], job_id);
    assert_eq!(second["decision"]["status"], "executable");
    assert_eq!(second["decision"]["action"], "remux");
    assert_eq!(second["decision"]["requires_new_job"], false);
    assert!(second["decision"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "pending_job_reused"));
    assert_eq!(
        jobs(&state).len(),
        1,
        "no duplicate job for the same target"
    );
}

/// Two requests for the same target arriving together must still leave one
/// job: `enqueue` dedupes on the target key. Depending on the race, one caller
/// sees `requires_new_job: false` (pending) or both were decided before the
/// other queued; either way both name the same job.
#[tokio::test]
async fn concurrent_negotiated_requests_create_a_single_job() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mkv(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
    let body = negotiation_body(caps);

    let (first, second) = tokio::join!(
        post_body(&state, media_id, "", &body),
        post_body(&state, media_id, "", &body),
    );

    for (status, response) in [&first, &second] {
        assert!(
            matches!(*status, StatusCode::ACCEPTED | StatusCode::OK),
            "unexpected status {status}: {response}"
        );
        assert_eq!(response["mode"], "preparing");
    }
    assert_eq!(first.1["job_id"], second.1["job_id"]);
    assert_eq!(jobs(&state).len(), 1, "concurrent polling queues one job");
}

#[tokio::test]
async fn negotiated_prepared_variant_is_ready_without_a_job() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});

    let target = expected_target(Some("copy"), Some("copy"), None, false);
    let (variant_key, _) = expected_dedupe_key(&state, media_id, &target, None);
    let filename = format!("transcode_j03_{variant_key}.mp4");
    std::fs::create_dir_all(&state.config.media.transcode_dir).unwrap();
    std::fs::write(state.config.media.transcode_dir.join(&filename), b"mp4").unwrap();
    state
        .media
        .record_variant(media_id, "transcode", &variant_key, &filename, 3)
        .unwrap();

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "ready");
    assert_eq!(body["url"], format!("/transcodes/{filename}"));
    assert_eq!(body["decision"]["requires_new_job"], false);
    assert!(body["decision"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "prepared_variant_reused"));
    assert!(jobs(&state).is_empty(), "a cached variant needs no job");
}

#[tokio::test]
async fn negotiated_job_completion_registers_a_reusable_variant() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mkv(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
    let body = negotiation_body(caps);

    let (status, first) = post_body(&state, media_id, "", &body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job_id = first["job_id"].as_str().unwrap().to_string();
    let target = expected_target(Some("copy"), Some("copy"), None, false);
    let (variant_key, _) = expected_dedupe_key(&state, media_id, &target, None);

    // Simulate the T08 handler: claim/complete the job and publish the variant
    // under the negotiated key. (Actual encoding is T08's acceptance.)
    let claimed = state.jobs.claim("test-worker", 60).unwrap().unwrap();
    assert_eq!(claimed.id, job_id);
    state
        .jobs
        .complete(&job_id, r#"{"negotiated":true}"#)
        .unwrap();
    let filename = format!("transcode_h264mkv_{variant_key}.mp4");
    std::fs::create_dir_all(&state.config.media.transcode_dir).unwrap();
    std::fs::write(state.config.media.transcode_dir.join(&filename), b"mp4").unwrap();
    state
        .media
        .record_variant(media_id, "transcode", &variant_key, &filename, 3)
        .unwrap();

    let (status, second) = post_body(&state, media_id, "", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["mode"], "ready");
    assert_eq!(second["url"], format!("/transcodes/{filename}"));
    assert_eq!(second["decision"]["requires_new_job"], false);
    assert_eq!(jobs(&state).len(), 1, "ready reuse creates no second job");
}

#[tokio::test]
async fn negotiated_failure_is_remembered_and_retry_requeues() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mkv(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
    let body = negotiation_body(caps);

    let (status, first) = post_body(&state, media_id, "", &body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let first_job = first["job_id"].as_str().unwrap().to_string();
    fail_transcode_job_terminally(&state, &first_job).await;

    // A plain poll reports the remembered failure and does not requeue.
    let (status, polled) = post_body(&state, media_id, "", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(polled["mode"], "failed");
    assert_eq!(polled["code"], "prepare_failed");
    assert_eq!(polled["message"], "this file could not be prepared");
    assert_eq!(polled["decision"]["status"], "blocked");
    assert_eq!(polled["decision"]["requires_new_job"], false);
    assert_eq!(jobs(&state).len(), 1);

    // `retry=true` lets the caller say "run it anyway": a new job is queued.
    let (status, retried) = post_body(&state, media_id, "?retry=true", &body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let second_job = retried["job_id"].as_str().unwrap();
    assert_ne!(second_job, first_job);
    assert_eq!(retried["decision"]["requires_new_job"], true);
    assert_eq!(jobs(&state).len(), 2);
}

// ===========================================================================
// Audio track selection maps onto requested_audio_track
// ===========================================================================

#[tokio::test]
async fn negotiated_audio_query_maps_to_the_requested_audio_track() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let (media_id, default_track, other_track) = seed_two_track_mp4(&state, dir.path());
    let body = negotiation_body(full_capabilities());

    // Choosing the default track keeps direct play (same as the legacy query).
    let (status, response) =
        post_body(&state, media_id, &format!("?audio={default_track}"), &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["mode"], "direct");
    assert_eq!(response["decision"]["action"], "direct");
    assert!(jobs(&state).is_empty());

    // Choosing another track forces processing; the target and payload carry
    // the stream index and the variant key includes `as-2`.
    let (status, response) =
        post_body(&state, media_id, &format!("?audio={other_track}"), &body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(response["mode"], "preparing");
    let decision = &response["decision"];
    assert_eq!(decision["status"], "executable");
    assert_eq!(decision["action"], "remux");
    assert_eq!(
        decision["reasons"],
        json!(["audio_track_switch_requires_processing"])
    );
    let mut expected = expected_target(Some("copy"), Some("copy"), None, false);
    expected.audio_stream = Some(2);
    assert_eq!(decision["target"], serde_json::to_value(&expected).unwrap());
    assert_eq!(decision["legacy_preset"], "remux_h264");

    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["audio_stream"], 2);
    assert_eq!(payload["target"]["audio_stream"], 2);
    let (variant_key, dedupe_key) = expected_dedupe_key(&state, media_id, &expected, Some(2));
    assert!(variant_key.ends_with("_as-a2"), "{variant_key}");
    assert_eq!(listed[0].dedupe_key.as_deref(), Some(dedupe_key.as_str()));

    // Unknown track ids keep the legacy 404/400 answers.
    let (status, _) = post_body(&state, media_id, "?audio=999", &body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ===========================================================================
// Preferences subset
// ===========================================================================

#[tokio::test]
async fn negotiation_preferences_are_applied_over_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_h264_mp4(&state, dir.path());

    // allow_direct=false on a direct-playable file -> blocked, no job.
    let body = negotiation_body_with(
        full_capabilities(),
        json!({"allow_direct": false}),
        json!({}),
    );
    let (status, response) = post_body(&state, media_id, "", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["mode"], "failed");
    assert_eq!(response["code"], "playback_blocked");
    assert_eq!(response["decision"]["status"], "blocked");
    assert_eq!(response["decision"]["action"], "direct");
    assert_eq!(
        response["decision"]["reasons"],
        json!(["direct_disallowed_by_user"])
    );
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn save_data_preference_degrades_the_video_bitrate() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let body = negotiation_body_with(full_capabilities(), json!({"save_data": true}), json!({}));
    let (status, response) = post_body(&state, media_id, "", &body).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    let decision = &response["decision"];
    assert_eq!(decision["action"], "degrade");
    assert_eq!(decision["target"]["video_bitrate_bps"], 1_500_000);
    assert!(decision["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "bitrate_cap_from_save_data"));
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    assert_eq!(
        job_payload(&listed[0])["target"]["video_bitrate_bps"],
        1_500_000
    );
}

#[tokio::test]
async fn degrade_acceptance_never_blocks_the_low_bandwidth_plan() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());

    let body = negotiation_body_with(
        full_capabilities(),
        json!({"degrade_acceptance": "never"}),
        json!({"bandwidth_bps": 2_000_000}),
    );
    let (status, response) = post_body(&state, media_id, "", &body).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["mode"], "failed");
    assert_eq!(response["code"], "playback_blocked");
    assert_eq!(response["decision"]["status"], "blocked");
    assert!(response["decision"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "degrade_disallowed_by_user"));
    assert_eq!(response["decision"]["requires_new_job"], false);
    assert!(
        jobs(&state).is_empty(),
        "a blocked degradation queues nothing"
    );
}

// ===========================================================================
// needs_probe / blocked mapping
// ===========================================================================

fn device_caps() -> Value {
    let mut caps = unknown_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
    caps["video_codecs"] = json!({"state": "supported", "values": ["h264", "hevc"]});
    caps["audio_codecs"] = json!({"state": "supported", "values": ["aac"]});
    caps
}

async fn processing_trial(
    state: &Arc<AppState>,
    media_id: i64,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/media/{media_id}/playback"))
        .header("host", "127.0.0.1:3001")
        .header("content-type", "application/json")
        .header("x-localreel-processing-trial", "1")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let raw = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&raw).unwrap())
}

#[tokio::test]
async fn processing_trial_preserves_unknown_limits_and_reuses_the_target() {
    for encode in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let id = seed_j03(&state, dir.path());
        let mut caps = device_caps();
        if encode {
            caps["video_codecs"] = json!({"state": "supported", "values": ["h264"]});
        }
        let request = negotiation_body(caps);
        let (_, strict) = post_body(&state, id, "", &request).await;
        assert_eq!(strict["code"], "probe_required");
        assert!(jobs(&state).is_empty());
        let (status, answer) = processing_trial(&state, id, request.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        let decision = &answer["decision"];
        assert_eq!(
            decision["action"],
            if encode { "video_transcode" } else { "remux" }
        );
        assert!(decision["unknowns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "client_resolution_limit"));
        let (_, again) = processing_trial(&state, id, request).await;
        assert_eq!(again["job_id"], answer["job_id"]);
        assert_eq!(jobs(&state).len(), 1);
    }
}

#[tokio::test]
async fn processing_trial_never_authorizes_original_or_overrides_prohibitions() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let id = seed_j03(&state, dir.path());
    let mut caps = device_caps();
    caps["containers"]["values"] = json!(["mkv", "mp4"]);
    let (_, direct) = processing_trial(&state, id, negotiation_body(caps)).await;
    assert_eq!(direct["code"], "authorization_required");
    let mut request = negotiation_body(device_caps());
    request["preferences"] = json!({
        "allow_remux": false, "allow_video_transcode": false, "allow_audio_transcode": false
    });
    let (_, denied) = processing_trial(&state, id, request).await;
    assert_eq!(denied["mode"], "failed");
    let (_, unknown) = processing_trial(&state, id, negotiation_body(unknown_capabilities())).await;
    assert_eq!(unknown["mode"], "failed");
    assert!(jobs(&state).is_empty());
}

#[tokio::test]
async fn processing_trial_respects_known_limits_and_unknown_codecs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let id = seed_j03(&state, dir.path());
    let mut caps = device_caps();
    caps["video_codecs"] = json!({"state": "unknown"});
    let (_, blocked) = processing_trial(&state, id, negotiation_body(caps)).await;
    assert_eq!(blocked["mode"], "failed", "{blocked}");
    assert!(jobs(&state).is_empty());

    let mut caps = device_caps();
    caps["max_width"] = json!({"state": "known", "value": 1280});
    caps["max_height"] = json!({"state": "known", "value": 720});
    let (status, limited) = processing_trial(&state, id, negotiation_body(caps)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{limited}");
    let decision = &limited["decision"];
    assert_eq!(decision["action"], "degrade");
    assert_eq!(decision["target"]["max_width"], 1280);
    assert_eq!(decision["target"]["max_height"], 720);
    assert_eq!(jobs(&state).len(), 1);
}

// Strict requests retain the v1 semantics.
// ===========================================================================

#[tokio::test]
async fn unresolved_client_limits_report_probe_required_without_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    // Container is unsupported (hard block), and the client cannot state its
    // resolution ceiling: no plan can be confirmed without a probe/answer.
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
    caps["max_width"] = json!({"state": "unknown"});
    caps["max_height"] = json!({"state": "unknown"});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "failed");
    assert_eq!(body["code"], "probe_required");
    assert_eq!(body["decision"]["status"], "needs_probe");
    assert_eq!(body["decision"]["requires_authorization"], false);
    assert_eq!(body["decision"]["requires_new_job"], false);
    assert!(body["decision"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "probe_required"));
    assert!(jobs(&state).is_empty(), "needs_probe queues nothing");
}

#[tokio::test]
async fn backend_that_cannot_execute_the_target_reports_blocked_without_a_job() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    // The client only accepts MKV, so T04 plans an MKV target; T08's transcode
    // adapter only executes MP4, so the route must refuse before queueing.
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mkv"]});
    caps["video_codecs"] = json!({"state": "supported", "values": ["h264"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "failed");
    assert_eq!(body["code"], "playback_blocked");
    assert_eq!(body["decision"]["status"], "blocked");
    assert_eq!(body["decision"]["target"]["container"], "mkv");
    assert_eq!(body["decision"]["requires_new_job"], false);
    assert!(
        body["decision"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "no_supported_target_container"),
        "the blocked decision must name the rejected target: {}",
        body["decision"]["reasons"]
    );
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("processing backend cannot execute"));
    assert!(
        jobs(&state).is_empty(),
        "an unsupported target is never queued"
    );
}

// ===========================================================================
// T08 backend capabilities: no ffmpeg / no encoder => zero encode jobs
// ===========================================================================

#[tokio::test]
async fn missing_or_probe_only_ffmpeg_never_queues_encode_jobs() {
    for capability in [FfmpegCapability::Missing, FfmpegCapability::ProbeOnly] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(
            dir.path(),
            MediaBackends::from_ffmpeg_capability(capability),
        );
        let media_id = seed_j03(&state, dir.path());
        let mut caps = full_capabilities();
        caps["containers"] = json!({"state": "supported", "values": ["mp4"]});

        let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

        assert_eq!(status, StatusCode::OK, "{capability:?}");
        assert_eq!(body["mode"], "failed", "{capability:?}");
        assert_eq!(body["code"], "playback_blocked", "{capability:?}");
        assert_eq!(body["decision"]["status"], "blocked", "{capability:?}");
        assert_eq!(
            body["decision"]["requires_new_job"], false,
            "{capability:?}"
        );
        let reasons = body["decision"]["reasons"].as_array().unwrap();
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "remux_backend_missing"),
            "{capability:?}: {reasons:?}"
        );
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "video_encoder_missing"),
            "{capability:?}: {reasons:?}"
        );
        assert!(
            jobs(&state).is_empty(),
            "{capability:?}: no ffmpeg means zero encode jobs"
        );
    }
}

#[tokio::test]
async fn missing_mp3_encoder_blocks_the_audio_only_target() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), backends_from_table(ENCODERS_NO_MP3));
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["audio_codecs"] = json!({"state": "supported", "values": ["mp3"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "failed");
    assert_eq!(body["code"], "playback_blocked");
    assert_eq!(body["decision"]["status"], "blocked");
    assert!(body["decision"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "audio_encoder_missing"));
    assert!(
        jobs(&state).is_empty(),
        "no mp3 encoder means no encode job"
    );
}

#[tokio::test]
async fn missing_video_encoder_blocks_the_video_transcode_target() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), backends_from_table(ENCODERS_AUDIO_ONLY));
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["video_codecs"] = json!({"state": "supported", "values": ["h264"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "failed");
    assert_eq!(body["code"], "playback_blocked");
    assert!(body["decision"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|reason| reason == "video_encoder_missing"));
    assert!(
        jobs(&state).is_empty(),
        "no video encoder means no encode job"
    );
}

#[tokio::test]
async fn remux_runs_without_any_video_encoder() {
    // Only audio encoders are confirmed; a remux copies the H.264 stream, so
    // no video encode (and no video encoder) is needed.
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), backends_from_table(ENCODERS_AUDIO_ONLY));
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["containers"] = json!({"state": "supported", "values": ["mp4"]});

    let (status, body) = post_body(&state, media_id, "", &negotiation_body(caps)).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["decision"]["action"], "remux");
    assert_eq!(body["decision"]["target"]["video_codec"], "copy");
    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert_eq!(payload["target"]["video_codec"], "copy");
    assert_eq!(payload["target"]["audio_codec"], "copy");
}

/// `degrade_acceptance=allow_audio_only` with a client that cannot play the
/// video codec: T04 drops video and T08's target matrix accepts the audio-only
/// mp4 target (`video_codec=None`), so the job is queued with that target.
#[tokio::test]
async fn audio_only_degrade_target_is_enqueued_without_video() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), full_backends());
    let media_id = seed_j03(&state, dir.path());
    let mut caps = full_capabilities();
    caps["video_codecs"] = json!({"state": "unsupported"});
    let body = negotiation_body_with(
        caps,
        json!({"degrade_acceptance": "allow_audio_only"}),
        json!({}),
    );

    let (status, response) = post_body(&state, media_id, "", &body).await;

    assert_eq!(status, StatusCode::ACCEPTED);
    let decision = &response["decision"];
    assert_eq!(decision["status"], "executable");
    assert_eq!(decision["action"], "degrade");
    assert_eq!(decision["legacy_preset"], Value::Null);
    assert_eq!(decision["constraints"], json!([{"kind": "audio_only"}]));
    assert_eq!(
        decision["reasons"],
        json!(["audio_only_degrade", "video_codec_unsupported_by_client"])
    );
    assert_eq!(decision["target"]["container"], "mp4");
    assert_eq!(decision["target"]["video_codec"], Value::Null);
    assert_eq!(decision["target"]["audio_codec"], "copy");

    let listed = jobs(&state);
    assert_eq!(listed.len(), 1);
    let payload = job_payload(&listed[0]);
    assert!(payload.get("preset").is_none());
    assert_eq!(payload["target"], decision["target"]);
    assert_eq!(payload["target"]["video_codec"], Value::Null);
}

// ===========================================================================
// Evidence samples: the concrete JSON quoted in the T05/05a result.md
// ===========================================================================

/// Print exact HTTP responses and job payloads for the evidence file.
///
/// Run with `cargo test ... --test playback_negotiation evidence_samples --
/// --nocapture`. The assertions keep the printed samples honest; the test also
/// doubles as an end-to-end smoke test of every negotiated outcome.
#[tokio::test]
async fn evidence_samples_for_legacy_and_negotiated_responses() {
    fn show(label: &str, request: &Value, status: StatusCode, response: &Value) {
        println!(
            "SAMPLE {label}\n  request: {request}\n  status: {}\n  response: {response}",
            status.as_u16()
        );
    }
    fn show_job(state: &AppState, label: &str) {
        for job in jobs(state) {
            println!(
                "SAMPLE {label} job kind={} dedupe_key={:?} payload={}",
                job.kind, job.dedupe_key, job.payload
            );
        }
    }

    // 1. Legacy no-body direct.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_h264_mp4(&state, dir.path());
        let (status, body) = post_raw(&state, media_id, "", None).await;
        show(
            "legacy_direct(no body)",
            &json!({"method": "POST", "path": format!("/api/v1/media/{media_id}/playback")}),
            status,
            &body,
        );
        assert_eq!(status, StatusCode::OK);
        assert!(body.get("decision").is_none());
    }

    // 2. Legacy no-body remux.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_h264_mkv(&state, dir.path());
        let (status, body) = post_raw(&state, media_id, "", None).await;
        show(
            "legacy_remux(no body)",
            &json!({"method": "POST", "path": format!("/api/v1/media/{media_id}/playback")}),
            status,
            &body,
        );
        show_job(&state, "legacy_remux");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(body.get("decision").is_none());
    }

    // 3. Negotiated J03 full support -> direct.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_j03(&state, dir.path());
        let request = negotiation_body(full_capabilities());
        let (status, body) = post_body(&state, media_id, "", &request).await;
        show("negotiated_j03_full_support", &request, status, &body);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["mode"], "direct");
        assert_eq!(body["decision"]["action"], "direct");
    }

    // 4. Negotiated only container missing -> remux with a copy target.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_j03(&state, dir.path());
        let mut caps = full_capabilities();
        caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
        let request = negotiation_body(caps);
        let (status, body) = post_body(&state, media_id, "", &request).await;
        show(
            "negotiated_j03_only_container_missing",
            &request,
            status,
            &body,
        );
        show_job(&state, "negotiated_j03_only_container_missing");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["decision"]["action"], "remux");
    }

    // 5. Negotiated missing audio -> audio-only mp4/copy/mp3 target.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_j03(&state, dir.path());
        let mut caps = full_capabilities();
        caps["audio_codecs"] = json!({"state": "supported", "values": ["mp3"]});
        let request = negotiation_body(caps);
        let (status, body) = post_body(&state, media_id, "", &request).await;
        show("negotiated_j03_missing_audio", &request, status, &body);
        show_job(&state, "negotiated_j03_missing_audio");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["decision"]["action"], "audio_transcode_only");
    }

    // 6. Negotiated low bandwidth -> degrade with a 1.4 Mbps target.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_j03(&state, dir.path());
        let request = negotiation_body_with(
            full_capabilities(),
            json!({}),
            json!({"bandwidth_bps": 2_000_000}),
        );
        let (status, body) = post_body(&state, media_id, "", &request).await;
        show("negotiated_j03_low_bandwidth", &request, status, &body);
        show_job(&state, "negotiated_j03_low_bandwidth");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["decision"]["target"]["video_bitrate_bps"], 1_400_000);
    }

    // 7. Negotiated unknown capabilities -> authorization_required, then trial.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), full_backends());
        let media_id = seed_j03(&state, dir.path());
        let first = negotiation_body(unknown_capabilities());
        let (status, body) = post_body(&state, media_id, "", &first).await;
        show("negotiated_j03_unknown_caps", &first, status, &body);
        assert_eq!(body["code"], "authorization_required");

        let retry = negotiation_body_with(
            unknown_capabilities(),
            json!({"allow_try_original_on_unknown": true}),
            json!({}),
        );
        let (status, body) = post_body(&state, media_id, "", &retry).await;
        show(
            "negotiated_j03_unknown_caps_authorized_retry",
            &retry,
            status,
            &body,
        );
        assert_eq!(body["mode"], "direct");
    }

    // 8. Negotiated blocked: missing ffmpeg backend, no job queued.
    {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(
            dir.path(),
            MediaBackends::from_ffmpeg_capability(FfmpegCapability::Missing),
        );
        let media_id = seed_j03(&state, dir.path());
        let mut caps = full_capabilities();
        caps["containers"] = json!({"state": "supported", "values": ["mp4"]});
        let request = negotiation_body(caps);
        let (status, body) = post_body(&state, media_id, "", &request).await;
        show("negotiated_blocked_missing_ffmpeg", &request, status, &body);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["code"], "playback_blocked");
        assert!(jobs(&state).is_empty());
    }
}
