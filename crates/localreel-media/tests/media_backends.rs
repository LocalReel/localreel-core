//! T08: FFmpeg-compatible backend capabilities, target transcode jobs and
//! negotiated variant keys.
//!
//! Pure tests cover the capability mapping, the T04 `ProcessingBackends`
//! bridge (F3 assumptions), target validation and the negotiated key. The job
//! tests run the real `MediaOps` (local ffmpeg/ffprobe on a synthetic
//! `testsrc`/`sine` sample) for the supported target matrix and the old preset
//! payloads, and fake binaries for missing-encoder / missing-ffmpeg rejection
//! (no output, no variant). No user media library, network or real library
//! files are touched.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use localreel_kernel::db::Database;
use localreel_kernel::events::EventBus;
use localreel_kernel::jobs::{JobQueue, JobRecord, JobRegistry, JobWorker};
use localreel_kernel::media_ops::{FakeCapabilityProvider, FfmpegCapability, HwAccel, MediaOps};
use localreel_kernel::migrations as kernel_migrations;
use serde_json::{json, Value};

use localreel_media::backends::MediaBackends;
use localreel_media::playback::{
    decide_playback, legacy_browser_input, transcode_variant_key, BackendState, HdrFormat,
    PlaybackAction, PlaybackStatus, PlaybackTarget, Support, SupportList,
};
use localreel_media::{negotiated_variant_key, Media, MediaJobs, MediaService};

// ---------------------------------------------------------------------------
// pure helpers
// ---------------------------------------------------------------------------

fn target(video: Option<&str>, audio: Option<&str>) -> PlaybackTarget {
    PlaybackTarget {
        container: Some("mp4".to_string()),
        video_codec: video.map(str::to_string),
        audio_codec: audio.map(str::to_string),
        audio_stream: None,
        video_bitrate_bps: None,
        max_width: None,
        max_height: None,
        max_bit_depth: None,
        hdr: None,
        hardware_acceleration: false,
    }
}

fn full_backends() -> MediaBackends {
    MediaBackends::from_capabilities(FakeCapabilityProvider::full().capabilities())
}

fn with_encoders(encoders: &str, filters: &str) -> MediaBackends {
    MediaBackends::from_capabilities(
        FakeCapabilityProvider::with_encoder_table(encoders, filters).capabilities(),
    )
}

const FILTERS_WITH_TONE_MAP: &str = "\
 TSC zscale              V->V       colorspace conversion\n \
 .S. tonemap             V->V       tone mapping\n";

fn target_error(backends: &MediaBackends, target: &PlaybackTarget) -> &'static str {
    backends
        .check_target(target)
        .expect_err("target must be rejected")
        .code
}

// ---------------------------------------------------------------------------
// 1. capability mapping, T04 bridge and F3 assumptions
// ---------------------------------------------------------------------------

#[test]
fn processing_backends_map_only_verified_capabilities() {
    // Full fake install: every target codec, HLS packaging, tone-map and
    // hardware acceleration confirmed; burn-in confirmed missing.
    let full = full_backends();
    assert_eq!(full.ffmpeg_capability, FfmpegCapability::Full);
    assert_eq!(full.probe, BackendState::Available);
    assert_eq!(full.thumbnail, BackendState::Available);
    assert_eq!(full.preview, BackendState::Available);
    assert_eq!(full.remux, BackendState::Available);
    assert_eq!(
        full.audio_encoders,
        SupportList::Supported(vec!["aac".into(), "mp3".into()])
    );
    assert_eq!(
        full.video_encoders,
        SupportList::Supported(vec!["h264".into(), "hevc".into()])
    );
    assert_eq!(full.hls_packaging, BackendState::Available);
    assert_eq!(full.subtitle_burn_in, BackendState::Missing);
    assert_eq!(full.hardware_acceleration, BackendState::Available);
    assert_eq!(full.tone_map_sdr, BackendState::Available);

    // F3 assumption 1 (video transcode includes muxing): VideoTranscode is
    // decided from confirmed video encoders, not from `remux`.
    let processing = full.to_processing_backends();
    assert_eq!(processing.remux, BackendState::Available);
    assert_eq!(
        processing.video_encoders,
        SupportList::Supported(vec!["h264".into(), "hevc".into()])
    );
    assert_eq!(
        processing.audio_encoders,
        SupportList::Supported(vec!["aac".into(), "mp3".into()])
    );
    assert_eq!(processing.hardware_acceleration, BackendState::Available);
    assert_eq!(processing.subtitle_burn_in, BackendState::Missing);
    // F3 assumption 2 (HLS packaging includes H.264/AAC encoding): packaging is
    // reported available only when libx264 + aac were confirmed.
    assert_eq!(processing.hls_packaging, BackendState::Available);

    // Partial encoder table: libx264 and libmp3lame absent, no hardware
    // encoder. HLS packaging must become Missing (it hardcodes libx264 + aac),
    // and the codec lists must be exhaustive, not "unknown".
    let partial = with_encoders(
        " V....D libx265 HEVC\n A....D aac AAC\n",
        FILTERS_WITH_TONE_MAP,
    );
    assert_eq!(partial.ffmpeg_capability, FfmpegCapability::Full);
    assert_eq!(
        partial.video_encoders,
        SupportList::Supported(vec!["hevc".into()])
    );
    assert_eq!(
        partial.audio_encoders,
        SupportList::Supported(vec!["aac".into()])
    );
    assert_eq!(partial.hls_packaging, BackendState::Missing);
    assert_eq!(partial.hardware_acceleration, BackendState::Missing);
    assert_eq!(partial.video_codec_state("h264"), BackendState::Missing);
    assert_eq!(partial.audio_codec_state("mp3"), BackendState::Missing);
    let processing = partial.to_processing_backends();
    assert_eq!(processing.hls_packaging, BackendState::Missing);
    assert_eq!(
        processing.video_encoders,
        SupportList::Supported(vec!["hevc".into()])
    );
    assert_eq!(
        processing.audio_encoders,
        SupportList::Supported(vec!["aac".into()])
    );

    // An ffmpeg build with no target encoder at all: confirmed empty lists,
    // which T04 treats as "backend missing", never as success.
    let encoderless = with_encoders(" V....D rawvideo raw\n A....D pcm_s16le pcm\n", "");
    assert_eq!(
        encoderless.video_encoders,
        SupportList::Supported(Vec::new())
    );
    assert_eq!(
        encoderless.audio_encoders,
        SupportList::Supported(Vec::new())
    );
    assert_eq!(encoderless.hls_packaging, BackendState::Missing);
    assert_eq!(encoderless.tone_map_sdr, BackendState::Missing);
}

