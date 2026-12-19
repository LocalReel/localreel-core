use std::path::Path;

use localreel_kernel::media_ops::TranscodePreset;
use localreel_kernel::storage::MediaUri;

use crate::model::Media;

/// How a file will be played. Compatibility mirror of the pure crate's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackMode {
    Direct,
    Remux,
    Transcode,
}

impl PlaybackMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PlaybackMode::Direct => "direct",
            PlaybackMode::Remux => "remux",
            PlaybackMode::Transcode => "transcode",
        }
    }

    fn from_pure(mode: localreel_media_playback::PlaybackMode) -> Self {
        match mode {
            localreel_media_playback::PlaybackMode::Direct => PlaybackMode::Direct,
            localreel_media_playback::PlaybackMode::Remux => PlaybackMode::Remux,
            localreel_media_playback::PlaybackMode::Transcode => PlaybackMode::Transcode,
        }
    }
}

/// Compatibility adapter over the one pure policy in `localreel-media-playback`.
pub fn playback_mode(
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
    filename: &str,
) -> PlaybackMode {
    PlaybackMode::from_pure(localreel_media_playback::playback_mode(
        video_codec,
        audio_codec,
        filename,
    ))
}

/// Default preset name used by the playback endpoint and transcode job.
pub const DEFAULT_TRANSCODE_PRESET: &str = "h264_aac";

/// Remux preset: copy the H.264 video stream and the audio stream into MP4.
pub const REMUX_PRESET: &str = "remux_h264";

/// Remux preset with an AAC audio track, for containers whose audio (AC-3,
/// DTS, FLAC, ...) the browser cannot play straight from MP4.
pub const REMUX_PRESET_AAC: &str = "remux_h264_aac";

/// The variant key for one transcode.
///
/// The audio choice is part of the key: two viewers watching the same file in
/// different languages need two different files, and neither may overwrite the
/// other. The default track keeps the historical key so existing caches stay
/// valid.
pub fn transcode_variant_key(preset: &str, audio_stream: Option<usize>) -> String {
    match audio_stream {
        Some(index) => format!("{preset}_a{index}"),
        None => preset.to_string(),
    }
}

/// True when the media URI is an HTTP(S) `.m3u8` playlist.
pub fn is_hls(media: &Media) -> bool {
    if !media.uri.to_ascii_lowercase().starts_with("http") {
        return false;
    }
    let without_query = media.uri.split('?').next().unwrap_or(&media.uri);
    without_query.to_ascii_lowercase().ends_with(".m3u8")
}

fn extension(media: &Media) -> Option<String> {
    match MediaUri::parse(&media.uri) {
        Ok(MediaUri::Local(path)) => extension_of(&path),
        Ok(MediaUri::Http(url)) => extension_of(Path::new(url.split('?').next().unwrap_or(&url))),
        _ => None,
    }
}

fn video_is_h264(media: &Media) -> bool {
    matches!(
        media
            .video_codec
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "h264" | "avc" | "avc1"
    )
}

fn audio_is_browser_safe(media: &Media) -> bool {
    matches!(
        media
            .audio_codec
            .as_deref()
            .unwrap_or("none")
            .to_ascii_lowercase()
            .as_str(),
        "aac" | "mp3" | "none"
    )
}

/// Containers that are not playable as-is but whose H.264 stream can be
/// rewritten into MP4 without re-encoding.
fn remux_container(extension: Option<&str>) -> bool {
    matches!(
        extension,
        Some("mkv") | Some("mov") | Some("ts") | Some("m2ts") | Some("flv") | Some("avi")
    )
}

/// Preset to use when direct play is not possible.
///
/// * H.264 in a non-MP4 container → copy the video stream (and the audio when
///   the browser can take it), which takes seconds instead of minutes.
/// * anything else → a full H.264/AAC re-encode.
pub fn preferred_preset(media: &Media) -> &'static str {
    let extension = extension(media);
    if remux_container(extension.as_deref()) && video_is_h264(media) {
        return if audio_is_browser_safe(media) {
            REMUX_PRESET
        } else {
            REMUX_PRESET_AAC
        };
    }
    DEFAULT_TRANSCODE_PRESET
}

/// Resolve a preset name to the typed preset the transcode job executes.
pub fn preset_by_name(name: &str) -> Option<TranscodePreset> {
    let preset = match name {
        DEFAULT_TRANSCODE_PRESET => TranscodePreset::default(),
        REMUX_PRESET => TranscodePreset {
            name: REMUX_PRESET.to_string(),
            video_codec: "copy".to_string(),
            audio_codec: "copy".to_string(),
            crf: 0,
            speed: "ultrafast".to_string(),
            audio_bitrate: "160k".to_string(),
        },
        REMUX_PRESET_AAC => TranscodePreset {
            name: REMUX_PRESET_AAC.to_string(),
            video_codec: "copy".to_string(),
            audio_codec: "aac".to_string(),
            crf: 0,
            speed: "ultrafast".to_string(),
            audio_bitrate: "160k".to_string(),
        },
        _ => return None,
    };
    Some(preset)
}

/// Whether the browser can play the file directly without a transcode.
///
/// This is deliberately conservative: unknown or missing codec metadata means
/// "transcode", not "hope the browser handles it".
pub fn direct_play_supported(media: &Media) -> bool {
    let extension = extension(media);
    let video = media
        .video_codec
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let audio = media
        .audio_codec
        .as_deref()
        .unwrap_or("none")
        .to_ascii_lowercase();

    match extension.as_deref() {
        Some("mp4") | Some("m4v") => {
            matches!(video.as_str(), "h264" | "avc" | "avc1")
                && matches!(audio.as_str(), "aac" | "mp3" | "none")
        }
        Some("webm") => {
            matches!(video.as_str(), "vp8" | "vp9")
                && matches!(audio.as_str(), "opus" | "vorbis" | "none")
        }
        _ => false,
    }
}

fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(uri: &str, video: Option<&str>, audio: Option<&str>) -> Media {
        Media {
            id: 1,
            uid: "u".into(),
            source_id: 1,
            uri: uri.into(),
            canonical_path: uri.into(),
            filename: "f".into(),
            title: None,
            duration: Some(10.0),
            width: Some(1280),
            height: Some(720),
            file_size: 1,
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

    #[test]
    fn mp4_h264_aac_is_direct() {
        assert!(direct_play_supported(&media(
            "file:///D:/a.mp4",
            Some("h264"),
            Some("aac")
        )));
    }

    #[test]
    fn mkv_and_unknown_codecs_are_not_direct() {
        assert!(!direct_play_supported(&media(
            "file:///D:/a.mkv",
            Some("h264"),
            Some("aac")
        )));
        assert!(!direct_play_supported(&media(
            "file:///D:/a.mp4",
            Some("hevc"),
            Some("aac")
        )));
        assert!(!direct_play_supported(&media(
            "file:///D:/a.mp4",
            None,
            None
        )));
    }

    #[test]
    fn hls_is_passthrough() {
        assert!(is_hls(&media(
            "https://example.com/live/index.m3u8?token=x",
            None,
            None
        )));
        assert!(!is_hls(&media("file:///D:/a.m3u8", None, None)));
    }

    #[test]
    fn mkv_h264_aac_is_remuxed() {
        assert_eq!(
            preferred_preset(&media("file:///D:/a.mkv", Some("h264"), Some("aac"))),
            REMUX_PRESET
        );
        assert_eq!(
            preferred_preset(&media("file:///D:/a.flv", Some("avc1"), Some("mp3"))),
            REMUX_PRESET
        );
    }

    #[test]
    fn remux_transcodes_only_the_audio_when_needed() {
        assert_eq!(
            preferred_preset(&media("file:///D:/a.mkv", Some("h264"), Some("ac3"))),
            REMUX_PRESET_AAC
        );
        assert_eq!(
            preferred_preset(&media("file:///D:/a.mkv", Some("h264"), Some("dts"))),
            REMUX_PRESET_AAC
        );
    }

    #[test]
    fn non_h264_or_unknown_needs_a_full_reencode() {
        assert_eq!(
            preferred_preset(&media("file:///D:/a.mkv", Some("hevc"), Some("aac"))),
            DEFAULT_TRANSCODE_PRESET
        );
        assert_eq!(
            preferred_preset(&media("file:///D:/a.flv", Some("rv40"), Some("aac"))),
            DEFAULT_TRANSCODE_PRESET
        );
        assert_eq!(
            preferred_preset(&media("file:///D:/a.mkv", None, None)),
            DEFAULT_TRANSCODE_PRESET
        );
    }

    #[test]
    fn presets_are_typed_and_reject_unknown_names() {
        let copy = preset_by_name(REMUX_PRESET).unwrap();
        assert_eq!(copy.video_codec, "copy");
        assert_eq!(copy.audio_codec, "copy");

        let copy_audio = preset_by_name(REMUX_PRESET_AAC).unwrap();
        assert_eq!(copy_audio.video_codec, "copy");
        assert_eq!(copy_audio.audio_codec, "aac");

        assert!(preset_by_name(DEFAULT_TRANSCODE_PRESET).is_some());
        assert!(preset_by_name("nope").is_none());
    }
    #[test]
    fn playback_mode_matches_the_api_policy() {
        assert_eq!(
            playback_mode(Some("h264"), Some("aac"), "a.mp4"),
            PlaybackMode::Direct
        );
        assert_eq!(
            playback_mode(Some("h264"), Some("mp3"), "a.mp4"),
            PlaybackMode::Direct
        );
        assert_eq!(
            playback_mode(Some("h264"), Some("aac"), "a.mkv"),
            PlaybackMode::Remux
        );
        assert_eq!(
            playback_mode(Some("h264"), Some("flac"), "a.mkv"),
            PlaybackMode::Transcode
        );
        assert_eq!(
            playback_mode(Some("hevc"), Some("aac"), "a.mkv"),
            PlaybackMode::Transcode
        );
        assert_eq!(playback_mode(None, None, "a.mkv"), PlaybackMode::Transcode);
    }
}

// >>> T04/04a pure decision layer begin
//
// Everything between the two `T04/04a pure decision layer` markers is pure:
// no file, process, clock, network, environment or job access, and no row
// type from the model module. The old helpers above are untouched; this
// layer is additive and only computes a plan from explicit facts.

use serde::{Deserialize, Serialize};

/// Stable default ceiling used when a measured bandwidth is turned into a
/// video bitrate cap: 70% of the measured bandwidth.
const BANDWIDTH_UTILIZATION_PERCENT: u64 = 70;

/// Video bitrate ceiling used when the user asks to save data.
const SAVE_DATA_MAX_VIDEO_BITRATE_BPS: u64 = 1_500_000;

/// Preferred target codecs for a video re-encode, before falling back to the
/// client's declaration order. Kept small and fixed so decisions are stable.
const VIDEO_TARGET_PREFERENCE: [&str; 5] = ["h264", "vp9", "vp8", "hevc", "av1"];

/// Preferred target codecs for an audio re-encode.
const AUDIO_TARGET_PREFERENCE: [&str; 4] = ["aac", "mp3", "opus", "vorbis"];

/// Sentinel used in [`PlaybackTarget`] for a stream that is copied as-is.
pub const STREAM_COPY: &str = "copy";

/// Tri-state support declaration. `Unknown` means the client did not declare
/// this dimension and must not be read as `Unsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

/// Declared support for a value dimension (containers, codecs, HDR formats).
///
/// * `Supported(values)` is an exhaustive declaration in client preference
///   order: a value not in the list is `Unsupported`.
/// * `Unsupported` declares that none of the values are supported.
/// * `Unknown` means nothing was declared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", content = "values", rename_all = "snake_case")]
pub enum SupportList {
    Supported(Vec<String>),
    Unsupported,
    #[default]
    Unknown,
}

impl SupportList {
    /// The tri-state state of the whole dimension.
    pub fn state(&self) -> Support {
        match self {
            SupportList::Supported(_) => Support::Supported,
            SupportList::Unsupported => Support::Unsupported,
            SupportList::Unknown => Support::Unknown,
        }
    }

    /// Support for one value, normalized before comparison.
    pub fn supports(&self, value: &str) -> Support {
        match self {
            SupportList::Supported(values) => {
                let needle = normalize_token(value);
                if values
                    .iter()
                    .any(|declared| normalize_token(declared) == needle)
                {
                    Support::Supported
                } else {
                    Support::Unsupported
                }
            }
            SupportList::Unsupported => Support::Unsupported,
            SupportList::Unknown => Support::Unknown,
        }
    }

    /// The declared values in client order, when the dimension is declared.
    pub fn supported_values(&self) -> Option<&[String]> {
        match self {
            SupportList::Supported(values) => Some(values),
            _ => None,
        }
    }
}

/// A numeric client limit. `Known(value)` is a hard ceiling, `Unlimited`
/// declares no ceiling, and `Unknown` means the client did not declare one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum DeclaredLimit<T> {
    Known(T),
    Unlimited,
    #[default]
    Unknown,
}

impl<T: Copy> DeclaredLimit<T> {
    /// The declared value, when there is one.
    pub fn known(&self) -> Option<T> {
        match self {
            DeclaredLimit::Known(value) => Some(*value),
            _ => None,
        }
    }

    /// True when the limit was not declared.
    pub fn is_unknown(&self) -> bool {
        matches!(self, DeclaredLimit::Unknown)
    }

    /// True when the client declared no ceiling.
    pub fn is_unlimited(&self) -> bool {
        matches!(self, DeclaredLimit::Unlimited)
    }
}

/// Availability of one processing backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    /// Confirmed usable; the only state that may be scheduled.
    Available,
    /// Confirmed absent.
    Missing,
    /// Not confirmed either way.
    #[default]
    Unknown,
}

/// HDR format of the media or of a processing target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HdrFormat {
    Sdr,
    Hdr10,
    Hlg,
    DolbyVision,
    #[default]
    Unknown,
}

impl HdrFormat {
    /// Stable serialized name; shared with HDR capability declarations.
    pub fn as_str(self) -> &'static str {
        match self {
            HdrFormat::Sdr => "sdr",
            HdrFormat::Hdr10 => "hdr10",
            HdrFormat::Hlg => "hlg",
            HdrFormat::DolbyVision => "dolby_vision",
            HdrFormat::Unknown => "unknown",
        }
    }

    /// True when the format is a known non-SDR HDR format.
    pub fn is_hdr(self) -> bool {
        matches!(
            self,
            HdrFormat::Hdr10 | HdrFormat::Hlg | HdrFormat::DolbyVision
        )
    }
}

/// Where a subtitle track currently lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleSource {
    /// Inside the media container.
    #[default]
    Embedded,
    /// A file next to the media.
    Sidecar,
}

/// How a selected subtitle track is delivered to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleDelivery {
    #[default]
    None,
    /// The track already inside the container.
    Embedded,
    /// A sidecar file next to the media.
    Sidecar,
    /// Burned into re-encoded video.
    BurnIn,
}

/// User subtitle preference: disabled, preferred (best effort) or required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SubtitlePreference {
    /// Whether subtitle delivery is requested at all.
    pub enabled: bool,
    /// Whether a matching subtitle is required rather than best effort.
    pub required: bool,
    /// Preferred languages; empty means "any".
    pub languages: Vec<String>,
}

impl SubtitlePreference {
    /// Subtitles are not requested; only track-level required/forced tracks are
    /// still honored.
    pub fn off() -> Self {
        Self {
            enabled: false,
            required: false,
            languages: Vec::new(),
        }
    }

    /// Deliver a matching subtitle when possible.
    pub fn preferred(languages: &[&str]) -> Self {
        Self {
            enabled: true,
            required: false,
            languages: languages.iter().map(|lang| (*lang).to_string()).collect(),
        }
    }

    /// A matching subtitle is required.
    pub fn required(languages: &[&str]) -> Self {
        Self {
            enabled: true,
            required: true,
            languages: languages.iter().map(|lang| (*lang).to_string()).collect(),
        }
    }
}

/// Which delivery the user asked preparation for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPreference {
    /// Play the original when possible.
    #[default]
    Auto,
    /// Package into HLS before playback (mirrors the old `format=hls` query).
    HlsPackage,
}

/// How much quality reduction the user accepts before the plan is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DegradeAcceptance {
    /// Never reduce bitrate, resolution, bit depth or HDR.
    Never,
    /// Allow quality reductions, but keep video.
    #[default]
    QualityOnly,
    /// Also allow dropping video and delivering audio only.
    AllowAudioOnly,
}

