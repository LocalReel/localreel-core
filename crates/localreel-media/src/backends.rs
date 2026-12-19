//! Media-layer view of the FFmpeg-compatible processing backend.
//!
//! `localreel_kernel::media_ops` owns the real probing and every ffmpeg
//! argument. This module maps the verified kernel description into the T04
//! decision types (`BackendState`, `SupportList`, `ProcessingBackends`),
//! validates a T04 `PlaybackTarget` against it, and gives the server and tests
//! one plain-data `MediaBackends` value to pass around. Nothing here spawns a
//! process.
//!
//! # F3 backend-model assumptions, confirmed and tightened
//!
//! T04's decision layer assumes three things about the real backend; the
//! capability description makes each one an explicit check instead of an
//! assumption:
//!
//! 1. **Video transcode includes muxing.** The adapter's target command writes
//!    `-f mp4 -movflags +faststart` itself
//!    (`localreel_kernel::media_ops::build_target_transcode_args`), so
//!    `VideoTranscode`/`Degrade` need confirmed video encoders, not `remux`.
//! 2. **HLS packaging includes H.264/AAC encoding and segmentation.** The old
//!    packaging command hardcodes `libx264`, `aac` and the `hls` muxer;
//!    `hls_packaging` is `Available` only when ffmpeg plus `libx264` and `aac`
//!    encoders are confirmed, so T04 never schedules packaging on a build that
//!    would fail for a missing encoder.
//! 3. **Audio encoders do not write a container themselves.** Audio-only
//!    targets and copy-video audio transcodes go through the ffmpeg muxer, so
//!    they need `remux = Available` exactly as T04 assumes; `audio_encoders`
//!    lists only target codecs with a confirmed encoder (`aac`, `mp3`).
//!
//! Subtitle burn-in is confirmed `Missing` (the adapter drops subtitles with
//! `-sn` and implements no burn-in command), so burn-in plans stay blocked
//! instead of being reported as supported. Hardware acceleration is only an
//! optimisation hint; the old preset path keeps its hardware/CPU fallback and
//! the target path uses the confirmed CPU encoders.

use localreel_kernel::media_ops::{
    normalize_target_codec, video_target_encoders, CapabilityState, CodecCapabilities,
    FfmpegCapability, MediaBackendCapabilities, MediaOps, TranscodeTargetSpec,
};
use localreel_media_processing::{MediaProcessingProvider, OperationState, ProcessingCapabilities};
use serde::{Deserialize, Serialize};

use crate::playback::{
    BackendState, HdrFormat, PlaybackTarget, ProcessingBackends, Support, SupportList,
};

pub use localreel_kernel::media_ops::TargetRejection;

/// Map the kernel capability tri-state to T04's backend state.
pub fn backend_state(state: CapabilityState) -> BackendState {
    match state {
        CapabilityState::Available => BackendState::Available,
        CapabilityState::Missing => BackendState::Missing,
        CapabilityState::Unknown => BackendState::Unknown,
    }
}

fn support_state(support: Support) -> BackendState {
    match support {
        Support::Supported => BackendState::Available,
        Support::Unsupported => BackendState::Missing,
        Support::Unknown => BackendState::Unknown,
    }
}

fn codec_support(codecs: &CodecCapabilities) -> SupportList {
    match codecs.state {
        CapabilityState::Available => SupportList::Supported(codecs.codecs.clone()),
        CapabilityState::Missing => SupportList::Unsupported,
        CapabilityState::Unknown => SupportList::Unknown,
    }
}