#[test]
fn old_pair_capability_stays_authoritative_and_missing_encoders_are_not_invented() {
    // ProbeOnly / Missing: nothing encodes, exactly like the old pair rule.
    for (capability, probe) in [
        (FfmpegCapability::ProbeOnly, BackendState::Available),
        (FfmpegCapability::Missing, BackendState::Missing),
    ] {
        let backends = MediaBackends::from_ffmpeg_capability(capability);
        assert_eq!(backends.probe, probe);
        assert_eq!(backends.remux, BackendState::Missing);
        assert_eq!(backends.thumbnail, BackendState::Missing);
        assert_eq!(backends.preview, BackendState::Missing);
        assert_eq!(backends.video_encoders, SupportList::Unsupported);
        assert_eq!(backends.audio_encoders, SupportList::Unsupported);
        assert_eq!(backends.hls_packaging, BackendState::Missing);
        assert_eq!(backends.hardware_acceleration, BackendState::Missing);
        assert_eq!(backends.tone_map_sdr, BackendState::Missing);
        assert_eq!(backends.subtitle_burn_in, BackendState::Missing);
        let processing = backends.to_processing_backends();
        assert_eq!(processing.remux, BackendState::Missing);
        assert_eq!(processing.video_encoders, SupportList::Unsupported);
        // Even a copy-only target needs ffmpeg: rejected as backend-missing.
        assert_eq!(
            target_error(&backends, &target(Some("copy"), Some("copy"))),
            "backend-missing"
        );
        assert_eq!(
            target_error(&backends, &target(Some("h264"), Some("aac"))),
            "backend-missing"
        );
    }

    // Full pair but no encoder table read: conservative. Only encoder-free
    // operations are available; encoders/HLS/hw/tone-map are Unknown, so T04
    // treats them as "needs confirmation" and never schedules an encode.
    let conservative = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full);
    assert_eq!(conservative.remux, BackendState::Available);
    assert_eq!(conservative.thumbnail, BackendState::Available);
    assert_eq!(conservative.preview, BackendState::Available);
    assert_eq!(conservative.audio_encoders, SupportList::Unknown);
    assert_eq!(conservative.video_encoders, SupportList::Unknown);
    assert_eq!(conservative.hls_packaging, BackendState::Unknown);
    assert_eq!(conservative.hardware_acceleration, BackendState::Unknown);
    assert_eq!(conservative.tone_map_sdr, BackendState::Unknown);
    assert_eq!(conservative.subtitle_burn_in, BackendState::Missing);
    assert_eq!(
        target_error(&conservative, &target(Some("h264"), Some("aac"))),
        "video-encoder-unknown"
    );
    assert_eq!(
        target_error(&conservative, &target(Some("copy"), Some("aac"))),
        "audio-encoder-unknown"
    );
}

// The placeholder above keeps the assertion list compact; this test pins the
// copy-only acceptance explicitly.
#[test]
fn conservative_full_pair_allows_copy_only_targets_but_no_encode() {
    let conservative = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full);
    assert!(conservative
        .check_target(&target(Some("copy"), Some("copy")))
        .is_ok());
    assert!(conservative
        .check_target(&target(Some("copy"), None))
        .is_ok());
    assert!(conservative
        .check_target(&target(None, Some("copy")))
        .is_ok());
    assert_eq!(
        target_error(&conservative, &target(Some("h264"), Some("copy"))),
        "video-encoder-unknown"
    );
    assert_eq!(
        target_error(&conservative, &target(Some("copy"), Some("mp3"))),
        "audio-encoder-unknown"
    );
    assert_eq!(
        target_error(&conservative, &target(Some("h264"), Some("aac"))),
        "video-encoder-unknown"
    );
}

#[test]
fn check_target_rejects_everything_outside_the_supported_matrix() {
    let full = full_backends();

    // Supported cells.
    for (video, audio) in [
        (Some("h264"), Some("aac")),
        (Some("h264"), Some("mp3")),
        (Some("hevc"), Some("aac")),
        (Some("hevc"), Some("mp3")),
        (Some("hevc"), None),
        (Some("copy"), Some("aac")),
        (Some("copy"), Some("copy")),
        (Some("copy"), None),
        (None, Some("copy")),
        (None, Some("aac")),
        (None, Some("mp3")),
    ] {
        assert!(
            full.check_target(&target(video, audio)).is_ok(),
            "expected {video:?}/{audio:?} to be accepted"
        );
    }

    // Container: only MP4; HLS is a different job.
    for container in [Some("hls"), Some("mkv"), Some("webm"), None] {
        let mut t = target(Some("h264"), Some("aac"));
        t.container = container.map(str::to_string);
        assert_eq!(
            target_error(&full, &t),
            "target-container-unsupported",
            "container {container:?}"
        );
    }

    // HDR: only tone-map to SDR or leave unchanged.
    let mut hdr_other = target(Some("h264"), Some("aac"));
    hdr_other.hdr = Some(HdrFormat::Hdr10);
    assert_eq!(target_error(&full, &hdr_other), "unsupported-hdr-target");
    let mut dv = target(Some("h264"), Some("aac"));
    dv.hdr = Some(HdrFormat::DolbyVision);
    assert_eq!(target_error(&full, &dv), "unsupported-hdr-target");
    let mut tone_map = target(Some("h264"), Some("aac"));
    tone_map.hdr = Some(HdrFormat::Sdr);
    assert!(full.check_target(&tone_map).is_ok());

    // Tone mapping needs zscale + tonemap.
    let no_tone_map = with_encoders(
        " V....D libx264 H.264\n A....D aac AAC\n",
        " TSC scale V->V scale\n",
    );
    assert_eq!(
        target_error(&no_tone_map, &tone_map),
        "tone-map-unavailable"
    );

    // Unsupported target codecs: rejected, never mapped to another codec.
    assert_eq!(
        target_error(&full, &target(Some("vp9"), Some("aac"))),
        "unsupported-video-target"
    );
    assert_eq!(
        target_error(&full, &target(Some("av1"), Some("aac"))),
        "unsupported-video-target"
    );
    assert_eq!(
        target_error(&full, &target(Some("h264"), Some("opus"))),
        "unsupported-audio-target"
    );
    assert_eq!(
        target_error(&full, &target(Some("h264"), Some("vorbis"))),
        "unsupported-audio-target"
    );

    // Constraints need a re-encoded video stream.
    let mut copy_bitrate = target(Some("copy"), Some("aac"));
    copy_bitrate.video_bitrate_bps = Some(1_000_000);
    assert_eq!(
        target_error(&full, &copy_bitrate),
        "constraints-require-reencode"
    );
    let mut copy_tone_map = target(Some("copy"), Some("copy"));
    copy_tone_map.hdr = Some(HdrFormat::Sdr);
    assert_eq!(
        target_error(&full, &copy_tone_map),
        "constraints-require-reencode"
    );
    let mut audio_only_width = target(None, Some("aac"));
    audio_only_width.max_width = Some(640);
    assert_eq!(
        target_error(&full, &audio_only_width),
        "constraints-require-video"
    );
    let mut audio_only_tone_map = target(None, Some("aac"));
    audio_only_tone_map.hdr = Some(HdrFormat::Sdr);
    assert_eq!(
        target_error(&full, &audio_only_tone_map),
        "constraints-require-video"
    );

    // Invalid limits.
    assert_eq!(target_error(&full, &target(None, None)), "empty-target");
    let mut zero_bitrate = target(Some("h264"), Some("aac"));
    zero_bitrate.video_bitrate_bps = Some(0);
    assert_eq!(target_error(&full, &zero_bitrate), "invalid-target");
    let mut tiny_width = target(Some("h264"), Some("aac"));
    tiny_width.max_width = Some(1);
    assert_eq!(target_error(&full, &tiny_width), "invalid-target");
    let mut shallow = target(Some("hevc"), Some("aac"));
    shallow.max_bit_depth = Some(7);
    assert_eq!(target_error(&full, &shallow), "invalid-target");
    // 8 and 10 bit-depth caps are accepted (8-bit output satisfies both).
    for depth in [8, 10] {
        let mut t = target(Some("hevc"), Some("aac"));
        t.max_bit_depth = Some(depth);
        assert!(full.check_target(&t).is_ok());
    }

    // Missing encoders on a partial install.
    let partial = with_encoders(
        " V....D libx265 HEVC\n A....D aac AAC\n",
        FILTERS_WITH_TONE_MAP,
    );
    assert_eq!(
        target_error(&partial, &target(Some("h264"), Some("aac"))),
        "video-encoder-missing"
    );
    assert_eq!(
        target_error(&partial, &target(Some("copy"), Some("mp3"))),
        "audio-encoder-missing"
    );
    assert!(partial
        .check_target(&target(Some("hevc"), Some("aac")))
        .is_ok());
    assert!(partial.check_target(&target(Some("hevc"), None)).is_ok());
}