/// One audio track declared by the media facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AudioTrackFacts {
    /// Container stream index; also the selector for
    /// [`PlaybackPreferences::requested_audio_track`].
    pub stream_index: usize,
    pub codec: Option<String>,
    pub channels: Option<u16>,
    pub is_default: bool,
    pub is_forced: bool,
    pub language: Option<String>,
    pub title: Option<String>,
}

/// One subtitle track declared by the media facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SubtitleTrackFacts {
    /// Container stream index (or sidecar ordinal).
    pub stream_index: usize,
    /// `srt`, `ass`, `pgs`, `webvtt`, ...
    pub format: Option<String>,
    pub source: SubtitleSource,
    pub is_default: bool,
    pub is_forced: bool,
    /// Content-required subtitles (for example a forced track) are always
    /// delivered when possible.
    pub is_required: bool,
    /// Preferred over other tracks of the same language.
    pub is_preferred: bool,
    pub language: Option<String>,
}

/// Plain media facts. Every field is optional or explicitly unknown; nothing
/// here is a row type or a database handle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MediaFacts {
    /// Container/extension hint (`mp4`, `mkv`, `webm`, ...). Derived from the
    /// filename when absent.
    pub container: Option<String>,
    /// Filename or URL used to derive the container when `container` is `None`.
    pub filename: Option<String>,
    /// True when the source is an HTTP(S) `.m3u8` playlist.
    pub is_hls: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_depth: Option<u8>,
    pub hdr: HdrFormat,
    /// Pixel format and codec level/profile; informational for future
    /// negotiation, not part of the 04a decisions.
    pub pixel_format: Option<String>,
    pub profile: Option<String>,
    pub video_bitrate_bps: Option<u64>,
    pub total_bitrate_bps: Option<u64>,
    pub duration_secs: Option<f64>,
    pub file_size_bytes: Option<u64>,
    pub audio_tracks: Vec<AudioTrackFacts>,
    pub subtitle_tracks: Vec<SubtitleTrackFacts>,
}

/// What the client says it can really play. Each dimension is tri-state so an
/// undeclared capability is never mistaken for an unsupported one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ClientPlaybackCapabilities {
    pub containers: SupportList,
    pub video_codecs: SupportList,
    pub audio_codecs: SupportList,
    /// Supported non-SDR HDR formats; SDR is always implicitly supported.
    pub hdr: SupportList,
    pub max_width: DeclaredLimit<u32>,
    pub max_height: DeclaredLimit<u32>,
    pub max_bit_depth: DeclaredLimit<u8>,
    pub max_bitrate_bps: DeclaredLimit<u64>,
    /// Client can display subtitles embedded in the container.
    pub embedded_subtitles: Support,
    /// Client can display sidecar subtitle files.
    pub sidecar_subtitles: Support,
    /// Client can play HLS directly.
    pub hls: Support,
}

/// Processing backends the host confirmed available (or confirmed missing, or
/// never probed). Only `Available` may be scheduled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProcessingBackends {
    /// Container rewrite without re-encoding streams (a remux/mux).
    pub remux: BackendState,
    /// Confirmed audio encoders (for example `aac`, `mp3`).
    pub audio_encoders: SupportList,
    /// Confirmed video encoders by target codec (for example `h264`, `hevc`).
    pub video_encoders: SupportList,
    /// Hardware acceleration availability; only an optimisation hint for
    /// re-encodes and never a substitute for a confirmed encoder.
    pub hardware_acceleration: BackendState,
    /// Confirmed ability to burn subtitles into re-encoded video.
    pub subtitle_burn_in: BackendState,
    /// Confirmed HLS packaging backend (re-encodes to H.264/AAC segments).
    pub hls_packaging: BackendState,
}

/// Measured network conditions. `None` bandwidth is unknown, not zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetworkConditions {
    pub bandwidth_bps: Option<u64>,
}

/// User preferences and limits. Every field is plain data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackPreferences {
    pub allow_direct: bool,
    pub allow_remux: bool,
    pub allow_audio_transcode: bool,
    pub allow_video_transcode: bool,
    /// Authorizes trying the original when client capability is unknown.
    pub allow_try_original_on_unknown: bool,
    /// Whether a required subtitle may be burned into re-encoded video.
    pub allow_burn_in: bool,
    pub degrade_acceptance: DegradeAcceptance,
    /// Prefer smaller video bitrate; applied even when bandwidth is unknown.
    pub save_data: bool,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_video_bitrate_bps: Option<u64>,
    /// Audio languages in preference order (`zh`, `en`, ...).
    pub preferred_audio_languages: Vec<String>,
    /// Explicit audio stream index to play; a non-default stream requires
    /// processing because a `<video>` element cannot switch embedded tracks.
    pub requested_audio_track: Option<usize>,
    pub subtitle: SubtitlePreference,
    pub delivery: DeliveryPreference,
}

impl Default for PlaybackPreferences {
    fn default() -> Self {
        Self {
            allow_direct: true,
            allow_remux: true,
            allow_audio_transcode: true,
            allow_video_transcode: true,
            allow_try_original_on_unknown: false,
            allow_burn_in: true,
            degrade_acceptance: DegradeAcceptance::QualityOnly,
            save_data: false,
            max_width: None,
            max_height: None,
            max_video_bitrate_bps: None,
            preferred_audio_languages: Vec::new(),
            requested_audio_track: None,
            subtitle: SubtitlePreference::off(),
            delivery: DeliveryPreference::Auto,
        }
    }
}

/// Caller-supplied environment facts. The decision only says whether a job may
/// be dispatched; it never starts one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackEnvironment {
    /// Whether this caller is allowed to start processing jobs at all.
    pub processing_allowed: bool,
    /// Explicit concurrency cap; `Some(0)` means none may run.
    pub max_concurrent_jobs: Option<u32>,
    /// Jobs already active for this media item.
    pub active_jobs_for_media: u32,
    /// True when the exact target output is already cached; no new job needed.
    pub prepared_variant: bool,
    /// True when a job for the exact target is already queued/running; no
    /// duplicate job may be dispatched.
    pub pending_job_for_target: bool,
}

impl Default for PlaybackEnvironment {
    fn default() -> Self {
        Self {
            processing_allowed: true,
            max_concurrent_jobs: None,
            active_jobs_for_media: 0,
            prepared_variant: false,
            pending_job_for_target: false,
        }
    }
}

/// Complete input to [`decide_playback`]: facts, declarations, backends,
/// network, preferences and environment, all separate and explicit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PlaybackDecisionInput {
    pub media: MediaFacts,
    pub client: ClientPlaybackCapabilities,
    pub backends: ProcessingBackends,
    pub network: NetworkConditions,
    pub preferences: PlaybackPreferences,
    pub environment: PlaybackEnvironment,
}

/// Stable reason codes, emitted sorted and deduplicated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    // Status and positive outcomes.
    HlsPassthrough,
    DirectCompatible,
    TryOriginalAuthorized,
    TryOriginalRequiresAuthorization,
    ProbeRequired,
    PreparedVariantReused,
    PendingJobReused,
    // Client capability unsupported / unknown.
    ContainerUnsupportedByClient,
    VideoCodecUnsupportedByClient,
    AudioCodecUnsupportedByClient,
    HlsUnsupportedByClient,
    NoSupportedTargetContainer,
    ClientContainerUnknown,
    ClientVideoCodecUnknown,
    ClientAudioCodecUnknown,
    ClientHdrUnknown,
    ClientResolutionLimitUnknown,
    ClientBitDepthLimitUnknown,
    ClientBitrateLimitUnknown,
    ClientSubtitleSupportUnknown,
    ClientHlsUnknown,
    // Unknowns about media facts (conservative path or informational).
    MediaContainerUnknown,
    MediaVideoCodecUnknown,
    MediaAudioCodecUnknown,
    MediaHdrUnknown,
    MediaResolutionUnknown,
    MediaBitDepthUnknown,
    MediaBitrateUnknown,
    // Audio selection.
    AudioTrackSwitchRequiresProcessing,
    AudioLanguagePreferenceApplied,
    AudioLanguagePreferenceUnmatched,
    RequestedAudioTrackMissing,
    RequestedAudioTrackUnverified,
    AudioOnlyDegrade,
    // Subtitles.
    SubtitleNativeDelivery,
    SubtitleMuxIntoContainerRequired,
    SubtitleBurnInRequired,
    SubtitleBurnInDisallowedByUser,
    SubtitleOptionalSkipped,
    SubtitlePreferenceUnmatched,
    SubtitleRequiredUnavailable,
    SubtitleDeliveryUnavailable,
    // Processing rationale.
    RemuxRequiredForContainer,
    AudioTranscodeRequired,
    VideoTranscodeRequired,
    HlsPackagingRequired,
    // Degrade constraints.
    BitrateCapFromBandwidth,
    BitrateCapFromSaveData,
    BitrateCapFromUserLimit,
    BitrateCapFromClientLimit,
    ResolutionCapFromClientLimit,
    ResolutionCapFromUserLimit,
    BitDepthCapFromClientLimit,
    HdrToneMappedToSdr,
    DegradeDisallowedByUser,
    // Backends.
    RemuxBackendMissing,
    RemuxBackendUnknown,
    AudioEncoderMissing,
    AudioEncoderUnknown,
    VideoEncoderMissing,
    VideoEncoderUnknown,
    SubtitleBurnInBackendMissing,
    SubtitleBurnInBackendUnknown,
    HlsPackagingBackendMissing,
    HlsPackagingBackendUnknown,
    // User action gates.
    DirectDisallowedByUser,
    RemuxDisallowedByUser,
    AudioTranscodeDisallowedByUser,
    VideoTranscodeDisallowedByUser,
    // Environment.
    ProcessingDisallowedByEnvironment,
    ProcessingConcurrencyLimitReached,
}

impl ReasonCode {
    /// Stable snake_case name, identical to the serialized form.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasonCode::HlsPassthrough => "hls_passthrough",
            ReasonCode::DirectCompatible => "direct_compatible",
            ReasonCode::TryOriginalAuthorized => "try_original_authorized",
            ReasonCode::TryOriginalRequiresAuthorization => "try_original_requires_authorization",
            ReasonCode::ProbeRequired => "probe_required",
            ReasonCode::PreparedVariantReused => "prepared_variant_reused",
            ReasonCode::PendingJobReused => "pending_job_reused",
            ReasonCode::ContainerUnsupportedByClient => "container_unsupported_by_client",
            ReasonCode::VideoCodecUnsupportedByClient => "video_codec_unsupported_by_client",
            ReasonCode::AudioCodecUnsupportedByClient => "audio_codec_unsupported_by_client",
            ReasonCode::HlsUnsupportedByClient => "hls_unsupported_by_client",
            ReasonCode::NoSupportedTargetContainer => "no_supported_target_container",
            ReasonCode::ClientContainerUnknown => "client_container_unknown",
            ReasonCode::ClientVideoCodecUnknown => "client_video_codec_unknown",
            ReasonCode::ClientAudioCodecUnknown => "client_audio_codec_unknown",
            ReasonCode::ClientHdrUnknown => "client_hdr_unknown",
            ReasonCode::ClientResolutionLimitUnknown => "client_resolution_limit_unknown",
            ReasonCode::ClientBitDepthLimitUnknown => "client_bit_depth_limit_unknown",
            ReasonCode::ClientBitrateLimitUnknown => "client_bitrate_limit_unknown",
            ReasonCode::ClientSubtitleSupportUnknown => "client_subtitle_support_unknown",
            ReasonCode::ClientHlsUnknown => "client_hls_unknown",
            ReasonCode::MediaContainerUnknown => "media_container_unknown",
            ReasonCode::MediaVideoCodecUnknown => "media_video_codec_unknown",
            ReasonCode::MediaAudioCodecUnknown => "media_audio_codec_unknown",
            ReasonCode::MediaHdrUnknown => "media_hdr_unknown",
            ReasonCode::MediaResolutionUnknown => "media_resolution_unknown",
            ReasonCode::MediaBitDepthUnknown => "media_bit_depth_unknown",
            ReasonCode::MediaBitrateUnknown => "media_bitrate_unknown",
            ReasonCode::AudioTrackSwitchRequiresProcessing => {
                "audio_track_switch_requires_processing"
            }
            ReasonCode::AudioLanguagePreferenceApplied => "audio_language_preference_applied",
            ReasonCode::AudioLanguagePreferenceUnmatched => "audio_language_preference_unmatched",
            ReasonCode::RequestedAudioTrackMissing => "requested_audio_track_missing",
            ReasonCode::RequestedAudioTrackUnverified => "requested_audio_track_unverified",
            ReasonCode::AudioOnlyDegrade => "audio_only_degrade",
            ReasonCode::SubtitleNativeDelivery => "subtitle_native_delivery",
            ReasonCode::SubtitleMuxIntoContainerRequired => "subtitle_mux_into_container_required",
            ReasonCode::SubtitleBurnInRequired => "subtitle_burn_in_required",
            ReasonCode::SubtitleBurnInDisallowedByUser => "subtitle_burn_in_disallowed_by_user",
            ReasonCode::SubtitleOptionalSkipped => "subtitle_optional_skipped",
            ReasonCode::SubtitlePreferenceUnmatched => "subtitle_preference_unmatched",
            ReasonCode::SubtitleRequiredUnavailable => "subtitle_required_unavailable",
            ReasonCode::SubtitleDeliveryUnavailable => "subtitle_delivery_unavailable",
            ReasonCode::RemuxRequiredForContainer => "remux_required_for_container",
            ReasonCode::AudioTranscodeRequired => "audio_transcode_required",
            ReasonCode::VideoTranscodeRequired => "video_transcode_required",
            ReasonCode::HlsPackagingRequired => "hls_packaging_required",
            ReasonCode::BitrateCapFromBandwidth => "bitrate_cap_from_bandwidth",
            ReasonCode::BitrateCapFromSaveData => "bitrate_cap_from_save_data",
            ReasonCode::BitrateCapFromUserLimit => "bitrate_cap_from_user_limit",
            ReasonCode::BitrateCapFromClientLimit => "bitrate_cap_from_client_limit",
            ReasonCode::ResolutionCapFromClientLimit => "resolution_cap_from_client_limit",
            ReasonCode::ResolutionCapFromUserLimit => "resolution_cap_from_user_limit",
            ReasonCode::BitDepthCapFromClientLimit => "bit_depth_cap_from_client_limit",
            ReasonCode::HdrToneMappedToSdr => "hdr_tone_mapped_to_sdr",
            ReasonCode::DegradeDisallowedByUser => "degrade_disallowed_by_user",
            ReasonCode::RemuxBackendMissing => "remux_backend_missing",
            ReasonCode::RemuxBackendUnknown => "remux_backend_unknown",
            ReasonCode::AudioEncoderMissing => "audio_encoder_missing",
            ReasonCode::AudioEncoderUnknown => "audio_encoder_unknown",
            ReasonCode::VideoEncoderMissing => "video_encoder_missing",
            ReasonCode::VideoEncoderUnknown => "video_encoder_unknown",
            ReasonCode::SubtitleBurnInBackendMissing => "subtitle_burn_in_backend_missing",
            ReasonCode::SubtitleBurnInBackendUnknown => "subtitle_burn_in_backend_unknown",
            ReasonCode::HlsPackagingBackendMissing => "hls_packaging_backend_missing",
            ReasonCode::HlsPackagingBackendUnknown => "hls_packaging_backend_unknown",
            ReasonCode::DirectDisallowedByUser => "direct_disallowed_by_user",
            ReasonCode::RemuxDisallowedByUser => "remux_disallowed_by_user",
            ReasonCode::AudioTranscodeDisallowedByUser => "audio_transcode_disallowed_by_user",
            ReasonCode::VideoTranscodeDisallowedByUser => "video_transcode_disallowed_by_user",
            ReasonCode::ProcessingDisallowedByEnvironment => "processing_disallowed_by_environment",
            ReasonCode::ProcessingConcurrencyLimitReached => "processing_concurrency_limit_reached",
        }
    }
}

