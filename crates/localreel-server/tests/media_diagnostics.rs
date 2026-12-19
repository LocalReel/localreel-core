//! T08 independent diagnostics sample: verified capability reporting for
//! Full / ProbeOnly / Missing / fake provider / partial encoders, the old
//! FFmpeg path on a synthetic sample, and the zero-encode-job gate through the
//! T04 decision layer with capabilities derived from the adapter.
//!
//! No user media library, network or real library files are touched; the
//! "real" part uses the locally installed ffmpeg on a generated `testsrc`/`sine`
//! sample and skips cleanly when ffmpeg/ffprobe are absent. Fake providers and
//! fake encoder tables cover the rest without any binary.

#[path = "../src/media_diagnostics.rs"]
mod media_diagnostics;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use localreel_kernel::media_ops::{
    FakeCapabilityProvider, FfmpegCapability, HlsRequest, MediaInput, MediaOps, TranscodeOptions,
    TranscodePreset, TranscodeRequest,
};
use localreel_media::backends::MediaBackends;
use localreel_media::playback::{
    decide_playback, legacy_browser_input, BackendState, HdrFormat, PlaybackStatus, PlaybackTarget,
    Support, SupportList,
};
use localreel_media::Media;

use media_diagnostics::{capability_report, emit_capability_report};

const TONE_MAP_FILTERS: &str = "\
 TSC zscale              V->V       colorspace conversion\n \
 .S. tonemap             V->V       tone mapping\n";

fn full_backends() -> MediaBackends {
    MediaBackends::from_capabilities(FakeCapabilityProvider::full().capabilities())
}

fn report(backends: &MediaBackends) -> Vec<String> {
    capability_report(backends)
}

fn assert_report(backends: &MediaBackends, expected: &[&str]) {
    let actual = report(backends);
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|line| (*line).to_string())
            .collect::<Vec<_>>(),
        "unexpected capability report for {backends:#?}"
    );
}