// ---------------------------------------------------------------------------
// 2. negotiated variant key
// ---------------------------------------------------------------------------

#[test]
fn negotiated_variant_key_is_deterministic_field_sensitive_and_legacy_free() {
    let base = target(Some("h264"), Some("aac"));
    let base_key = negotiated_variant_key(&base, None);
    assert_eq!(
        base_key,
        "neg1_mp4_v-h264_a-aac_vb-none_w-none_h-none_bd-none_hdr-none_as-auto"
    );
    // Deterministic.
    assert_eq!(base_key, negotiated_variant_key(&base, None));

    // Every output-affecting field changes the key...
    let mut variants: Vec<(&str, PlaybackTarget, Option<usize>)> = Vec::new();
    let mut t = base.clone();
    t.container = Some("mkv".into());
    variants.push(("container", t, None));
    for codec in ["copy", "hevc", "vp9"] {
        let mut t = base.clone();
        t.video_codec = Some(codec.into());
        variants.push(("video", t, None));
    }
    let mut t = base.clone();
    t.video_codec = None;
    variants.push(("video-none", t, None));
    for codec in ["copy", "mp3", "opus"] {
        let mut t = base.clone();
        t.audio_codec = Some(codec.into());
        variants.push(("audio", t, None));
    }
    let mut t = base.clone();
    t.audio_codec = None;
    variants.push(("audio-none", t, None));
    let mut t = base.clone();
    t.video_bitrate_bps = Some(1_400_000);
    variants.push(("bitrate", t, None));
    let mut t = base.clone();
    t.max_width = Some(1280);
    variants.push(("width", t, None));
    let mut t = base.clone();
    t.max_height = Some(720);
    variants.push(("height", t, None));
    let mut t = base.clone();
    t.max_bit_depth = Some(8);
    variants.push(("depth", t, None));
    for hdr in [
        HdrFormat::Sdr,
        HdrFormat::Hdr10,
        HdrFormat::DolbyVision,
        HdrFormat::Unknown,
    ] {
        let mut t = base.clone();
        t.hdr = Some(hdr);
        variants.push(("hdr", t, None));
    }
    variants.push(("stream-arg", base.clone(), Some(3)));

    let mut seen = std::collections::BTreeSet::new();
    assert!(seen.insert(base_key.clone()));
    for (name, variant, stream) in &variants {
        let key = negotiated_variant_key(variant, *stream);
        assert_ne!(&key, &base_key, "{name} must change the key");
        assert!(seen.insert(key.clone()), "key collision for {name}: {key}");
        assert!(
            key.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'),
            "key must be filename-safe: {key}"
        );
        assert!(key.len() <= 120, "key stays bounded: {key}");
    }

    // hardware_acceleration is an optimisation hint and never changes the key:
    // a CPU fallback and a GPU encode of one target share the variant.
    let mut accelerated = base.clone();
    accelerated.hardware_acceleration = true;
    assert_eq!(negotiated_variant_key(&accelerated, None), base_key);

    // Effective audio stream: the explicit argument wins; a target-only stream
    // produces the same key as the explicit one (same output, so it must NOT be
    // a second key), and a conflict names both so it can never alias either
    // valid choice.
    let explicit = negotiated_variant_key(&base, Some(3));
    let target_only = {
        let mut t = base.clone();
        t.audio_stream = Some(3);
        negotiated_variant_key(&t, None)
    };
    let both_same = {
        let mut t = base.clone();
        t.audio_stream = Some(3);
        negotiated_variant_key(&t, Some(3))
    };
    assert_eq!(explicit, target_only);
    assert_eq!(explicit, both_same);
    assert!(explicit.ends_with("_as-a3"));
    let conflict = {
        let mut t = base.clone();
        t.audio_stream = Some(4);
        negotiated_variant_key(&t, Some(3))
    };
    assert!(conflict.ends_with("_as-a3-t4"), "conflict key: {conflict}");
    assert_ne!(conflict, explicit);

    // Escaping: non-alphanumeric bytes become `-xx` hex so field values can
    // never contain the `_` separator or shell/path metacharacters.
    let mut odd = base.clone();
    odd.container = Some("m kv".into());
    odd.hdr = Some(HdrFormat::DolbyVision);
    let odd_key = negotiated_variant_key(&odd, None);
    assert!(
        odd_key.starts_with("neg1_m-20kv_"),
        "escaped key: {odd_key}"
    );
    assert!(
        odd_key.contains("_hdr-dolby-5fvision_"),
        "escaped hdr: {odd_key}"
    );
    assert!(odd_key
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'));
    let missing_container = {
        let mut t = base.clone();
        t.container = None;
        negotiated_variant_key(&t, None)
    };
    assert!(missing_container.starts_with("neg1_none_v-h264_"));

    // New keys live in their own namespace: never equal to, and never a
    // prefix-extension of, an old `transcode_variant_key` value.
    let legacy_keys = [
        transcode_variant_key("h264_aac", None),
        transcode_variant_key("h264_aac", Some(2)),
        transcode_variant_key("remux_h264", None),
        transcode_variant_key("remux_h264_aac", None),
        transcode_variant_key("remux_h264_aac", Some(1)),
    ];
    assert_eq!(legacy_keys[0], "h264_aac");
    assert_eq!(legacy_keys[1], "h264_aac_a2");
    assert_eq!(legacy_keys[2], "remux_h264");
    assert_eq!(legacy_keys[3], "remux_h264_aac");
    for key in [&base_key, &explicit, &conflict, &odd_key] {
        assert!(key.starts_with("neg1_"));
        for legacy in &legacy_keys {
            assert_ne!(key, legacy);
            assert!(!key.starts_with(legacy.as_str()));
        }
    }
}

// ---------------------------------------------------------------------------
// 3. real ffmpeg: target jobs, old payloads and the synthetic sample
// ---------------------------------------------------------------------------

fn fake_script(dir: &Path, name: &str, windows_body: &str, unix_body: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = unix_body;
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(&path, windows_body).unwrap();
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let _ = windows_body;
        let path = dir.join(name);
        std::fs::write(&path, unix_body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

fn open_test_db(dir: &Path) -> Database {
    let db = Database::open(dir.join("media.db").to_str().unwrap(), 1).unwrap();
    kernel_migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
    kernel_migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    db
}

/// Add one local source, walk it into media rows, return the service and rows.
fn scan_directory(db: &Database, videos: &Path) -> (MediaService, Vec<Media>) {
    let service = MediaService::new(db.clone());
    let source = service.add_source(videos.to_str().unwrap()).unwrap();
    localreel_media::discover_source(db, &source).unwrap();
    let media = service.list_media(50, 0).unwrap();
    (service, media)
}

fn media_by_filename<'a>(media: &'a [Media], filename: &str) -> &'a Media {
    media
        .iter()
        .find(|item| item.filename == filename)
        .unwrap_or_else(|| panic!("media {filename} was not discovered: {media:#?}"))
}

struct Worker {
    queue: JobQueue,
    shutdown: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

fn spawn_worker(db: &Database, ops: Arc<MediaOps>, transcodes: &Path, thumbnails: &Path) -> Worker {
    let queue = JobQueue::new(db.clone(), EventBus::new(64));
    let mut registry = JobRegistry::new();
    MediaJobs::new(
        db.clone(),
        ops,
        thumbnails.to_path_buf(),
        transcodes.to_path_buf(),
    )
    .register(&mut registry);
    let shutdown = Arc::new(AtomicBool::new(false));
    let handle = JobWorker::new(
        queue.clone(),
        Arc::new(registry),
        "t08-media-worker",
        Duration::from_secs(10),
        Duration::from_millis(20),
    )
    .spawn_with_shutdown(shutdown.clone());
    Worker {
        queue,
        shutdown,
        handle,
    }
}

impl Worker {
    async fn stop(self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.handle.await;
    }

    async fn run(&self, payload: Value, max_attempts: i64) -> JobRecord {
        let job_id = self
            .queue
            .enqueue("transcode", &payload.to_string(), None, max_attempts)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let job = self.queue.get(&job_id).unwrap().expect("job row");
            if job.status != "queued" && job.status != "running" {
                return job;
            }
            assert!(
                Instant::now() < deadline,
                "transcode job did not settle: {job:#?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn generate_synthetic_sample(ffmpeg: &Path, path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg to generate the synthetic sample");
    assert!(status.success(), "could not generate the synthetic sample");
}

fn generate_hdr_sample(ffmpeg: &Path, path: &Path) -> bool {
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "2",
            "-c:v",
            "libx265",
            "-pix_fmt",
            "yuv420p10le",
            "-x265-params",
            "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited:log-level=error",
            "-c:a",
            "aac",
            "-f",
            "matroska",
        ])
        .arg(path)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    status
}

#[derive(Debug, Clone)]
struct StreamInfo {
    codec_type: String,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
}

fn probe_streams(ffprobe: &Path, file: &Path) -> Vec<StreamInfo> {
    let output = Command::new(ffprobe)
        .args(["-v", "error", "-print_format", "json", "-show_streams"])
        .arg(file)
        .output()
        .expect("run ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed for {}: {}",
        file.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    json["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stream| StreamInfo {
            codec_type: stream["codec_type"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            codec_name: stream["codec_name"].as_str().map(str::to_string),
            width: stream["width"].as_u64().map(|value| value as u32),
            height: stream["height"].as_u64().map(|value| value as u32),
            pix_fmt: stream["pix_fmt"].as_str().map(str::to_string),
        })
        .collect()
}

fn video_stream(streams: &[StreamInfo]) -> &StreamInfo {
    let videos: Vec<_> = streams.iter().filter(|s| s.codec_type == "video").collect();
    assert_eq!(videos.len(), 1, "expected one video stream: {streams:#?}");
    videos[0]
}

fn audio_stream(streams: &[StreamInfo]) -> &StreamInfo {
    let audios: Vec<_> = streams.iter().filter(|s| s.codec_type == "audio").collect();
    assert_eq!(audios.len(), 1, "expected one audio stream: {streams:#?}");
    audios[0]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_ffmpeg_target_jobs_and_legacy_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Arc::new(
        MediaOps::discover(
            PathBuf::from("ffmpeg"),
            PathBuf::from("ffprobe"),
            Duration::from_secs(10),
            Duration::from_secs(15),
            Duration::from_secs(90),
        )
        .with_hwaccel(HwAccel::None),
    );
    if !ops.available() {
        eprintln!("skipping real-ffmpeg target job test: ffmpeg/ffprobe not available");
        return;
    }
    let backends = MediaBackends::from_media_ops(&ops);
    assert_eq!(backends.ffmpeg_capability, FfmpegCapability::Full);
    assert_eq!(backends.probe, BackendState::Available);
    assert_eq!(backends.thumbnail, BackendState::Available);
    assert_eq!(backends.preview, BackendState::Available);
    assert_eq!(backends.remux, BackendState::Available);
    // The synthetic sample and old preset path need libx264 + aac.
    assert_eq!(backends.hls_packaging, BackendState::Available);

    let videos = dir.path().join("videos");
    generate_synthetic_sample(ops.ffmpeg_path(), &videos.join("sample.mp4"));
    let hdr_generated = if backends.video_encoders.supports("hevc") == Support::Supported
        && backends.tone_map_sdr == BackendState::Available
    {
        generate_hdr_sample(ops.ffmpeg_path(), &videos.join("hdr10.mkv"))
    } else {
        false
    };

    let db = open_test_db(dir.path());
    let (service, media) = scan_directory(&db, &videos);
    let sample = media_by_filename(&media, "sample.mp4").clone();
    assert!(sample.file_size > 0);
    let transcodes = dir.path().join("transcodes");
    let thumbnails = dir.path().join("thumbnails");
    let worker = spawn_worker(&db, ops.clone(), &transcodes, &thumbnails);

    // --- target: MP4/H.264/AAC with bitrate, resolution and bit-depth caps ---
    let mut constrained = target(Some("h264"), Some("aac"));
    constrained.video_bitrate_bps = Some(800_000);
    constrained.max_width = Some(320);
    constrained.max_height = Some(240);
    constrained.max_bit_depth = Some(8);
    let key = negotiated_variant_key(&constrained, None);
    assert_eq!(
        key,
        "neg1_mp4_v-h264_a-aac_vb-800000_w-320_h-240_bd-8_hdr-none_as-auto"
    );
    let first_target_key = key.clone();
    let job = worker
        .run(json!({ "media_id": sample.id, "target": constrained }), 1)
        .await;
    assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
    let result: Value = serde_json::from_str(job.result.as_deref().unwrap()).unwrap();
    assert_eq!(result["variant_key"], key);
    assert_eq!(result["negotiated"].as_bool(), Some(true));
    assert_eq!(result["hwaccel"], "cpu");
    let variant = service
        .find_variant(sample.id, "transcode", &key)
        .unwrap()
        .expect("variant recorded under the negotiated key");
    assert_eq!(variant.path, result["path"].as_str().unwrap());
    assert!(
        variant.path.starts_with("transcode_") && variant.path.contains("_neg1_"),
        "new filename expected, got {}",
        variant.path
    );
    assert_ne!(
        variant.path,
        format!(
            "transcode_{}_h264_aac_aauto_{}_{}.mp4",
            sample.uid, sample.file_size, sample.modified_at
        ),
        "the negotiated variant must not reuse an old filename"
    );
    assert!(transcodes.join(&variant.path).is_file());
    // The old unconstrained variant key was not written or overwritten.
    assert!(service
        .find_variant(
            sample.id,
            "transcode",
            &transcode_variant_key("h264_aac", None)
        )
        .unwrap()
        .is_none());
    let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&variant.path));
    let video = video_stream(&streams);
    assert_eq!(video.codec_name.as_deref(), Some("h264"));
    assert_eq!(video.width, Some(320));
    assert_eq!(video.height, Some(180), "16:9 source capped to 320x240");
    assert_eq!(video.pix_fmt.as_deref(), Some("yuv420p"));
    assert_eq!(audio_stream(&streams).codec_name.as_deref(), Some("aac"));

    // --- target: HEVC + AAC (CPU libx265) ---
    if backends.video_encoders.supports("hevc") == Support::Supported {
        let hevc = target(Some("hevc"), Some("aac"));
        let key = negotiated_variant_key(&hevc, None);
        let job = worker
            .run(json!({ "media_id": sample.id, "target": hevc }), 1)
            .await;
        assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
        let variant = service
            .find_variant(sample.id, "transcode", &key)
            .unwrap()
            .expect("hevc variant");
        let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&variant.path));
        assert_eq!(video_stream(&streams).codec_name.as_deref(), Some("hevc"));
        assert_eq!(audio_stream(&streams).codec_name.as_deref(), Some("aac"));
    }

    // --- target: audio-only (video_codec = None) MP4 with MP3 ---
    let audio_only = target(None, Some("mp3"));
    let key = negotiated_variant_key(&audio_only, None);
    let job = worker
        .run(json!({ "media_id": sample.id, "target": audio_only }), 1)
        .await;
    assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
    let variant = service
        .find_variant(sample.id, "transcode", &key)
        .unwrap()
        .expect("audio-only variant");
    let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&variant.path));
    assert!(
        streams.iter().all(|stream| stream.codec_type == "audio"),
        "audio-only target must not contain video: {streams:#?}"
    );
    assert_eq!(audio_stream(&streams).codec_name.as_deref(), Some("mp3"));

    // --- target: video-only MP4 copying the H.264 stream (audio_codec = None) ---
    let video_only = target(Some("copy"), None);
    let key = negotiated_variant_key(&video_only, None);
    let job = worker
        .run(json!({ "media_id": sample.id, "target": video_only }), 1)
        .await;
    assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
    let variant = service
        .find_variant(sample.id, "transcode", &key)
        .unwrap()
        .expect("video-only variant");
    let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&variant.path));
    assert!(
        streams.iter().all(|stream| stream.codec_type == "video"),
        "video-only target must not contain audio: {streams:#?}"
    );
    let video = video_stream(&streams);
    assert_eq!(video.codec_name.as_deref(), Some("h264"));
    assert_eq!((video.width, video.height), (Some(640), Some(360)));

    // --- target: audio-transcode-only (copy video + encode AAC) ---
    let audio_transcode = target(Some("copy"), Some("aac"));
    let key = negotiated_variant_key(&audio_transcode, None);
    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": audio_transcode }),
            1,
        )
        .await;
    assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
    let variant = service
        .find_variant(sample.id, "transcode", &key)
        .unwrap()
        .expect("audio-transcode-only variant");
    let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&variant.path));
    assert_eq!(video_stream(&streams).codec_name.as_deref(), Some("h264"));
    assert_eq!(
        (video_stream(&streams).width, video_stream(&streams).height),
        (Some(640), Some(360))
    );
    assert_eq!(audio_stream(&streams).codec_name.as_deref(), Some("aac"));

    // --- target: HDR10 -> SDR tone-map on an HDR-tagged synthetic sample ---
    if hdr_generated && backends.tone_map_sdr == BackendState::Available {
        let hdr = media_by_filename(&media, "hdr10.mkv").clone();
        let mut tone_map = target(Some("h264"), Some("aac"));
        tone_map.hdr = Some(HdrFormat::Sdr);
        tone_map.max_width = Some(320);
        let key = negotiated_variant_key(&tone_map, None);
        assert!(key.contains("_hdr-sdr_"), "tone-map target key: {key}");
        let job = worker
            .run(json!({ "media_id": hdr.id, "target": tone_map }), 1)
            .await;
        assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
        let variant = service
            .find_variant(hdr.id, "transcode", &key)
            .unwrap()
            .expect("tone-mapped variant");
        let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&variant.path));
        let video = video_stream(&streams);
        assert_eq!(video.codec_name.as_deref(), Some("h264"));
        assert_eq!(
            video.pix_fmt.as_deref(),
            Some("yuv420p"),
            "SDR tone-map output must be 8-bit 4:2:0"
        );
        assert_eq!(video.width, Some(320));
        assert_eq!(audio_stream(&streams).codec_name.as_deref(), Some("aac"));
    } else {
        eprintln!("skipping HDR tone-map job: hevc/x265 or zscale+tonemap not available");
    }

    // --- old payload path is unchanged: h264_aac preset, old key/filename ---
    let old_key = transcode_variant_key("h264_aac", None);
    assert_eq!(old_key, "h264_aac");
    let job = worker
        .run(
            json!({ "media_id": sample.id, "preset": "h264_aac", "audio_stream": null }),
            1,
        )
        .await;
    assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
    let result: Value = serde_json::from_str(job.result.as_deref().unwrap()).unwrap();
    assert_eq!(result["preset"], "h264_aac");
    assert!(result.get("negotiated").is_none());
    let old_variant = service
        .find_variant(sample.id, "transcode", &old_key)
        .unwrap()
        .expect("legacy variant under the untouched old key");
    assert_eq!(old_variant.path, result["path"].as_str().unwrap());
    assert_eq!(
        old_variant.path,
        format!(
            "transcode_{}_h264_aac_aauto_{}_{}.mp4",
            sample.uid, sample.file_size, sample.modified_at
        ),
        "legacy filename must be unchanged"
    );
    assert!(transcodes.join(&old_variant.path).is_file());
    let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&old_variant.path));
    assert_eq!(video_stream(&streams).codec_name.as_deref(), Some("h264"));
    assert_eq!(audio_stream(&streams).codec_name.as_deref(), Some("aac"));
    // New and old variants coexist; the old job did not delete the new one.
    assert!(service
        .find_variant(sample.id, "transcode", &first_target_key)
        .unwrap()
        .is_some());
    assert_ne!(old_variant.path, variant.path);

    // --- old remux payload (copy/copy) still works and keeps its own variant ---
    let remux_key = transcode_variant_key("remux_h264", None);
    let job = worker
        .run(
            json!({ "media_id": sample.id, "preset": "remux_h264", "audio_stream": null }),
            1,
        )
        .await;
    assert_eq!(job.status, "succeeded", "job error: {:?}", job.error);
    let remux_variant = service
        .find_variant(sample.id, "transcode", &remux_key)
        .unwrap()
        .expect("legacy remux variant");
    assert_eq!(
        remux_variant.path,
        format!(
            "transcode_{}_remux_h264_aauto_{}_{}.mp4",
            sample.uid, sample.file_size, sample.modified_at
        )
    );
    let streams = probe_streams(ops.ffprobe_path(), &transcodes.join(&remux_variant.path));
    assert_eq!(video_stream(&streams).codec_name.as_deref(), Some("h264"));

    worker.stop().await;
}