/// True for reasons that record a user prohibition. They may explain why a
/// plan is not executable, but an executable plan must never rely on or report
/// a prohibited action.
fn is_user_prohibition(reason: ReasonCode) -> bool {
    matches!(
        reason,
        ReasonCode::DirectDisallowedByUser
            | ReasonCode::RemuxDisallowedByUser
            | ReasonCode::AudioTranscodeDisallowedByUser
            | ReasonCode::VideoTranscodeDisallowedByUser
            | ReasonCode::DegradeDisallowedByUser
            | ReasonCode::SubtitleBurnInDisallowedByUser
    )
}

/// Dimensions whose state is unknown and that were relevant to the decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownDimension {
    MediaContainer,
    MediaVideoCodec,
    MediaAudioCodec,
    MediaHdr,
    MediaResolution,
    MediaBitDepth,
    MediaBitrate,
    ClientContainer,
    ClientVideoCodec,
    ClientAudioCodec,
    ClientHdr,
    ClientResolutionLimit,
    ClientBitDepthLimit,
    ClientBitrateLimit,
    ClientSubtitleDisplay,
    ClientHls,
    BackendRemux,
    BackendAudioEncoders,
    BackendVideoEncoders,
    BackendSubtitleBurnIn,
    BackendHlsPackaging,
}

impl UnknownDimension {
    /// Stable snake_case name, identical to the serialized form.
    pub fn as_str(self) -> &'static str {
        match self {
            UnknownDimension::MediaContainer => "media_container",
            UnknownDimension::MediaVideoCodec => "media_video_codec",
            UnknownDimension::MediaAudioCodec => "media_audio_codec",
            UnknownDimension::MediaHdr => "media_hdr",
            UnknownDimension::MediaResolution => "media_resolution",
            UnknownDimension::MediaBitDepth => "media_bit_depth",
            UnknownDimension::MediaBitrate => "media_bitrate",
            UnknownDimension::ClientContainer => "client_container",
            UnknownDimension::ClientVideoCodec => "client_video_codec",
            UnknownDimension::ClientAudioCodec => "client_audio_codec",
            UnknownDimension::ClientHdr => "client_hdr",
            UnknownDimension::ClientResolutionLimit => "client_resolution_limit",
            UnknownDimension::ClientBitDepthLimit => "client_bit_depth_limit",
            UnknownDimension::ClientBitrateLimit => "client_bitrate_limit",
            UnknownDimension::ClientSubtitleDisplay => "client_subtitle_display",
            UnknownDimension::ClientHls => "client_hls",
            UnknownDimension::BackendRemux => "backend_remux",
            UnknownDimension::BackendAudioEncoders => "backend_audio_encoders",
            UnknownDimension::BackendVideoEncoders => "backend_video_encoders",
            UnknownDimension::BackendSubtitleBurnIn => "backend_subtitle_burn_in",
            UnknownDimension::BackendHlsPackaging => "backend_hls_packaging",
        }
    }

    /// The reason code paired with this unknown dimension.
    pub fn reason_code(self) -> ReasonCode {
        match self {
            UnknownDimension::MediaContainer => ReasonCode::MediaContainerUnknown,
            UnknownDimension::MediaVideoCodec => ReasonCode::MediaVideoCodecUnknown,
            UnknownDimension::MediaAudioCodec => ReasonCode::MediaAudioCodecUnknown,
            UnknownDimension::MediaHdr => ReasonCode::MediaHdrUnknown,
            UnknownDimension::MediaResolution => ReasonCode::MediaResolutionUnknown,
            UnknownDimension::MediaBitDepth => ReasonCode::MediaBitDepthUnknown,
            UnknownDimension::MediaBitrate => ReasonCode::MediaBitrateUnknown,
            UnknownDimension::ClientContainer => ReasonCode::ClientContainerUnknown,
            UnknownDimension::ClientVideoCodec => ReasonCode::ClientVideoCodecUnknown,
            UnknownDimension::ClientAudioCodec => ReasonCode::ClientAudioCodecUnknown,
            UnknownDimension::ClientHdr => ReasonCode::ClientHdrUnknown,
            UnknownDimension::ClientResolutionLimit => ReasonCode::ClientResolutionLimitUnknown,
            UnknownDimension::ClientBitDepthLimit => ReasonCode::ClientBitDepthLimitUnknown,
            UnknownDimension::ClientBitrateLimit => ReasonCode::ClientBitrateLimitUnknown,
            UnknownDimension::ClientSubtitleDisplay => ReasonCode::ClientSubtitleSupportUnknown,
            UnknownDimension::ClientHls => ReasonCode::ClientHlsUnknown,
            UnknownDimension::BackendRemux => ReasonCode::RemuxBackendUnknown,
            UnknownDimension::BackendAudioEncoders => ReasonCode::AudioEncoderUnknown,
            UnknownDimension::BackendVideoEncoders => ReasonCode::VideoEncoderUnknown,
            UnknownDimension::BackendSubtitleBurnIn => ReasonCode::SubtitleBurnInBackendUnknown,
            UnknownDimension::BackendHlsPackaging => ReasonCode::HlsPackagingBackendUnknown,
        }
    }
}

/// Explicit quality reduction attached to a [`PlaybackAction::Degrade`] plan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum DegradeConstraint {
    MaxVideoBitrate {
        max_bps: u64,
    },
    MaxResolution {
        max_width: Option<u32>,
        max_height: Option<u32>,
    },
    MaxBitDepth {
        max_bit_depth: u8,
    },
    ToneMapToSdr,
    AudioOnly,
}

/// Outcome status. Only `Executable` means a plan may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    /// A confirmed, schedulable plan exists.
    Executable,
    /// The original may be tried only after the user authorizes it because a
    /// needed client capability is unknown.
    NeedsAuthorization,
    /// More information is needed (media probe or client/backend capability
    /// confirmation) before any plan can be confirmed.
    NeedsProbe,
    /// No allowed or schedulable plan exists.
    Blocked,
}

/// The primary action of a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackAction {
    /// Play the original without processing.
    Direct,
    /// Rewrite the container and copy streams.
    Remux,
    /// Copy video and transcode only the audio.
    AudioTranscodeOnly,
    /// Re-encode video (and copy or re-encode audio).
    VideoTranscode,
    /// Re-encode with explicit quality constraints (bitrate, resolution, bit
    /// depth, HDR tone mapping or audio-only fallback).
    Degrade,
}

/// Mapping onto an existing legacy transcode preset, when the target fits one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LegacyPreset {
    #[serde(rename = "h264_aac")]
    H264Aac,
    #[serde(rename = "remux_h264")]
    RemuxH264,
    #[serde(rename = "remux_h264_aac")]
    RemuxH264Aac,
}

impl LegacyPreset {
    /// The legacy preset name; resolves through [`preset_by_name`].
    pub fn as_preset_name(self) -> &'static str {
        match self {
            LegacyPreset::H264Aac => DEFAULT_TRANSCODE_PRESET,
            LegacyPreset::RemuxH264 => REMUX_PRESET,
            LegacyPreset::RemuxH264Aac => REMUX_PRESET_AAC,
        }
    }
}

/// Processing target for a non-direct plan. Streams that are copied carry
/// [`STREAM_COPY`]; no field is inferred from the old row type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaybackTarget {
    /// Target container (`mp4`, `mkv`, `hls`, ...).
    pub container: Option<String>,
    /// `copy` or the target video codec.
    pub video_codec: Option<String>,
    /// `copy`, the target audio codec, or `None` when there is no audio.
    pub audio_codec: Option<String>,
    /// Selected non-default audio stream index, when a track switch applies.
    pub audio_stream: Option<usize>,
    /// Video bitrate ceiling.
    pub video_bitrate_bps: Option<u64>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_bit_depth: Option<u8>,
    /// Target HDR format; `None` means "leave the source format unchanged".
    pub hdr: Option<HdrFormat>,
    /// True when a confirmed hardware encoder path is available for a
    /// re-encode. Never affects whether the plan is executable.
    pub hardware_acceleration: bool,
}

/// Result of the pure playback decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackDecision {
    pub status: PlaybackStatus,
    pub action: PlaybackAction,
    /// Processing target; `None` for Direct and for non-executable decisions
    /// that have no concrete blocked plan.
    pub target: Option<PlaybackTarget>,
    /// Closest legacy preset that produces a compatible output, when any.
    pub legacy_preset: Option<LegacyPreset>,
    /// Stable reason codes, sorted and deduplicated.
    pub reasons: Vec<ReasonCode>,
    /// Unknown dimensions relevant to this decision, sorted and deduplicated.
    pub unknowns: Vec<UnknownDimension>,
    /// Explicit quality constraints; non-empty for Degrade plans.
    pub constraints: Vec<DegradeConstraint>,
    /// True only for `NeedsAuthorization`.
    pub requires_authorization: bool,
    /// True only when a new processing job must be dispatched. Never true for
    /// Direct, authorization/probe/blocked outcomes, or when a prepared or
    /// pending target can be reused.
    pub requires_new_job: bool,
    /// Subtitle delivery chosen for this decision.
    pub subtitle: SubtitleDelivery,
    /// Subtitle stream index when a track is delivered.
    pub subtitle_stream: Option<usize>,
}

// --- normalization helpers -------------------------------------------------

/// Normalize a container, codec or HDR token for comparisons.
fn normalize_token(raw: &str) -> String {
    let value = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    match value.as_str() {
        "matroska" => "mkv".to_string(),
        "mpegts" => "ts".to_string(),
        "quicktime" => "mov".to_string(),
        "avc" | "avc1" | "h.264" | "h264" | "libx264" | "x264" => "h264".to_string(),
        "h.265" | "h265" | "hevc" | "libx265" | "x265" => "hevc".to_string(),
        "ac-3" => "ac3".to_string(),
        "e-ac-3" | "eac-3" => "eac3".to_string(),
        "libfdk-aac" => "aac".to_string(),
        "libmp3lame" => "mp3".to_string(),
        "libopus" => "opus".to_string(),
        "libvorbis" => "vorbis".to_string(),
        "dolbyvision" | "dolby-vision" | "dovi" | "dv" => "dolby_vision".to_string(),
        "hdr-10" => "hdr10".to_string(),
        other => other.to_string(),
    }
}

/// Normalize a codec name, treating empty and `none` as absent.
fn normalized_codec(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let token = normalize_token(raw);
    if token.is_empty() || token == "none" {
        None
    } else {
        Some(token)
    }
}

/// Extract the lowercased extension from a filename or URL, ignoring a query
/// string and directories. Pure string work; no filesystem access.
fn extension_of_filename(filename: &str) -> Option<String> {
    let without_query = filename.split('?').next().unwrap_or(filename);
    let base = without_query
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(without_query);
    let (_, extension) = base.rsplit_once('.')?;
    let extension = extension.trim().to_ascii_lowercase();
    if extension.is_empty() {
        None
    } else {
        Some(extension)
    }
}

/// Resolve the source container from the explicit hint or the filename.
fn source_container_of(media: &MediaFacts) -> Option<String> {
    if let Some(container) = media.container.as_deref() {
        let token = normalize_token(container);
        if !token.is_empty() {
            return Some(token);
        }
    }
    media.filename.as_deref().and_then(extension_of_filename)
}

/// Compare a media language tag with a preference tag. Pure; uses the crate's
/// existing normalization so `chi`/`zh-CN` match `zh`.
fn language_matches(track_language: Option<&str>, preference: &str) -> bool {
    let Some(track) = track_language.and_then(crate::tracks::normalize_language) else {
        return false;
    };
    let Some(wanted) = crate::tracks::normalize_language(preference) else {
        return false;
    };
    let track_lower = track.to_ascii_lowercase();
    let wanted_lower = wanted.to_ascii_lowercase();
    if track_lower == wanted_lower {
        return true;
    }
    let track_base = track_lower.split('-').next().unwrap_or(&track_lower);
    let wanted_base = wanted_lower.split('-').next().unwrap_or(&wanted_lower);
    track_base == wanted_base
}

// --- internal planning types ----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtitleMode {
    None,
    Native,
    Mux,
    BurnIn,
    Unavailable,
}

#[derive(Debug, Clone)]
struct SubtitleOutcome {
    mode: SubtitleMode,
    delivery: SubtitleDelivery,
    stream: Option<usize>,
    reasons: Vec<ReasonCode>,
    unknowns: Vec<UnknownDimension>,
    probe_resolvable: bool,
    /// Native delivery is plausible but the client's subtitle support is unknown.
    native_unknown: bool,
}

impl SubtitleOutcome {
    fn none(reasons: Vec<ReasonCode>) -> Self {
        Self {
            mode: SubtitleMode::None,
            delivery: SubtitleDelivery::None,
            stream: None,
            reasons,
            unknowns: Vec::new(),
            probe_resolvable: false,
            native_unknown: false,
        }
    }