#[test]
fn fake_provider_reports_full_probe_only_missing_and_partial_encoders() {
    // --- Full: every verified capability is available; burn-in is missing. ---
    assert_report(
        &full_backends(),
        &[
            "  media backend:   full (ffprobe + ffmpeg)",
            "  media probe:     available",
            "  media thumbnail: available",
            "  media preview:   available",
            "  media remux:     available",
            "  media audio:     available (aac, mp3)",
            "  media video:     available (h264, hevc)",
            "  media hls:       available (libx264 + aac)",
            "  media burn-in:   missing (not implemented by the FFmpeg adapter)",
            "  media tone-map:  available (zscale + tonemap)",
            "  media hwaccel:   available (optimisation only; CPU fallback retained)",
        ],
    );

    // --- ProbeOnly: probing works; nothing encodes. ---
    assert_report(
        &MediaBackends::from_ffmpeg_capability(FfmpegCapability::ProbeOnly),
        &[
            "  media backend:   probe-only (ffprobe only; encoding disabled)",
            "  media probe:     available",
            "  media thumbnail: missing (ffmpeg unavailable)",
            "  media preview:   missing (ffmpeg unavailable)",
            "  media remux:     missing (ffmpeg unavailable)",
            "  media audio:     missing (ffmpeg unavailable)",
            "  media video:     missing (ffmpeg unavailable)",
            "  media hls:       missing (ffmpeg unavailable)",
            "  media burn-in:   missing (ffmpeg unavailable)",
            "  media tone-map:  missing (ffmpeg unavailable)",
            "  media hwaccel:   missing (ffmpeg unavailable)",
        ],
    );

    // --- Missing: neither binary works. ---
    assert_report(
        &MediaBackends::from_ffmpeg_capability(FfmpegCapability::Missing),
        &[
            "  media backend:   missing (ffmpeg/ffprobe unavailable)",
            "  media probe:     missing (ffprobe unavailable)",
            "  media thumbnail: missing (ffmpeg unavailable)",
            "  media preview:   missing (ffmpeg unavailable)",
            "  media remux:     missing (ffmpeg unavailable)",
            "  media audio:     missing (ffmpeg unavailable)",
            "  media video:     missing (ffmpeg unavailable)",
            "  media hls:       missing (ffmpeg unavailable)",
            "  media burn-in:   missing (ffmpeg unavailable)",
            "  media tone-map:  missing (ffmpeg unavailable)",
            "  media hwaccel:   missing (ffmpeg unavailable)",
        ],
    );

    // --- Full pair but the encoder table was never read: nothing is invented;
    // encoders/HLS/tone-map/hwaccel stay unknown (T04 needs confirmation). ---
    assert_report(
        &MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full),
        &[
            "  media backend:   full (ffprobe + ffmpeg)",
            "  media probe:     available",
            "  media thumbnail: available",
            "  media preview:   available",
            "  media remux:     available",
            "  media audio:     unknown (encoder table unavailable)",
            "  media video:     unknown (encoder table unavailable)",
            "  media hls:       unknown (encoder table unavailable)",
            "  media burn-in:   missing (not implemented by the FFmpeg adapter)",
            "  media tone-map:  unknown (filter table unavailable)",
            "  media hwaccel:   unknown (encoder table unavailable)",
        ],
    );

    // --- Partial encoder table (libx265 + aac only, no hardware encoder):
    // the missing codecs and HLS packaging are reported missing with reasons. ---
    let partial = MediaBackends::from_capabilities(
        FakeCapabilityProvider::with_encoder_table(
            " V....D libx265 HEVC\n A....D aac AAC\n",
            TONE_MAP_FILTERS,
        )
        .capabilities(),
    );
    assert_report(
        &partial,
        &[
            "  media backend:   full (ffprobe + ffmpeg)",
            "  media probe:     available",
            "  media thumbnail: available",
            "  media preview:   available",
            "  media remux:     available",
            "  media audio:     available (aac)",
            "  media video:     available (hevc)",
            "  media hls:       missing (requires libx264 + aac encoder, HLS segmenter)",
            "  media burn-in:   missing (not implemented by the FFmpeg adapter)",
            "  media tone-map:  available (zscale + tonemap)",
            "  media hwaccel:   missing (no hardware encoder compiled in)",
        ],
    );

    // --- Full ffmpeg with no target encoder at all: explicit "no encoder"
    // lines (the zero-encode-job backend), and no tone-map filter either. ---
    let encoderless = MediaBackends::from_capabilities(
        FakeCapabilityProvider::with_encoder_table(
            " V....D rawvideo raw\n A....D pcm_s16le pcm\n",
            " TSC scale V->V scale\n",
        )
        .capabilities(),
    );
    let lines = report(&encoderless);
    let joined = lines.join("\n");
    assert!(joined.contains("  media audio:     missing (no aac/mp3 encoder detected)"));
    assert!(joined.contains("  media video:     missing (no h264/hevc encoder detected)"));
    assert!(joined
        .contains("  media hls:       missing (requires libx264 + aac encoder, HLS segmenter)"));
    assert!(joined.contains("  media tone-map:  missing (zscale/tonemap filters unavailable)"));
    assert!(joined.contains("  media hwaccel:   missing (no hardware encoder compiled in)"));
    assert!(joined.contains("  media probe:     available"));
    assert!(joined.contains("  media remux:     available"));

    // emit_capability_report is the startup formatter: a header plus the lines.
    let mut emitted = Vec::new();
    emit_capability_report(&full_backends(), |line| emitted.push(line.to_string()));
    assert_eq!(emitted[0], "media capabilities (verified):");
    assert_eq!(emitted[1..], report(&full_backends())[..]);
}