// ---------------------------------------------------------------------------
// 4. missing encoder / missing ffmpeg: reject before any output exists
// ---------------------------------------------------------------------------

// `ffmpeg -hide_banner -encoders` / `-filters`: the table switch is the second
// argument; cmd.exe would treat `>` in `V->V` as redirection, and the filter
// parser only needs the flag token and the filter name.
const FAKE_FFMPEG_PARTIAL: &str = "@echo off\r\nif \"%~1\"==\"-version\" exit /b 0\r\nif \"%~2\"==\"-encoders\" goto enc\r\nif \"%~2\"==\"-filters\" goto filt\r\nexit /b 1\r\n:enc\r\necho  V....D libx265 HEVC\r\necho  A....D aac AAC\r\nexit /b 0\r\n:filt\r\necho  TSC zscale colorspace\r\necho  .S. tonemap dynamic-range\r\nexit /b 0\r\n";
const FAKE_FFMPEG_PARTIAL_UNIX: &str = "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then exit 0; fi\nif [ \"$2\" = \"-encoders\" ]; then printf ' V....D libx265 HEVC\\n A....D aac AAC\\n'; exit 0; fi\nif [ \"$2\" = \"-filters\" ]; then printf ' TSC zscale colorspace\\n .S. tonemap dynamic-range\\n'; exit 0; fi\nexit 1\n";
const FAKE_FFPROBE_VERSION_ONLY: &str =
    "@echo off\r\nif \"%~1\"==\"-version\" exit /b 0\r\nexit /b 1\r\n";