/// Verified capabilities of the media processing backend, in the media layer's
/// vocabulary.
///
/// T05 keeps this on `AppState` and maps it with
/// [`MediaBackends::to_processing_backends`] into `decide_playback`; the server
/// builds it from the real [`MediaOps`] at startup; tests build it with
/// [`MediaBackends::from_ffmpeg_capability`] or from a fake kernel provider.
/// Only confirmed capabilities are `Available`; an unread encoder table stays
/// `Unknown` and is never treated as supported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBackends {
    /// Old binary-pair capability (`full`, `probe-only`, `missing`), unchanged.
    pub ffmpeg_capability: FfmpegCapability,
    /// Metadata probing through ffprobe.
    pub probe: BackendState,
    /// Single-frame thumbnails through ffmpeg.
    pub thumbnail: BackendState,
    /// Preview sprite sheets through ffmpeg.
    pub preview: BackendState,
    /// Container rewrite / mux without re-encoding; also the muxer that writes
    /// audio-only and copy-video target outputs.
    pub remux: BackendState,
    /// Confirmed audio target codecs (`aac`, `mp3`), sorted. A confirmed list
    /// is exhaustive: a codec absent from it is `Missing`, not `Unknown`.
    pub audio_encoders: SupportList,
    /// Confirmed video target codecs (`h264`, `hevc`), sorted.
    pub video_encoders: SupportList,
    /// HLS packaging (ffmpeg + `libx264` + `aac`; the command encodes and
    /// segments itself).
    pub hls_packaging: BackendState,
    /// Subtitle burn-in. Confirmed `Missing` for the current adapter.
    pub subtitle_burn_in: BackendState,
    /// Hardware acceleration as an optimisation: an accelerator encoder is
    /// compiled in. Never a substitute for a confirmed CPU target encoder.
    pub hardware_acceleration: BackendState,
    /// HDR-to-SDR tone mapping (`zscale` + `tonemap` filters confirmed). Extra
    /// beyond T04's backend model; checked by target validation.
    pub tone_map_sdr: BackendState,
}

impl MediaBackends {
    /// Describe from the verified kernel capability description.
    pub fn from_capabilities(capabilities: &MediaBackendCapabilities) -> Self {
        Self {
            ffmpeg_capability: capabilities.ffmpeg_capability,
            probe: backend_state(capabilities.probe),
            thumbnail: backend_state(capabilities.thumbnail),
            preview: backend_state(capabilities.preview),
            remux: backend_state(capabilities.remux),
            audio_encoders: codec_support(&capabilities.audio_encoders),
            video_encoders: codec_support(&capabilities.video_encoders),
            hls_packaging: backend_state(capabilities.hls_packaging),
            subtitle_burn_in: backend_state(capabilities.subtitle_burn_in),
            hardware_acceleration: backend_state(capabilities.hardware_acceleration),
            tone_map_sdr: backend_state(capabilities.tone_map_sdr),
        }
    }

    /// Describe from a live [`MediaOps`] adapter (checks the binaries and
    /// reads the cached encoder/filter tables).
    pub fn from_media_ops(ops: &MediaOps) -> Self {
        Self::from_capabilities(&ops.capabilities())
    }

    /// Conservative description from the old binary-pair capability alone.
    ///
    /// Nothing is invented: when the pair is `Full`, only the ffmpeg-backed
    /// basic operations that need no encoder (`probe`, `thumbnail`, `preview`,
    /// `remux`) are `Available`; the encoder lists, HLS packaging, hardware
    /// acceleration and tone mapping are `Unknown` because no encoder/filter
    /// table was read. `ProbeOnly` makes everything but `probe` `Missing`, and
    /// `Missing` makes everything `Missing`. T04 therefore never schedules an
    /// encode from this conservative value.
    pub fn from_ffmpeg_capability(capability: FfmpegCapability) -> Self {
        match capability {
            FfmpegCapability::Full => Self {
                ffmpeg_capability: capability,
                probe: BackendState::Available,
                thumbnail: BackendState::Available,
                preview: BackendState::Available,
                remux: BackendState::Available,
                audio_encoders: SupportList::Unknown,
                video_encoders: SupportList::Unknown,
                hls_packaging: BackendState::Unknown,
                subtitle_burn_in: BackendState::Missing,
                hardware_acceleration: BackendState::Unknown,
                tone_map_sdr: BackendState::Unknown,
            },
            FfmpegCapability::ProbeOnly => Self {
                ffmpeg_capability: capability,
                probe: BackendState::Available,
                thumbnail: BackendState::Missing,
                preview: BackendState::Missing,
                remux: BackendState::Missing,
                audio_encoders: SupportList::Unsupported,
                video_encoders: SupportList::Unsupported,
                hls_packaging: BackendState::Missing,
                subtitle_burn_in: BackendState::Missing,
                hardware_acceleration: BackendState::Missing,
                tone_map_sdr: BackendState::Missing,
            },
            FfmpegCapability::Missing => Self {
                ffmpeg_capability: capability,
                probe: BackendState::Missing,
                thumbnail: BackendState::Missing,
                preview: BackendState::Missing,
                remux: BackendState::Missing,
                audio_encoders: SupportList::Unsupported,
                video_encoders: SupportList::Unsupported,
                hls_packaging: BackendState::Missing,
                subtitle_burn_in: BackendState::Missing,
                hardware_acceleration: BackendState::Missing,
                tone_map_sdr: BackendState::Missing,
            },
        }
    }