fn generate_sample(ffmpeg: &std::path::Path, path: &std::path::Path) {
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=10",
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

#[test]
fn real_ffmpeg_sample_reports_verified_capabilities_and_handles_old_paths() {
    let ops = MediaOps::discover(
        PathBuf::from("ffmpeg"),
        PathBuf::from("ffprobe"),
        Duration::from_secs(10),
        Duration::from_secs(15),
        Duration::from_secs(60),
    );
    if !ops.available() {
        eprintln!("skipping real-ffmpeg diagnostics sample: ffmpeg/ffprobe not available");
        return;
    }
    let backends = MediaBackends::from_media_ops(&ops);
    assert_eq!(backends.ffmpeg_capability, FfmpegCapability::Full);
    assert_eq!(backends.probe, BackendState::Available);
    assert_eq!(backends.thumbnail, BackendState::Available);
    assert_eq!(backends.preview, BackendState::Available);
    assert_eq!(backends.remux, BackendState::Available);
    assert_eq!(backends.subtitle_burn_in, BackendState::Missing);
    // A full build: libx264/aac are present, so packaging is confirmed.
    assert_eq!(backends.hls_packaging, BackendState::Available);
    assert_eq!(backends.video_encoders.supports("h264"), Support::Supported);
    assert_eq!(backends.audio_encoders.supports("aac"), Support::Supported);
    assert_eq!(backends.audio_encoders.supports("mp3"), Support::Supported);

    // The report matches what the adapter actually confirmed.
    let lines = report(&backends);
    for line in &lines {
        eprintln!("{line}");
    }
    let joined = lines.join("\n");
    assert!(joined.contains("  media backend:   full (ffprobe + ffmpeg)"));
    assert!(joined.contains("  media probe:     available"));
    assert!(joined.contains("  media thumbnail: available"));
    assert!(joined.contains("  media preview:   available"));
    assert!(joined.contains("  media remux:     available"));
    assert!(joined.contains("  media audio:     available (aac, mp3)"));
    assert!(joined.contains("  media video:     available (h264, hevc)"));
    assert!(joined.contains("  media hls:       available (libx264 + aac)"));
    assert!(joined.contains("  media burn-in:   missing (not implemented by the FFmpeg adapter)"));

    // --- Old FFmpeg path on the synthetic sample: still processes what it
    // always supported (probe, thumbnail, preview sprite, transcode, HLS). ---
    let dir = tempfile::tempdir().unwrap();
    let sample = dir.path().join("sample.mp4");
    generate_sample(ops.ffmpeg_path(), &sample);
    let input = MediaInput::path(&sample);
    let cancel = AtomicBool::new(false);

    let probe = ops.probe(&input, &cancel).unwrap();
    assert_eq!(probe.video_codec.as_deref(), Some("h264"));
    assert_eq!(probe.audio_codec.as_deref(), Some("aac"));
    assert!(probe.duration.is_some_and(|duration| duration > 1.0));

    let thumbnail = dir.path().join("thumb.jpg");
    ops.thumbnail(&input, &thumbnail, 0.5, 160, &cancel)
        .unwrap();
    assert!(std::fs::metadata(&thumbnail).is_ok_and(|meta| meta.len() > 0));

    let preview = dir.path().join("preview.jpg");
    let interval = localreel_kernel::media_ops::preview_interval(probe.duration);
    ops.preview_sprite(&input, &preview, interval, &cancel)
        .unwrap();
    assert!(std::fs::metadata(&preview).is_ok_and(|meta| meta.len() > 0));

    let transcoded = dir.path().join("legacy.mp4");
    let preset = TranscodePreset::default();
    ops.transcode(
        &input,
        &transcoded,
        &preset,
        &TranscodeRequest {
            options: TranscodeOptions::default(),
            duration_secs: probe.duration,
            cancel: &cancel,
        },
        |_| {},
    )
    .unwrap();
    let out_probe = ops.probe(&MediaInput::path(&transcoded), &cancel).unwrap();
    assert_eq!(out_probe.video_codec.as_deref(), Some("h264"));
    assert_eq!(out_probe.audio_codec.as_deref(), Some("aac"));

    let hls_dir = dir.path().join("hls");
    ops.package_hls(
        &input,
        &hls_dir,
        &HlsRequest {
            segment_secs: 1,
            duration_secs: probe.duration,
            audio_stream: None,
            cancel: &cancel,
        },
        |_| {},
    )
    .unwrap();
    assert!(hls_dir.join("index.m3u8").is_file());
}

// ---------------------------------------------------------------------------
// zero-encode-job dispatch sample (T05-style: decide -> check_target -> enqueue)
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

fn target_encodes(target: &PlaybackTarget) -> bool {
    target
        .video_codec
        .as_deref()
        .is_some_and(|codec| codec != "copy")
        || target
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec != "copy")
}

/// Simulate the T05 dispatch gate: a new job is enqueued only when the T04
/// decision is Executable, requests a new job, and `check_target` accepts the
/// target against the derived backends. Returns (encode jobs, copy/remux jobs,
/// blocked-for-review targets).
fn dispatch_counts(
    backends: &MediaBackends,
    inputs: &[localreel_media::playback::PlaybackDecisionInput],
) -> (usize, usize, usize) {
    let mut encode_jobs = 0;
    let mut copy_jobs = 0;
    let mut gated = 0;
    for input in inputs {
        let decision = decide_playback(input);
        let Some(target) = decision.target.as_ref() else {
            continue;
        };
        let encodes = target_encodes(target);
        if encodes && backends.check_target(target).is_err() {
            gated += 1;
        }
        if decision.requires_new_job && backends.check_target(target).is_ok() {
            if encodes {
                encode_jobs += 1;
            } else {
                copy_jobs += 1;
            }
        }
    }
    (encode_jobs, copy_jobs, gated)
}