    fn unavailable(
        reasons: Vec<ReasonCode>,
        unknowns: Vec<UnknownDimension>,
        probe_resolvable: bool,
    ) -> Self {
        Self {
            mode: SubtitleMode::Unavailable,
            delivery: SubtitleDelivery::None,
            stream: None,
            reasons,
            unknowns,
            probe_resolvable,
            native_unknown: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct AudioSelection {
    has_audio: bool,
    codec: Option<String>,
    stream: Option<usize>,
    switching: bool,
    reasons: Vec<ReasonCode>,
    blocked: Option<ReasonCode>,
}

/// Result of translating known/user limits into explicit quality constraints.
#[derive(Debug, Clone, Default)]
struct LimitAnalysis {
    /// Ordered constraints: bitrate, resolution, bit depth, tone map.
    constraints: Vec<DegradeConstraint>,
    reasons: Vec<ReasonCode>,
    /// Client limit unknowns that no processing plan can resolve; only an
    /// authorized direct trial (or a probe/negotiation) can settle them.
    unresolvable_unknowns: Vec<UnknownDimension>,
    /// `ClientHdr` when HDR capability is unknown for HDR/unknown-HDR media.
    /// Direct is tentative for it; a tone-map to SDR resolves it.
    hdr_unknown: Option<UnknownDimension>,
    hdr_target_for_transcode: Option<HdrFormat>,
    max_video_bitrate_bps: Option<u64>,
    max_width: Option<u32>,
    max_height: Option<u32>,
    max_bit_depth: Option<u8>,
}

impl LimitAnalysis {
    /// Unknowns that remain unresolved for copy/no-transcode plans.
    fn copy_unknowns(&self) -> Vec<UnknownDimension> {
        let mut dims = self.unresolvable_unknowns.clone();
        if let Some(dim) = self.hdr_unknown {
            dims.push(dim);
        }
        dims
    }
}

fn min_opt<T: Ord + Copy>(left: Option<T>, right: Option<T>) -> Option<T> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Scale `width x height` down to fit inside the optional limits while
/// preserving aspect ratio. Integer math only.
fn fit_within(
    width: u32,
    height: u32,
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> (u32, u32) {
    let mut target_width = width;
    let mut target_height = height;
    if let Some(limit) = max_width {
        if target_width > limit {
            target_height = ((u64::from(target_height) * u64::from(limit))
                / u64::from(target_width))
            .max(1) as u32;
            target_width = limit;
        }
    }
    if let Some(limit) = max_height {
        if target_height > limit {
            target_width = ((u64::from(target_width) * u64::from(limit)) / u64::from(target_height))
                .max(1) as u32;
            target_height = limit;
        }
    }
    (target_width, target_height)
}

fn analyze_limits(input: &PlaybackDecisionInput) -> LimitAnalysis {
    let media = &input.media;
    let client = &input.client;
    let prefs = &input.preferences;
    let mut out = LimitAnalysis::default();

    // --- bitrate: an explicit cap requires re-encoding video -----------------
    let source_bitrate = media.video_bitrate_bps.or(media.total_bitrate_bps);
    let mut caps: Vec<(u64, ReasonCode)> = Vec::new();
    if let Some(bandwidth) = input.network.bandwidth_bps {
        let cap = bandwidth
            .saturating_mul(BANDWIDTH_UTILIZATION_PERCENT)
            .saturating_div(100)
            .max(1);
        caps.push((cap, ReasonCode::BitrateCapFromBandwidth));
    }
    if prefs.save_data {
        caps.push((
            SAVE_DATA_MAX_VIDEO_BITRATE_BPS,
            ReasonCode::BitrateCapFromSaveData,
        ));
    }
    if let Some(limit) = prefs.max_video_bitrate_bps {
        caps.push((limit, ReasonCode::BitrateCapFromUserLimit));
    }
    if let Some(limit) = client.max_bitrate_bps.known() {
        caps.push((limit, ReasonCode::BitrateCapFromClientLimit));
    }
    if client.max_bitrate_bps.is_unknown() && (source_bitrate.is_some() || !caps.is_empty()) {
        out.unresolvable_unknowns
            .push(UnknownDimension::ClientBitrateLimit);
    }
    if let Some(cap) = caps.iter().map(|(value, _)| *value).min() {
        let cap = cap.max(1);
        let exceeds = match source_bitrate {
            Some(source) => source > cap,
            None => true,
        };
        if exceeds {
            out.constraints
                .push(DegradeConstraint::MaxVideoBitrate { max_bps: cap });
            out.max_video_bitrate_bps = Some(cap);
            for (value, reason) in &caps {
                if source_bitrate.is_none_or(|source| *value < source) {
                    out.reasons.push(*reason);
                }
            }
            if source_bitrate.is_none() {
                out.reasons.push(ReasonCode::MediaBitrateUnknown);
            }
        }
    }

    // --- resolution ----------------------------------------------------------
    let client_width = client.max_width.known();
    let client_height = client.max_height.known();
    let user_width = prefs.max_width;
    let user_height = prefs.max_height;
    let any_media_dimension = media.width.is_some() || media.height.is_some();
    if (client.max_width.is_unknown() || client.max_height.is_unknown())
        && (any_media_dimension || user_width.is_some() || user_height.is_some())
    {
        out.unresolvable_unknowns
            .push(UnknownDimension::ClientResolutionLimit);
    }
    let max_width = min_opt(client_width, user_width).map(|value| value.max(1));
    let max_height = min_opt(client_height, user_height).map(|value| value.max(1));
    let any_resolution_limit = max_width.is_some() || max_height.is_some();
    let (target_width, target_height, downscale) = match (media.width, media.height) {
        (Some(width), Some(height)) => {
            let (target_width, target_height) = fit_within(width, height, max_width, max_height);
            (
                target_width,
                target_height,
                target_width != width || target_height != height,
            )
        }
        _ => (
            max_width.unwrap_or(0),
            max_height.unwrap_or(0),
            any_resolution_limit,
        ),
    };
    if downscale {
        let client_triggers = match (media.width, media.height) {
            (Some(width), Some(height)) => {
                client_width.is_some_and(|limit| width > limit)
                    || client_height.is_some_and(|limit| height > limit)
            }
            _ => client_width.is_some() || client_height.is_some(),
        };
        let user_triggers = match (media.width, media.height) {
            (Some(width), Some(height)) => {
                user_width.is_some_and(|limit| width > limit)
                    || user_height.is_some_and(|limit| height > limit)
            }
            _ => user_width.is_some() || user_height.is_some(),
        };
        out.constraints.push(DegradeConstraint::MaxResolution {
            max_width: if target_width > 0 {
                Some(target_width)
            } else {
                None
            },
            max_height: if target_height > 0 {
                Some(target_height)
            } else {
                None
            },
        });
        out.max_width = if target_width > 0 {
            Some(target_width)
        } else {
            None
        };
        out.max_height = if target_height > 0 {
            Some(target_height)
        } else {
            None
        };
        if client_triggers {
            out.reasons.push(ReasonCode::ResolutionCapFromClientLimit);
        }
        if user_triggers {
            out.reasons.push(ReasonCode::ResolutionCapFromUserLimit);
        }
        if media.width.is_none() || media.height.is_none() {
            out.reasons.push(ReasonCode::MediaResolutionUnknown);
        }
    }

    // --- bit depth -----------------------------------------------------------
    if client.max_bit_depth.is_unknown() && media.bit_depth.is_some() {
        out.unresolvable_unknowns
            .push(UnknownDimension::ClientBitDepthLimit);
    }
    if let Some(limit) = client.max_bit_depth.known() {
        let exceeds = media.bit_depth.is_none_or(|depth| depth > limit);
        if exceeds {
            out.constraints.push(DegradeConstraint::MaxBitDepth {
                max_bit_depth: limit,
            });
            out.max_bit_depth = Some(limit);
            out.reasons.push(ReasonCode::BitDepthCapFromClientLimit);
            if media.bit_depth.is_none() {
                out.reasons.push(ReasonCode::MediaBitDepthUnknown);
            }
        }
    }

    // --- HDR: SDR is implicit; HDR formats are matched against declarations --
    let tone_map = match media.hdr {
        HdrFormat::Sdr => false,
        HdrFormat::Unknown => {
            if client.hdr == SupportList::Unknown {
                out.hdr_unknown = Some(UnknownDimension::ClientHdr);
            }
            true
        }
        known_hdr => match &client.hdr {
            SupportList::Supported(values) => !values
                .iter()
                .any(|value| normalize_token(value) == known_hdr.as_str()),
            SupportList::Unsupported => true,
            SupportList::Unknown => {
                out.hdr_unknown = Some(UnknownDimension::ClientHdr);
                true
            }
        },
    };
    if tone_map {
        out.constraints.push(DegradeConstraint::ToneMapToSdr);
        out.hdr_target_for_transcode = Some(HdrFormat::Sdr);
        out.reasons.push(ReasonCode::HdrToneMappedToSdr);
        if media.hdr == HdrFormat::Unknown {
            out.reasons.push(ReasonCode::MediaHdrUnknown);
        }
    }
    out
}

// --- audio and subtitle selection ------------------------------------------

fn select_audio(media: &MediaFacts, prefs: &PlaybackPreferences) -> AudioSelection {
    let media_codec = normalized_codec(media.audio_codec.as_deref());
    let tracks = &media.audio_tracks;

    if let Some(requested) = prefs.requested_audio_track {
        if let Some(track) = tracks.iter().find(|track| track.stream_index == requested) {
            let codec = normalized_codec(track.codec.as_deref()).or_else(|| media_codec.clone());
            let switching = !track.is_default;
            let mut reasons = Vec::new();
            if switching {
                reasons.push(ReasonCode::AudioTrackSwitchRequiresProcessing);
            }
            return AudioSelection {
                has_audio: true,
                codec,
                stream: if switching {
                    Some(track.stream_index)
                } else {
                    None
                },
                switching,
                reasons,
                blocked: None,
            };
        }
        if !tracks.is_empty() {
            return AudioSelection {
                has_audio: true,
                codec: media_codec,
                stream: Some(requested),
                switching: true,
                reasons: vec![ReasonCode::AudioTrackSwitchRequiresProcessing],
                blocked: Some(ReasonCode::RequestedAudioTrackMissing),
            };
        }
        // No track list to verify against; an explicit selection still cannot
        // be honored by direct play.
        let has_audio = media_codec.is_some();
        return AudioSelection {
            has_audio,
            codec: media_codec,
            stream: Some(requested),
            switching: true,
            reasons: vec![
                ReasonCode::AudioTrackSwitchRequiresProcessing,
                ReasonCode::RequestedAudioTrackUnverified,
            ],
            blocked: None,
        };
    }

    if tracks.is_empty() {
        let has_audio = media_codec.is_some();
        return AudioSelection {
            has_audio,
            codec: media_codec,
            stream: None,
            switching: false,
            reasons: Vec::new(),
            blocked: None,
        };
    }

    let implicit_default = tracks
        .iter()
        .find(|track| track.is_default)
        .or_else(|| tracks.iter().min_by_key(|track| track.stream_index))
        .map(|track| track.stream_index);

    let mut reasons = Vec::new();
    let mut chosen: Option<&AudioTrackFacts> = None;
    if !prefs.preferred_audio_languages.is_empty() {
        for language in &prefs.preferred_audio_languages {
            if let Some(track) = tracks
                .iter()
                .filter(|track| language_matches(track.language.as_deref(), language))
                .min_by_key(|track| (!track.is_default, track.stream_index))
            {
                chosen = Some(track);
                reasons.push(ReasonCode::AudioLanguagePreferenceApplied);
                break;
            }
        }
        if chosen.is_none() {
            reasons.push(ReasonCode::AudioLanguagePreferenceUnmatched);
        }
    }
    let chosen = chosen
        .or_else(|| tracks.iter().find(|track| track.is_default))
        .or_else(|| tracks.iter().min_by_key(|track| track.stream_index));
    let Some(chosen) = chosen else {
        let has_audio = media_codec.is_some();
        return AudioSelection {
            has_audio,
            codec: media_codec,
            stream: None,
            switching: false,
            reasons,
            blocked: None,
        };
    };
    let switching = Some(chosen.stream_index) != implicit_default;
    if switching {
        reasons.push(ReasonCode::AudioTrackSwitchRequiresProcessing);
    }
    let codec = normalized_codec(chosen.codec.as_deref()).or_else(|| media_codec.clone());
    AudioSelection {
        has_audio: true,
        codec,
        stream: if switching {
            Some(chosen.stream_index)
        } else {
            None
        },
        switching,
        reasons,
        blocked: None,
    }
}

fn pick_subtitle<F: Fn(&SubtitleTrackFacts) -> bool>(
    tracks: &[SubtitleTrackFacts],
    filter: F,
) -> Option<&SubtitleTrackFacts> {
    tracks
        .iter()
        .filter(|track| filter(track))
        .min_by_key(|track| (!track.is_default, !track.is_preferred, track.stream_index))
}

fn select_subtitles(
    media: &MediaFacts,
    prefs: &PlaybackPreferences,
    client: &ClientPlaybackCapabilities,
    backends: &ProcessingBackends,
) -> SubtitleOutcome {
    let pref = &prefs.subtitle;
    let tracks = &media.subtitle_tracks;
    let mut chosen: Option<&SubtitleTrackFacts> = None;
    let mut unmatched_language = false;

    if pref.enabled {
        if pref.languages.is_empty() {
            if pref.required {
                chosen = pick_subtitle(tracks, |_| true);
                if chosen.is_none() {
                    return SubtitleOutcome::unavailable(
                        vec![ReasonCode::SubtitleRequiredUnavailable],
                        Vec::new(),
                        false,
                    );
                }
            } else {
                chosen = pick_subtitle(tracks, |track| track.is_preferred);
            }
        } else {
            for language in &pref.languages {
                if let Some(track) = pick_subtitle(tracks, |track| {
                    language_matches(track.language.as_deref(), language)
                }) {
                    chosen = Some(track);
                    break;
                }
            }
            if chosen.is_none() {
                if pref.required {
                    chosen = pick_subtitle(tracks, |track| track.is_required || track.is_forced);
                    if chosen.is_none() {
                        return SubtitleOutcome::unavailable(
                            vec![ReasonCode::SubtitleRequiredUnavailable],
                            Vec::new(),
                            false,
                        );
                    }
                } else {
                    unmatched_language = !tracks.is_empty();
                }
            }
        }
    }
    if chosen.is_none() {
        chosen = pick_subtitle(tracks, |track| track.is_required || track.is_forced);
    }
    let Some(track) = chosen else {
        let reasons = if unmatched_language {
            vec![ReasonCode::SubtitlePreferenceUnmatched]
        } else {
            Vec::new()
        };
        return SubtitleOutcome::none(reasons);
    };

    let required = pref.required || track.is_required || track.is_forced;
    let native_support = match track.source {
        SubtitleSource::Embedded => client.embedded_subtitles,
        SubtitleSource::Sidecar => client.sidecar_subtitles,
    };
    let native_delivery = match track.source {
        SubtitleSource::Embedded => SubtitleDelivery::Embedded,
        SubtitleSource::Sidecar => SubtitleDelivery::Sidecar,
    };

    if native_support == Support::Supported {
        return SubtitleOutcome {
            mode: SubtitleMode::Native,
            delivery: native_delivery,
            stream: Some(track.stream_index),
            reasons: vec![ReasonCode::SubtitleNativeDelivery],
            unknowns: Vec::new(),
            probe_resolvable: false,
            native_unknown: false,
        };
    }

    if !required {
        return SubtitleOutcome::none(vec![ReasonCode::SubtitleOptionalSkipped]);
    }

    // Required subtitle: prefer a confirmed delivery path.
    let mux_possible =
        track.source == SubtitleSource::Sidecar && client.embedded_subtitles == Support::Supported;
    if mux_possible {
        return SubtitleOutcome {
            mode: SubtitleMode::Mux,
            delivery: SubtitleDelivery::Embedded,
            stream: Some(track.stream_index),
            reasons: vec![ReasonCode::SubtitleMuxIntoContainerRequired],
            unknowns: Vec::new(),
            probe_resolvable: false,
            native_unknown: false,
        };
    }

    let burn_in_available = backends.subtitle_burn_in == BackendState::Available;
    if prefs.allow_burn_in && burn_in_available {
        return SubtitleOutcome {
            mode: SubtitleMode::BurnIn,
            delivery: SubtitleDelivery::BurnIn,
            stream: Some(track.stream_index),
            reasons: vec![ReasonCode::SubtitleBurnInRequired],
            unknowns: Vec::new(),
            probe_resolvable: false,
            native_unknown: false,
        };
    }

    if native_support == Support::Unknown {
        let mut unknowns = vec![UnknownDimension::ClientSubtitleDisplay];
        let mut reasons = vec![ReasonCode::ClientSubtitleSupportUnknown];
        if prefs.allow_burn_in && backends.subtitle_burn_in == BackendState::Unknown {
            unknowns.push(UnknownDimension::BackendSubtitleBurnIn);
            reasons.push(ReasonCode::SubtitleBurnInBackendUnknown);
        }
        return SubtitleOutcome {
            mode: SubtitleMode::Native,
            delivery: native_delivery,
            stream: Some(track.stream_index),
            reasons,
            unknowns,
            probe_resolvable: true,
            native_unknown: true,
        };
    }

    // Native delivery is confirmed unsupported.
    if track.source == SubtitleSource::Sidecar && client.embedded_subtitles == Support::Unknown {
        return SubtitleOutcome::unavailable(
            vec![
                ReasonCode::ClientSubtitleSupportUnknown,
                ReasonCode::SubtitleDeliveryUnavailable,
            ],
            vec![UnknownDimension::ClientSubtitleDisplay],
            true,
        );
    }
    if prefs.allow_burn_in {
        if backends.subtitle_burn_in == BackendState::Unknown {
            return SubtitleOutcome::unavailable(
                vec![
                    ReasonCode::SubtitleBurnInBackendUnknown,
                    ReasonCode::SubtitleDeliveryUnavailable,
                ],
                vec![UnknownDimension::BackendSubtitleBurnIn],
                true,
            );
        }
        return SubtitleOutcome::unavailable(
            vec![
                ReasonCode::SubtitleBurnInBackendMissing,
                ReasonCode::SubtitleDeliveryUnavailable,
            ],
            Vec::new(),
            false,
        );
    }
    SubtitleOutcome::unavailable(
        vec![
            ReasonCode::SubtitleBurnInDisallowedByUser,
            ReasonCode::SubtitleDeliveryUnavailable,
        ],
        Vec::new(),
        false,
    )
}

// --- candidate plumbing ----------------------------------------------------

#[derive(Debug, Clone)]
struct PlanShape {
    action: PlaybackAction,
    target: PlaybackTarget,
    legacy_preset: Option<LegacyPreset>,
    constraints: Vec<DegradeConstraint>,
}

#[derive(Debug, Clone)]
struct ExecutablePlan {
    shape: PlanShape,
    reasons: Vec<ReasonCode>,
    requires_new_job: bool,
}

#[derive(Debug, Default, Clone)]
struct CandidateFailure {
    reasons: Vec<ReasonCode>,
    unknowns: Vec<UnknownDimension>,
    probe_resolvable: bool,
    capability_blocked: bool,
    backend_blocked: bool,
    policy_blocked: bool,
    environment_blocked: bool,
    attempted: Option<PlaybackAction>,
    planned: Option<Box<PlanShape>>,
}

impl CandidateFailure {
    fn has_blockers(&self) -> bool {
        !self.reasons.is_empty() || !self.unknowns.is_empty() || self.probe_resolvable
    }

    fn capability(&mut self, reason: ReasonCode) {
        self.reasons.push(reason);
        self.capability_blocked = true;
    }

    fn capability_many(&mut self, reasons: impl IntoIterator<Item = ReasonCode>) {
        for reason in reasons {
            self.capability(reason);
        }
    }

    fn unknown(&mut self, dimension: UnknownDimension) {
        self.reasons.push(dimension.reason_code());
        self.unknowns.push(dimension);
        self.probe_resolvable = true;
        self.capability_blocked = true;
    }

    fn backend_missing(&mut self, reason: ReasonCode) {
        self.reasons.push(reason);
        self.backend_blocked = true;
    }

    fn backend_unknown(&mut self, dimension: UnknownDimension) {
        self.reasons.push(dimension.reason_code());
        self.unknowns.push(dimension);
        self.probe_resolvable = true;
        self.backend_blocked = true;
    }

    fn policy(&mut self, reason: ReasonCode) {
        self.reasons.push(reason);
        self.policy_blocked = true;
    }

    fn environment(&mut self, reason: ReasonCode) {
        self.reasons.push(reason);
        self.environment_blocked = true;
    }

    fn merge(&mut self, other: CandidateFailure) {
        self.reasons.extend(other.reasons);
        self.unknowns.extend(other.unknowns);
        self.probe_resolvable |= other.probe_resolvable;
        self.capability_blocked |= other.capability_blocked;
        self.backend_blocked |= other.backend_blocked;
        self.policy_blocked |= other.policy_blocked;
        self.environment_blocked |= other.environment_blocked;
        if self.attempted.is_none() {
            self.attempted = other.attempted;
        }
        if self.planned.is_none() {
            self.planned = other.planned;
        }
    }
}

#[derive(Debug)]
enum CandidateOutcome {
    Executable(ExecutablePlan),
    Failed(CandidateFailure),
}

impl CandidateOutcome {
    fn failed(failure: CandidateFailure) -> Self {
        CandidateOutcome::Failed(failure)
    }
}

fn choose_target_container(
    client: &ClientPlaybackCapabilities,
    source: Option<&str>,
) -> Result<String, CandidateFailure> {
    match &client.containers {
        SupportList::Supported(values) => {
            let mut preferred: Vec<String> = vec!["mp4".to_string()];
            if let Some(source) = source {
                let normalized = normalize_token(source);
                if normalized != "mp4" {
                    preferred.push(normalized);
                }
            }
            for candidate in &preferred {
                if client.containers.supports(candidate) == Support::Supported {
                    return Ok(candidate.clone());
                }
            }
            if let Some(first) = values.first() {
                return Ok(normalize_token(first));
            }
            let mut failure = CandidateFailure::default();
            failure.capability(ReasonCode::NoSupportedTargetContainer);
            Err(failure)
        }
        SupportList::Unsupported => {
            let mut failure = CandidateFailure::default();
            failure.capability(ReasonCode::NoSupportedTargetContainer);
            Err(failure)
        }
        SupportList::Unknown => {
            let mut failure = CandidateFailure::default();
            failure.unknown(UnknownDimension::ClientContainer);
            Err(failure)
        }
    }
}

fn choose_video_target(
    client: &ClientPlaybackCapabilities,
    backends: &ProcessingBackends,
) -> Result<String, CandidateFailure> {
    let mut failure = CandidateFailure::default();
    let values = match &client.video_codecs {
        SupportList::Supported(values) => values,
        SupportList::Unsupported => {
            failure.capability(ReasonCode::VideoCodecUnsupportedByClient);
            return Err(failure);
        }
        SupportList::Unknown => {
            failure.unknown(UnknownDimension::ClientVideoCodec);
            return Err(failure);
        }
    };
    if values.is_empty() {
        failure.capability(ReasonCode::VideoCodecUnsupportedByClient);
        return Err(failure);
    }
    let encoders = match &backends.video_encoders {
        SupportList::Supported(encoders) => encoders,
        SupportList::Unsupported => {
            failure.backend_missing(ReasonCode::VideoEncoderMissing);
            return Err(failure);
        }
        SupportList::Unknown => {
            failure.backend_unknown(UnknownDimension::BackendVideoEncoders);
            return Err(failure);
        }
    };
    if encoders.is_empty() {
        failure.backend_missing(ReasonCode::VideoEncoderMissing);
        return Err(failure);
    }
    for preferred in VIDEO_TARGET_PREFERENCE {
        if client.video_codecs.supports(preferred) == Support::Supported
            && backends.video_encoders.supports(preferred) == Support::Supported
        {
            return Ok(preferred.to_string());
        }
    }
    for value in values {
        let normalized = normalize_token(value);
        if backends.video_encoders.supports(&normalized) == Support::Supported {
            return Ok(normalized);
        }
    }
    failure.backend_missing(ReasonCode::VideoEncoderMissing);
    Err(failure)
}

fn choose_audio_target(
    client: &ClientPlaybackCapabilities,
    backends: &ProcessingBackends,
) -> Result<String, CandidateFailure> {
    let mut failure = CandidateFailure::default();
    let values = match &client.audio_codecs {
        SupportList::Supported(values) => values,
        SupportList::Unsupported => {
            failure.capability(ReasonCode::AudioCodecUnsupportedByClient);
            return Err(failure);
        }
        SupportList::Unknown => {
            failure.unknown(UnknownDimension::ClientAudioCodec);
            return Err(failure);
        }
    };
    if values.is_empty() {
        failure.capability(ReasonCode::AudioCodecUnsupportedByClient);
        return Err(failure);
    }
    let encoders = match &backends.audio_encoders {
        SupportList::Supported(encoders) => encoders,
        SupportList::Unsupported => {
            failure.backend_missing(ReasonCode::AudioEncoderMissing);
            return Err(failure);
        }
        SupportList::Unknown => {
            failure.backend_unknown(UnknownDimension::BackendAudioEncoders);
            return Err(failure);
        }
    };
    if encoders.is_empty() {
        failure.backend_missing(ReasonCode::AudioEncoderMissing);
        return Err(failure);
    }
    for preferred in AUDIO_TARGET_PREFERENCE {
        if client.audio_codecs.supports(preferred) == Support::Supported
            && backends.audio_encoders.supports(preferred) == Support::Supported
        {
            return Ok(preferred.to_string());
        }
    }
    for value in values {
        let normalized = normalize_token(value);
        if backends.audio_encoders.supports(&normalized) == Support::Supported {
            return Ok(normalized);
        }
    }
    failure.backend_missing(ReasonCode::AudioEncoderMissing);
    Err(failure)
}

/// Decide whether a new processing job may be dispatched. Prepared/pending
/// targets are reused without a new job; environment limits only apply when a
/// new job would be needed.
fn processing_dispatch(
    environment: &PlaybackEnvironment,
) -> Result<(bool, Vec<ReasonCode>), CandidateFailure> {
    if environment.prepared_variant {
        return Ok((false, vec![ReasonCode::PreparedVariantReused]));
    }
    if environment.pending_job_for_target {
        return Ok((false, vec![ReasonCode::PendingJobReused]));
    }
    let mut failure = CandidateFailure::default();
    if !environment.processing_allowed {
        failure.environment(ReasonCode::ProcessingDisallowedByEnvironment);
    }
    if let Some(max) = environment.max_concurrent_jobs {
        if environment.active_jobs_for_media >= max {
            failure.environment(ReasonCode::ProcessingConcurrencyLimitReached);
        }
    }
    if failure.has_blockers() {
        Err(failure)
    } else {
        Ok((true, Vec::new()))
    }
}

fn legacy_preset_for(
    target_container: &str,
    video_codec: &str,
    audio_codec: Option<&str>,
    source_audio_codec: Option<&str>,
) -> Option<LegacyPreset> {
    if target_container != "mp4" {
        return None;
    }
    match (video_codec, audio_codec) {
        ("copy", None) | ("copy", Some("copy")) => Some(LegacyPreset::RemuxH264),
        ("copy", Some("aac")) => Some(LegacyPreset::RemuxH264Aac),
        ("h264", None) | ("h264", Some("aac")) => Some(LegacyPreset::H264Aac),
        ("h264", Some("copy")) => {
            if source_audio_codec == Some("aac") {
                Some(LegacyPreset::H264Aac)
            } else {
                None
            }
        }
        _ => None,
    }
}

struct Ctx<'a> {
    input: &'a PlaybackDecisionInput,
    source_container: Option<String>,
    video_codec: Option<String>,
    has_audio: bool,
    audio_codec: Option<String>,
    audio_stream: Option<usize>,
    switching_audio: bool,
    audio_reasons: Vec<ReasonCode>,
    audio_blocked: Option<ReasonCode>,
    limits: LimitAnalysis,
    subtitle: SubtitleOutcome,
    media_unresolved: Vec<UnknownDimension>,
}

impl Ctx<'_> {
    fn audio_copyable(&self) -> bool {
        match &self.audio_codec {
            Some(codec) => self.input.client.audio_codecs.supports(codec) == Support::Supported,
            None => false,
        }
    }

    fn video_copyable(&self) -> bool {
        match &self.video_codec {
            Some(codec) => self.input.client.video_codecs.supports(codec) == Support::Supported,
            None => false,
        }
    }

    fn source_container_unsupported(&self) -> bool {
        match &self.source_container {
            Some(container) => {
                self.input.client.containers.supports(container) != Support::Supported
            }
            None => true,
        }
    }

    fn remux_needed(&self) -> bool {
        self.source_container_unsupported()
            || self.switching_audio
            || self.subtitle.mode == SubtitleMode::Mux
    }

    fn hw_accel(&self) -> bool {
        self.input.backends.hardware_acceleration == BackendState::Available
    }
}

fn build_ctx(input: &PlaybackDecisionInput) -> Ctx<'_> {
    let audio = select_audio(&input.media, &input.preferences);
    let source_container = if input.media.is_hls {
        None
    } else {
        source_container_of(&input.media)
    };
    let video_codec = normalized_codec(input.media.video_codec.as_deref());
    let limits = analyze_limits(input);
    let subtitle = select_subtitles(
        &input.media,
        &input.preferences,
        &input.client,
        &input.backends,
    );
    let mut media_unresolved = Vec::new();
    if source_container.is_none() && !input.media.is_hls {
        media_unresolved.push(UnknownDimension::MediaContainer);
    }
    if video_codec.is_none() {
        media_unresolved.push(UnknownDimension::MediaVideoCodec);
    }
    if audio.has_audio && audio.codec.is_none() {
        media_unresolved.push(UnknownDimension::MediaAudioCodec);
    }
    Ctx {
        input,
        source_container,
        video_codec,
        has_audio: audio.has_audio,
        audio_codec: audio.codec,
        audio_stream: audio.stream,
        switching_audio: audio.switching,
        audio_reasons: audio.reasons,
        audio_blocked: audio.blocked,
        limits,
        subtitle,
        media_unresolved,
    }
}

// --- shared candidate helpers ----------------------------------------------

fn subtitle_fields(ctx: &Ctx<'_>) -> (SubtitleDelivery, Option<usize>) {
    match ctx.subtitle.mode {
        SubtitleMode::Native | SubtitleMode::Mux | SubtitleMode::BurnIn => {
            (ctx.subtitle.delivery, ctx.subtitle.stream)
        }
        SubtitleMode::None | SubtitleMode::Unavailable => (SubtitleDelivery::None, None),
    }
}

fn container_reason(ctx: &Ctx<'_>) -> Option<ReasonCode> {
    match &ctx.source_container {
        None => {
            if ctx.input.media.is_hls {
                None
            } else {
                Some(ReasonCode::MediaContainerUnknown)
            }
        }
        Some(container) => {
            if ctx.input.client.containers.supports(container) == Support::Unsupported {
                Some(ReasonCode::ContainerUnsupportedByClient)
            } else {
                None
            }
        }
    }
}

/// Reason why an HLS source cannot be remuxed as a plain container.
fn hls_not_copyable_reason(ctx: &Ctx<'_>) -> ReasonCode {
    match ctx.input.client.hls {
        Support::Unsupported => ReasonCode::HlsUnsupportedByClient,
        Support::Unknown => ReasonCode::ClientHlsUnknown,
        Support::Supported => ReasonCode::MediaContainerUnknown,
    }
}

/// Reason why no source container can be copied. An HLS source has no plain
/// container, so its reason depends on the client's HLS capability; any other
/// source without a container or filename is an unknown media fact and must
/// never be blamed on HLS support.
fn missing_source_container_reason(ctx: &Ctx<'_>) -> ReasonCode {
    if ctx.input.media.is_hls {
        hls_not_copyable_reason(ctx)
    } else {
        ReasonCode::MediaContainerUnknown
    }
}

/// Subtitle checks for processing plans that copy video (a remux/mux).
fn check_processing_subtitles(ctx: &Ctx<'_>, allow_burn_in: bool, failure: &mut CandidateFailure) {
    match ctx.subtitle.mode {
        SubtitleMode::None => {}
        SubtitleMode::Native => {
            if ctx.subtitle.native_unknown {
                for dimension in &ctx.subtitle.unknowns {
                    match dimension {
                        UnknownDimension::ClientSubtitleDisplay => failure.unknown(*dimension),
                        _ => failure.backend_unknown(*dimension),
                    }
                }
            }
        }
        SubtitleMode::Mux => {}
        SubtitleMode::BurnIn => {
            if !allow_burn_in {
                failure.capability_many(ctx.subtitle.reasons.iter().copied());
                return;
            }
            match ctx.input.backends.subtitle_burn_in {
                BackendState::Available => {}
                BackendState::Missing => {
                    failure.backend_missing(ReasonCode::SubtitleBurnInBackendMissing)
                }
                BackendState::Unknown => {
                    failure.backend_unknown(UnknownDimension::BackendSubtitleBurnIn)
                }
            }
        }
        SubtitleMode::Unavailable => {
            if ctx.subtitle.probe_resolvable {
                for dimension in &ctx.subtitle.unknowns {
                    failure.unknown(*dimension);
                }
                failure.reasons.extend(ctx.subtitle.reasons.iter().copied());
            } else {
                failure.capability_many(ctx.subtitle.reasons.iter().copied());
            }
        }
    }
}

fn audio_encode_reason(ctx: &Ctx<'_>, reasons: &mut Vec<ReasonCode>) {
    match &ctx.audio_codec {
        None => reasons.push(ReasonCode::MediaAudioCodecUnknown),
        Some(codec) if ctx.input.client.audio_codecs.supports(codec) == Support::Unsupported => {
            reasons.push(ReasonCode::AudioCodecUnsupportedByClient);
        }
        _ => {}
    }
}

fn video_encode_reason(ctx: &Ctx<'_>, reasons: &mut Vec<ReasonCode>) {
    match &ctx.video_codec {
        None => reasons.push(ReasonCode::MediaVideoCodecUnknown),
        Some(codec) if ctx.input.client.video_codecs.supports(codec) == Support::Unsupported => {
            reasons.push(ReasonCode::VideoCodecUnsupportedByClient);
        }
        _ => {}
    }
}

/// When an HLS source had to leave the passthrough path, record why.
fn hls_reprocess_reason(ctx: &Ctx<'_>, reasons: &mut Vec<ReasonCode>) {
    if ctx.input.media.is_hls && ctx.input.preferences.delivery == DeliveryPreference::Auto {
        match ctx.input.client.hls {
            Support::Unsupported => reasons.push(ReasonCode::HlsUnsupportedByClient),
            Support::Unknown => reasons.push(ReasonCode::ClientHlsUnknown),
            Support::Supported => {}
        }
    }
}

fn failure_parts(failure: &mut CandidateFailure, action: PlaybackAction) -> &mut CandidateFailure {
    failure.attempted = Some(action);
    failure
}

// --- candidates ------------------------------------------------------------

fn try_remux(ctx: &Ctx<'_>) -> CandidateOutcome {
    let client = &ctx.input.client;
    let prefs = &ctx.input.preferences;
    let backends = &ctx.input.backends;
    let Some(source) = ctx.source_container.clone() else {
        let mut failure = CandidateFailure::default();
        failure_parts(&mut failure, PlaybackAction::Remux)
            .capability(missing_source_container_reason(ctx));
        return CandidateOutcome::failed(failure);
    };
    let container_unsupported = client.containers.supports(&source) != Support::Supported;
    let needed =
        container_unsupported || ctx.switching_audio || ctx.subtitle.mode == SubtitleMode::Mux;
    if !needed {
        return CandidateOutcome::failed(CandidateFailure::default());
    }

    let mut failure = CandidateFailure::default();
    failure_parts(&mut failure, PlaybackAction::Remux);

    let target_container = match choose_target_container(client, Some(&source)) {
        Ok(container) => Some(container),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    match &ctx.video_codec {
        Some(codec) => match client.video_codecs.supports(codec) {
            Support::Supported => {}
            Support::Unsupported => failure.capability(ReasonCode::VideoCodecUnsupportedByClient),
            Support::Unknown => failure.unknown(UnknownDimension::ClientVideoCodec),
        },
        None => failure.unknown(UnknownDimension::MediaVideoCodec),
    }
    if ctx.has_audio {
        match &ctx.audio_codec {
            Some(codec) => match client.audio_codecs.supports(codec) {
                Support::Supported => {}
                Support::Unsupported => {
                    failure.capability(ReasonCode::AudioCodecUnsupportedByClient)
                }
                Support::Unknown => failure.unknown(UnknownDimension::ClientAudioCodec),
            },
            None => failure.unknown(UnknownDimension::MediaAudioCodec),
        }
    }
    for dimension in ctx.limits.copy_unknowns() {
        failure.unknown(dimension);
    }
    if !ctx.limits.constraints.is_empty() {
        failure.capability_many(ctx.limits.reasons.iter().copied());
    }
    check_processing_subtitles(ctx, false, &mut failure);

    let Some(target_container) = target_container else {
        return CandidateOutcome::failed(failure);
    };
    if failure.has_blockers() {
        return CandidateOutcome::failed(failure);
    }

    let target = PlaybackTarget {
        container: Some(target_container.clone()),
        video_codec: Some(STREAM_COPY.to_string()),
        audio_codec: if ctx.has_audio {
            Some(STREAM_COPY.to_string())
        } else {
            None
        },
        audio_stream: ctx.audio_stream,
        video_bitrate_bps: None,
        max_width: None,
        max_height: None,
        max_bit_depth: None,
        hdr: None,
        hardware_acceleration: false,
    };
    let legacy_preset = legacy_preset_for(
        &target_container,
        STREAM_COPY,
        target.audio_codec.as_deref(),
        ctx.audio_codec.as_deref(),
    );
    let shape = PlanShape {
        action: PlaybackAction::Remux,
        target,
        legacy_preset,
        constraints: Vec::new(),
    };

    if !prefs.allow_remux {
        failure.policy(ReasonCode::RemuxDisallowedByUser);
    }
    match backends.remux {
        BackendState::Available => {}
        BackendState::Missing => failure.backend_missing(ReasonCode::RemuxBackendMissing),
        BackendState::Unknown => failure.backend_unknown(UnknownDimension::BackendRemux),
    }
    let mut reuse_reasons = Vec::new();
    let mut requires_new_job = false;
    match processing_dispatch(&ctx.input.environment) {
        Ok((new_job, reasons)) => {
            requires_new_job = new_job;
            reuse_reasons = reasons;
        }
        Err(other) => failure.merge(other),
    }
    if failure.has_blockers() {
        failure.planned = Some(Box::new(shape));
        return CandidateOutcome::failed(failure);
    }

    let mut reasons = Vec::new();
    if container_unsupported {
        reasons.push(ReasonCode::ContainerUnsupportedByClient);
        reasons.push(ReasonCode::RemuxRequiredForContainer);
    }
    reasons.extend(ctx.audio_reasons.iter().copied());
    reasons.extend(ctx.subtitle.reasons.iter().copied());
    reasons.extend(reuse_reasons);
    CandidateOutcome::Executable(ExecutablePlan {
        shape,
        reasons,
        requires_new_job,
    })
}

fn try_audio_transcode_only(ctx: &Ctx<'_>) -> CandidateOutcome {
    let client = &ctx.input.client;
    let prefs = &ctx.input.preferences;
    let backends = &ctx.input.backends;
    let Some(source) = ctx.source_container.clone() else {
        return CandidateOutcome::failed(CandidateFailure::default());
    };
    if !ctx.has_audio || ctx.audio_copyable() {
        return CandidateOutcome::failed(CandidateFailure::default());
    }

    let mut failure = CandidateFailure::default();
    failure_parts(&mut failure, PlaybackAction::AudioTranscodeOnly);

    match &ctx.video_codec {
        Some(codec) => match client.video_codecs.supports(codec) {
            Support::Supported => {}
            Support::Unsupported => failure.capability(ReasonCode::VideoCodecUnsupportedByClient),
            Support::Unknown => failure.unknown(UnknownDimension::ClientVideoCodec),
        },
        None => failure.unknown(UnknownDimension::MediaVideoCodec),
    }
    let target_container = match choose_target_container(client, Some(&source)) {
        Ok(container) => Some(container),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    for dimension in ctx.limits.copy_unknowns() {
        failure.unknown(dimension);
    }
    if !ctx.limits.constraints.is_empty() {
        failure.capability_many(ctx.limits.reasons.iter().copied());
    }
    check_processing_subtitles(ctx, false, &mut failure);
    let target_audio = match choose_audio_target(client, backends) {
        Ok(codec) => Some(codec),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    let (Some(target_container), Some(target_audio)) = (target_container, target_audio) else {
        return CandidateOutcome::failed(failure);
    };
    if failure.has_blockers() {
        return CandidateOutcome::failed(failure);
    }

    let target = PlaybackTarget {
        container: Some(target_container.clone()),
        video_codec: Some(STREAM_COPY.to_string()),
        audio_codec: Some(target_audio.clone()),
        audio_stream: ctx.audio_stream,
        video_bitrate_bps: None,
        max_width: None,
        max_height: None,
        max_bit_depth: None,
        hdr: None,
        hardware_acceleration: false,
    };
    let legacy_preset = legacy_preset_for(
        &target_container,
        STREAM_COPY,
        Some(&target_audio),
        ctx.audio_codec.as_deref(),
    );
    let shape = PlanShape {
        action: PlaybackAction::AudioTranscodeOnly,
        target,
        legacy_preset,
        constraints: Vec::new(),
    };

    if !prefs.allow_audio_transcode {
        failure.policy(ReasonCode::AudioTranscodeDisallowedByUser);
    }
    if !prefs.allow_remux {
        // Copying the video stream into a new container needs the remux
        // backend, so this fallback is not allowed when remux is forbidden.
        failure.policy(ReasonCode::RemuxDisallowedByUser);
    }
    match backends.remux {
        BackendState::Available => {}
        BackendState::Missing => failure.backend_missing(ReasonCode::RemuxBackendMissing),
        BackendState::Unknown => failure.backend_unknown(UnknownDimension::BackendRemux),
    }
    let mut reuse_reasons = Vec::new();
    let mut requires_new_job = false;
    match processing_dispatch(&ctx.input.environment) {
        Ok((new_job, reasons)) => {
            requires_new_job = new_job;
            reuse_reasons = reasons;
        }
        Err(other) => failure.merge(other),
    }
    if failure.has_blockers() {
        failure.planned = Some(Box::new(shape));
        return CandidateOutcome::failed(failure);
    }

    let mut reasons = Vec::new();
    audio_encode_reason(ctx, &mut reasons);
    reasons.push(ReasonCode::AudioTranscodeRequired);
    if let Some(reason) = container_reason(ctx) {
        reasons.push(reason);
    }
    reasons.extend(ctx.audio_reasons.iter().copied());
    reasons.extend(ctx.subtitle.reasons.iter().copied());
    reasons.extend(reuse_reasons);
    CandidateOutcome::Executable(ExecutablePlan {
        shape,
        reasons,
        requires_new_job,
    })
}

fn try_video_transcode(ctx: &Ctx<'_>) -> CandidateOutcome {
    let client = &ctx.input.client;
    let prefs = &ctx.input.preferences;
    let backends = &ctx.input.backends;
    let mut failure = CandidateFailure::default();
    failure_parts(&mut failure, PlaybackAction::VideoTranscode);

    let video_copyable = ctx.video_copyable();
    let audio_copyable = ctx.audio_copyable();
    let audio_needs_encode = ctx.has_audio && !audio_copyable;
    let burn_in = ctx.subtitle.mode == SubtitleMode::BurnIn;
    let applicable = !video_copyable || burn_in || ctx.remux_needed() || audio_needs_encode;
    if !applicable {
        return CandidateOutcome::failed(CandidateFailure::default());
    }

    for dimension in ctx.limits.unresolvable_unknowns.iter().copied() {
        failure.unknown(dimension);
    }
    if let Some(dimension) = ctx.limits.hdr_unknown {
        failure.unknown(dimension);
    }
    if !ctx.limits.constraints.is_empty() {
        failure.capability_many(ctx.limits.reasons.iter().copied());
    }
    let target_container = match choose_target_container(client, ctx.source_container.as_deref()) {
        Ok(container) => Some(container),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    let target_video = match choose_video_target(client, backends) {
        Ok(codec) => Some(codec),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    let target_audio: Option<Option<String>> = if !ctx.has_audio {
        Some(None)
    } else if audio_copyable {
        Some(Some(STREAM_COPY.to_string()))
    } else {
        match choose_audio_target(client, backends) {
            Ok(codec) => Some(Some(codec)),
            Err(other) => {
                failure.merge(other);
                None
            }
        }
    };
    check_processing_subtitles(ctx, true, &mut failure);

    let (Some(target_container), Some(target_video), Some(target_audio)) =
        (target_container, target_video, target_audio)
    else {
        return CandidateOutcome::failed(failure);
    };
    if failure.has_blockers() {
        return CandidateOutcome::failed(failure);
    }

    let target = PlaybackTarget {
        container: Some(target_container.clone()),
        video_codec: Some(target_video.clone()),
        audio_codec: target_audio,
        audio_stream: ctx.audio_stream,
        video_bitrate_bps: None,
        max_width: None,
        max_height: None,
        max_bit_depth: None,
        hdr: None,
        hardware_acceleration: ctx.hw_accel(),
    };
    let legacy_preset = legacy_preset_for(
        &target_container,
        &target_video,
        target.audio_codec.as_deref(),
        ctx.audio_codec.as_deref(),
    );
    let shape = PlanShape {
        action: PlaybackAction::VideoTranscode,
        target,
        legacy_preset,
        constraints: Vec::new(),
    };

    if !prefs.allow_video_transcode {
        failure.policy(ReasonCode::VideoTranscodeDisallowedByUser);
    }
    if audio_needs_encode && !prefs.allow_audio_transcode {
        failure.policy(ReasonCode::AudioTranscodeDisallowedByUser);
    }
    let mut reuse_reasons = Vec::new();
    let mut requires_new_job = false;
    match processing_dispatch(&ctx.input.environment) {
        Ok((new_job, reasons)) => {
            requires_new_job = new_job;
            reuse_reasons = reasons;
        }
        Err(other) => failure.merge(other),
    }
    if failure.has_blockers() {
        failure.planned = Some(Box::new(shape));
        return CandidateOutcome::failed(failure);
    }

    let mut reasons = Vec::new();
    if video_copyable {
        // Encoding video although the client supports the source codec only
        // happens as a fallback when the remux path is unavailable (backend
        // missing/unknown) or forbidden by the user. The plan performs a real
        // video transcode and does not use the remux backend; a prohibition
        // reason belongs to non-executable outcomes only.
        match backends.remux {
            BackendState::Missing => reasons.push(ReasonCode::RemuxBackendMissing),
            BackendState::Unknown => reasons.push(ReasonCode::RemuxBackendUnknown),
            BackendState::Available => {}
        }
    } else {
        video_encode_reason(ctx, &mut reasons);
    }
    if let Some(reason) = container_reason(ctx) {
        reasons.push(reason);
    }
    if audio_needs_encode {
        audio_encode_reason(ctx, &mut reasons);
        reasons.push(ReasonCode::AudioTranscodeRequired);
    }
    hls_reprocess_reason(ctx, &mut reasons);
    reasons.push(ReasonCode::VideoTranscodeRequired);
    reasons.extend(ctx.audio_reasons.iter().copied());
    reasons.extend(ctx.subtitle.reasons.iter().copied());
    reasons.extend(reuse_reasons);
    CandidateOutcome::Executable(ExecutablePlan {
        shape,
        reasons,
        requires_new_job,
    })
}

fn try_degrade_quality(ctx: &Ctx<'_>) -> CandidateOutcome {
    let client = &ctx.input.client;
    let prefs = &ctx.input.preferences;
    let backends = &ctx.input.backends;
    if ctx.limits.constraints.is_empty() {
        return CandidateOutcome::failed(CandidateFailure::default());
    }
    let mut failure = CandidateFailure::default();
    failure_parts(&mut failure, PlaybackAction::Degrade);

    for dimension in ctx.limits.unresolvable_unknowns.iter().copied() {
        failure.unknown(dimension);
    }
    let audio_copyable = ctx.audio_copyable();
    let audio_needs_encode = ctx.has_audio && !audio_copyable;
    let target_container = match choose_target_container(client, ctx.source_container.as_deref()) {
        Ok(container) => Some(container),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    let target_video = match choose_video_target(client, backends) {
        Ok(codec) => Some(codec),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    let target_audio: Option<Option<String>> = if !ctx.has_audio {
        Some(None)
    } else if audio_copyable {
        Some(Some(STREAM_COPY.to_string()))
    } else {
        match choose_audio_target(client, backends) {
            Ok(codec) => Some(Some(codec)),
            Err(other) => {
                failure.merge(other);
                None
            }
        }
    };
    check_processing_subtitles(ctx, true, &mut failure);

    let (Some(target_container), Some(target_video), Some(target_audio)) =
        (target_container, target_video, target_audio)
    else {
        return CandidateOutcome::failed(failure);
    };
    if failure.has_blockers() {
        return CandidateOutcome::failed(failure);
    }

    let target = PlaybackTarget {
        container: Some(target_container.clone()),
        video_codec: Some(target_video.clone()),
        audio_codec: target_audio,
        audio_stream: ctx.audio_stream,
        video_bitrate_bps: ctx.limits.max_video_bitrate_bps,
        max_width: ctx.limits.max_width,
        max_height: ctx.limits.max_height,
        max_bit_depth: ctx.limits.max_bit_depth,
        hdr: ctx.limits.hdr_target_for_transcode,
        hardware_acceleration: ctx.hw_accel(),
    };
    let legacy_preset = legacy_preset_for(
        &target_container,
        &target_video,
        target.audio_codec.as_deref(),
        ctx.audio_codec.as_deref(),
    );
    let shape = PlanShape {
        action: PlaybackAction::Degrade,
        target,
        legacy_preset,
        constraints: ctx.limits.constraints.clone(),
    };

    if prefs.degrade_acceptance == DegradeAcceptance::Never {
        failure.policy(ReasonCode::DegradeDisallowedByUser);
        failure.reasons.extend(ctx.limits.reasons.iter().copied());
    }
    if !prefs.allow_video_transcode {
        failure.policy(ReasonCode::VideoTranscodeDisallowedByUser);
        failure.reasons.extend(ctx.limits.reasons.iter().copied());
    }
    if audio_needs_encode && !prefs.allow_audio_transcode {
        failure.policy(ReasonCode::AudioTranscodeDisallowedByUser);
    }
    let mut reuse_reasons = Vec::new();
    let mut requires_new_job = false;
    match processing_dispatch(&ctx.input.environment) {
        Ok((new_job, reasons)) => {
            requires_new_job = new_job;
            reuse_reasons = reasons;
        }
        Err(other) => failure.merge(other),
    }
    if failure.has_blockers() {
        failure.planned = Some(Box::new(shape));
        return CandidateOutcome::failed(failure);
    }

    let mut reasons = Vec::new();
    reasons.extend(ctx.limits.reasons.iter().copied());
    if !ctx.video_copyable() {
        video_encode_reason(ctx, &mut reasons);
    }
    if let Some(reason) = container_reason(ctx) {
        reasons.push(reason);
    }
    if audio_needs_encode {
        audio_encode_reason(ctx, &mut reasons);
        reasons.push(ReasonCode::AudioTranscodeRequired);
    }
    hls_reprocess_reason(ctx, &mut reasons);
    reasons.push(ReasonCode::VideoTranscodeRequired);
    reasons.extend(ctx.audio_reasons.iter().copied());
    reasons.extend(ctx.subtitle.reasons.iter().copied());
    reasons.extend(reuse_reasons);
    CandidateOutcome::Executable(ExecutablePlan {
        shape,
        reasons,
        requires_new_job,
    })
}

fn try_audio_only(ctx: &Ctx<'_>, prior_reasons: &[ReasonCode]) -> CandidateOutcome {
    let client = &ctx.input.client;
    let prefs = &ctx.input.preferences;
    let backends = &ctx.input.backends;
    if prefs.degrade_acceptance != DegradeAcceptance::AllowAudioOnly {
        return CandidateOutcome::failed(CandidateFailure::default());
    }
    if !ctx.has_audio {
        return CandidateOutcome::failed(CandidateFailure::default());
    }
    if ctx.subtitle.mode != SubtitleMode::None {
        return CandidateOutcome::failed(CandidateFailure::default());
    }
    let mut failure = CandidateFailure::default();
    failure_parts(&mut failure, PlaybackAction::Degrade);

    let audio_copyable = ctx.audio_copyable();
    let audio_needs_encode = !audio_copyable;
    let target_container = match choose_target_container(client, ctx.source_container.as_deref()) {
        Ok(container) => Some(container),
        Err(other) => {
            failure.merge(other);
            None
        }
    };
    let target_audio = if audio_copyable {
        Some(STREAM_COPY.to_string())
    } else {
        match choose_audio_target(client, backends) {
            Ok(codec) => Some(codec),
            Err(other) => {
                failure.merge(other);
                None
            }
        }
    };
    let (Some(target_container), Some(target_audio)) = (target_container, target_audio) else {
        return CandidateOutcome::failed(failure);
    };

    if audio_needs_encode && !prefs.allow_audio_transcode {
        failure.policy(ReasonCode::AudioTranscodeDisallowedByUser);
    }
    if !prefs.allow_remux {
        // An audio-only output is written through the remux/mux backend, so it
        // is not available when remux is forbidden.
        failure.policy(ReasonCode::RemuxDisallowedByUser);
    }
    match backends.remux {
        BackendState::Available => {}
        BackendState::Missing => failure.backend_missing(ReasonCode::RemuxBackendMissing),
        BackendState::Unknown => failure.backend_unknown(UnknownDimension::BackendRemux),
    }
    let target = PlaybackTarget {
        container: Some(target_container),
        video_codec: None,
        audio_codec: Some(target_audio.clone()),
        audio_stream: ctx.audio_stream,
        video_bitrate_bps: None,
        max_width: None,
        max_height: None,
        max_bit_depth: None,
        hdr: None,
        hardware_acceleration: false,
    };
    let shape = PlanShape {
        action: PlaybackAction::Degrade,
        target,
        legacy_preset: None,
        constraints: vec![DegradeConstraint::AudioOnly],
    };
    let mut reuse_reasons = Vec::new();
    let mut requires_new_job = false;
    match processing_dispatch(&ctx.input.environment) {
        Ok((new_job, reasons)) => {
            requires_new_job = new_job;
            reuse_reasons = reasons;
        }
        Err(other) => failure.merge(other),
    }
    if failure.has_blockers() {
        failure.planned = Some(Box::new(shape));
        return CandidateOutcome::failed(failure);
    }

    let mut reasons = vec![ReasonCode::AudioOnlyDegrade];
    // Earlier candidates may have failed because of a user prohibition. An
    // executable plan must not report a prohibition as its own premise, so
    // only non-prohibition reasons are carried over as context.
    reasons.extend(
        prior_reasons
            .iter()
            .copied()
            .filter(|reason| !is_user_prohibition(*reason)),
    );
    reasons.extend(ctx.audio_reasons.iter().copied());
    if audio_needs_encode {
        audio_encode_reason(ctx, &mut reasons);
        reasons.push(ReasonCode::AudioTranscodeRequired);
    }
    hls_reprocess_reason(ctx, &mut reasons);
    if let Some(reason) = container_reason(ctx) {
        reasons.push(reason);
    }
    reasons.extend(ctx.subtitle.reasons.iter().copied());
    reasons.extend(reuse_reasons);
    CandidateOutcome::Executable(ExecutablePlan {
        shape,
        reasons,
        requires_new_job,
    })
}

// --- direct evaluation -----------------------------------------------------

#[derive(Debug, Default)]
struct DirectEvaluation {
    reasons: Vec<ReasonCode>,
    hard_blocks: Vec<ReasonCode>,
    processing_blocks: Vec<ReasonCode>,
    blocking_unknowns: Vec<UnknownDimension>,
    hls_passthrough: bool,
}

impl DirectEvaluation {
    fn add_unknown(&mut self, dimension: UnknownDimension) {
        self.blocking_unknowns.push(dimension);
    }

    fn tentative(&self) -> bool {
        self.hard_blocks.is_empty()
            && self.processing_blocks.is_empty()
            && !self.blocking_unknowns.is_empty()
    }
}

fn evaluate_direct(ctx: &Ctx<'_>) -> DirectEvaluation {
    let input = ctx.input;
    let prefs = &input.preferences;
    let client = &input.client;
    let mut ev = DirectEvaluation::default();
    let hls_candidate =
        input.media.is_hls && prefs.delivery == DeliveryPreference::Auto && !ctx.switching_audio;
    ev.hls_passthrough = hls_candidate;

    if !prefs.allow_direct {
        ev.hard_blocks.push(ReasonCode::DirectDisallowedByUser);
    }
    if hls_candidate {
        match client.hls {
            Support::Supported => ev.reasons.push(ReasonCode::HlsPassthrough),
            Support::Unsupported => ev.hard_blocks.push(ReasonCode::HlsUnsupportedByClient),
            Support::Unknown => ev.add_unknown(UnknownDimension::ClientHls),
        }
    } else {
        if !input.media.is_hls {
            match &ctx.source_container {
                None => ev.hard_blocks.push(ReasonCode::MediaContainerUnknown),
                Some(container) => match client.containers.supports(container) {
                    Support::Supported => {}
                    Support::Unsupported => ev
                        .hard_blocks
                        .push(ReasonCode::ContainerUnsupportedByClient),
                    Support::Unknown => ev.add_unknown(UnknownDimension::ClientContainer),
                },
            }
        }
        match &ctx.video_codec {
            None => ev.hard_blocks.push(ReasonCode::MediaVideoCodecUnknown),
            Some(codec) => match client.video_codecs.supports(codec) {
                Support::Supported => {}
                Support::Unsupported => ev
                    .hard_blocks
                    .push(ReasonCode::VideoCodecUnsupportedByClient),
                Support::Unknown => ev.add_unknown(UnknownDimension::ClientVideoCodec),
            },
        }
        if ctx.has_audio {
            match &ctx.audio_codec {
                None => ev.hard_blocks.push(ReasonCode::MediaAudioCodecUnknown),
                Some(codec) => match client.audio_codecs.supports(codec) {
                    Support::Supported => {}
                    Support::Unsupported => ev
                        .hard_blocks
                        .push(ReasonCode::AudioCodecUnsupportedByClient),
                    Support::Unknown => ev.add_unknown(UnknownDimension::ClientAudioCodec),
                },
            }
        }
    }

    for dimension in ctx.limits.unresolvable_unknowns.iter().copied() {
        ev.add_unknown(dimension);
    }
    if let Some(dimension) = ctx.limits.hdr_unknown {
        ev.add_unknown(dimension);
    }
    let soft_tone_map_only = ctx.limits.constraints.len() == 1
        && matches!(
            ctx.limits.constraints.first(),
            Some(DegradeConstraint::ToneMapToSdr)
        )
        && ctx.limits.hdr_unknown.is_some();
    if !ctx.limits.constraints.is_empty() && !soft_tone_map_only {
        ev.hard_blocks.extend(ctx.limits.reasons.iter().copied());
    }
    if ctx.switching_audio {
        ev.processing_blocks
            .push(ReasonCode::AudioTrackSwitchRequiresProcessing);
    }
    ev.reasons.extend(ctx.audio_reasons.iter().copied());

    match ctx.subtitle.mode {
        SubtitleMode::None | SubtitleMode::Native => {
            if ctx.subtitle.native_unknown {
                ev.add_unknown(UnknownDimension::ClientSubtitleDisplay);
            }
            ev.reasons.extend(ctx.subtitle.reasons.iter().copied());
        }
        SubtitleMode::Mux | SubtitleMode::BurnIn | SubtitleMode::Unavailable => {
            ev.processing_blocks
                .extend(ctx.subtitle.reasons.iter().copied());
        }
    }
    ev
}

// --- decision assembly -----------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn finalize_decision(
    status: PlaybackStatus,
    action: PlaybackAction,
    target: Option<PlaybackTarget>,
    legacy_preset: Option<LegacyPreset>,
    constraints: Vec<DegradeConstraint>,
    requires_authorization: bool,
    requires_new_job: bool,
    subtitle: SubtitleDelivery,
    subtitle_stream: Option<usize>,
    mut reasons: Vec<ReasonCode>,
    mut unknowns: Vec<UnknownDimension>,
) -> PlaybackDecision {
    reasons.sort_by_key(|reason| reason.as_str());
    reasons.dedup();
    unknowns.sort_by_key(|dimension| dimension.as_str());
    unknowns.dedup();
    let mut constraints = constraints;
    constraints.sort();
    constraints.dedup();
    PlaybackDecision {
        status,
        action,
        target,
        legacy_preset,
        reasons,
        unknowns,
        constraints,
        requires_authorization,
        requires_new_job,
        subtitle,
        subtitle_stream,
    }
}

fn executable_decision(
    ctx: &Ctx<'_>,
    plan: ExecutablePlan,
    subtitle: SubtitleDelivery,
    subtitle_stream: Option<usize>,
) -> PlaybackDecision {
    let mut unknowns = Vec::new();
    if plan.shape.action != PlaybackAction::Direct {
        unknowns.extend(ctx.media_unresolved.iter().copied());
    }
    // Candidate builders block prohibited actions before they can succeed.
    // This final guard makes "an executable plan never reports a user
    // prohibition" a property of the assembly step as well.
    let total_reasons = plan.reasons.len();
    let reasons: Vec<ReasonCode> = plan
        .reasons
        .into_iter()
        .filter(|reason| !is_user_prohibition(*reason))
        .collect();
    debug_assert_eq!(
        reasons.len(),
        total_reasons,
        "executable plan carried a user-prohibition reason"
    );
    finalize_decision(
        PlaybackStatus::Executable,
        plan.shape.action,
        Some(plan.shape.target),
        plan.shape.legacy_preset,
        plan.shape.constraints,
        false,
        plan.requires_new_job,
        subtitle,
        subtitle_stream,
        reasons,
        unknowns,
    )
}

fn failed_decision(ctx: &Ctx<'_>, failure: CandidateFailure) -> PlaybackDecision {
    let (subtitle, subtitle_stream) = subtitle_fields(ctx);
    let mut unknowns = failure.unknowns;
    unknowns.extend(ctx.media_unresolved.iter().copied());
    if failure.probe_resolvable {
        let mut reasons = failure.reasons;
        reasons.push(ReasonCode::ProbeRequired);
        return finalize_decision(
            PlaybackStatus::NeedsProbe,
            PlaybackAction::Direct,
            None,
            None,
            Vec::new(),
            false,
            false,
            subtitle,
            subtitle_stream,
            reasons,
            unknowns,
        );
    }
    let (action, target, legacy_preset, constraints) = match failure.planned {
        Some(shape) => (
            shape.action,
            Some(shape.target),
            shape.legacy_preset,
            shape.constraints,
        ),
        None => (
            failure.attempted.unwrap_or(PlaybackAction::Direct),
            None,
            None,
            Vec::new(),
        ),
    };
    finalize_decision(
        PlaybackStatus::Blocked,
        action,
        target,
        legacy_preset,
        constraints,
        false,
        false,
        subtitle,
        subtitle_stream,
        failure.reasons,
        unknowns,
    )
}

/// Allow a processing attempt when the only missing information is the
/// device's numeric decoder ceilings. Never relax direct-play authorization,
/// an explicit limit, a media/backend unknown, or a processing prohibition.
pub fn decide_processing_trial(input: &PlaybackDecisionInput) -> PlaybackDecision {
    let strict = decide_playback(input);
    if strict.status != PlaybackStatus::NeedsProbe
        || strict.unknowns.is_empty()
        || !strict.unknowns.iter().all(|dimension| {
            matches!(
                dimension,
                UnknownDimension::ClientResolutionLimit
                    | UnknownDimension::ClientBitDepthLimit
                    | UnknownDimension::ClientBitrateLimit
            )
        })
    {
        return strict;
    }
    let mut trial = decide_impl(input, true);
    if trial.status != PlaybackStatus::Executable || trial.action == PlaybackAction::Direct {
        return strict;
    }
    trial
        .reasons
        .extend(strict.unknowns.iter().map(|d| d.reason_code()));
    trial.reasons.sort_by_key(|r| r.as_str());
    trial.reasons.dedup();
    trial.unknowns.extend(strict.unknowns);
    trial.unknowns.sort_by_key(|d| d.as_str());
    trial.unknowns.dedup();
    trial
}

/// Pure playback decision.
pub fn decide_playback(input: &PlaybackDecisionInput) -> PlaybackDecision {
    decide_impl(input, false)
}

fn decide_impl(input: &PlaybackDecisionInput, processing_trial: bool) -> PlaybackDecision {
    let mut ctx = build_ctx(input);
    if let Some(reason) = ctx.audio_blocked {
        return finalize_decision(
            PlaybackStatus::Blocked,
            PlaybackAction::Direct,
            None,
            None,
            Vec::new(),
            false,
            false,
            SubtitleDelivery::None,
            None,
            vec![reason],
            Vec::new(),
        );
    }
    if input.preferences.delivery == DeliveryPreference::HlsPackage {
        return decide_hls_package(&ctx);
    }

    let ev = evaluate_direct(&ctx);
    let (subtitle, subtitle_stream) = subtitle_fields(&ctx);
    let direct_unknowns = |ev: &DirectEvaluation| -> Vec<UnknownDimension> {
        let mut unknowns = ev.blocking_unknowns.clone();
        if !ev.hls_passthrough {
            unknowns.extend(ctx.media_unresolved.iter().copied());
        }
        unknowns
    };

    // 1. Confirmed direct play.
    if ev.hard_blocks.is_empty()
        && ev.processing_blocks.is_empty()
        && ev.blocking_unknowns.is_empty()
    {
        let mut reasons = Vec::new();
        if !ev.hls_passthrough {
            reasons.push(ReasonCode::DirectCompatible);
        }
        reasons.extend(ev.reasons.iter().copied());
        return finalize_decision(
            PlaybackStatus::Executable,
            PlaybackAction::Direct,
            None,
            None,
            Vec::new(),
            false,
            false,
            subtitle,
            subtitle_stream,
            reasons,
            Vec::new(),
        );
    }

    // 2. Authorized trial of the original.
    if ev.tentative() && input.preferences.allow_try_original_on_unknown {
        let mut reasons = vec![ReasonCode::TryOriginalAuthorized];
        reasons.extend(
            ev.blocking_unknowns
                .iter()
                .map(|dimension| dimension.reason_code()),
        );
        reasons.extend(ev.reasons.iter().copied());
        if !ev.hls_passthrough {
            reasons.extend(
                ctx.media_unresolved
                    .iter()
                    .map(|dimension| dimension.reason_code()),
            );
        }
        return finalize_decision(
            PlaybackStatus::Executable,
            PlaybackAction::Direct,
            None,
            None,
            Vec::new(),
            false,
            false,
            subtitle,
            subtitle_stream,
            reasons,
            direct_unknowns(&ev),
        );
    }

    // 3. Processing candidates in priority order.
    if processing_trial {
        // Keep the original capability declarations and all known constraints.
        ctx.limits.unresolvable_unknowns.clear();
    }
    let mut pool: Vec<ReasonCode> = Vec::new();
    pool.extend(ev.reasons.iter().copied());
    pool.extend(ev.hard_blocks.iter().copied());
    pool.extend(ev.processing_blocks.iter().copied());
    pool.extend(ctx.limits.reasons.iter().copied());
    let mut failures: Vec<CandidateFailure> = Vec::new();
    macro_rules! run_candidate {
        ($outcome:expr) => {
            match $outcome {
                CandidateOutcome::Executable(plan) => {
                    return executable_decision(&ctx, plan, subtitle, subtitle_stream);
                }
                CandidateOutcome::Failed(failure) => {
                    pool.extend(failure.reasons.iter().copied());
                    failures.push(failure);
                }
            }
        };
    }
    run_candidate!(try_remux(&ctx));
    run_candidate!(try_audio_transcode_only(&ctx));
    run_candidate!(try_video_transcode(&ctx));
    run_candidate!(try_degrade_quality(&ctx));
    run_candidate!(try_audio_only(&ctx, &pool));

    // 4. No executable plan.
    let probe_resolvable =
        failures.iter().any(|failure| failure.probe_resolvable) || !ev.blocking_unknowns.is_empty();
    let mut unknowns = direct_unknowns(&ev);
    for failure in &failures {
        unknowns.extend(failure.unknowns.iter().copied());
    }

    if ev.tentative() {
        let mut reasons: Vec<ReasonCode> = ev
            .blocking_unknowns
            .iter()
            .map(|dimension| dimension.reason_code())
            .collect();
        reasons.extend(ev.reasons.iter().copied());
        if !ev.hls_passthrough {
            reasons.extend(
                ctx.media_unresolved
                    .iter()
                    .map(|dimension| dimension.reason_code()),
            );
        }
        reasons.push(ReasonCode::TryOriginalRequiresAuthorization);
        return finalize_decision(
            PlaybackStatus::NeedsAuthorization,
            PlaybackAction::Direct,
            None,
            None,
            Vec::new(),
            true,
            false,
            subtitle,
            subtitle_stream,
            reasons,
            unknowns,
        );
    }

    if probe_resolvable {
        pool.push(ReasonCode::ProbeRequired);
        return finalize_decision(
            PlaybackStatus::NeedsProbe,
            PlaybackAction::Direct,
            None,
            None,
            Vec::new(),
            false,
            false,
            subtitle,
            subtitle_stream,
            pool,
            unknowns,
        );
    }

    let planned = failures.iter().find_map(|failure| failure.planned.clone());
    let (action, target, legacy_preset, constraints) = match planned {
        Some(shape) => (
            shape.action,
            Some(shape.target),
            shape.legacy_preset,
            shape.constraints,
        ),
        None => {
            let action = failures
                .iter()
                .filter(|failure| !failure.capability_blocked)
                .find_map(|failure| failure.attempted)
                .unwrap_or(PlaybackAction::Direct);
            // The only candidate that reports `Degrade` without a planned
            // shape is the audio-only fallback failing before it can build a
            // target (for example when no audio encoder is confirmed). Report
            // its constraint so a blocked Degrade decision is still explicit
            // about what was attempted.
            let constraints = if action == PlaybackAction::Degrade {
                vec![DegradeConstraint::AudioOnly]
            } else {
                Vec::new()
            };
            (action, None, None, constraints)
        }
    };
    finalize_decision(
        PlaybackStatus::Blocked,
        action,
        target,
        legacy_preset,
        constraints,
        false,
        false,
        subtitle,
        subtitle_stream,
        pool,
        unknowns,
    )
}

fn decide_hls_package(ctx: &Ctx<'_>) -> PlaybackDecision {
    let input = ctx.input;
    let client = &input.client;
    let prefs = &input.preferences;
    let backends = &input.backends;
    let (subtitle, subtitle_stream) = subtitle_fields(ctx);
    let mut failure = CandidateFailure::default();
    failure_parts(&mut failure, PlaybackAction::VideoTranscode);

    match client.hls {
        Support::Supported => {}
        Support::Unsupported => failure.capability(ReasonCode::HlsUnsupportedByClient),
        Support::Unknown => failure.unknown(UnknownDimension::ClientHls),
    }
    match client.video_codecs.supports("h264") {
        Support::Supported => {}
        Support::Unsupported => failure.capability(ReasonCode::VideoCodecUnsupportedByClient),
        Support::Unknown => failure.unknown(UnknownDimension::ClientVideoCodec),
    }
    if ctx.has_audio {
        match client.audio_codecs.supports("aac") {
            Support::Supported => {}
            Support::Unsupported => failure.capability(ReasonCode::AudioCodecUnsupportedByClient),
            Support::Unknown => failure.unknown(UnknownDimension::ClientAudioCodec),
        }
    }
    match backends.hls_packaging {
        BackendState::Available => {}
        BackendState::Missing => failure.backend_missing(ReasonCode::HlsPackagingBackendMissing),
        BackendState::Unknown => failure.backend_unknown(UnknownDimension::BackendHlsPackaging),
    }
    match ctx.subtitle.mode {
        SubtitleMode::None => {}
        SubtitleMode::Native => {
            if ctx.subtitle.native_unknown {
                for dimension in &ctx.subtitle.unknowns {
                    match dimension {
                        UnknownDimension::ClientSubtitleDisplay => failure.unknown(*dimension),
                        _ => failure.backend_unknown(*dimension),
                    }
                }
            }
        }
        SubtitleMode::BurnIn => match backends.subtitle_burn_in {
            BackendState::Available => {}
            BackendState::Missing => {
                failure.backend_missing(ReasonCode::SubtitleBurnInBackendMissing)
            }
            BackendState::Unknown => {
                failure.backend_unknown(UnknownDimension::BackendSubtitleBurnIn)
            }
        },
        SubtitleMode::Mux | SubtitleMode::Unavailable => {
            if ctx.subtitle.probe_resolvable {
                for dimension in &ctx.subtitle.unknowns {
                    failure.unknown(*dimension);
                }
                failure.reasons.extend(ctx.subtitle.reasons.iter().copied());
            } else {
                failure.capability_many(ctx.subtitle.reasons.iter().copied());
            }
        }
    }
    for dimension in ctx.limits.unresolvable_unknowns.iter().copied() {
        failure.unknown(dimension);
    }
    let mut constraints: Vec<DegradeConstraint> = Vec::new();
    let mut constraint_reasons: Vec<ReasonCode> = Vec::new();
    for constraint in &ctx.limits.constraints {
        if !matches!(constraint, DegradeConstraint::ToneMapToSdr) {
            constraints.push(constraint.clone());
        }
    }
    for reason in &ctx.limits.reasons {
        if !matches!(
            reason,
            ReasonCode::HdrToneMappedToSdr | ReasonCode::MediaHdrUnknown
        ) {
            constraint_reasons.push(*reason);
        }
    }
    if input.media.hdr != HdrFormat::Sdr {
        constraints.push(DegradeConstraint::ToneMapToSdr);
        constraint_reasons.push(ReasonCode::HdrToneMappedToSdr);
        if input.media.hdr == HdrFormat::Unknown {
            constraint_reasons.push(ReasonCode::MediaHdrUnknown);
        }
    }
    if !constraints.is_empty() && prefs.degrade_acceptance == DegradeAcceptance::Never {
        failure.policy(ReasonCode::DegradeDisallowedByUser);
        failure.reasons.extend(constraint_reasons.iter().copied());
    }
    // HLS packaging re-encodes video to H.264 and, when the media has audio, to
    // AAC (the packaging backend includes those encoders). Explicit HLS
    // delivery therefore never overrides the user's transcode prohibitions:
    // there is no no-transcode packaging path in this model.
    if !prefs.allow_video_transcode {
        failure.policy(ReasonCode::VideoTranscodeDisallowedByUser);
        failure.reasons.extend(constraint_reasons.iter().copied());
    }
    if ctx.has_audio && !prefs.allow_audio_transcode {
        failure.policy(ReasonCode::AudioTranscodeDisallowedByUser);
    }
    let action = if constraints.is_empty() {
        PlaybackAction::VideoTranscode
    } else {
        PlaybackAction::Degrade
    };
    let target = PlaybackTarget {
        container: Some("hls".to_string()),
        video_codec: Some("h264".to_string()),
        audio_codec: if ctx.has_audio {
            Some("aac".to_string())
        } else {
            None
        },
        audio_stream: ctx.audio_stream,
        video_bitrate_bps: ctx.limits.max_video_bitrate_bps,
        max_width: ctx.limits.max_width,
        max_height: ctx.limits.max_height,
        max_bit_depth: ctx.limits.max_bit_depth,
        hdr: Some(HdrFormat::Sdr),
        hardware_acceleration: false,
    };
    let shape = PlanShape {
        action,
        target,
        legacy_preset: None,
        constraints: constraints.clone(),
    };
    if failure.has_blockers() {
        if failure.planned.is_none() && !failure.capability_blocked {
            failure.planned = Some(Box::new(shape));
        }
        return failed_decision(ctx, failure);
    }
    let (requires_new_job, reuse_reasons) = match processing_dispatch(&input.environment) {
        Ok((new_job, reasons)) => (new_job, reasons),
        Err(other) => {
            failure.merge(other);
            failure.planned = Some(Box::new(shape));
            return failed_decision(ctx, failure);
        }
    };

    let mut reasons = vec![
        ReasonCode::HlsPackagingRequired,
        ReasonCode::VideoTranscodeRequired,
    ];
    if ctx.has_audio {
        reasons.push(ReasonCode::AudioTranscodeRequired);
    }
    reasons.extend(constraint_reasons);
    reasons.extend(ctx.audio_reasons.iter().copied());
    reasons.extend(ctx.subtitle.reasons.iter().copied());
    reasons.extend(reuse_reasons);
    finalize_decision(
        PlaybackStatus::Executable,
        action,
        Some(shape.target),
        None,
        shape.constraints,
        false,
        requires_new_job,
        subtitle,
        subtitle_stream,
        reasons,
        ctx.media_unresolved.clone(),
    )
}

impl PlaybackStatus {
    /// Stable name for diagnostics; identical to the serialized form.
    pub fn as_str(self) -> &'static str {
        match self {
            PlaybackStatus::Executable => "executable",
            PlaybackStatus::NeedsAuthorization => "needs_authorization",
            PlaybackStatus::NeedsProbe => "needs_probe",
            PlaybackStatus::Blocked => "blocked",
        }
    }
}

impl PlaybackAction {
    /// Stable name for diagnostics; identical to the serialized form.
    pub fn as_str(self) -> &'static str {
        match self {
            PlaybackAction::Direct => "direct",
            PlaybackAction::Remux => "remux",
            PlaybackAction::AudioTranscodeOnly => "audio_transcode_only",
            PlaybackAction::VideoTranscode => "video_transcode",
            PlaybackAction::Degrade => "degrade",
        }
    }
}

// <<< T04/04a pure decision layer end

// >>> T04/04a bypass adapter begin
//
// Bypass-only helpers: they translate the legacy `Media` row into plain facts
// and compare the old helpers with the new pure decision under the legacy
// default-browser profile. Nothing here is used by the pure layer, by the
// playback route, or by any route; the old path stays the default.

/// Legacy default-browser capability profile.
///
/// It reproduces what the old helpers assumed: H.264/VP8/VP9 video,
/// AAC/MP3/Opus/Vorbis audio, MP4/M4V/WebM containers, SDR, no resolution,
/// bit-depth or bitrate ceiling, and HLS passthrough. HDR, resolution and bit
/// depth limits are `Unlimited` because the old policy never checked them.
pub fn legacy_browser_capabilities() -> ClientPlaybackCapabilities {
    ClientPlaybackCapabilities {
        containers: SupportList::Supported(vec![
            "mp4".to_string(),
            "m4v".to_string(),
            "webm".to_string(),
        ]),
        video_codecs: SupportList::Supported(vec![
            "h264".to_string(),
            "vp8".to_string(),
            "vp9".to_string(),
        ]),
        audio_codecs: SupportList::Supported(vec![
            "aac".to_string(),
            "mp3".to_string(),
            "opus".to_string(),
            "vorbis".to_string(),
        ]),
        hdr: SupportList::Supported(vec!["sdr".to_string()]),
        max_width: DeclaredLimit::Unlimited,
        max_height: DeclaredLimit::Unlimited,
        max_bit_depth: DeclaredLimit::Unlimited,
        max_bitrate_bps: DeclaredLimit::Unlimited,
        embedded_subtitles: Support::Unsupported,
        sidecar_subtitles: Support::Unsupported,
        hls: Support::Supported,
    }
}

/// Legacy processing backends: FFmpeg remux, AAC/MP3 audio encoders,
/// libx264 video encoder and HLS packaging confirmed available; subtitle
/// burn-in confirmed missing; hardware acceleration left undeclared because
/// the old policy never depended on it.
pub fn legacy_browser_backends() -> ProcessingBackends {
    ProcessingBackends {
        remux: BackendState::Available,
        audio_encoders: SupportList::Supported(vec!["aac".to_string(), "mp3".to_string()]),
        video_encoders: SupportList::Supported(vec!["h264".to_string()]),
        hardware_acceleration: BackendState::Unknown,
        subtitle_burn_in: BackendState::Missing,
        hls_packaging: BackendState::Available,
    }
}

/// Translate a legacy `Media` row into plain facts for bypass comparison.
///
/// The old schema has no HDR, bit-depth or per-track facts. This adapter maps
/// those to the assumptions the old policy implicitly made: SDR, 8-bit, no
/// track list. It is bypass-only and must not be used as a decision input in
/// production; the pure layer itself accepts explicit facts only.
pub fn media_facts_from_media(media: &Media) -> MediaFacts {
    MediaFacts {
        container: extension(media),
        filename: Some(media.filename.clone()),
        is_hls: is_hls(media),
        video_codec: media.video_codec.clone(),
        audio_codec: media.audio_codec.clone(),
        width: media.width.and_then(|value| u32::try_from(value).ok()),
        height: media.height.and_then(|value| u32::try_from(value).ok()),
        // Legacy assumptions: the old row type has no HDR or bit-depth field.
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        pixel_format: None,
        profile: None,
        video_bitrate_bps: None,
        total_bitrate_bps: media.bitrate.and_then(|value| u64::try_from(value).ok()),
        duration_secs: media.duration,
        file_size_bytes: u64::try_from(media.file_size).ok(),
        audio_tracks: Vec::new(),
        subtitle_tracks: Vec::new(),
    }
}

/// Bypass input for one `Media` row under the legacy default-browser profile
/// with default preferences and an unrestricted environment.
pub fn legacy_browser_input(media: &Media) -> PlaybackDecisionInput {
    PlaybackDecisionInput {
        media: media_facts_from_media(media),
        client: legacy_browser_capabilities(),
        backends: legacy_browser_backends(),
        network: NetworkConditions::default(),
        preferences: PlaybackPreferences::default(),
        environment: PlaybackEnvironment::default(),
    }
}

/// Old-versus-new comparison row for one `Media` row under the legacy profile.
///
/// The old fields come from the untouched helpers above; the decision comes
/// from [`decide_playback`] with [`legacy_browser_input`]. No route, job or
/// file is touched.
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyPlaybackComparison {
    /// Old `is_hls` result.
    pub old_hls: bool,
    /// Old `direct_play_supported` result.
    pub old_direct_play_supported: bool,
    /// What the old playback route actually does first: HLS or direct play.
    pub old_effective_direct: bool,
    /// Old `preferred_preset` result (even when direct play wins).
    pub old_preferred_preset: &'static str,
    /// Old `playback_mode` result.
    pub old_playback_mode: PlaybackMode,
    /// Old `playback_mode` rendered as its stable string.
    pub old_playback_mode_str: &'static str,
    /// New pure decision under the legacy profile.
    pub decision: PlaybackDecision,
}

impl LegacyPlaybackComparison {
    /// The old effective action: HLS/direct wins first, otherwise the old
    /// playback mode (`direct` / `remux` / `transcode`).
    pub fn old_effective_action(&self) -> &'static str {
        if self.old_hls || self.old_direct_play_supported {
            "direct"
        } else {
            self.old_playback_mode_str
        }
    }

    /// The old preset that would actually be executed, or `None` when the old
    /// path returns direct play.
    pub fn old_effective_preset(&self) -> Option<&'static str> {
        if self.old_hls || self.old_direct_play_supported {
            None
        } else {
            Some(self.old_preferred_preset)
        }
    }
}

/// Run the old helpers and the new pure decision side by side for one `Media`
/// row under the legacy default-browser profile.
pub fn compare_legacy_playback(media: &Media) -> LegacyPlaybackComparison {
    let old_hls = is_hls(media);
    let old_direct_play_supported = direct_play_supported(media);
    let old_playback_mode = playback_mode(
        media.video_codec.as_deref(),
        media.audio_codec.as_deref(),
        &media.filename,
    );
    let old_preferred_preset = preferred_preset(media);
    let decision = decide_playback(&legacy_browser_input(media));
    LegacyPlaybackComparison {
        old_hls,
        old_direct_play_supported,
        old_effective_direct: old_hls || old_direct_play_supported,
        old_preferred_preset,
        old_playback_mode,
        old_playback_mode_str: old_playback_mode.as_str(),
        decision,
    }
}

// <<< T04/04a bypass adapter end
