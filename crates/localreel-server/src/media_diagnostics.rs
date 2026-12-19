//! Startup and diagnostic reporting for the verified media backend.
//!
//! `main.rs` builds one [`MediaBackends`] from the real [`localreel_kernel::media_ops::MediaOps`]
//! at startup and prints this report in `serve` and `doctor`. The report is a
//! pure function of the verified capability value: probe, thumbnail, preview,
//! remux, audio encoders, video encoders, HLS packaging, subtitle burn-in,
//! tone-map and hardware acceleration are each reported as `available`,
//! `missing` or `unknown`, with the reason a capability is missing.
//!
//! Existing startup lines (`ffmpeg not found...`, `ffprobe only...`, hints)
//! and exit behaviour are unchanged; the report is additive. Tests inject
//! [`FakeCapabilityProvider`](localreel_kernel::media_ops::FakeCapabilityProvider)
//! to cover Full / ProbeOnly / Missing / missing-encoder combinations without
//! binaries, and run the real adapter on a synthetic sample where ffmpeg is
//! installed.

use localreel_kernel::media_ops::FfmpegCapability;
use localreel_media::backends::MediaBackends;
use localreel_media::playback::{BackendState, SupportList};

fn ffmpeg_unavailable(backends: &MediaBackends) -> bool {
    backends.ffmpeg_capability != FfmpegCapability::Full
}

fn line(label: &str, detail: &str) -> String {
    format!("  media {:<10} {}", format!("{label}:"), detail)
}

fn encoder_detail(support: &SupportList, supported: &str, unavailable: &str) -> String {
    match support {
        SupportList::Supported(values) if values.is_empty() => {
            format!("missing (no {supported} encoder detected)")
        }
        SupportList::Supported(values) => format!("available ({})", values.join(", ")),
        SupportList::Unsupported => format!("missing ({unavailable})"),
        SupportList::Unknown => "unknown (encoder table unavailable)".to_string(),
    }
}

/// One line per verified capability group, in a fixed order.
///
/// The lines are stable and human-readable; each starts with two spaces and
/// `media <name>:`. A capability is only reported `available` when the
/// installation was checked and it is usable; `missing` carries the concrete
/// reason (missing binary, missing encoder, unimplemented feature).
pub fn capability_report(backends: &MediaBackends) -> Vec<String> {
    let mut lines = Vec::with_capacity(11);
    let backend_detail = match backends.ffmpeg_capability {
        FfmpegCapability::Full => "full (ffprobe + ffmpeg)",
        FfmpegCapability::ProbeOnly => "probe-only (ffprobe only; encoding disabled)",
        FfmpegCapability::Missing => "missing (ffmpeg/ffprobe unavailable)",
    };
    lines.push(line("backend", backend_detail));

    let probe_detail = match backends.probe {
        BackendState::Available => "available".to_string(),
        BackendState::Missing => "missing (ffprobe unavailable)".to_string(),
        BackendState::Unknown => "unknown".to_string(),
    };
    lines.push(line("probe", &probe_detail));

    let ffmpeg_detail = |state: BackendState| match state {
        BackendState::Available => "available".to_string(),
        BackendState::Missing if ffmpeg_unavailable(backends) => {
            "missing (ffmpeg unavailable)".to_string()
        }
        BackendState::Missing => "missing".to_string(),
        BackendState::Unknown => "unknown".to_string(),
    };
    lines.push(line("thumbnail", &ffmpeg_detail(backends.thumbnail)));
    lines.push(line("preview", &ffmpeg_detail(backends.preview)));
    lines.push(line("remux", &ffmpeg_detail(backends.remux)));

    let unavailable = if ffmpeg_unavailable(backends) {
        "ffmpeg unavailable"
    } else {
        "encoder table unavailable"
    };
    lines.push(line(
        "audio",
        &encoder_detail(&backends.audio_encoders, "aac/mp3", unavailable),
    ));
    lines.push(line(
        "video",
        &encoder_detail(&backends.video_encoders, "h264/hevc", unavailable),
    ));

    let hls_detail = match backends.hls_packaging {
        BackendState::Available => "available (libx264 + aac)".to_string(),
        BackendState::Missing if ffmpeg_unavailable(backends) => {
            "missing (ffmpeg unavailable)".to_string()
        }
        BackendState::Missing => {
            "missing (requires libx264 + aac encoder, HLS segmenter)".to_string()
        }
        BackendState::Unknown => "unknown (encoder table unavailable)".to_string(),
    };
    lines.push(line("hls", &hls_detail));

    let burn_in_detail = match backends.subtitle_burn_in {
        BackendState::Available => "available".to_string(),
        BackendState::Missing if ffmpeg_unavailable(backends) => {
            "missing (ffmpeg unavailable)".to_string()
        }
        BackendState::Missing => "missing (not implemented by the FFmpeg adapter)".to_string(),
        BackendState::Unknown => "unknown".to_string(),
    };
    lines.push(line("burn-in", &burn_in_detail));

    let tone_map_detail = match backends.tone_map_sdr {
        BackendState::Available => "available (zscale + tonemap)".to_string(),
        BackendState::Missing if ffmpeg_unavailable(backends) => {
            "missing (ffmpeg unavailable)".to_string()
        }
        BackendState::Missing => "missing (zscale/tonemap filters unavailable)".to_string(),
        BackendState::Unknown => "unknown (filter table unavailable)".to_string(),
    };
    lines.push(line("tone-map", &tone_map_detail));

    let hwaccel_detail = match backends.hardware_acceleration {
        BackendState::Available => {
            "available (optimisation only; CPU fallback retained)".to_string()
        }
        BackendState::Missing if ffmpeg_unavailable(backends) => {
            "missing (ffmpeg unavailable)".to_string()
        }
        BackendState::Missing => "missing (no hardware encoder compiled in)".to_string(),
        BackendState::Unknown => "unknown (encoder table unavailable)".to_string(),
    };
    lines.push(line("hwaccel", &hwaccel_detail));

    lines
}

/// Print the verified capability report through `emit` (the real server passes
/// `println!`; tests collect the lines).
pub fn emit_capability_report(backends: &MediaBackends, mut emit: impl FnMut(&str)) {
    emit("media capabilities (verified):");
    for line in capability_report(backends) {
        emit(&line);
    }
}