const FAKE_FFPROBE_VERSION_ONLY_UNIX: &str =
    "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then exit 0; fi\nexit 1\n";

fn assert_no_transcode_output(transcodes: &Path) {
    let produced: Vec<_> = match std::fs::read_dir(transcodes) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    assert!(
        produced.is_empty(),
        "a rejected target must not create output: {produced:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_encoder_or_ffmpeg_rejects_before_creating_output() {
    // --- Full pair with a partial encoder table: libx264 and libmp3lame absent ---
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = fake_script(
        dir.path(),
        "partial_ffmpeg",
        FAKE_FFMPEG_PARTIAL,
        FAKE_FFMPEG_PARTIAL_UNIX,
    );
    let ffprobe = fake_script(
        dir.path(),
        "fake_ffprobe",
        FAKE_FFPROBE_VERSION_ONLY,
        FAKE_FFPROBE_VERSION_ONLY_UNIX,
    );
    let ops = Arc::new(MediaOps::new(
        ffmpeg,
        ffprobe,
        Duration::from_secs(5),
        Duration::from_secs(5),
        Duration::from_secs(5),
    ));
    let backends = MediaBackends::from_media_ops(&ops);
    assert_eq!(backends.ffmpeg_capability, FfmpegCapability::Full);
    assert_eq!(
        backends.video_encoders,
        SupportList::Supported(vec!["hevc".into()])
    );
    assert_eq!(
        backends.audio_encoders,
        SupportList::Supported(vec!["aac".into()])
    );
    assert_eq!(backends.hls_packaging, BackendState::Missing);

    let videos = dir.path().join("videos");
    std::fs::create_dir_all(&videos).unwrap();
    std::fs::write(videos.join("sample.mp4"), b"not a real video").unwrap();
    let db = open_test_db(dir.path());
    let (service, media) = scan_directory(&db, &videos);
    let sample = media_by_filename(&media, "sample.mp4").clone();
    let transcodes = dir.path().join("transcodes");
    let thumbnails = dir.path().join("thumbnails");
    let worker = spawn_worker(&db, ops.clone(), &transcodes, &thumbnails);

    // Pre-enqueue gate (T05): check_target returns the concrete reason.
    let h264 = target(Some("h264"), Some("aac"));
    let rejection = backends.check_target(&h264).unwrap_err();
    assert_eq!(rejection.code, "video-encoder-missing");
    assert!(rejection.message.contains("libx264"));
    assert!(backends
        .check_target(&target(Some("hevc"), Some("aac")))
        .is_ok());
    assert_eq!(
        backends
            .check_target(&target(None, Some("mp3")))
            .unwrap_err()
            .code,
        "audio-encoder-missing"
    );
    let mut hls_target = target(Some("h264"), Some("aac"));
    hls_target.container = Some("hls".into());
    assert_eq!(
        backends.check_target(&hls_target).unwrap_err().code,
        "target-container-unsupported"
    );

    // Handler-level rejection: missing video encoder, no output/variant.
    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": target(Some("h264"), Some("aac")) }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    let error = job.error.unwrap_or_default();
    assert!(
        error.contains("video-encoder-missing") && error.contains("libx264"),
        "unexpected job error: {error}"
    );
    assert_no_transcode_output(&transcodes);
    assert!(service
        .find_variant(
            sample.id,
            "transcode",
            &negotiated_variant_key(&target(Some("h264"), Some("aac")), None)
        )
        .unwrap()
        .is_none());

    // Missing audio encoder on an otherwise supported HEVC + copy-video target.
    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": target(Some("copy"), Some("mp3")) }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    let error = job.error.unwrap_or_default();
    assert!(
        error.contains("audio-encoder-missing") && error.contains("libmp3lame"),
        "unexpected job error: {error}"
    );
    assert_no_transcode_output(&transcodes);

    // Unsupported target shapes are rejected by the handler too.
    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": {
                "container": "hls", "video_codec": "h264", "audio_codec": "aac",
                "audio_stream": null, "video_bitrate_bps": null, "max_width": null,
                "max_height": null, "max_bit_depth": null, "hdr": null,
                "hardware_acceleration": false
            } }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    assert!(job
        .error
        .unwrap_or_default()
        .contains("target-container-unsupported"));
    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": target(Some("vp9"), Some("aac")) }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    assert!(job
        .error
        .unwrap_or_default()
        .contains("unsupported-video-target"));
    assert_no_transcode_output(&transcodes);

    // Conflicting explicit/target audio streams: rejected, never guessed.
    let mut conflict_target = target(Some("copy"), Some("aac"));
    conflict_target.audio_stream = Some(3);
    let job = worker
        .run(
            json!({ "media_id": sample.id, "audio_stream": 2, "target": conflict_target }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    let error = job.error.unwrap_or_default();
    assert!(
        error.contains("conflicts with target.audio_stream"),
        "unexpected job error: {error}"
    );
    assert_no_transcode_output(&transcodes);

    // An acceptable target (`hevc` + `aac` are confirmed) reaches the ffmpeg
    // spawn: the fake binary refuses the encode, the job fails, and the
    // cleanup path leaves no partial output or variant behind. (The fake
    // ffprobe returns no color metadata, so the HDR probe is false.)
    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": target(Some("hevc"), Some("aac")) }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    assert_no_transcode_output(&transcodes);
    worker.stop().await;

    // --- Missing ffmpeg/ffprobe entirely: the target path rejects, the old
    // preset path keeps its old "failed to spawn" failure, neither produces
    // output or a variant. ---
    let dir = tempfile::tempdir().unwrap();
    let missing_ops = Arc::new(MediaOps::new(
        dir.path().join("no-ffmpeg.exe"),
        dir.path().join("no-ffprobe.exe"),
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(2),
    ));
    let backends = MediaBackends::from_media_ops(&missing_ops);
    assert_eq!(backends.ffmpeg_capability, FfmpegCapability::Missing);
    assert_eq!(
        backends
            .check_target(&target(Some("copy"), Some("copy")))
            .unwrap_err()
            .code,
        "backend-missing"
    );
    let videos = dir.path().join("videos");
    std::fs::create_dir_all(&videos).unwrap();
    std::fs::write(videos.join("sample.mp4"), b"not a real video").unwrap();
    let db = open_test_db(dir.path());
    let (service, media) = scan_directory(&db, &videos);
    let sample = media_by_filename(&media, "sample.mp4").clone();
    let transcodes = dir.path().join("transcodes");
    let thumbnails = dir.path().join("thumbnails");
    let worker = spawn_worker(&db, missing_ops, &transcodes, &thumbnails);

    let job = worker
        .run(
            json!({ "media_id": sample.id, "target": target(Some("copy"), Some("copy")) }),
            1,
        )
        .await;
    assert_eq!(job.status, "failed");
    let error = job.error.unwrap_or_default();
    assert!(
        error.contains("backend-missing"),
        "unexpected job error: {error}"
    );
    assert_no_transcode_output(&transcodes);

    // Old payload: unchanged old behavior (ffmpeg spawn failure, no output).
    let job = worker
        .run(json!({ "media_id": sample.id, "preset": "h264_aac" }), 1)
        .await;
    assert_eq!(job.status, "failed");
    let error = job.error.unwrap_or_default();
    assert!(
        error.contains("failed to spawn"),
        "old path should keep its spawn failure, got: {error}"
    );
    assert_no_transcode_output(&transcodes);
    assert!(service
        .find_variant(
            sample.id,
            "transcode",
            &transcode_variant_key("h264_aac", None)
        )
        .unwrap()
        .is_none());
    worker.stop().await;
}

// ---------------------------------------------------------------------------
// 5. derived backends gate T04 decisions: zero encode jobs without encoders
// ---------------------------------------------------------------------------

fn media_row(id: i64, filename: &str, video: Option<&str>, audio: Option<&str>) -> Media {
    Media {
        id,
        uid: format!("u{id}"),
        source_id: 1,
        uri: format!("file:///D:/library/{filename}"),
        canonical_path: format!("D:/library/{filename}"),
        filename: filename.to_string(),
        title: None,
        duration: Some(1200.0),
        width: Some(1920),
        height: Some(1080),
        file_size: 1024,
        modified_at: 1,
        video_codec: video.map(str::to_string),
        audio_codec: audio.map(str::to_string),
        bitrate: None,
        thumbnail_path: None,
        missing_at: None,
        created_at: 1,
        updated_at: 1,
        series_key: None,
        series_title: None,
        episode: None,
        series_id: None,
    }
}

/// A target job "encodes" when it re-encodes at least one stream; copy-only
/// remux and audio-only copy targets are not encode jobs.
fn target_encodes(target: &PlaybackTarget) -> bool {
    let video_encodes = target
        .video_codec
        .as_deref()
        .is_some_and(|codec| codec != "copy");
    let audio_encodes = target
        .audio_codec
        .as_deref()
        .is_some_and(|codec| codec != "copy");
    video_encodes || audio_encodes
}

struct EncodeJobCount {
    encode_jobs: usize,
    copy_jobs: usize,
    executable: usize,
}

fn count_jobs(inputs: &[localreel_media::playback::PlaybackDecisionInput]) -> EncodeJobCount {
    let mut count = EncodeJobCount {
        encode_jobs: 0,
        copy_jobs: 0,
        executable: 0,
    };
    for input in inputs {
        let decision = decide_playback(input);
        if decision.status == PlaybackStatus::Executable {
            count.executable += 1;
        }
        if decision.requires_new_job {
            if let Some(target) = decision.target.as_ref() {
                if target_encodes(target) {
                    count.encode_jobs += 1;
                } else {
                    count.copy_jobs += 1;
                }
            }
        }
    }
    count
}

#[test]
fn derived_backends_schedule_zero_encode_jobs_without_encoders() {
    // Full pair, no target encoders at all (`rawvideo`/`pcm` only): remux is
    // still available, every encode must be blocked. This is the real
    // "ffmpeg exists but has no h264/aac/mp3 encoder" case.
    let encoderless = with_encoders(" V....D rawvideo raw\n A....D pcm_s16le pcm\n", "");
    let backends = encoderless.to_processing_backends();
    assert_eq!(backends.remux, BackendState::Available);
    assert_eq!(backends.video_encoders, SupportList::Supported(Vec::new()));
    assert_eq!(backends.audio_encoders, SupportList::Supported(Vec::new()));
    assert_eq!(backends.hls_packaging, BackendState::Missing);

    let hevc_mkv = media_row(1, "episode.mkv", Some("hevc"), Some("aac"));
    let h264_ac3_mkv = media_row(2, "episode.mkv", Some("h264"), Some("ac3"));
    let hevc_hdr_mkv = media_row(3, "episode.mkv", Some("hevc"), Some("aac"));

    // Profile 1: legacy browser (h264/aac only, mp4 containers cannot hold the
    // HEVC source codec) -> needs video transcode to h264; no encoder -> no job.
    let mut p1 = legacy_browser_input(&hevc_mkv);
    p1.backends = backends.clone();

    // Profile 2: client supports HEVC + MP4, only the container is missing ->
    // remux copy/copy is executable and needs no encoder (1 copy job, 0 encodes).
    let mut p2 = legacy_browser_input(&hevc_mkv);
    p2.backends = backends.clone();
    p2.client.containers = SupportList::Supported(vec!["mp4".into()]);
    p2.client.video_codecs = SupportList::Supported(vec!["hevc".into(), "h264".into()]);
    p2.client.audio_codecs = SupportList::Supported(vec!["aac".into(), "mp3".into()]);

    // Profile 3: H.264/AC3 MKV with legacy audio (aac/mp3 only) -> audio
    // transcode needs an audio encoder; none -> no job.
    let mut p3 = legacy_browser_input(&h264_ac3_mkv);
    p3.backends = backends.clone();

    // Profile 4: low bandwidth -> bitrate/quality degrade needs a video encoder.
    let mut p4 = legacy_browser_input(&hevc_mkv);
    p4.backends = backends.clone();
    p4.network.bandwidth_bps = Some(2_000_000);

    // Profile 5: HDR10 source, SDR-only client -> tone-map degrade needs a
    // video encoder (and tone-map filters); none -> no job.
    let mut p5 = legacy_browser_input(&hevc_hdr_mkv);
    p5.backends = backends.clone();
    p5.media.hdr = HdrFormat::Hdr10;

    let encoderless_inputs = [p1, p2, p3, p4, p5];
    let count = count_jobs(&encoderless_inputs);
    assert_eq!(count.encode_jobs, 0, "no encoder => zero encode jobs");
    assert_eq!(
        count.copy_jobs, 1,
        "the HEVC-capable remux is still a copy job"
    );
    assert!(count.executable >= 1);
    for input in &encoderless_inputs {
        let decision = decide_playback(input);
        assert!(
            !decision.requires_new_job
                || decision.target.as_ref().is_some_and(|t| !target_encodes(t)),
            "encoderless backend scheduled an encode: {decision:#?}"
        );
    }

    // Same inputs, real encoder table available: the legacy HEVC profile now
    // gets an Executable VideoTranscode needing a new job; the counter is not
    // trivially zero. (Sanity check that the gate is the capability, not the
    // profile.)
    let full = full_backends();
    let mut with_encoders_input = legacy_browser_input(&hevc_mkv);
    with_encoders_input.backends = full.to_processing_backends();
    let decision = decide_playback(&with_encoders_input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert!(decision.requires_new_job);
    let encode_target = decision.target.as_ref().expect("video transcode target");
    assert!(target_encodes(encode_target));
    assert_eq!(encode_target.container.as_deref(), Some("mp4"));
    assert_eq!(encode_target.video_codec.as_deref(), Some("h264"));
    // The AAC track is copied when the client supports it; only video encodes.
    assert_eq!(encode_target.audio_codec.as_deref(), Some("copy"));
    // And the pre-enqueue check accepts it against the full backend.
    assert!(full.check_target(encode_target).is_ok());
    let count = count_jobs(&[with_encoders_input]);
    assert_eq!(count.encode_jobs, 1);

    // Conservative full-pair mapping (encoder table unread): encoders are
    // Unknown, so T04 must not schedule an encode on a guess.
    let conservative = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full);
    let mut maybe = legacy_browser_input(&hevc_mkv);
    maybe.backends = conservative.to_processing_backends();
    let decision = decide_playback(&maybe);
    assert!(
        !decision.requires_new_job,
        "unknown encoders must not schedule: {decision:#?}"
    );
    assert_eq!(count_jobs(&[maybe]).encode_jobs, 0);

    // ProbeOnly / Missing installs: zero encode jobs as well.
    for capability in [FfmpegCapability::ProbeOnly, FfmpegCapability::Missing] {
        let down = MediaBackends::from_ffmpeg_capability(capability);
        let mut input = legacy_browser_input(&hevc_mkv);
        input.backends = down.to_processing_backends();
        let decision = decide_playback(&input);
        assert!(
            !decision.requires_new_job,
            "{capability:?} must not schedule: {decision:#?}"
        );
        assert_eq!(count_jobs(&[input]).encode_jobs, 0);
    }
}