    /// The T04 decision input derived from the verified capabilities.
    ///
    /// Mapping: `remux`, `hardware_acceleration`, `subtitle_burn_in` and
    /// `hls_packaging` pass through one-to-one; `audio_encoders` and
    /// `video_encoders` keep their tri-state (confirmed list / `Unsupported` /
    /// `Unknown`). See the module docs for how this confirms and tightens the
    /// F3 assumptions.
    pub fn to_processing_backends(&self) -> ProcessingBackends {
        ProcessingBackends {
            remux: self.remux,
            audio_encoders: self.audio_encoders.clone(),
            video_encoders: self.video_encoders.clone(),
            hardware_acceleration: self.hardware_acceleration,
            subtitle_burn_in: self.subtitle_burn_in,
            hls_packaging: self.hls_packaging,
        }
    }

    /// State of one target video codec family (`h264`, `hevc`, ...) in this
    /// backend: confirmed, confirmed absent from a read table, or unconfirmed.
    pub fn video_codec_state(&self, codec: &str) -> BackendState {
        support_state(self.video_encoders.supports(codec))
    }

    /// State of one target audio codec family (`aac`, `mp3`, ...).
    pub fn audio_codec_state(&self, codec: &str) -> BackendState {
        support_state(self.audio_encoders.supports(codec))
    }