#[test]
fn zero_encode_jobs_without_encoders_through_derived_backends() {
    // Full pair with no target encoders: only encoder-free (copy) work may run.
    let encoderless = MediaBackends::from_capabilities(
        FakeCapabilityProvider::with_encoder_table(
            " V....D rawvideo raw\n A....D pcm_s16le pcm\n",
            "",
        )
        .capabilities(),
    );
    let hevc_mkv = media_row(1, "episode.mkv", Some("hevc"), Some("aac"));
    let h264_ac3_mkv = media_row(2, "episode.mkv", Some("h264"), Some("ac3"));
    let hdr_mkv = media_row(3, "episode.mkv", Some("hevc"), Some("aac"));

    // 1. Legacy browser (h264 only): HEVC source needs a video transcode.
    let mut legacy = legacy_browser_input(&hevc_mkv);
    legacy.backends = encoderless.to_processing_backends();
    // 2. Container-only-missing profile: HEVC copy remux needs no encoder.
    let mut remux_only = legacy_browser_input(&hevc_mkv);
    remux_only.backends = encoderless.to_processing_backends();
    remux_only.client.containers = SupportList::Supported(vec!["mp4".into()]);
    remux_only.client.video_codecs = SupportList::Supported(vec!["hevc".into(), "h264".into()]);
    remux_only.client.audio_codecs = SupportList::Supported(vec!["aac".into(), "mp3".into()]);
    // 3. HDR10 source, SDR-only client: tone-map degrade needs a video encoder.
    let mut hdr = legacy_browser_input(&hdr_mkv);
    hdr.backends = encoderless.to_processing_backends();
    hdr.media.hdr = HdrFormat::Hdr10;
    // 4. H.264/AC3 with legacy audio: audio transcode needs an audio encoder.
    let mut audio_missing = legacy_browser_input(&h264_ac3_mkv);
    audio_missing.backends = encoderless.to_processing_backends();

    let inputs = [legacy, remux_only, hdr, audio_missing];
    let (encode_jobs, copy_jobs, _) = dispatch_counts(&encoderless, &inputs);
    assert_eq!(encode_jobs, 0, "no encoder => zero encode jobs dispatched");
    assert_eq!(
        copy_jobs, 1,
        "the HEVC-capable profile only needs a copy remux and is dispatched"
    );
    // For every input, an executable encode plan (if any) must be rejected by
    // check_target; with the encoderless backend none may be executable.
    for input in &inputs {
        let decision = decide_playback(input);
        if decision.requires_new_job {
            let target = decision.target.as_ref().expect("new job needs a target");
            assert!(
                !target_encodes(target),
                "encoderless backend must not schedule an encode: {decision:#?}"
            );
            assert_eq!(decision.status, PlaybackStatus::Executable);
        }
    }
    // The pre-enqueue gate names the concrete missing encoder.
    assert_eq!(
        encoderless
            .check_target(&target(Some("h264"), Some("aac")))
            .unwrap_err()
            .code,
        "video-encoder-missing"
    );
    assert_eq!(
        encoderless
            .check_target(&target(Some("copy"), Some("mp3")))
            .unwrap_err()
            .code,
        "audio-encoder-missing"
    );

    // Same profiles with a confirmed encoder table: the legacy HEVC profile now
    // gets an Executable video transcode that passes the gate (1 encode job).
    let full = full_backends();
    let mut legacy_full = legacy_browser_input(&hevc_mkv);
    legacy_full.backends = full.to_processing_backends();
    let (encode_jobs, copy_jobs, _) = dispatch_counts(&full, &[legacy_full]);
    assert_eq!(encode_jobs, 1);
    assert_eq!(copy_jobs, 0);

    // Conservative mapping from the old pair alone (encoder table unread):
    // Unknown encoders never schedule an encode.
    let conservative = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full);
    let mut legacy_conservative = legacy_browser_input(&hevc_mkv);
    legacy_conservative.backends = conservative.to_processing_backends();
    let (encode_jobs, copy_jobs, _) = dispatch_counts(&conservative, &[legacy_conservative]);
    assert_eq!(encode_jobs, 0);
    assert_eq!(copy_jobs, 0);

    // ProbeOnly / Missing: zero new jobs of any kind.
    for capability in [FfmpegCapability::ProbeOnly, FfmpegCapability::Missing] {
        let down = MediaBackends::from_ffmpeg_capability(capability);
        let mut input = legacy_browser_input(&hevc_mkv);
        input.backends = down.to_processing_backends();
        let (encode_jobs, copy_jobs, _) = dispatch_counts(&down, &[input]);
        assert_eq!(encode_jobs, 0, "{capability:?}");
        assert_eq!(copy_jobs, 0, "{capability:?}");
    }
}