    /// Pre-enqueue check for a T04 target: is this target inside the adapter's
    /// supported matrix and backed by confirmed capabilities?
    ///
    /// Pure and cheap; T05 can call it after `decide_playback` and before
    /// enqueueing a job (`Err` means do not enqueue, report a blocked plan).
    /// The handler repeats the same static rules and encoder resolution before
    /// it creates any output, so a target accepted here that later proves
    /// undeliverable (for example an HDR source without tone-map filters) is
    /// still rejected with no file and a failed job.
    pub fn check_target(&self, target: &PlaybackTarget) -> Result<(), TargetRejection> {
        let spec = target_spec(target)?;
        if self.ffmpeg_capability != FfmpegCapability::Full {
            return Err(TargetRejection::new(
                "backend-missing",
                format!(
                    "ffmpeg/ffprobe are not fully available ({})",
                    self.ffmpeg_capability.as_str()
                ),
            ));
        }
        match self.remux {
            BackendState::Available => {}
            BackendState::Unknown => {
                return Err(TargetRejection::new(
                    "backend-unknown",
                    "the ffmpeg mux/remux path could not be confirmed",
                ));
            }
            BackendState::Missing => {
                return Err(TargetRejection::new(
                    "backend-missing",
                    "ffmpeg is not available",
                ));
            }
        }
        if spec.tone_map_sdr {
            match self.tone_map_sdr {
                BackendState::Available => {}
                BackendState::Unknown => {
                    return Err(TargetRejection::new(
                        "tone-map-unknown",
                        "HDR-to-SDR tone mapping could not be confirmed (filter table unread)",
                    ));
                }
                BackendState::Missing => {
                    return Err(TargetRejection::new(
                        "tone-map-unavailable",
                        "HDR-to-SDR tone mapping requires the ffmpeg zscale and tonemap filters, which are not available",
                    ));
                }
            }
        }
        if let Some(video) = spec.video_codec.as_deref() {
            if video != "copy" {
                match self.video_codec_state(video) {
                    BackendState::Available => {}
                    BackendState::Unknown => {
                        return Err(TargetRejection::new(
                            "video-encoder-unknown",
                            format!(
                                "video target '{video}' could not be confirmed (encoder table unread)"
                            ),
                        ));
                    }
                    BackendState::Missing => {
                        let candidates = video_target_encoders(video)
                            .map(|list| list.join(" or "))
                            .unwrap_or_default();
                        return Err(TargetRejection::new(
                            "video-encoder-missing",
                            format!(
                                "video target '{video}' requires an ffmpeg encoder ({candidates}) that is not available"
                            ),
                        ));
                    }
                }
            }
        }
        if let Some(audio) = spec.audio_codec.as_deref() {
            if audio != "copy" {
                match self.audio_codec_state(audio) {
                    BackendState::Available => {}
                    BackendState::Unknown => {
                        return Err(TargetRejection::new(
                            "audio-encoder-unknown",
                            format!(
                                "audio target '{audio}' could not be confirmed (encoder table unread)"
                            ),
                        ));
                    }
                    BackendState::Missing => {
                        let candidates = localreel_kernel::media_ops::audio_target_encoders(audio)
                            .map(|list| list.join(" or "))
                            .unwrap_or_default();
                        return Err(TargetRejection::new(
                            "audio-encoder-missing",
                            format!(
                                "audio target '{audio}' requires an ffmpeg encoder ({candidates}) that is not available"
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Validate the static shape of a T04 target and map it to the adapter's
/// target spec.
///
/// This is the single source of truth for the supported target matrix,
/// independent of which encoder tables are loaded:
///
/// * container must be `mp4` (`hls` belongs to the `hls_package` job; anything
///   else is rejected);
/// * video is `copy`, `h264`, `hevc`, or `None` for an audio-only output;
/// * audio is `copy`, `aac`, `mp3`, or `None` for a video-only output;
/// * `hdr` is `None` (leave the source format unchanged) or `Some(Sdr)`
///   (tone-map to SDR); any other HDR target is rejected;
/// * video constraints (`video_bitrate_bps`, `max_width`, `max_height`,
///   `max_bit_depth`, tone-map) need a video stream and cannot be applied to
///   `copy`; audio-only targets must not carry them;
/// * limits must be meaningful: bitrate > 0, width/height >= 2 pixels (rounded
///   down to even in the planner), `max_bit_depth >= 8`;
/// * a target with neither video nor audio is rejected.
pub fn target_spec(target: &PlaybackTarget) -> Result<TranscodeTargetSpec, TargetRejection> {
    let container = match target
        .container
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
    {
        Some(container) if container == "mp4" => Some(container),
        Some(container) if container == "hls" => {
            return Err(TargetRejection::new(
                "target-container-unsupported",
                "HLS targets are executed by the hls_package job; the transcode handler only produces mp4",
            ));
        }
        Some(container) => {
            return Err(TargetRejection::new(
                "target-container-unsupported",
                format!(
                    "transcode target container '{container}' is not supported; only mp4 is produced"
                ),
            ));
        }
        None => {
            return Err(TargetRejection::new(
                "target-container-unsupported",
                "target.container is required and must be \"mp4\"",
            ));
        }
    };
    let tone_map_sdr = match target.hdr {
        None => false,
        Some(HdrFormat::Sdr) => true,
        Some(other) => {
            return Err(TargetRejection::new(
                "unsupported-hdr-target",
                format!(
                    "target hdr '{}' is not supported; only tone-map to Sdr (hdr = Some(Sdr)) or leaving the source unchanged (None) is implemented",
                    other.as_str()
                ),
            ));
        }
    };
    let video_codec = match target.video_codec.as_deref() {
        None => None,
        Some(raw) => {
            let token = normalize_target_codec(raw);
            if token == "copy" || video_target_encoders(&token).is_some() {
                Some(token)
            } else {
                return Err(TargetRejection::new(
                    "unsupported-video-target",
                    format!(
                        "unsupported video target codec '{}'; supported targets: h264, hevc (or copy)",
                        raw.trim()
                    ),
                ));
            }
        }
    };
    let audio_codec = match target.audio_codec.as_deref() {
        None => None,
        Some(raw) => {
            let token = normalize_target_codec(raw);
            if token == "copy"
                || localreel_kernel::media_ops::audio_target_encoders(&token).is_some()
            {
                Some(token)
            } else {
                return Err(TargetRejection::new(
                    "unsupported-audio-target",
                    format!(
                        "unsupported audio target codec '{}'; supported targets: aac, mp3 (or copy)",
                        raw.trim()
                    ),
                ));
            }
        }
    };
    if video_codec.is_none() && audio_codec.is_none() {
        return Err(TargetRejection::new(
            "empty-target",
            "target has neither a video nor an audio stream to produce",
        ));
    }
    let has_video_constraints = target.video_bitrate_bps.is_some()
        || target.max_width.is_some()
        || target.max_height.is_some()
        || target.max_bit_depth.is_some()
        || tone_map_sdr;
    if video_codec.is_none() && has_video_constraints {
        return Err(TargetRejection::new(
            "constraints-require-video",
            "target carries video bitrate/resolution/bit-depth/HDR constraints but no video stream",
        ));
    }
    if video_codec.as_deref() == Some("copy") && has_video_constraints {
        return Err(TargetRejection::new(
            "constraints-require-reencode",
            "video copy cannot apply bitrate/resolution/bit-depth/tone-map constraints; choose a video encoder target",
        ));
    }
    if target.video_bitrate_bps == Some(0) {
        return Err(TargetRejection::new(
            "invalid-target",
            "video_bitrate_bps must be greater than 0",
        ));
    }
    if target.max_width.is_some_and(|cap| cap < 2) {
        return Err(TargetRejection::new(
            "invalid-target",
            "max_width must be at least 2 pixels",
        ));
    }
    if target.max_height.is_some_and(|cap| cap < 2) {
        return Err(TargetRejection::new(
            "invalid-target",
            "max_height must be at least 2 pixels",
        ));
    }
    if let Some(depth) = target.max_bit_depth {
        if depth < 8 {
            return Err(TargetRejection::new(
                "invalid-target",
                format!(
                    "max_bit_depth {depth} is not supported; the target path emits at least 8-bit 4:2:0"
                ),
            ));
        }
    }
    Ok(TranscodeTargetSpec {
        container,
        video_codec,
        audio_codec,
        video_bitrate_bps: target.video_bitrate_bps,
        max_width: target.max_width,
        max_height: target.max_height,
        max_bit_depth: target.max_bit_depth,
        tone_map_sdr,
    })
}

fn provider_operation_state(state: BackendState) -> OperationState {
    match state {
        BackendState::Available => OperationState::Available,
        BackendState::Missing => OperationState::Missing,
        BackendState::Unknown => OperationState::Unknown,
    }
}

fn provider_support_state(support: &SupportList) -> OperationState {
    match support {
        SupportList::Supported(values) if values.is_empty() => OperationState::Missing,
        SupportList::Supported(_) => OperationState::Available,
        SupportList::Unsupported => OperationState::Missing,
        SupportList::Unknown => OperationState::Unknown,
    }
}

/// FFmpeg compatibility provider: exposes the verified T08 matrix through the
/// 18c replaceable provider contract without introducing a kernel type there.
impl MediaProcessingProvider for MediaBackends {
    fn provider(&self) -> &'static str {
        localreel_media_processing::PROVIDER_FFMPEG_COMPAT
    }

    fn capabilities(&self) -> ProcessingCapabilities {
        ProcessingCapabilities {
            probe: provider_operation_state(self.probe),
            thumbnail: provider_operation_state(self.thumbnail),
            preview: provider_operation_state(self.preview),
            remux: provider_operation_state(self.remux),
            audio_transcode: provider_support_state(&self.audio_encoders),
            video_transcode: provider_support_state(&self.video_encoders),
            hls_package: provider_operation_state(self.hls_packaging),
            burn_in: provider_operation_state(self.subtitle_burn_in),
            tone_map: provider_operation_state(self.tone_map_sdr),
            hardware_acceleration: provider_operation_state(self.hardware_acceleration),
        }
    }
}
