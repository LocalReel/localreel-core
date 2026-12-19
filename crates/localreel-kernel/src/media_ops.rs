use std::env;
#[cfg(windows)]
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{KernelError, Result};

/// What the installed ffmpeg/ffprobe pair can do.
///
/// A full ffmpeg build is ~100 MB, which is a real cost on a Windows first
/// install or a small NAS. Probing only needs `ffprobe`, so a "probe-only"
/// install is a supported configuration: the library is catalogued, posters are
/// generated, and nothing encodes until a full ffmpeg appears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FfmpegCapability {
    /// ffmpeg and ffprobe: probing, thumbnails, transcodes and HLS.
    Full,
    /// ffprobe only: the library can be scanned and catalogued, nothing encodes.
    ProbeOnly,
    /// Neither binary is usable.
    Missing,
}

impl FfmpegCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ProbeOnly => "probe-only",
            Self::Missing => "missing",
        }
    }

    /// Whether thumbnails, transcodes and HLS packaging are possible.
    pub const fn can_transcode(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Whether a file can be probed (scan metadata, thumbnails aside).
    pub const fn can_probe(self) -> bool {
        matches!(self, Self::Full | Self::ProbeOnly)
    }
}

/// One stream reported by `ffprobe`.
///
/// Everything the track menu needs: which audio streams exist, what language the
/// container says they are, and whether one is marked default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeStream {
    /// ffmpeg stream index, the value `-map 0:<index>` expects.
    pub index: i64,
    /// `video`, `audio`, `subtitle`, `data`, ...
    pub codec_type: String,
    pub codec_name: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub is_default: bool,
    pub is_forced: bool,
}

/// Metadata extracted from `ffprobe`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub duration: Option<f64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate: Option<i64>,
    /// Every stream, in container order.
    pub streams: Vec<ProbeStream>,
}

/// Why a probe did not produce metadata.
///
/// A probe only reports facts about the input or why reading it failed. It is
/// never authoritative about whether the file still exists: only a storage walk
/// can decide that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeFailureKind {
    /// The executable could not be started (missing, not executable, ...).
    SpawnFailed,
    /// The tool or the input is temporarily busy.
    Busy,
    /// The probe exceeded its time budget.
    Timeout,
    /// The caller canceled the probe.
    Canceled,
    /// The input is malformed or the installed tool cannot decode it.
    Unsupported,
    /// The tool ran, but its output was not usable metadata.
    InvalidOutput,
    /// Any other tool-side failure.
    ToolFailed,
}

impl ProbeFailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpawnFailed => "spawn-failed",
            Self::Busy => "busy",
            Self::Timeout => "timeout",
            Self::Canceled => "canceled",
            Self::Unsupported => "unsupported",
            Self::InvalidOutput => "invalid-output",
            Self::ToolFailed => "tool-failed",
        }
    }

    /// Only temporary conditions may consume the bounded job retry budget.
    /// Missing tools, corrupt inputs and bad output would fail identically on
    /// every attempt, so they are reported once and left for a later scan.
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Busy | Self::Timeout)
    }
}

/// A classified probe failure. `message` is safe to show to a signed-in user;
/// `detail` carries local paths and tool stderr and is never serialized into a
/// job result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeFailure {
    pub kind: ProbeFailureKind,
    pub message: String,
    #[serde(skip)]
    pub detail: Option<String>,
}

impl ProbeFailure {
    pub fn new(kind: ProbeFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn into_kernel_error(self) -> KernelError {
        match self.detail {
            Some(detail) => KernelError::media_detail(self.message, detail),
            None => KernelError::Media(self.message),
        }
    }
}

/// Input to one ffprobe/ffmpeg invocation.
///
/// Local files are opened directly. Remote sources are served by the host's own
/// stream endpoint (`/api/v1/media/<id>/stream`), which supports byte ranges, so
/// ffmpeg reads remote media without downloading it first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaInput {
    Path(PathBuf),
    Url(String),
}

impl MediaInput {
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::Path(path.into())
    }

    pub fn url(url: impl Into<String>) -> Self {
        Self::Url(url.into())
    }

    pub fn is_url(&self) -> bool {
        matches!(self, Self::Url(_))
    }

    pub fn display(&self) -> String {
        match self {
            Self::Path(path) => path.display().to_string(),
            Self::Url(url) => url.clone(),
        }
    }

    fn as_os(&self) -> std::ffi::OsString {
        match self {
            Self::Path(path) => path.as_os_str().to_owned(),
            Self::Url(url) => url.into(),
        }
    }
}

/// Hardware acceleration requested for transcoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HwAccel {
    /// Use the best encoder this machine actually has, else the CPU.
    #[default]
    Auto,
    /// Always encode on the CPU.
    None,
    Nvenc,
    Qsv,
    Vaapi,
    Videotoolbox,
}

/// `(accelerator, codec family, ffmpeg encoder name)`.
const HARDWARE_ENCODERS: &[(HwAccel, &str, &str)] = &[
    (HwAccel::Nvenc, "h264", "h264_nvenc"),
    (HwAccel::Nvenc, "hevc", "hevc_nvenc"),
    (HwAccel::Qsv, "h264", "h264_qsv"),
    (HwAccel::Qsv, "hevc", "hevc_qsv"),
    (HwAccel::Vaapi, "h264", "h264_vaapi"),
    (HwAccel::Vaapi, "hevc", "hevc_vaapi"),
    (HwAccel::Videotoolbox, "h264", "h264_videotoolbox"),
    (HwAccel::Videotoolbox, "hevc", "hevc_videotoolbox"),
];

impl HwAccel {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "none" | "off" | "cpu" => Some(Self::None),
            "nvenc" => Some(Self::Nvenc),
            "qsv" => Some(Self::Qsv),
            "vaapi" => Some(Self::Vaapi),
            "videotoolbox" => Some(Self::Videotoolbox),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Nvenc => "nvenc",
            Self::Qsv => "qsv",
            Self::Vaapi => "vaapi",
            Self::Videotoolbox => "videotoolbox",
        }
    }

    /// The ffmpeg encoder that implements this accelerator for `video_codec`.
    ///
    /// Presets name an encoder (`libx264`), not a codec family, so both spellings
    /// are accepted. `copy` and codecs nobody accelerates return `None`, which
    /// keeps the CPU path in charge.
    pub fn encoder_for(self, video_codec: &str) -> Option<&'static str> {
        let family = match video_codec {
            "h264" | "libx264" | "x264" => "h264",
            "hevc" | "h265" | "libx265" | "x265" => "hevc",
            _ => return None,
        };
        HARDWARE_ENCODERS
            .iter()
            .find(|(accel, codec, _)| *accel == self && *codec == family)
            .map(|(_, _, name)| *name)
    }
}

/// Options for one transcode. Extend this instead of growing the argument list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscodeOptions {
    /// The accelerator to use. `Auto` must be resolved before it gets here.
    pub hwaccel: HwAccel,
    /// ffmpeg stream index of the audio track to keep.
    ///
    /// `None` means "the first audio track" — the behaviour every earlier
    /// release had, which keeps the existing variant names valid.
    pub audio_stream: Option<usize>,
}

/// Everything one transcode needs besides the input, output and preset.
#[derive(Debug, Clone, Copy)]
pub struct TranscodeRequest<'a> {
    pub options: TranscodeOptions,
    /// Source length, used to turn ffmpeg's progress into a 0..1 ratio.
    pub duration_secs: Option<f64>,
    /// Polled while ffmpeg runs; set it to stop the encode.
    pub cancel: &'a AtomicBool,
}

/// Everything one HLS packaging run needs.
#[derive(Debug, Clone, Copy)]
pub struct HlsRequest<'a> {
    pub segment_secs: u32,
    pub duration_secs: Option<f64>,
    /// ffmpeg stream index of the audio to keep; `None` keeps the first track.
    pub audio_stream: Option<usize>,
    pub cancel: &'a AtomicBool,
}

/// The encoders an ffmpeg build reports.
///
/// `ffmpeg -encoders` is the only portable way to know whether `h264_nvenc`
/// exists on this machine; the list is parsed once per process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncoderSet {
    names: std::collections::BTreeSet<String>,
    /// True when the table came from an actual `ffmpeg -encoders` run. An
    /// unread table (`Default`) means "not known", never "no encoders".
    known: bool,
}

impl EncoderSet {
    /// Parse the table printed by `ffmpeg -hide_banner -encoders`.
    pub fn parse(text: &str) -> Self {
        let mut names = std::collections::BTreeSet::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(_flags) = fields.next() else {
                continue;
            };
            let Some(name) = fields.next() else {
                continue;
            };
            if name.len() > 1
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
            {
                names.insert(name.to_string());
            }
        }
        Self { names, known: true }
    }

    pub fn has(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// True when the table was actually read from `ffmpeg -encoders`.
    pub fn is_known(&self) -> bool {
        self.known
    }

    /// The first accelerator this build supports on this platform.
    pub fn hardware(&self) -> Option<HwAccel> {
        // VAAPI is a Linux interface and VideoToolbox is Apple's; asking for
        // them elsewhere only produces a failed transcode.
        let candidates: &[HwAccel] = if cfg!(target_os = "linux") {
            &[HwAccel::Nvenc, HwAccel::Qsv, HwAccel::Vaapi]
        } else if cfg!(target_os = "macos") {
            &[HwAccel::Videotoolbox]
        } else {
            &[HwAccel::Nvenc, HwAccel::Qsv]
        };
        candidates.iter().copied().find(|accel| {
            accel
                .encoder_for("h264")
                .is_some_and(|encoder| self.has(encoder))
        })
    }
}

/// Resolve a configured preference against what the build can do.
pub fn resolve_hwaccel(preference: HwAccel, encoders: &EncoderSet) -> HwAccel {
    match preference {
        HwAccel::None => HwAccel::None,
        HwAccel::Auto => encoders.hardware().unwrap_or(HwAccel::None),
        explicit => {
            let usable = explicit
                .encoder_for("h264")
                .is_some_and(|encoder| encoders.has(encoder));
            if usable {
                explicit
            } else {
                HwAccel::None
            }
        }
    }
}

/// Whether ffmpeg's failure looks like "this machine cannot do hardware
/// encoding" rather than "this file is broken".
///
/// Only these failures are retried on the CPU: retrying a corrupt input would
/// just fail twice and hide the real error.
pub fn is_hardware_failure(stderr: &str) -> bool {
    const MARKERS: &[&str] = &[
        "no capable devices",
        "cannot load",
        "invalid device",
        "device not found",
        "failed to initialise",
        "hardware accelerator failed",
        "impossible to convert between the formats",
    ];
    let lower = stderr.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Typed transcode profile. Extensions never pass raw ffmpeg argv; they pick a
/// named preset that the host knows how to execute.
#[derive(Debug, Clone)]
pub struct TranscodePreset {
    pub name: String,
    pub video_codec: String,
    pub audio_codec: String,
    pub crf: u8,
    pub speed: String,
    pub audio_bitrate: String,
}

impl Default for TranscodePreset {
    fn default() -> Self {
        Self {
            name: "h264_aac".to_string(),
            video_codec: "libx264".to_string(),
            audio_codec: "aac".to_string(),
            crf: 23,
            speed: "veryfast".to_string(),
            audio_bitrate: "160k".to_string(),
        }
    }
}

/// Typed media operations backed by external `ffmpeg`/`ffprobe`.
///
/// All calls have a timeout and a cancellation flag, and children are killed on
/// timeout/cancel. This is the only place in the workspace that spawns ffmpeg.
#[derive(Debug, Clone)]
pub struct MediaOps {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    probe_timeout: Duration,
    thumbnail_timeout: Duration,
    transcode_timeout: Duration,
    /// Configured preference; resolved against [`MediaOps::encoders`].
    hwaccel_preference: HwAccel,
    /// `ffmpeg -encoders`, detected once (the call costs a spawn).
    encoders: Arc<std::sync::OnceLock<EncoderSet>>,
    /// `ffmpeg -filters`, detected once (tone-map capability).
    filters: Arc<std::sync::OnceLock<FilterSet>>,
}

impl MediaOps {
    pub fn new(
        ffmpeg: PathBuf,
        ffprobe: PathBuf,
        probe_timeout: Duration,
        thumbnail_timeout: Duration,
        transcode_timeout: Duration,
    ) -> Self {
        Self {
            ffmpeg,
            ffprobe,
            probe_timeout,
            thumbnail_timeout,
            transcode_timeout,
            hwaccel_preference: HwAccel::Auto,
            encoders: Arc::new(std::sync::OnceLock::new()),
            filters: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Choose how hardware acceleration is picked (`auto` by default).
    pub fn with_hwaccel(mut self, preference: HwAccel) -> Self {
        self.hwaccel_preference = preference;
        self
    }

    /// The encoders this ffmpeg build reports, detected on first use.
    pub fn encoders(&self) -> &EncoderSet {
        self.encoders.get_or_init(|| self.detect_encoders())
    }

    /// The filters this ffmpeg build reports, detected on first use.
    pub fn filters(&self) -> &FilterSet {
        self.filters.get_or_init(|| self.detect_filters())
    }

    /// The verified processing capabilities of this installation.
    ///
    /// Checks the binary pair and reads the cached encoder/filter tables (one
    /// spawn each on first use). Only confirmed capabilities are `Available`.
    pub fn capabilities(&self) -> MediaBackendCapabilities {
        describe_capabilities(self.capability(), self.encoders(), self.filters())
    }

    /// The accelerator to use right now: the configured one when it works,
    /// otherwise the best available, otherwise the CPU.
    pub fn hwaccel(&self) -> HwAccel {
        resolve_hwaccel(self.hwaccel_preference, self.encoders())
    }

    fn detect_encoders(&self) -> EncoderSet {
        if !command_available(&self.ffmpeg) {
            return EncoderSet::default();
        }
        let mut command = binary_command(&self.ffmpeg);
        command.args(["-hide_banner", "-encoders"]);
        match run_capture(
            &mut command,
            Duration::from_secs(10),
            &AtomicBool::new(false),
        ) {
            Ok(output) if output.status_success => {
                EncoderSet::parse(&String::from_utf8_lossy(&output.stdout))
            }
            Ok(_) | Err(_) => EncoderSet::default(),
        }
    }

    fn detect_filters(&self) -> FilterSet {
        if !command_available(&self.ffmpeg) {
            return FilterSet::default();
        }
        let mut command = binary_command(&self.ffmpeg);
        command.args(["-hide_banner", "-filters"]);
        match run_capture(
            &mut command,
            Duration::from_secs(10),
            &AtomicBool::new(false),
        ) {
            Ok(output) if output.status_success => {
                FilterSet::parse(&String::from_utf8_lossy(&output.stdout))
            }
            Ok(_) | Err(_) => FilterSet::default(),
        }
    }

    /// Build with ffmpeg/ffprobe discovery.
    ///
    /// Explicit config/PATH wins; otherwise look next to the executable, in
    /// `ffmpeg/bin`, `tools/ffmpeg/bin`, and `LOCALREEL_FFMPEG_DIR`. This keeps
    /// a portable package working when ffmpeg is shipped beside `localreel.exe`
    /// without requiring PATH changes.
    pub fn discover(
        ffmpeg: PathBuf,
        ffprobe: PathBuf,
        probe_timeout: Duration,
        thumbnail_timeout: Duration,
        transcode_timeout: Duration,
    ) -> Self {
        let (ffmpeg, ffprobe) = discover_binaries(&ffmpeg, &ffprobe);
        Self::new(
            ffmpeg,
            ffprobe,
            probe_timeout,
            thumbnail_timeout,
            transcode_timeout,
        )
    }

    pub fn ffmpeg_path(&self) -> &Path {
        &self.ffmpeg
    }

    pub fn ffprobe_path(&self) -> &Path {
        &self.ffprobe
    }

    pub fn available(&self) -> bool {
        self.capability().can_transcode()
    }

    /// What the resolved binaries can actually do.
    pub fn capability(&self) -> FfmpegCapability {
        capability_from(
            command_available(&self.ffmpeg),
            command_available(&self.ffprobe),
        )
    }

    pub fn probe(&self, input: &MediaInput, cancel: &AtomicBool) -> Result<ProbeResult> {
        self.probe_classified(input, cancel)
            .map_err(ProbeFailure::into_kernel_error)
    }

    /// Probe while preserving the distinction between temporary tool failures
    /// and failures that say nothing about the file's existence.
    pub fn probe_classified(
        &self,
        input: &MediaInput,
        cancel: &AtomicBool,
    ) -> std::result::Result<ProbeResult, ProbeFailure> {
        let mut command = binary_command(&self.ffprobe);
        command.args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ]);
        command.arg(input.as_os());
        let output = run_capture_raw(&mut command, self.probe_timeout, cancel)
            .map_err(probe_failure_from_command)?;
        if !output.status_success {
            let stderr = tail_text(&output.stderr, 4096);
            return Err(ProbeFailure::new(
                classify_probe_stderr(&stderr),
                "ffprobe could not read this file",
            )
            // The input path and ffprobe's stderr are diagnostics: the
            // response body gets the summary, the administrator gets the
            // rest.
            .with_detail(format!("input={}; stderr: {stderr}", input.display())));
        }
        parse_probe_json(&output.stdout).map_err(|error| {
            ProbeFailure::new(
                ProbeFailureKind::InvalidOutput,
                "ffprobe returned invalid metadata",
            )
            .with_detail(error.to_string())
        })
    }

    pub fn thumbnail(
        &self,
        input: &MediaInput,
        output: &Path,
        at_secs: f64,
        width: u32,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Never let an old image make a zero-frame ffmpeg run look successful.
        if output.exists() {
            std::fs::remove_file(output)?;
        }
        let mut command = binary_command(&self.ffmpeg);
        command
            .args(["-y", "-v", "error", "-ss"])
            .arg(format!("{at_secs:.3}"))
            .arg("-i")
            .arg(input.as_os())
            .args(["-frames:v", "1", "-vf"])
            .arg(format!("scale={width}:-1"))
            .args(["-q:v", "5"])
            .arg(output);
        let result = run_capture(&mut command, self.thumbnail_timeout, cancel);
        match result {
            Ok(captured) if captured.status_success => {
                if std::fs::metadata(output).is_ok_and(|meta| meta.len() > 0) {
                    Ok(())
                } else {
                    Err(KernelError::Media(
                        "ffmpeg generated no thumbnail frame".into(),
                    ))
                }
            }
            Ok(output) => Err(KernelError::media_detail(
                "ffmpeg could not generate a thumbnail",
                format!(
                    "input={}; stderr: {}",
                    input.display(),
                    tail_text(&output.stderr, 4096)
                ),
            )),
            Err(error) => {
                let _ = std::fs::remove_file(output);
                Err(error)
            }
        }
    }

    /// Render one sprite sheet of `input` into `output`.
    ///
    /// The sheet is a 10x10 grid sampled every `interval` seconds; the player
    /// turns it into progress-bar previews through the WebVTT the media layer
    /// generates.
    pub fn preview_sprite(
        &self,
        input: &MediaInput,
        output: &Path,
        interval: f64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut command = binary_command(&self.ffmpeg);
        command.args(build_preview_args(input, output, interval));
        let result = run_capture(&mut command, self.thumbnail_timeout, cancel);
        match result {
            Ok(captured) if captured.status_success => Ok(()),
            Ok(captured) => Err(KernelError::media_detail(
                "ffmpeg could not build a preview sprite",
                format!(
                    "input={}; stderr: {}",
                    input.display(),
                    tail_text(&captured.stderr, 4096)
                ),
            )),
            Err(error) => {
                let _ = std::fs::remove_file(output);
                Err(error)
            }
        }
    }

    /// Package `input` as an HLS VOD playlist into `output_dir`.
    ///
    /// Segments are MPEG-TS slices with a keyframe at each boundary; the
    /// playlist is written last, so a truncated run never leaves a valid-looking
    /// playlist behind.
    pub fn package_hls(
        &self,
        input: &MediaInput,
        output_dir: &Path,
        request: &HlsRequest<'_>,
        mut on_progress: impl FnMut(f64),
    ) -> Result<()> {
        let request = *request;
        let duration_secs = request.duration_secs;
        let cancel = request.cancel;
        std::fs::create_dir_all(output_dir)?;
        let mut command = binary_command(&self.ffmpeg);
        command.args(build_hls_args(input, output_dir, &request));
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|error| {
            KernelError::Media(format!(
                "failed to spawn {}: {error}",
                self.ffmpeg.display()
            ))
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| KernelError::Media("ffmpeg stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| KernelError::Media("ffmpeg stderr unavailable".into()))?;

        let (progress_tx, progress_rx) = mpsc::channel::<f64>();
        let progress_reader = thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(|line| line.ok()) {
                if let Some(value) = line.strip_prefix("out_time_ms=") {
                    if let Ok(micros) = value.trim().parse::<f64>() {
                        let _ = progress_tx.send(micros / 1_000_000.0);
                    }
                }
            }
        });
        let stderr_reader = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buffer = Vec::new();
            let _ = reader.read_to_end(&mut buffer);
            buffer
        });

        let started = Instant::now();
        let result = loop {
            for seconds in progress_rx.try_iter() {
                if let Some(total) = duration_secs.filter(|total| *total > 0.0) {
                    on_progress((seconds / total).clamp(0.0, 0.999));
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status.success()),
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(KernelError::Media(format!(
                        "failed to query ffmpeg status: {error}"
                    )));
                }
            }
            if cancel.load(Ordering::Relaxed) {
                terminate(&mut child);
                break Err(KernelError::Media("hls packaging canceled".into()));
            }
            if started.elapsed() >= self.transcode_timeout {
                terminate(&mut child);
                break Err(KernelError::Media(format!(
                    "hls packaging timed out after {} seconds",
                    self.transcode_timeout.as_secs()
                )));
            }
            thread::sleep(Duration::from_millis(50));
        };

        for seconds in progress_rx.try_iter() {
            if let Some(total) = duration_secs.filter(|total| *total > 0.0) {
                on_progress((seconds / total).clamp(0.0, 0.999));
            }
        }
        let _ = progress_reader.join();
        let stderr = stderr_reader.join().unwrap_or_default();

        match result {
            Ok(true) => {
                if duration_secs.is_some() {
                    on_progress(1.0);
                }
                Ok(())
            }
            Ok(false) => {
                let _ = std::fs::remove_dir_all(output_dir);
                Err(KernelError::media_detail(
                    "ffmpeg could not package this file for HLS",
                    format!(
                        "input={}; stderr: {}",
                        input.display(),
                        tail_text(&stderr, 4096)
                    ),
                ))
            }
            Err(error) => {
                let _ = std::fs::remove_dir_all(output_dir);
                Err(error)
            }
        }
    }

    /// Transcode `input` into `output` using a typed preset.
    ///
    /// `duration_secs` is used to turn ffmpeg's `out_time_ms` progress into a
    /// 0..1 ratio. The callback is invoked from the calling thread.
    pub fn transcode(
        &self,
        input: &MediaInput,
        output: &Path,
        preset: &TranscodePreset,
        request: &TranscodeRequest<'_>,
        on_progress: impl FnMut(f64),
    ) -> Result<()> {
        let request = *request;
        let args = build_transcode_args(input, output, preset, &request.options);
        self.run_transcode(input, output, args, &request, on_progress)
    }

    /// Run one negotiated target transcode into `output` as MP4.
    ///
    /// Same timeout, cancellation, progress and error-cleanup semantics as
    /// [`MediaOps::transcode`]; the arguments come from
    /// [`build_target_transcode_args`]. Targets are planned before this is
    /// called, so a rejected target never reaches this point.
    pub fn transcode_target(
        &self,
        input: &MediaInput,
        output: &Path,
        plan: &TargetTranscodePlan,
        audio_stream: Option<usize>,
        request: &TranscodeRequest<'_>,
        on_progress: impl FnMut(f64),
    ) -> Result<()> {
        let request = *request;
        let args = build_target_transcode_args(input, output, plan, audio_stream);
        self.run_transcode(input, output, args, &request, on_progress)
    }

    /// Resolve a requested target against the verified capabilities and the
    /// cached encoder table. Reads cached discovery state only; no encode runs.
    pub fn plan_target_transcode(
        &self,
        target: &TranscodeTargetSpec,
        source_is_hdr: bool,
    ) -> std::result::Result<TargetTranscodePlan, TargetRejection> {
        plan_target_transcode(&self.capabilities(), self.encoders(), target, source_is_hdr)
    }

    /// Best-effort HDR detection for the source: reads the video stream's
    /// `color_transfer`/`color_primaries` metadata with ffprobe.
    ///
    /// Returns `false` when the source is SDR, untagged, unreadable or ffprobe
    /// fails: untagged input cannot be reliably tone-mapped and is emitted as
    /// 8-bit SDR when a tone-map target asks for SDR.
    pub fn source_is_hdr(&self, input: &MediaInput, cancel: &AtomicBool) -> bool {
        let mut command = binary_command(&self.ffprobe);
        command.args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=color_transfer,color_primaries",
            "-of",
            "default=nw=1:nk=0",
        ]);
        command.arg(input.as_os());
        match run_capture(&mut command, self.probe_timeout, cancel) {
            Ok(output) if output.status_success => {
                color_metadata_is_hdr(&String::from_utf8_lossy(&output.stdout))
            }
            _ => false,
        }
    }

    fn run_transcode(
        &self,
        input: &MediaInput,
        output: &Path,
        args: Vec<std::ffi::OsString>,
        request: &TranscodeRequest<'_>,
        mut on_progress: impl FnMut(f64),
    ) -> Result<()> {
        let duration_secs = request.duration_secs;
        let cancel = request.cancel;
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut command = binary_command(&self.ffmpeg);
        command.args(args);

        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|error| {
            KernelError::Media(format!(
                "failed to spawn {}: {error}",
                self.ffmpeg.display()
            ))
        })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| KernelError::Media("ffmpeg stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| KernelError::Media("ffmpeg stderr unavailable".into()))?;

        let (progress_tx, progress_rx) = mpsc::channel::<f64>();
        let progress_reader = thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(|line| line.ok()) {
                if let Some(value) = line.strip_prefix("out_time_ms=") {
                    if let Ok(micros) = value.trim().parse::<f64>() {
                        let _ = progress_tx.send(micros / 1_000_000.0);
                    }
                }
            }
        });
        let stderr_reader = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buffer = Vec::new();
            let _ = reader.read_to_end(&mut buffer);
            buffer
        });

        let started = Instant::now();
        let result = loop {
            for seconds in progress_rx.try_iter() {
                if let Some(total) = duration_secs.filter(|total| *total > 0.0) {
                    on_progress((seconds / total).clamp(0.0, 0.999));
                }
            }

            match child.try_wait() {
                Ok(Some(status)) => break Ok(status.success()),
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(KernelError::Media(format!(
                        "failed to query ffmpeg status: {error}"
                    )));
                }
            }

            if cancel.load(Ordering::Relaxed) {
                terminate(&mut child);
                break Err(KernelError::Media("transcode canceled".into()));
            }
            if started.elapsed() >= self.transcode_timeout {
                terminate(&mut child);
                break Err(KernelError::Media(format!(
                    "transcode timed out after {} seconds",
                    self.transcode_timeout.as_secs()
                )));
            }
            thread::sleep(Duration::from_millis(50));
        };

        // Drain any last progress events before joining the reader.
        for seconds in progress_rx.try_iter() {
            if let Some(total) = duration_secs.filter(|total| *total > 0.0) {
                on_progress((seconds / total).clamp(0.0, 0.999));
            }
        }
        let _ = progress_reader.join();
        let stderr = stderr_reader.join().unwrap_or_default();

        match result {
            Ok(true) => {
                if duration_secs.is_some() {
                    on_progress(1.0);
                }
                Ok(())
            }
            Ok(false) => {
                let _ = std::fs::remove_file(output);
                Err(KernelError::media_detail(
                    "ffmpeg could not transcode this file",
                    format!(
                        "input={}; output={}; stderr: {}",
                        input.display(),
                        output.display(),
                        tail_text(&stderr, 8192)
                    ),
                ))
            }
            Err(error) => {
                let _ = std::fs::remove_file(output);
                Err(error)
            }
        }
    }
}

/// Parse ffprobe JSON into the subset LocalReel needs.
pub fn parse_probe_json(bytes: &[u8]) -> Result<ProbeResult> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| KernelError::Media(format!("invalid ffprobe JSON: {error}")))?;
    let duration = value["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok());
    let bitrate = value["format"]["bit_rate"]
        .as_str()
        .and_then(|value| value.parse::<i64>().ok());

    let streams = value["streams"].as_array();
    let video = streams.and_then(|streams| {
        streams
            .iter()
            .find(|stream| stream["codec_type"] == "video")
    });
    let audio = streams.and_then(|streams| {
        streams
            .iter()
            .find(|stream| stream["codec_type"] == "audio")
    });
    let details: Vec<ProbeStream> = streams
        .map(|streams| streams.iter().filter_map(parse_stream).collect())
        .unwrap_or_default();

    Ok(ProbeResult {
        duration,
        width: video.and_then(|stream| stream["width"].as_i64().map(|value| value as i32)),
        height: video.and_then(|stream| stream["height"].as_i64().map(|value| value as i32)),
        video_codec: video
            .and_then(|stream| stream["codec_name"].as_str())
            .map(str::to_string),
        audio_codec: match audio {
            Some(stream) => stream["codec_name"].as_str().map(str::to_string),
            None => Some("none".to_string()),
        },
        bitrate,
        streams: details,
    })
}

/// Parse one element of `streams[]`. A stream without an index cannot be mapped
/// later, so it is dropped rather than stored half-known.
fn parse_stream(value: &serde_json::Value) -> Option<ProbeStream> {
    let index = value["index"].as_i64()?;
    Some(ProbeStream {
        index,
        codec_type: value["codec_type"].as_str().unwrap_or_default().to_string(),
        codec_name: value["codec_name"].as_str().map(str::to_string),
        language: value["tags"]["language"].as_str().map(str::to_string),
        title: value["tags"]["title"].as_str().map(str::to_string),
        channels: value["channels"].as_i64().map(|value| value as i32),
        width: value["width"].as_i64().map(|value| value as i32),
        height: value["height"].as_i64().map(|value| value as i32),
        is_default: value["disposition"]["default"].as_i64() == Some(1),
        is_forced: value["disposition"]["forced"].as_i64() == Some(1),
    })
}

struct CommandOutput {
    status_success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn classify_probe_stderr(stderr: &str) -> ProbeFailureKind {
    let lower = stderr.to_ascii_lowercase();
    const BUSY: &[&str] = &[
        "resource busy",
        "resource temporarily unavailable",
        "sharing violation",
        "being used by another process",
        "os error 32",
        "os error 33",
    ];
    if BUSY.iter().any(|marker| lower.contains(marker)) {
        return ProbeFailureKind::Busy;
    }
    const UNSUPPORTED: &[&str] = &[
        "unsupported",
        "not supported",
        "invalid data found",
        "protocol not found",
        "unknown decoder",
        "codec not found",
        "could not find codec parameters",
        "moov atom not found",
    ];
    if UNSUPPORTED.iter().any(|marker| lower.contains(marker)) {
        return ProbeFailureKind::Unsupported;
    }
    ProbeFailureKind::ToolFailed
}

fn is_busy_io(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(32 | 33)) {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(16) {
        return true;
    }
    false
}

enum CommandRunFailure {
    Spawn {
        program: String,
        error: std::io::Error,
    },
    StdoutUnavailable,
    StderrUnavailable,
    Wait(std::io::Error),
    Canceled,
    Timeout(Duration),
}

impl CommandRunFailure {
    fn into_kernel_error(self) -> KernelError {
        match self {
            Self::Spawn { program, error } => {
                KernelError::Media(format!("failed to spawn '{program}': {error}"))
            }
            Self::StdoutUnavailable => KernelError::Media("child stdout unavailable".into()),
            Self::StderrUnavailable => KernelError::Media("child stderr unavailable".into()),
            Self::Wait(error) => {
                KernelError::Media(format!("failed to query child status: {error}"))
            }
            Self::Canceled => KernelError::Media("operation canceled".into()),
            Self::Timeout(duration) => KernelError::Media(format!(
                "operation timed out after {} seconds",
                duration.as_secs()
            )),
        }
    }
}

fn probe_failure_from_command(failure: CommandRunFailure) -> ProbeFailure {
    match failure {
        CommandRunFailure::Spawn { program, error } if is_busy_io(&error) => ProbeFailure::new(
            ProbeFailureKind::Busy,
            format!("ffprobe is busy: failed to spawn '{program}': {error}"),
        ),
        CommandRunFailure::Spawn { program, error } => ProbeFailure::new(
            ProbeFailureKind::SpawnFailed,
            format!("failed to spawn '{program}': {error}"),
        ),
        CommandRunFailure::StdoutUnavailable => {
            ProbeFailure::new(ProbeFailureKind::ToolFailed, "child stdout unavailable")
        }
        CommandRunFailure::StderrUnavailable => {
            ProbeFailure::new(ProbeFailureKind::ToolFailed, "child stderr unavailable")
        }
        CommandRunFailure::Wait(error) => ProbeFailure::new(
            ProbeFailureKind::ToolFailed,
            format!("failed to query child status: {error}"),
        ),
        CommandRunFailure::Canceled => {
            ProbeFailure::new(ProbeFailureKind::Canceled, "operation canceled")
        }
        CommandRunFailure::Timeout(duration) => ProbeFailure::new(
            ProbeFailureKind::Timeout,
            format!("operation timed out after {} seconds", duration.as_secs()),
        ),
    }
}

fn run_capture(
    command: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<CommandOutput> {
    run_capture_raw(command, timeout, cancel).map_err(CommandRunFailure::into_kernel_error)
}

fn run_capture_raw(
    command: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> std::result::Result<CommandOutput, CommandRunFailure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .spawn()
        .map_err(|error| CommandRunFailure::Spawn { program, error })?;

    let stdout = child
        .stdout
        .take()
        .ok_or(CommandRunFailure::StdoutUnavailable)?;
    let stderr = child
        .stderr
        .take()
        .ok_or(CommandRunFailure::StderrUnavailable)?;

    let stdout_reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buffer = Vec::new();
        let _ = reader.read_to_end(&mut buffer);
        buffer
    });
    let stderr_reader = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut buffer = Vec::new();
        let _ = reader.read_to_end(&mut buffer);
        buffer
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => {
                terminate(&mut child);
                break Err(CommandRunFailure::Wait(error));
            }
        }
        if cancel.load(Ordering::Relaxed) {
            terminate(&mut child);
            break Err(CommandRunFailure::Canceled);
        }
        if started.elapsed() >= timeout {
            terminate(&mut child);
            break Err(CommandRunFailure::Timeout(timeout));
        }
        thread::sleep(Duration::from_millis(25));
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let status = status?;
    Ok(CommandOutput {
        status_success: status.success(),
        stdout,
        stderr,
    })
}

/// VAAPI render node. The usual one on a Linux desktop or NAS with an iGPU.
pub const DEFAULT_VAAPI_DEVICE: &str = "/dev/dri/renderD128";

/// Preview sprite geometry: a 10x10 grid of 160 px wide tiles.
///
/// The grid is fixed and the sampling interval is derived from the duration, so
/// a two-hour film and a ten-minute episode both produce one small image.
pub const PREVIEW_COLUMNS: u32 = 10;
pub const PREVIEW_ROWS: u32 = 10;
pub const PREVIEW_TILE_WIDTH: u32 = 160;

/// Seconds between two preview frames for a file of `duration`.
///
/// Never below one second: a sprite sheet full of duplicate frames is useless.
pub fn preview_interval(duration: Option<f64>) -> f64 {
    let total = duration.filter(|value| *value > 0.0).unwrap_or(600.0);
    let slots = f64::from(PREVIEW_COLUMNS * PREVIEW_ROWS);
    (total / slots).max(1.0)
}

/// Build the ffmpeg arguments for a sprite sheet.
///
/// Pure so the sampling maths is unit-tested; the encode itself runs through
/// [`MediaOps::preview_sprite`].
pub fn build_preview_args(
    input: &MediaInput,
    output: &Path,
    interval: f64,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;

    let mut args: Vec<OsString> = ["-y", "-v", "error", "-i"]
        .iter()
        .map(OsString::from)
        .collect();
    args.push(input.as_os());
    args.push(OsString::from("-vf"));
    args.push(OsString::from(format!(
        "fps=1/{interval:.6},scale={PREVIEW_TILE_WIDTH}:-1,tile={PREVIEW_COLUMNS}x{PREVIEW_ROWS}"
    )));
    args.extend(["-frames:v", "1", "-q:v", "5"].iter().map(OsString::from));
    args.push(output.as_os_str().to_owned());
    args
}

/// The `-map` value for an audio track.
///
/// `?` keeps a video-only file working: without it ffmpeg fails when the source
/// has no audio at all, which is a legitimate library item.
fn audio_map(stream: Option<usize>) -> String {
    match stream {
        Some(index) => format!("0:{index}?"),
        None => "0:a:0?".to_string(),
    }
}

/// Build the ffmpeg arguments for an HLS package.
///
/// Pure, like [`build_transcode_args`], so the audio mapping is testable without
/// running ffmpeg.
pub fn build_hls_args(
    input: &MediaInput,
    output_dir: &Path,
    request: &HlsRequest<'_>,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;

    fn text(value: &str) -> OsString {
        OsString::from(value)
    }

    let mut args: Vec<OsString> = ["-y", "-v", "error", "-nostats", "-progress", "pipe:1", "-i"]
        .iter()
        .map(|value| text(value))
        .collect();
    args.push(input.as_os());
    args.extend(["-map", "0:v:0", "-map"].iter().map(|value| text(value)));
    args.push(text(&audio_map(request.audio_stream)));
    args.extend(
        [
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-f",
            "hls",
            "-hls_time",
        ]
        .iter()
        .map(|value| text(value)),
    );
    args.push(text(&request.segment_secs.to_string()));
    args.extend(
        [
            "-hls_playlist_type",
            "vod",
            "-hls_flags",
            "independent_segments",
            "-hls_segment_filename",
        ]
        .iter()
        .map(|value| text(value)),
    );
    args.push(output_dir.join("seg_%05d.ts").into_os_string());
    args.push(output_dir.join("index.m3u8").into_os_string());
    args
}

/// Build the ffmpeg arguments for a typed preset.
///
/// Pure on purpose: every hardware/CPU combination is covered by a snapshot test
/// instead of by watching a real encode.
///
/// `copy` means "remux this stream as-is": encoder-only flags (`-preset`,
/// `-crf`, `-b:a`) are dropped, which turns a multi-minute re-encode of an
/// H.264 file into a few seconds of container rewriting.
pub fn build_transcode_args(
    input: &MediaInput,
    output: &Path,
    preset: &TranscodePreset,
    options: &TranscodeOptions,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;

    fn text(value: &str) -> OsString {
        OsString::from(value)
    }

    let mut args: Vec<OsString> = ["-y", "-v", "error", "-nostats", "-progress", "pipe:1", "-i"]
        .iter()
        .map(|value| text(value))
        .collect();
    args.push(input.as_os());
    // Keep the web output clean: video + one audio track. Subtitles, data
    // streams and chapters are dropped — the mp4 muxer otherwise writes
    // chapters as an extra `text` track that no browser player needs.
    args.extend(["-map", "0:v:0", "-map"].iter().map(|value| text(value)));
    args.push(text(&audio_map(options.audio_stream)));
    args.extend(
        ["-sn", "-dn", "-map_chapters", "-1"]
            .iter()
            .map(|value| text(value)),
    );

    let hardware = options
        .hwaccel
        .encoder_for(&preset.video_codec)
        .filter(|_| preset.video_codec != "copy");
    match hardware {
        Some(encoder) => {
            if options.hwaccel == HwAccel::Vaapi {
                // Surfaces must be uploaded to the render node before the
                // encoder sees them, so the device and the filter precede `-c:v`.
                args.extend(
                    [
                        "-vaapi_device",
                        DEFAULT_VAAPI_DEVICE,
                        "-vf",
                        "format=nv12,hwupload",
                    ]
                    .iter()
                    .map(|value| text(value)),
                );
            }
            args.push(text("-c:v"));
            args.push(text(encoder));
            // Hardware encoders have their own quality knobs; `-crf`/`-preset`
            // belong to libx264 and would be rejected here.
            let quality: &[&str] = match options.hwaccel {
                HwAccel::Nvenc => &["-cq", "23", "-preset", "p5"],
                HwAccel::Qsv => &["-global_quality", "23"],
                HwAccel::Vaapi => &["-qp", "23"],
                HwAccel::Videotoolbox => &["-q:v", "65"],
                HwAccel::Auto | HwAccel::None => &[],
            };
            args.extend(quality.iter().map(|value| text(value)));
        }
        None => {
            args.push(text("-c:v"));
            args.push(text(&preset.video_codec));
            if preset.video_codec != "copy" {
                args.extend([
                    text("-preset"),
                    text(&preset.speed),
                    text("-crf"),
                    text(&preset.crf.to_string()),
                ]);
            }
        }
    }

    args.push(text("-c:a"));
    args.push(text(&preset.audio_codec));
    if preset.audio_codec != "copy" {
        args.push(text("-b:a"));
        args.push(text(&preset.audio_bitrate));
    }
    args.extend(
        ["-movflags", "+faststart", "-f", "mp4"]
            .iter()
            .map(|value| text(value)),
    );
    args.push(output.as_os_str().to_owned());
    args
}

fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        // Wrappers may leave helpers holding the capture pipes open. Signal
        // the dedicated group while the child still owns its process ID.
        use rustix::process::{kill_process_group, Pid, Signal};
        let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    }
    #[cfg(windows)]
    {
        // Kill the whole tree. On Windows the resolved ffmpeg can be a shim or
        // wrapper that spawns the real encoder; killing only the direct child
        // would leave the encoder running as an orphan.
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn discover_binaries(configured_ffmpeg: &Path, configured_ffprobe: &Path) -> (PathBuf, PathBuf) {
    let explicit = |path: &Path| {
        path.parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty())
    };
    if explicit(configured_ffmpeg)
        && explicit(configured_ffprobe)
        && command_available(configured_ffmpeg)
        && command_available(configured_ffprobe)
    {
        return (
            configured_ffmpeg.to_path_buf(),
            configured_ffprobe.to_path_buf(),
        );
    }

    let ffmpeg_names: &[&str] = if cfg!(windows) {
        &["ffmpeg.exe", "ffmpeg.cmd", "ffmpeg.bat"]
    } else {
        &["ffmpeg"]
    };
    let ffprobe_names: &[&str] = if cfg!(windows) {
        &["ffprobe.exe", "ffprobe.cmd", "ffprobe.bat"]
    } else {
        &["ffprobe"]
    };
    let push_names = |candidates: &mut Vec<PathBuf>, base: &Path| {
        for name in ffmpeg_names {
            candidates.push(base.join(name));
        }
    };

    let mut candidates = Vec::new();
    if let Some(dir) = env::var_os("LOCALREEL_FFMPEG_DIR") {
        let dir = PathBuf::from(dir);
        push_names(&mut candidates, &dir);
        push_names(&mut candidates, &dir.join("bin"));
    }
    if let Ok(executable) = env::current_exe() {
        if let Some(parent) = executable.parent() {
            push_names(&mut candidates, parent);
            for subdir in ["ffmpeg", "ffmpeg/bin", "tools/ffmpeg/bin", "bin"] {
                push_names(&mut candidates, &parent.join(subdir));
            }
        }
    }
    if let Ok(cwd) = env::current_dir() {
        push_names(&mut candidates, &cwd);
        for subdir in ["ffmpeg", "ffmpeg/bin", "tools/ffmpeg/bin", "bin"] {
            push_names(&mut candidates, &cwd.join(subdir));
        }
    }
    for configured in [configured_ffmpeg, configured_ffprobe] {
        if let Some(parent) = configured.parent() {
            if !parent.as_os_str().is_empty() {
                push_names(&mut candidates, parent);
            }
        }
    }

    for candidate in candidates {
        if !command_available(&candidate) {
            continue;
        }
        for probe_name in ffprobe_names {
            let ffprobe = candidate.with_file_name(probe_name);
            if command_available(&ffprobe) {
                return (candidate, ffprobe);
            }
        }
    }

    // Bare configured names (the default) resolve through PATH last, after
    // bundled/explicit directories.
    if command_available(configured_ffmpeg) && command_available(configured_ffprobe) {
        return (
            configured_ffmpeg.to_path_buf(),
            configured_ffprobe.to_path_buf(),
        );
    }

    if command_available(configured_ffmpeg) {
        for probe_name in ffprobe_names {
            let ffprobe = configured_ffmpeg.with_file_name(probe_name);
            if command_available(&ffprobe) {
                return (configured_ffmpeg.to_path_buf(), ffprobe);
            }
        }
    }

    (
        configured_ffmpeg.to_path_buf(),
        configured_ffprobe.to_path_buf(),
    )
}

fn binary_command(binary: &Path) -> Command {
    #[cfg(windows)]
    {
        let extension = binary
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        if extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat") {
            let mut command = Command::new("cmd.exe");
            command.arg("/C").arg(binary);
            return command;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(binary);
        command.process_group(0);
        command
    }
    #[cfg(not(unix))]
    Command::new(binary)
}

/// Decide the capability from the two availability probes.
///
/// Pure so the decision (and its table) can be tested without binaries.
fn capability_from(ffmpeg: bool, ffprobe: bool) -> FfmpegCapability {
    match (ffmpeg, ffprobe) {
        (true, true) => FfmpegCapability::Full,
        (false, true) => FfmpegCapability::ProbeOnly,
        // ffprobe is what makes the library readable; ffmpeg alone cannot probe,
        // so the pair is meaningless without it.
        _ => FfmpegCapability::Missing,
    }
}

fn command_available(binary: &Path) -> bool {
    binary_command(binary)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn tail_text(bytes: &[u8], max: usize) -> String {
    let start = bytes.len().saturating_sub(max);
    String::from_utf8_lossy(&bytes[start..]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_binary(dir: &Path, name: &str, windows_body: &str, unix_body: &str) -> PathBuf {
        #[cfg(windows)]
        {
            let _ = unix_body;
            let path = dir.join(format!("{name}.cmd"));
            std::fs::write(&path, windows_body).unwrap();
            path
        }
        #[cfg(unix)]
        {
            let _ = windows_body;
            use std::os::unix::fs::PermissionsExt;

            let path = dir.join(name);
            std::fs::write(&path, unix_body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
    }

    #[test]
    fn parses_probe_json() {
        let json = br#"{
            "format": {"duration": "12.5", "bit_rate": "800000"},
            "streams": [
                {"codec_type": "video", "codec_name": "h264", "width": 1280, "height": 720},
                {"codec_type": "audio", "codec_name": "aac"}
            ]
        }"#;
        let result = parse_probe_json(json).unwrap();
        assert_eq!(result.duration, Some(12.5));
        assert_eq!(result.width, Some(1280));
        assert_eq!(result.height, Some(720));
        assert_eq!(result.video_codec.as_deref(), Some("h264"));
        assert_eq!(result.audio_codec.as_deref(), Some("aac"));
        assert_eq!(result.bitrate, Some(800_000));
    }

    #[test]
    fn probe_command_failures_are_classified() {
        assert_eq!(
            classify_probe_stderr("Error opening input: Device or resource busy"),
            ProbeFailureKind::Busy
        );
        assert_eq!(
            classify_probe_stderr("Invalid data found when processing input"),
            ProbeFailureKind::Unsupported
        );
        assert_eq!(
            classify_probe_stderr("an unexpected tool failure"),
            ProbeFailureKind::ToolFailed
        );
        assert!(ProbeFailureKind::Busy.retryable());
        assert!(ProbeFailureKind::Timeout.retryable());
        assert!(!ProbeFailureKind::SpawnFailed.retryable());
        assert!(!ProbeFailureKind::Canceled.retryable());
        assert!(!ProbeFailureKind::Unsupported.retryable());
        assert!(!ProbeFailureKind::InvalidOutput.retryable());
        assert!(!ProbeFailureKind::ToolFailed.retryable());
    }

    #[test]
    fn missing_probe_binary_is_a_spawn_failure_not_a_media_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let ops = MediaOps::new(
            dir.path().join("no-ffmpeg.exe"),
            dir.path().join("no-ffprobe.exe"),
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        let failure = ops
            .probe_classified(
                &MediaInput::path(dir.path().join("a.mp4")),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert_eq!(failure.kind, ProbeFailureKind::SpawnFailed);
        assert!(!failure.kind.retryable());
        let error = ops
            .probe(
                &MediaInput::path(dir.path().join("a.mp4")),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(error.to_string().contains("failed to spawn"));
    }

    #[test]
    fn invalid_probe_output_is_classified() {
        let dir = tempfile::tempdir().unwrap();
        let ffprobe = fake_binary(
            dir.path(),
            "fake_ffprobe",
            "@echo off\r\necho not-json\r\nexit /b 0\r\n",
            "#!/bin/sh\necho not-json\n",
        );
        let ops = MediaOps::new(
            ffprobe.clone(),
            ffprobe,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let input = dir.path().join("a.mp4");
        std::fs::write(&input, b"not a real video").unwrap();
        let failure = ops
            .probe_classified(&MediaInput::path(input), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(failure.kind, ProbeFailureKind::InvalidOutput);
    }

    #[test]
    fn a_hanging_probe_is_classified_as_timed_out() {
        let dir = tempfile::tempdir().unwrap();
        let ffprobe = fake_binary(
            dir.path(),
            "slow_ffprobe",
            "@echo off\r\nping -n 10 127.0.0.1 >nul\r\n",
            "#!/bin/sh\nsleep 10\n",
        );
        let ops = MediaOps::new(
            ffprobe.clone(),
            ffprobe,
            Duration::from_millis(100),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        let input = dir.path().join("a.mp4");
        std::fs::write(&input, b"not a real video").unwrap();
        let failure = ops
            .probe_classified(&MediaInput::path(input), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(failure.kind, ProbeFailureKind::Timeout);
        assert!(failure.kind.retryable());
    }

    #[cfg(windows)]
    #[test]
    fn probe_runs_a_fake_cmd_harness() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_ffprobe.cmd");
        std::fs::write(
            &script,
            "@echo off\r\necho {\"format\":{\"duration\":\"2.0\",\"bit_rate\":\"123\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"width\":320,\"height\":240},{\"codec_type\":\"audio\",\"codec_name\":\"aac\"}]}\r\n",
        )
        .unwrap();
        let input = dir.path().join("a.mp4");
        std::fs::write(&input, b"not a real video").unwrap();

        let ops = MediaOps::new(
            script.clone(),
            script,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
        );
        assert!(ops.available());
        let probe = ops
            .probe(&MediaInput::path(input), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(probe.duration, Some(2.0));
        assert_eq!(probe.width, Some(320));
        assert_eq!(probe.height, Some(240));
        assert_eq!(probe.video_codec.as_deref(), Some("h264"));
        assert_eq!(probe.audio_codec.as_deref(), Some("aac"));
        assert_eq!(probe.bitrate, Some(123));
    }

    #[test]
    fn capability_depends_on_the_binaries_that_exist() {
        assert_eq!(capability_from(true, true), FfmpegCapability::Full);
        assert_eq!(capability_from(false, true), FfmpegCapability::ProbeOnly);
        // ffmpeg without ffprobe cannot catalogue anything.
        assert_eq!(capability_from(true, false), FfmpegCapability::Missing);
        assert_eq!(capability_from(false, false), FfmpegCapability::Missing);

        assert!(FfmpegCapability::Full.can_probe());
        assert!(FfmpegCapability::Full.can_transcode());
        assert!(FfmpegCapability::ProbeOnly.can_probe());
        assert!(!FfmpegCapability::ProbeOnly.can_transcode());
        assert!(!FfmpegCapability::Missing.can_probe());
        assert_eq!(FfmpegCapability::ProbeOnly.as_str(), "probe-only");
    }

    #[test]
    fn missing_audio_is_recorded_as_none() {
        let json = br#"{
            "format": {"duration": "1"},
            "streams": [{"codec_type": "video", "codec_name": "vp9"}]
        }"#;
        let result = parse_probe_json(json).unwrap();
        assert_eq!(result.audio_codec.as_deref(), Some("none"));
    }

    fn args_of(preset: &TranscodePreset) -> Vec<String> {
        args_with(preset, HwAccel::None)
    }

    fn args_with(preset: &TranscodePreset, hwaccel: HwAccel) -> Vec<String> {
        args_with_audio(preset, hwaccel, None)
    }

    fn args_with_audio(
        preset: &TranscodePreset,
        hwaccel: HwAccel,
        audio_stream: Option<usize>,
    ) -> Vec<String> {
        build_transcode_args(
            &MediaInput::path("in.mkv"),
            Path::new("out.mp4"),
            preset,
            &TranscodeOptions {
                hwaccel,
                audio_stream,
            },
        )
        .into_iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn transcode_args_accept_a_url_input() {
        let args: Vec<String> = build_transcode_args(
            &MediaInput::url("http://127.0.0.1:3001/api/v1/media/7/stream"),
            Path::new("out.mp4"),
            &TranscodePreset::default(),
            &TranscodeOptions::default(),
        )
        .into_iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-i", "http://127.0.0.1:3001/api/v1/media/7/stream"]));
    }

    #[test]
    fn transcode_args_drop_subtitles_data_and_chapters() {
        // The mp4 muxer would otherwise turn chapters into an extra `text`
        // track, which no browser player uses and which bloats the variant.
        let args = args_of(&TranscodePreset::default());
        assert!(args.windows(2).any(|pair| pair == ["-sn", "-dn"]));
        assert!(args.windows(2).any(|pair| pair == ["-map_chapters", "-1"]));
        assert_eq!(args.iter().filter(|arg| *arg == "-map_chapters").count(), 1);
    }

    #[test]
    fn transcode_args_keep_encoder_flags_for_a_reencode() {
        let args = args_of(&TranscodePreset::default());
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"-preset".to_string()));
        assert!(args.contains(&"veryfast".to_string()));
        assert!(args.contains(&"-crf".to_string()));
        assert!(args.contains(&"23".to_string()));
        assert!(args.contains(&"aac".to_string()));
        assert!(args.contains(&"-b:a".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("out.mp4"));
    }

    #[test]
    fn hardware_encoders_replace_libx264_and_its_quality_flags() {
        let preset = TranscodePreset::default();
        let nvenc = args_with(&preset, HwAccel::Nvenc);
        assert!(nvenc.windows(2).any(|pair| pair == ["-c:v", "h264_nvenc"]));
        assert!(nvenc.windows(2).any(|pair| pair == ["-cq", "23"]));
        assert!(nvenc.windows(2).any(|pair| pair == ["-preset", "p5"]));
        // `-crf`/`-preset veryfast` are libx264 flags; ffmpeg rejects them here.
        assert!(!nvenc.contains(&"-crf".to_string()));
        assert!(!nvenc.contains(&"veryfast".to_string()));
        assert!(!nvenc.contains(&"libx264".to_string()));

        let qsv = args_with(&preset, HwAccel::Qsv);
        assert!(qsv.windows(2).any(|pair| pair == ["-c:v", "h264_qsv"]));
        assert!(qsv.windows(2).any(|pair| pair == ["-global_quality", "23"]));

        let apple = args_with(&preset, HwAccel::Videotoolbox);
        assert!(apple
            .windows(2)
            .any(|pair| pair == ["-c:v", "h264_videotoolbox"]));
        assert!(apple.windows(2).any(|pair| pair == ["-q:v", "65"]));

        // Audio handling is unchanged on every path.
        for args in [&nvenc, &qsv, &apple] {
            assert!(args.windows(2).any(|pair| pair == ["-c:a", "aac"]));
            assert_eq!(args.last().map(String::as_str), Some("out.mp4"));
        }
    }

    #[test]
    fn vaapi_uploads_to_the_render_node_before_the_encoder() {
        let args = args_with(&TranscodePreset::default(), HwAccel::Vaapi);
        let device = args
            .iter()
            .position(|arg| arg == "-vaapi_device")
            .expect("vaapi needs a device");
        assert_eq!(args[device + 1], DEFAULT_VAAPI_DEVICE);
        let upload = args
            .iter()
            .position(|arg| arg == "-vf")
            .expect("vaapi needs the upload filter");
        assert_eq!(args[upload + 1], "format=nv12,hwupload");
        let encoder = args
            .iter()
            .position(|arg| arg == "-c:v")
            .expect("an encoder is required");
        // The device and the filter must be configured before the encoder.
        assert!(device < encoder);
        assert!(upload < encoder);
        assert_eq!(args[encoder + 1], "h264_vaapi");
        assert!(args.windows(2).any(|pair| pair == ["-qp", "23"]));
        assert!(!args.contains(&"-crf".to_string()));
    }

    #[test]
    fn hevc_presets_pick_the_hevc_encoder() {
        let preset = TranscodePreset {
            name: "hevc".into(),
            video_codec: "hevc".into(),
            audio_codec: "aac".into(),
            crf: 26,
            speed: "veryfast".into(),
            audio_bitrate: "160k".into(),
        };
        let args = args_with(&preset, HwAccel::Nvenc);
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "hevc_nvenc"]));
        // A codec no accelerator provides stays on the CPU.
        let av1 = TranscodePreset {
            video_codec: "libsvtav1".into(),
            ..preset.clone()
        };
        let cpu = args_with(&av1, HwAccel::Nvenc);
        assert!(cpu.windows(2).any(|pair| pair == ["-c:v", "libsvtav1"]));
        assert!(!cpu.contains(&"hevc_nvenc".to_string()));
    }

    #[test]
    fn a_remux_ignores_hardware_entirely() {
        let preset = TranscodePreset {
            name: "remux".into(),
            video_codec: "copy".into(),
            audio_codec: "copy".into(),
            crf: 23,
            speed: "veryfast".into(),
            audio_bitrate: "160k".into(),
        };
        let args = args_with(&preset, HwAccel::Nvenc);
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "copy"]));
        assert!(!args.contains(&"h264_nvenc".to_string()));
        assert!(!args.contains(&"-vaapi_device".to_string()));
    }

    #[test]
    fn the_encoder_table_is_parsed_from_ffmpeg_output() {
        let table = "\
Encoders:
 V..... = Video
 A..... = Audio
 ------
 V....D libx264              libx264 H.264 / AVC (codec h264)
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)
 V....D h264_vaapi           H.264/MPEG-4 AVC (VAAPI) (codec h264)
 A....D aac                  AAC (Advanced Audio Coding)
";
        let set = EncoderSet::parse(table);
        assert!(set.has("libx264"));
        assert!(set.has("h264_nvenc"));
        assert!(set.has("h264_vaapi"));
        assert!(set.has("aac"));
        // Header and legend lines must not become encoder names.
        assert!(!set.has("Video"));
        assert!(!set.has("Encoders:"));
        assert!(!EncoderSet::parse("").has("libx264"));
    }

    #[test]
    fn acceleration_resolution_prefers_what_the_machine_has() {
        let nvenc = EncoderSet::parse(" V....D h264_nvenc NVIDIA\n");
        assert_eq!(resolve_hwaccel(HwAccel::Nvenc, &nvenc), HwAccel::Nvenc);
        // Asked for something this build does not have: CPU.
        assert_eq!(resolve_hwaccel(HwAccel::Vaapi, &nvenc), HwAccel::None);
        assert_eq!(resolve_hwaccel(HwAccel::None, &nvenc), HwAccel::None);
        // Nothing detected at all: CPU.
        assert_eq!(
            resolve_hwaccel(HwAccel::Auto, &EncoderSet::default()),
            HwAccel::None
        );
        // Auto picks the first usable accelerator on this platform.
        let both = EncoderSet::parse(" V....D h264_nvenc NVIDIA\n V....D h264_qsv Intel\n");
        let resolved = resolve_hwaccel(HwAccel::Auto, &both);
        if cfg!(any(target_os = "linux", target_os = "windows")) {
            assert_eq!(resolved, HwAccel::Nvenc);
        } else if cfg!(target_os = "macos") {
            assert_eq!(resolved, HwAccel::None);
        }
    }

    #[test]
    fn only_hardware_failures_justify_a_cpu_retry() {
        assert!(is_hardware_failure(
            "Cannot load libnvidia-encode.so.1\n Impossible to convert between the formats"
        ));
        assert!(is_hardware_failure(
            "[h264_nvenc @ 0x1] No capable devices found"
        ));
        assert!(is_hardware_failure("Invalid device: /dev/dri/renderD128"));
        // A broken file must not be retried: it would fail twice and hide why.
        assert!(!is_hardware_failure(
            "Invalid data found when processing input"
        ));
        assert!(!is_hardware_failure(""));
    }

    #[test]
    fn a_selected_audio_track_maps_its_stream_index() {
        let preset = TranscodePreset::default();
        let default = args_with(&preset, HwAccel::None);
        assert!(default.windows(2).any(|pair| pair == ["-map", "0:a:0?"]));

        let chosen = args_with_audio(&preset, HwAccel::None, Some(3));
        assert!(chosen.windows(2).any(|pair| pair == ["-map", "0:3?"]));
        assert!(!chosen.contains(&"0:a:0?".to_string()));
        // Exactly one audio map: two would mux both tracks into the output.
        assert_eq!(chosen.iter().filter(|arg| arg.starts_with("0:")).count(), 2);
    }

    #[test]
    fn hls_packaging_can_pick_an_audio_track_too() {
        let dir = Path::new("hls-out");
        let request = HlsRequest {
            segment_secs: 4,
            duration_secs: None,
            audio_stream: Some(1),
            cancel: &AtomicBool::new(false),
        };
        let args: Vec<String> = build_hls_args(&MediaInput::path("in.mkv"), dir, &request)
            .into_iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:1?"]));
        assert!(args.contains(&"4".to_string()));
        assert!(args.iter().any(|arg| arg.ends_with("index.m3u8")));
    }

    #[test]
    fn probe_json_reports_every_stream() {
        let json = br#"{
            "format": {"duration": "60.0"},
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264",
                 "width": 1920, "height": 1080, "disposition": {"default": 1}},
                {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2,
                 "tags": {"language": "jpn", "title": "Japanese"},
                 "disposition": {"default": 1}},
                {"index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6,
                 "tags": {"language": "eng"}, "disposition": {"default": 0, "forced": 0}}
            ]
        }"#;
        let probe = parse_probe_json(json).unwrap();
        assert_eq!(probe.streams.len(), 3);

        let video = &probe.streams[0];
        assert_eq!(video.codec_type, "video");
        assert_eq!(video.width, Some(1920));
        assert!(video.is_default);

        let japanese = &probe.streams[1];
        assert_eq!(japanese.index, 1);
        assert_eq!(japanese.codec_name.as_deref(), Some("aac"));
        assert_eq!(japanese.language.as_deref(), Some("jpn"));
        assert_eq!(japanese.title.as_deref(), Some("Japanese"));
        assert_eq!(japanese.channels, Some(2));
        assert!(japanese.is_default);

        let english = &probe.streams[2];
        assert_eq!(english.index, 2);
        assert_eq!(english.language.as_deref(), Some("eng"));
        assert!(!english.is_default);
        assert!(!english.is_forced);

        // The legacy summary fields are still derived from the same payload.
        assert_eq!(probe.width, Some(1920));
        assert_eq!(probe.video_codec.as_deref(), Some("h264"));
        assert_eq!(probe.audio_codec.as_deref(), Some("aac"));
    }

    #[test]
    fn a_stream_without_an_index_is_dropped() {
        let json = br#"{"streams": [{"codec_type": "audio", "codec_name": "aac"}]}"#;
        let probe = parse_probe_json(json).unwrap();
        assert!(probe.streams.is_empty(), "an unmappable stream is useless");
    }

    #[test]
    fn transcode_args_drop_encoder_flags_for_copy() {
        let preset = TranscodePreset {
            name: "remux".into(),
            video_codec: "copy".into(),
            audio_codec: "copy".into(),
            crf: 23,
            speed: "veryfast".into(),
            audio_bitrate: "160k".into(),
        };
        let args = args_of(&preset);
        assert!(args.contains(&"copy".to_string()));
        // Encoder-only flags would make ffmpeg fail when copying streams.
        assert!(!args.contains(&"-preset".to_string()));
        assert!(!args.contains(&"-crf".to_string()));
        assert!(!args.contains(&"-b:a".to_string()));
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "copy"]));
    }

    #[test]
    fn packages_a_short_video_as_hls_when_ffmpeg_is_available() {
        let ops = MediaOps::discover(
            PathBuf::from("ffmpeg"),
            PathBuf::from("ffprobe"),
            Duration::from_secs(30),
            Duration::from_secs(60),
            Duration::from_secs(120),
        );
        if !ops.available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("localreel-hls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mp4");
        let status = std::process::Command::new(ops.ffmpeg_path())
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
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
            .arg(&input)
            .status()
            .expect("run ffmpeg");
        assert!(status.success());

        let output = dir.join("hls");
        ops.package_hls(
            &MediaInput::path(&input),
            &output,
            &HlsRequest {
                segment_secs: 1,
                duration_secs: Some(2.0),
                audio_stream: None,
                cancel: &AtomicBool::new(false),
            },
            |_| {},
        )
        .unwrap();
        assert!(output.join("index.m3u8").is_file());
        let segments = std::fs::read_dir(&output)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "ts"))
            .count();
        assert!(segments >= 1, "expected at least one HLS segment");
        let playlist = std::fs::read_to_string(output.join("index.m3u8")).unwrap();
        assert!(playlist.starts_with("#EXTM3U"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// --- verified processing capabilities (T08 compatible-backend isolation) -----
//
// Everything below is derived from checks that actually ran: the ffmpeg
// binary pair (`FfmpegCapability`), the encoder table the ffmpeg binary printed
// and the filter table it printed. A capability is never inferred from a
// requested target or a client declaration, and an unread table is `Unknown`,
// never "supported".

/// Tri-state availability of one processing capability.
///
/// `Available` means the installation was checked and the capability is usable;
/// `Missing` means it was checked and cannot be used; `Unknown` means it could
/// not be confirmed (for example the encoder table could not be read) and must
/// never be treated as usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CapabilityState {
    /// Confirmed usable on this installation.
    Available,
    /// Confirmed unavailable (tool, encoder or filter absent, or not
    /// implemented by the adapter).
    Missing,
    /// Not confirmed either way; must not be scheduled.
    #[default]
    Unknown,
}

impl CapabilityState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
        }
    }

    /// True only when the capability was confirmed on this installation.
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Target video codec families the compatible adapter can encode, paired with
/// the ffmpeg CPU encoder names checked in `ffmpeg -encoders` (preference
/// order). Anything outside this table is rejected for a target transcode.
///
/// Hardware encoders are an optimisation on top of these CPU encoders and
/// never make an otherwise missing codec available.
pub const TARGET_VIDEO_ENCODERS: &[(&str, &[&str])] =
    &[("h264", &["libx264"]), ("hevc", &["libx265"])];

/// Target audio codec families the compatible adapter can encode, paired with
/// the ffmpeg encoder names checked in `ffmpeg -encoders` (preference order).
pub const TARGET_AUDIO_ENCODERS: &[(&str, &[&str])] =
    &[("aac", &["aac"]), ("mp3", &["libmp3lame", "libshine"])];

/// Normalize a target codec name or alias to the name used by the target
/// tables (`h264`, `hevc`, `aac`, `mp3`); `copy` is returned as `"copy"`.
pub fn normalize_target_codec(raw: &str) -> String {
    let value = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    match value.as_str() {
        "avc" | "avc1" | "h.264" | "x264" | "libx264" | "h264" => "h264".to_string(),
        "h265" | "h.265" | "x265" | "libx265" | "hevc" => "hevc".to_string(),
        "libfdk-aac" | "aac" => "aac".to_string(),
        "libmp3lame" | "libshine" | "mp3" => "mp3".to_string(),
        other => other.to_string(),
    }
}

/// CPU encoder candidates for a target video codec family, or `None` when the
/// adapter does not support that target codec.
pub fn video_target_encoders(codec: &str) -> Option<&'static [&'static str]> {
    let token = normalize_target_codec(codec);
    TARGET_VIDEO_ENCODERS
        .iter()
        .find(|(name, _)| *name == token)
        .map(|(_, encoders)| *encoders)
}

/// CPU encoder candidates for a target audio codec family, or `None` when the
/// adapter does not support that target codec.
pub fn audio_target_encoders(codec: &str) -> Option<&'static [&'static str]> {
    let token = normalize_target_codec(codec);
    TARGET_AUDIO_ENCODERS
        .iter()
        .find(|(name, _)| *name == token)
        .map(|(_, encoders)| *encoders)
}

/// Resolve the ffmpeg encoder for a target video codec family from the
/// confirmed encoder table. `None` when the target codec is unsupported or no
/// candidate encoder is present.
pub fn encoder_for_video_codec(codec: &str, encoders: &EncoderSet) -> Option<&'static str> {
    video_target_encoders(codec)?
        .iter()
        .copied()
        .find(|encoder| encoders.has(encoder))
}

/// Resolve the ffmpeg encoder for a target audio codec family from the
/// confirmed encoder table.
pub fn encoder_for_audio_codec(codec: &str, encoders: &EncoderSet) -> Option<&'static str> {
    audio_target_encoders(codec)?
        .iter()
        .copied()
        .find(|encoder| encoders.has(encoder))
}

/// The filters an ffmpeg build reports (`ffmpeg -filters`).
///
/// Verified the same way as [`EncoderSet`]: an unread table (`Default`) means
/// "unknown", never "no filters".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterSet {
    names: std::collections::BTreeSet<String>,
    known: bool,
}

impl FilterSet {
    /// Parse the table printed by `ffmpeg -hide_banner -filters`.
    pub fn parse(text: &str) -> Self {
        let mut names = std::collections::BTreeSet::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(_flags) = fields.next() else {
                continue;
            };
            let Some(name) = fields.next() else {
                continue;
            };
            if name.len() > 1
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
            {
                names.insert(name.to_string());
            }
        }
        Self { names, known: true }
    }

    pub fn has(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// True when the table was actually read from `ffmpeg -filters`.
    pub fn is_known(&self) -> bool {
        self.known
    }
}

/// Confirmed encoder families for one media kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecCapabilities {
    /// Overall state of this encoder table: `Available` means the table was
    /// read and `codecs` is exhaustive, `Missing` means ffmpeg is absent (no
    /// encoder is usable), `Unknown` means the table could not be read.
    pub state: CapabilityState,
    /// Target codec families with a confirmed CPU encoder, sorted.
    pub codecs: Vec<String>,
}

impl Default for CodecCapabilities {
    fn default() -> Self {
        Self {
            state: CapabilityState::Unknown,
            codecs: Vec::new(),
        }
    }
}

impl CodecCapabilities {
    /// State of one target codec family. A codec absent from a confirmed table
    /// is `Missing`; an unread table stays `Unknown`.
    pub fn state_of(&self, codec: &str) -> CapabilityState {
        match self.state {
            CapabilityState::Available => {
                let token = normalize_target_codec(codec);
                if self.codecs.contains(&token) {
                    CapabilityState::Available
                } else {
                    CapabilityState::Missing
                }
            }
            other => other,
        }
    }
}

/// Verified description of what the installed FFmpeg-compatible backend can do.
///
/// Built only from checks that actually ran: the ffmpeg/ffprobe pair
/// ([`FfmpegCapability`]), the encoder table the ffmpeg binary printed and the
/// filter table it printed. The old pair capability keeps its meaning: nothing
/// ffmpeg-backed is available unless the pair is `Full`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBackendCapabilities {
    /// Old binary-pair capability; `Full`/`ProbeOnly`/`Missing` semantics are
    /// unchanged.
    pub ffmpeg_capability: FfmpegCapability,
    /// Metadata probe via ffprobe.
    pub probe: CapabilityState,
    /// Single-frame thumbnail via ffmpeg.
    pub thumbnail: CapabilityState,
    /// Preview sprite sheet via ffmpeg.
    pub preview: CapabilityState,
    /// Container rewrite / mux without re-encoding via ffmpeg. This is also
    /// the muxer that writes audio-only and copy-video target outputs.
    pub remux: CapabilityState,
    /// Audio target codecs with a confirmed encoder (`aac`, `mp3`).
    pub audio_encoders: CodecCapabilities,
    /// Video target codecs with a confirmed CPU encoder (`h264`, `hevc`).
    pub video_encoders: CodecCapabilities,
    /// HLS packaging. The packaging command encodes H.264/AAC and segments
    /// itself; `Available` only when ffmpeg plus `libx264` and `aac` encoders
    /// are confirmed.
    pub hls_packaging: CapabilityState,
    /// Subtitle burn-in. Confirmed `Missing`: the compatible adapter drops
    /// subtitles (`-sn`) and has no burn-in command.
    pub subtitle_burn_in: CapabilityState,
    /// Hardware acceleration usable as an optimisation. `Available` when an
    /// encoder for this platform is compiled into ffmpeg; actual device
    /// operation is not verified here and the old encode path falls back to
    /// the CPU.
    pub hardware_acceleration: CapabilityState,
    /// HDR-to-SDR tone mapping for a tone-map target. Requires the `zscale`
    /// and `tonemap` filters; SDR/untagged input needs no filter.
    pub tone_map_sdr: CapabilityState,
}

/// Derive the verified capability description from discovery results.
///
/// Pure: the caller passes the pair capability and the parsed encoder/filter
/// tables, so every Full / ProbeOnly / Missing / missing-encoder combination is
/// testable without binaries. Rules:
///
/// * `probe` needs ffprobe; `thumbnail`, `preview`, `remux` need the full pair.
/// * Codec families are listed only when ffmpeg is usable and the encoder table
///   was read; an unread table yields `Unknown` with an empty list.
/// * `hls_packaging` needs `libx264` and `aac` (the packaging command hardcodes
///   both; a missing encoder reports `Missing`, never "maybe").
/// * `hardware_acceleration` reports whether an accelerator encoder for this
///   platform is compiled in; it is never a substitute for a CPU encoder.
/// * `subtitle_burn_in` is `Missing`: the current adapter does not implement it.
/// * `tone_map_sdr` needs both the `zscale` and `tonemap` filters.
pub fn describe_capabilities(
    capability: FfmpegCapability,
    encoders: &EncoderSet,
    filters: &FilterSet,
) -> MediaBackendCapabilities {
    let ffmpeg_ok = capability.can_transcode();
    let probe_state = if capability.can_probe() {
        CapabilityState::Available
    } else {
        CapabilityState::Missing
    };
    let ffmpeg_state = if ffmpeg_ok {
        CapabilityState::Available
    } else {
        CapabilityState::Missing
    };
    let table_state = if !ffmpeg_ok {
        CapabilityState::Missing
    } else if encoders.is_known() {
        CapabilityState::Available
    } else {
        CapabilityState::Unknown
    };
    let codecs = |supported: &[(&str, &[&str])]| -> CodecCapabilities {
        if table_state != CapabilityState::Available {
            return CodecCapabilities {
                state: table_state,
                codecs: Vec::new(),
            };
        }
        let mut found: Vec<String> = supported
            .iter()
            .filter(|(_, candidates)| candidates.iter().any(|encoder| encoders.has(encoder)))
            .map(|(codec, _)| (*codec).to_string())
            .collect();
        found.sort();
        CodecCapabilities {
            state: CapabilityState::Available,
            codecs: found,
        }
    };
    let hls_packaging = if !ffmpeg_ok {
        CapabilityState::Missing
    } else if !encoders.is_known() {
        CapabilityState::Unknown
    } else if encoders.has("libx264") && encoders.has("aac") {
        CapabilityState::Available
    } else {
        CapabilityState::Missing
    };
    let hardware_acceleration = if !ffmpeg_ok {
        CapabilityState::Missing
    } else if !encoders.is_known() {
        CapabilityState::Unknown
    } else if resolve_hwaccel(HwAccel::Auto, encoders) != HwAccel::None {
        CapabilityState::Available
    } else {
        CapabilityState::Missing
    };
    let tone_map_sdr = if !ffmpeg_ok {
        CapabilityState::Missing
    } else if !filters.is_known() {
        CapabilityState::Unknown
    } else if filters.has("zscale") && filters.has("tonemap") {
        CapabilityState::Available
    } else {
        CapabilityState::Missing
    };
    MediaBackendCapabilities {
        ffmpeg_capability: capability,
        probe: probe_state,
        thumbnail: ffmpeg_state,
        preview: ffmpeg_state,
        remux: ffmpeg_state,
        audio_encoders: codecs(TARGET_AUDIO_ENCODERS),
        video_encoders: codecs(TARGET_VIDEO_ENCODERS),
        hls_packaging,
        subtitle_burn_in: CapabilityState::Missing,
        hardware_acceleration,
        tone_map_sdr,
    }
}

/// Source of a verified capability description.
///
/// [`MediaOps`] is the production implementation (the FFmpeg-compatible
/// adapter); tests and diagnostics inject [`FakeCapabilityProvider`] so Full,
/// ProbeOnly, Missing and missing-encoder combinations need no binaries.
pub trait MediaCapabilityProvider {
    fn media_capabilities(&self) -> MediaBackendCapabilities;
}

/// Fake encoder table covering every target codec the adapter supports plus
/// platform hardware encoders (used by [`FakeCapabilityProvider::full`]).
pub const FAKE_FULL_ENCODER_TABLE: &str = "\
 V....D libx264              H.264 (codec h264)\n \
 V....D libx265              HEVC (codec hevc)\n \
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder\n \
 V....D h264_videotoolbox    VideoToolbox H.264 encoder\n \
 A....D aac                  AAC (Advanced Audio Coding)\n \
 A....D libmp3lame           libmp3lame MP3 (codec mp3)\n";

/// Fake filter table with the two filters HDR-to-SDR tone mapping needs.
pub const FAKE_TONE_MAP_FILTER_TABLE: &str = "\
 TSC zscale              V->V       Apply resizing, colorspace and bit depth conversion.\n \
 .S. tonemap             V->V       Conversion to/from different dynamic ranges.\n";

/// Injectable fake capability provider for tests and diagnostics.
///
/// It only describes capabilities; it never executes media operations. The
/// real adapter remains [`MediaOps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeCapabilityProvider {
    capabilities: MediaBackendCapabilities,
}

impl FakeCapabilityProvider {
    /// Wrap an explicit capability description.
    pub fn new(capabilities: MediaBackendCapabilities) -> Self {
        Self { capabilities }
    }

    /// Describe from fake discovery results (no process is run).
    pub fn from_discovery(
        capability: FfmpegCapability,
        encoders: &EncoderSet,
        filters: &FilterSet,
    ) -> Self {
        Self::new(describe_capabilities(capability, encoders, filters))
    }

    /// Full install with fake encoder and filter tables.
    pub fn with_encoder_table(encoders: &str, filters: &str) -> Self {
        Self::from_discovery(
            FfmpegCapability::Full,
            &EncoderSet::parse(encoders),
            &FilterSet::parse(filters),
        )
    }

    /// Full install with every target codec, HLS packaging, hardware
    /// acceleration and tone mapping confirmed.
    pub fn full() -> Self {
        Self::with_encoder_table(FAKE_FULL_ENCODER_TABLE, FAKE_TONE_MAP_FILTER_TABLE)
    }

    /// Probe-only install: ffprobe works, nothing encodes.
    pub fn probe_only() -> Self {
        Self::from_discovery(
            FfmpegCapability::ProbeOnly,
            &EncoderSet::default(),
            &FilterSet::default(),
        )
    }

    /// Missing install: neither binary works.
    pub fn missing() -> Self {
        Self::from_discovery(
            FfmpegCapability::Missing,
            &EncoderSet::default(),
            &FilterSet::default(),
        )
    }

    pub fn capabilities(&self) -> &MediaBackendCapabilities {
        &self.capabilities
    }
}

impl MediaCapabilityProvider for FakeCapabilityProvider {
    fn media_capabilities(&self) -> MediaBackendCapabilities {
        self.capabilities.clone()
    }
}

// --- negotiated target transcode (T04 target execution, T08 adapter side) ----

/// Default H.264 quality for a negotiated target transcode (T04 targets carry
/// constraints, not a typed preset).
pub const TARGET_H264_CRF: u8 = 23;
/// Default HEVC quality for a negotiated target transcode.
pub const TARGET_HEVC_CRF: u8 = 26;
/// Default speed preset for a target video re-encode.
pub const TARGET_ENCODER_SPEED: &str = "veryfast";
/// Default bitrate for a target audio re-encode.
pub const TARGET_AUDIO_BITRATE: &str = "160k";

/// Filter chain that tone-maps HDR-tagged input to 8-bit SDR (BT.709).
///
/// Verified against an HDR10-tagged (`smpte2084`/`bt2020`) sample: the output
/// is 8-bit `yuv420p` tagged BT.709. SDR/untagged input cannot take this chain
/// (zimg has no 8-bit linear path and no colorspace metadata to follow), so it
/// is never applied to untagged input.
pub const TONE_MAP_SDR_FILTER: &str = "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

/// Requested target for one negotiated transcode: the adapter-side subset of
/// the T04 `PlaybackTarget`.
///
/// The media layer maps a `PlaybackTarget` into this after checking its static
/// shape; [`plan_target_transcode`] resolves it against the verified
/// capabilities and encoder table. Fields outside the supported matrix are
/// rejected, never silently ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscodeTargetSpec {
    /// Target container; only `mp4` is executable by the transcode job.
    pub container: Option<String>,
    /// `copy`, `h264`, `hevc`, or `None` for an audio-only output.
    pub video_codec: Option<String>,
    /// `copy`, `aac`, `mp3`, or `None` for a video-only output.
    pub audio_codec: Option<String>,
    /// Video bitrate ceiling in bits per second.
    pub video_bitrate_bps: Option<u64>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    /// Maximum output bit depth; the target path emits 8-bit 4:2:0 for any
    /// cap of 8 or more and rejects caps below 8.
    pub max_bit_depth: Option<u8>,
    /// Tone-map HDR input to SDR (T04 `hdr = Some(Sdr)`).
    pub tone_map_sdr: bool,
}

/// A target the compatible backend refuses to execute.
///
/// Rejection happens before any output is created; callers must not report
/// success, and T05 can preflight with it to avoid enqueueing the job at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRejection {
    /// Stable machine-readable code (for example `video-encoder-missing`).
    pub code: &'static str,
    /// Human-readable detail for logs and job errors.
    pub message: String,
}

impl TargetRejection {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Resolved video plan for one target transcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetVideoStream {
    /// Target video codec family (`copy`, `h264`, `hevc`).
    pub codec: String,
    /// `copy`, or the resolved ffmpeg CPU encoder name (`libx264`, `libx265`).
    pub encoder: String,
    /// Video bitrate ceiling (bits/s), applied as `-maxrate`/`-bufsize`.
    pub max_bitrate_bps: Option<u64>,
    /// Even-rounded caps; scaling never upscales.
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

/// Resolved audio plan for one target transcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAudioStream {
    /// Target audio codec family (`copy`, `aac`, `mp3`).
    pub codec: String,
    /// `copy`, or the resolved ffmpeg encoder name (`aac`, `libmp3lame`, ...).
    pub encoder: String,
}

/// Fully resolved plan for one negotiated target transcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetTranscodePlan {
    /// Video stream plan; `None` for an audio-only output.
    pub video: Option<TargetVideoStream>,
    /// Audio stream plan; `None` for a video-only output.
    pub audio: Option<TargetAudioStream>,
    /// Apply the HDR-to-SDR tone-map filter chain (the source was detected as
    /// HDR and the target asked for SDR).
    pub tone_map: bool,
    /// Force an 8-bit 4:2:0 output pixel format.
    pub eight_bit: bool,
}

/// Resolve a requested target against verified capabilities and the confirmed
/// encoder table.
///
/// Pure: no process is spawned. `source_is_hdr` only decides whether a
/// tone-map request needs the filter chain; an SDR/untagged source is already
/// SDR and is emitted as 8-bit 4:2:0 without one. `hardware_acceleration` is
/// not part of the target: the target path encodes on the confirmed CPU
/// encoders (the old preset path keeps hardware acceleration and CPU fallback).
pub fn plan_target_transcode(
    capabilities: &MediaBackendCapabilities,
    encoders: &EncoderSet,
    target: &TranscodeTargetSpec,
    source_is_hdr: bool,
) -> std::result::Result<TargetTranscodePlan, TargetRejection> {
    fn reject<T>(
        code: &'static str,
        message: impl Into<String>,
    ) -> std::result::Result<T, TargetRejection> {
        Err(TargetRejection::new(code, message))
    }

    // 1. The old pair capability stays authoritative: no ffmpeg-backed target
    //    runs unless the pair is Full and the remux/mux path is available.
    if capabilities.ffmpeg_capability != FfmpegCapability::Full {
        return reject(
            "backend-missing",
            format!(
                "ffmpeg/ffprobe are not fully available ({})",
                capabilities.ffmpeg_capability.as_str()
            ),
        );
    }
    match capabilities.remux {
        CapabilityState::Available => {}
        CapabilityState::Unknown => {
            return reject(
                "backend-unknown",
                "the ffmpeg mux/remux path could not be confirmed",
            );
        }
        CapabilityState::Missing => {
            return reject("backend-missing", "ffmpeg is not available");
        }
    }

    // 2. Container: the transcode job only produces MP4. HLS is a different
    //    job and a different old path; non-MP4 targets are rejected.
    match target
        .container
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => {}
        Some("hls") => {
            return reject(
                "target-container-unsupported",
                "HLS targets are executed by the hls_package job; the transcode handler only produces mp4",
            );
        }
        Some(other) => {
            return reject(
                "target-container-unsupported",
                format!(
                    "transcode target container '{other}' is not supported; only mp4 is produced"
                ),
            );
        }
        None => {
            return reject(
                "target-container-unsupported",
                "target.container is required and must be \"mp4\"",
            );
        }
    }

    // 3. HDR: only tone-map to SDR is implemented; when demanded, the filters
    //    it needs must have been confirmed.
    if target.tone_map_sdr && !capabilities.tone_map_sdr.is_available() {
        return match capabilities.tone_map_sdr {
            CapabilityState::Unknown => reject(
                "tone-map-unknown",
                "HDR-to-SDR tone mapping could not be confirmed (filter table unread)",
            ),
            _ => reject(
                "tone-map-unavailable",
                "HDR-to-SDR tone mapping requires the ffmpeg zscale and tonemap filters, which are not available",
            ),
        };
    }

    // 4. Codec targets: `copy` or a target family from the static support
    //    table; everything else is rejected explicitly.
    enum VideoRequest {
        Copy,
        Encode(String),
    }
    let video = match target.video_codec.as_deref() {
        None => None,
        Some(raw) if raw.trim().eq_ignore_ascii_case("copy") => Some(VideoRequest::Copy),
        Some(raw) => {
            let token = normalize_target_codec(raw);
            if video_target_encoders(&token).is_none() {
                return reject(
                    "unsupported-video-target",
                    format!(
                        "unsupported video target codec '{}'; supported targets: h264, hevc (or copy)",
                        raw.trim()
                    ),
                );
            }
            Some(VideoRequest::Encode(token))
        }
    };
    enum AudioRequest {
        Copy,
        Encode(String),
    }
    let audio = match target.audio_codec.as_deref() {
        None => None,
        Some(raw) if raw.trim().eq_ignore_ascii_case("copy") => Some(AudioRequest::Copy),
        Some(raw) => {
            let token = normalize_target_codec(raw);
            if audio_target_encoders(&token).is_none() {
                return reject(
                    "unsupported-audio-target",
                    format!(
                        "unsupported audio target codec '{}'; supported targets: aac, mp3 (or copy)",
                        raw.trim()
                    ),
                );
            }
            Some(AudioRequest::Encode(token))
        }
    };
    if video.is_none() && audio.is_none() {
        return reject(
            "empty-target",
            "target has neither a video nor an audio stream to produce",
        );
    }

    // 5. Constraints only apply to a re-encoded video stream.
    let has_video_constraints = target.video_bitrate_bps.is_some()
        || target.max_width.is_some()
        || target.max_height.is_some()
        || target.max_bit_depth.is_some()
        || target.tone_map_sdr;
    if video.is_none() && has_video_constraints {
        return reject(
            "constraints-require-video",
            "target carries video bitrate/resolution/bit-depth/HDR constraints but no video stream",
        );
    }
    if matches!(video, Some(VideoRequest::Copy)) && has_video_constraints {
        return reject(
            "constraints-require-reencode",
            "video copy cannot apply bitrate/resolution/bit-depth/tone-map constraints; choose a video encoder target",
        );
    }
    if target.video_bitrate_bps == Some(0) {
        return reject("invalid-target", "video_bitrate_bps must be greater than 0");
    }
    let even_cap =
        |value: Option<u32>, field: &str| -> std::result::Result<Option<u32>, TargetRejection> {
            match value {
                None => Ok(None),
                Some(cap) if cap < 2 => Err(TargetRejection::new(
                    "invalid-target",
                    format!("{field} must be at least 2 pixels"),
                )),
                // yuv420p needs even dimensions; cap rounded down still obeys the limit.
                Some(cap) => Ok(Some(cap - (cap % 2))),
            }
        };
    let max_width = even_cap(target.max_width, "max_width")?;
    let max_height = even_cap(target.max_height, "max_height")?;
    if let Some(depth) = target.max_bit_depth {
        if depth < 8 {
            return reject(
                "invalid-target",
                format!(
                    "max_bit_depth {depth} is not supported; the target path emits at least 8-bit 4:2:0"
                ),
            );
        }
    }

    // 6. Resolve encoders from the confirmed table; a missing or unconfirmed
    //    encoder is a rejection, never a silent fallback to another codec.
    let video_stream = match video {
        None => None,
        Some(VideoRequest::Copy) => Some(TargetVideoStream {
            codec: "copy".to_string(),
            encoder: "copy".to_string(),
            max_bitrate_bps: None,
            max_width: None,
            max_height: None,
        }),
        Some(VideoRequest::Encode(codec)) => {
            match capabilities.video_encoders.state_of(&codec) {
                CapabilityState::Available => {}
                CapabilityState::Unknown => {
                    return reject(
                        "video-encoder-unknown",
                        format!(
                            "video target '{codec}' could not be confirmed (encoder table unread)"
                        ),
                    );
                }
                CapabilityState::Missing => {
                    let candidates = video_target_encoders(&codec)
                        .map(|list| list.join(" or "))
                        .unwrap_or_default();
                    return reject(
                        "video-encoder-missing",
                        format!(
                            "video target '{codec}' requires an ffmpeg encoder ({candidates}) that is not available"
                        ),
                    );
                }
            }
            let Some(encoder) = encoder_for_video_codec(&codec, encoders) else {
                return reject(
                    "video-encoder-missing",
                    format!("video target '{codec}' has no confirmed ffmpeg encoder"),
                );
            };
            Some(TargetVideoStream {
                codec,
                encoder: encoder.to_string(),
                max_bitrate_bps: target.video_bitrate_bps,
                max_width,
                max_height,
            })
        }
    };
    let audio_stream = match audio {
        None => None,
        Some(AudioRequest::Copy) => Some(TargetAudioStream {
            codec: "copy".to_string(),
            encoder: "copy".to_string(),
        }),
        Some(AudioRequest::Encode(codec)) => {
            match capabilities.audio_encoders.state_of(&codec) {
                CapabilityState::Available => {}
                CapabilityState::Unknown => {
                    return reject(
                        "audio-encoder-unknown",
                        format!(
                            "audio target '{codec}' could not be confirmed (encoder table unread)"
                        ),
                    );
                }
                CapabilityState::Missing => {
                    let candidates = audio_target_encoders(&codec)
                        .map(|list| list.join(" or "))
                        .unwrap_or_default();
                    return reject(
                        "audio-encoder-missing",
                        format!(
                            "audio target '{codec}' requires an ffmpeg encoder ({candidates}) that is not available"
                        ),
                    );
                }
            }
            let Some(encoder) = encoder_for_audio_codec(&codec, encoders) else {
                return reject(
                    "audio-encoder-missing",
                    format!("audio target '{codec}' has no confirmed ffmpeg encoder"),
                );
            };
            Some(TargetAudioStream {
                codec,
                encoder: encoder.to_string(),
            })
        }
    };

    // 7. Output pixel policy: tone-map or any bit-depth cap emits 8-bit 4:2:0
    //    (which satisfies every cap >= 8); otherwise the source pixel format is
    //    left to the encoder, like the old transcode path.
    let tone_map = target.tone_map_sdr && source_is_hdr;
    let eight_bit = target.tone_map_sdr || target.max_bit_depth.is_some();
    Ok(TargetTranscodePlan {
        video: video_stream,
        audio: audio_stream,
        tone_map,
        eight_bit,
    })
}

/// No-upscale scale filter for target resolution caps (even already guaranteed
/// by [`plan_target_transcode`]).
fn scale_filter(max_width: Option<u32>, max_height: Option<u32>) -> Option<String> {
    match (max_width, max_height) {
        (Some(width), Some(height)) => Some(format!(
            "scale=w='min(iw,{width})':h='min(ih,{height})':force_original_aspect_ratio=decrease:force_divisible_by=2"
        )),
        (Some(width), None) => Some(format!("scale=w='min(iw,{width})':h=-2")),
        (None, Some(height)) => Some(format!("scale=w=-2:h='min(ih,{height})'")),
        (None, None) => None,
    }
}

/// Build the ffmpeg arguments for a negotiated target transcode.
///
/// Pure: every target cell is covered by argument snapshot tests instead of a
/// real encode. The output is always MP4 (`-movflags +faststart -f mp4`).
/// Audio-only targets map only audio; video-only targets map only video.
/// `copy` streams drop every encoder-only flag; a video re-encode carries
/// `-maxrate`/`-bufsize` for a bitrate ceiling, a no-upscale `-vf scale=...`
/// for resolution caps, the tone-map chain for HDR→SDR and `-pix_fmt yuv420p`
/// for 8-bit output. Hardware acceleration is not used on this path.
pub fn build_target_transcode_args(
    input: &MediaInput,
    output: &Path,
    plan: &TargetTranscodePlan,
    audio_stream: Option<usize>,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;

    fn text(value: &str) -> OsString {
        OsString::from(value)
    }

    let mut args: Vec<OsString> = ["-y", "-v", "error", "-nostats", "-progress", "pipe:1", "-i"]
        .iter()
        .map(|value| text(value))
        .collect();
    args.push(input.as_os());
    if plan.video.is_some() {
        args.extend(["-map", "0:v:0"].iter().map(|value| text(value)));
    }
    if plan.audio.is_some() {
        args.push(text("-map"));
        args.push(text(&audio_map(audio_stream)));
    }
    args.extend(
        ["-sn", "-dn", "-map_chapters", "-1"]
            .iter()
            .map(|value| text(value)),
    );

    if let Some(video) = &plan.video {
        if video.encoder == "copy" {
            args.extend(["-c:v", "copy"].iter().map(|value| text(value)));
        } else {
            let mut filters: Vec<String> = Vec::new();
            if plan.tone_map {
                filters.push(TONE_MAP_SDR_FILTER.to_string());
            }
            if let Some(scale) = scale_filter(video.max_width, video.max_height) {
                filters.push(scale);
            }
            if !filters.is_empty() {
                args.push(text("-vf"));
                args.push(text(&filters.join(",")));
            }
            args.push(text("-c:v"));
            args.push(text(&video.encoder));
            args.extend(
                ["-preset", TARGET_ENCODER_SPEED]
                    .iter()
                    .map(|value| text(value)),
            );
            let crf = if video.codec == "hevc" {
                TARGET_HEVC_CRF
            } else {
                TARGET_H264_CRF
            };
            args.push(text("-crf"));
            args.push(text(&crf.to_string()));
            if let Some(maxrate) = video.max_bitrate_bps {
                let maxrate_text = maxrate.to_string();
                let bufsize_text = maxrate.saturating_mul(2).to_string();
                args.push(text("-maxrate"));
                args.push(text(&maxrate_text));
                args.push(text("-bufsize"));
                args.push(text(&bufsize_text));
            }
            if plan.eight_bit {
                args.extend(["-pix_fmt", "yuv420p"].iter().map(|value| text(value)));
            }
        }
    }
    if let Some(audio) = &plan.audio {
        if audio.encoder == "copy" {
            args.extend(["-c:a", "copy"].iter().map(|value| text(value)));
        } else {
            args.push(text("-c:a"));
            args.push(text(&audio.encoder));
            args.extend(
                ["-b:a", TARGET_AUDIO_BITRATE]
                    .iter()
                    .map(|value| text(value)),
            );
        }
    }
    args.extend(
        ["-movflags", "+faststart", "-f", "mp4"]
            .iter()
            .map(|value| text(value)),
    );
    args.push(output.as_os_str().to_owned());
    args
}

/// Whether a `color_transfer`/`color_primaries` pair describes HDR.
///
/// `unknown`/`unspecified` transfer is treated as SDR (untagged): there is no
/// reliable tone-map path without metadata.
pub fn is_hdr_color(transfer: Option<&str>, primaries: Option<&str>) -> bool {
    const HDR_TRANSFERS: &[&str] = &[
        "smpte2084",
        "arib-std-b67",
        "smpte428",
        "bt2020-10",
        "bt2020-12",
    ];
    transfer
        .is_some_and(|value| HDR_TRANSFERS.contains(&value.trim().to_ascii_lowercase().as_str()))
        || primaries.is_some_and(|value| value.trim().eq_ignore_ascii_case("bt2020"))
}

/// Parse the `color_transfer=`/`color_primaries=` lines printed by the color
/// probe and decide whether the source is HDR. Pure; unknown metadata is SDR.
pub fn color_metadata_is_hdr(text: &str) -> bool {
    let mut transfer = None;
    let mut primaries = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("color_transfer=") {
            transfer = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("color_primaries=") {
            primaries = Some(value.trim().to_string());
        }
    }
    is_hdr_color(transfer.as_deref(), primaries.as_deref())
}

impl MediaCapabilityProvider for MediaOps {
    fn media_capabilities(&self) -> MediaBackendCapabilities {
        MediaOps::capabilities(self)
    }
}

#[cfg(test)]
mod t08_tests {
    use super::*;

    fn fake_binary(dir: &Path, name: &str, windows_body: &str, unix_body: &str) -> PathBuf {
        #[cfg(windows)]
        {
            let _ = unix_body;
            let path = dir.join(format!("{name}.cmd"));
            std::fs::write(&path, windows_body).unwrap();
            path
        }
        #[cfg(unix)]
        {
            let _ = windows_body;
            use std::os::unix::fs::PermissionsExt;

            let path = dir.join(name);
            std::fs::write(&path, unix_body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
    }

    // --- T08 verified capabilities and target transcode ----------------------

    const TEST_ENCODER_TABLE: &str = "\
 V....D libx264              H.264 (codec h264)\n \
 V....D libx265              HEVC (codec hevc)\n \
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder\n \
 V....D h264_videotoolbox    VideoToolbox H.264 encoder\n \
 A....D aac                  AAC (Advanced Audio Coding)\n \
 A....D libmp3lame           libmp3lame MP3 (codec mp3)\n";

    const TEST_FILTER_TABLE: &str = "\
 TSC zscale              V->V       colorspace conversion\n \
 .S. tonemap             V->V       tone mapping\n";

    fn full_capabilities() -> MediaBackendCapabilities {
        describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::parse(TEST_ENCODER_TABLE),
            &FilterSet::parse(TEST_FILTER_TABLE),
        )
    }

    fn spec(video: Option<&str>, audio: Option<&str>) -> TranscodeTargetSpec {
        TranscodeTargetSpec {
            container: Some("mp4".to_string()),
            video_codec: video.map(str::to_string),
            audio_codec: audio.map(str::to_string),
            video_bitrate_bps: None,
            max_width: None,
            max_height: None,
            max_bit_depth: None,
            tone_map_sdr: false,
        }
    }

    fn rejection_code(
        capabilities: &MediaBackendCapabilities,
        encoders: &EncoderSet,
        target: &TranscodeTargetSpec,
        source_is_hdr: bool,
    ) -> &'static str {
        plan_target_transcode(capabilities, encoders, target, source_is_hdr)
            .expect_err("target must be rejected")
            .code
    }

    fn target_args(plan: &TargetTranscodePlan, audio_stream: Option<usize>) -> Vec<String> {
        build_target_transcode_args(
            &MediaInput::path("in.mkv"),
            Path::new("out.mp4"),
            plan,
            audio_stream,
        )
        .into_iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn capabilities_report_only_verified_encoders_and_tools() {
        let full = full_capabilities();
        assert_eq!(full.ffmpeg_capability, FfmpegCapability::Full);
        assert_eq!(full.probe, CapabilityState::Available);
        assert_eq!(full.thumbnail, CapabilityState::Available);
        assert_eq!(full.preview, CapabilityState::Available);
        assert_eq!(full.remux, CapabilityState::Available);
        assert_eq!(full.audio_encoders.state, CapabilityState::Available);
        assert_eq!(full.audio_encoders.codecs, vec!["aac", "mp3"]);
        assert_eq!(full.video_encoders.state, CapabilityState::Available);
        assert_eq!(full.video_encoders.codecs, vec!["h264", "hevc"]);
        assert_eq!(full.hls_packaging, CapabilityState::Available);
        assert_eq!(full.tone_map_sdr, CapabilityState::Available);
        assert_eq!(full.hardware_acceleration, CapabilityState::Available);
        // The adapter drops subtitles and has no burn-in command: confirmed
        // missing, never reported as supported.
        assert_eq!(full.subtitle_burn_in, CapabilityState::Missing);

        // A codec absent from a confirmed table is missing, not "maybe".
        assert_eq!(
            full.video_encoders.state_of("h264"),
            CapabilityState::Available
        );
        assert_eq!(
            full.video_encoders.state_of("avc"),
            CapabilityState::Available
        );
        assert_eq!(
            full.video_encoders.state_of("vp9"),
            CapabilityState::Missing
        );
        assert_eq!(
            full.audio_encoders.state_of("mp3"),
            CapabilityState::Available
        );
        assert_eq!(
            full.audio_encoders.state_of("opus"),
            CapabilityState::Missing
        );
    }

    #[test]
    fn partial_encoder_table_reports_missing_h264_and_hls() {
        let caps = describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::parse(" V....D libx265 HEVC\n A....D aac AAC\n A....D libmp3lame MP3\n"),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        assert_eq!(caps.video_encoders.codecs, vec!["hevc"]);
        assert_eq!(
            caps.video_encoders.state_of("h264"),
            CapabilityState::Missing
        );
        assert_eq!(
            caps.video_encoders.state_of("hevc"),
            CapabilityState::Available
        );
        assert_eq!(caps.audio_encoders.codecs, vec!["aac", "mp3"]);
        // HLS packaging hardcodes libx264 + aac: without libx264 it is missing.
        assert_eq!(caps.hls_packaging, CapabilityState::Missing);
        assert_eq!(caps.hardware_acceleration, CapabilityState::Missing);
        // The basic ffmpeg-backed operations still work with the full pair.
        assert_eq!(caps.remux, CapabilityState::Available);
        assert_eq!(caps.tone_map_sdr, CapabilityState::Available);
    }

    #[test]
    fn probe_only_and_missing_report_no_encoding() {
        let probe_only = describe_capabilities(
            FfmpegCapability::ProbeOnly,
            &EncoderSet::parse(TEST_ENCODER_TABLE),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        assert_eq!(probe_only.probe, CapabilityState::Available);
        for state in [
            probe_only.thumbnail,
            probe_only.preview,
            probe_only.remux,
            probe_only.hls_packaging,
            probe_only.subtitle_burn_in,
            probe_only.hardware_acceleration,
            probe_only.tone_map_sdr,
        ] {
            assert_eq!(state, CapabilityState::Missing);
        }
        assert_eq!(probe_only.audio_encoders.state, CapabilityState::Missing);
        assert!(probe_only.audio_encoders.codecs.is_empty());
        assert_eq!(probe_only.video_encoders.state, CapabilityState::Missing);
        assert!(probe_only.video_encoders.codecs.is_empty());

        let missing = describe_capabilities(
            FfmpegCapability::Missing,
            &EncoderSet::parse(TEST_ENCODER_TABLE),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        assert_eq!(missing.probe, CapabilityState::Missing);
        for state in [
            missing.thumbnail,
            missing.preview,
            missing.remux,
            missing.hls_packaging,
            missing.subtitle_burn_in,
            missing.hardware_acceleration,
            missing.tone_map_sdr,
        ] {
            assert_eq!(state, CapabilityState::Missing);
        }
        assert_eq!(missing.audio_encoders.state, CapabilityState::Missing);
        assert_eq!(missing.video_encoders.state, CapabilityState::Missing);
    }

    #[test]
    fn unread_tables_are_unknown_and_a_read_empty_table_is_confirmed_empty() {
        assert!(!EncoderSet::default().is_known());
        assert!(EncoderSet::parse("").is_known());
        assert!(!FilterSet::default().is_known());
        assert!(FilterSet::parse("").is_known());

        let unknown = describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::default(),
            &FilterSet::default(),
        );
        assert_eq!(unknown.remux, CapabilityState::Available);
        assert_eq!(unknown.audio_encoders.state, CapabilityState::Unknown);
        assert_eq!(
            unknown.audio_encoders.state_of("aac"),
            CapabilityState::Unknown
        );
        assert_eq!(unknown.video_encoders.state, CapabilityState::Unknown);
        assert_eq!(unknown.hls_packaging, CapabilityState::Unknown);
        assert_eq!(unknown.hardware_acceleration, CapabilityState::Unknown);
        assert_eq!(unknown.tone_map_sdr, CapabilityState::Unknown);
        assert!(unknown.video_encoders.codecs.is_empty());

        let empty = describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::parse(""),
            &FilterSet::parse(""),
        );
        assert_eq!(empty.audio_encoders.state, CapabilityState::Available);
        assert!(empty.audio_encoders.codecs.is_empty());
        assert_eq!(
            empty.audio_encoders.state_of("aac"),
            CapabilityState::Missing
        );
        assert_eq!(empty.video_encoders.state, CapabilityState::Available);
        assert_eq!(
            empty.video_encoders.state_of("h264"),
            CapabilityState::Missing
        );
        assert_eq!(empty.hls_packaging, CapabilityState::Missing);
        assert_eq!(empty.tone_map_sdr, CapabilityState::Missing);
    }

    #[test]
    fn tone_map_needs_both_zscale_and_tonemap_filters() {
        let encoders = EncoderSet::parse(TEST_ENCODER_TABLE);
        let no_filters = describe_capabilities(
            FfmpegCapability::Full,
            &encoders,
            &FilterSet::parse(" TSC scale V->V scale\n"),
        );
        assert_eq!(no_filters.tone_map_sdr, CapabilityState::Missing);
        let only_zscale = describe_capabilities(
            FfmpegCapability::Full,
            &encoders,
            &FilterSet::parse(" TSC zscale V->V colorspace\n"),
        );
        assert_eq!(only_zscale.tone_map_sdr, CapabilityState::Missing);
        let only_tonemap = describe_capabilities(
            FfmpegCapability::Full,
            &encoders,
            &FilterSet::parse(" .S. tonemap V->V tonemap\n"),
        );
        assert_eq!(only_tonemap.tone_map_sdr, CapabilityState::Missing);
        // An unread filter table leaves tone mapping unconfirmed; the encoder
        // table that was read stays usable.
        let unknown_filters =
            describe_capabilities(FfmpegCapability::Full, &encoders, &FilterSet::default());
        assert_eq!(unknown_filters.tone_map_sdr, CapabilityState::Unknown);
        assert_eq!(
            unknown_filters.video_encoders.state,
            CapabilityState::Available
        );
    }

    #[test]
    fn fake_provider_covers_full_probe_only_missing_and_missing_encoders() {
        let full = FakeCapabilityProvider::full();
        let caps = full.media_capabilities();
        assert_eq!(caps.ffmpeg_capability, FfmpegCapability::Full);
        assert_eq!(caps.video_encoders.codecs, vec!["h264", "hevc"]);
        assert_eq!(caps.audio_encoders.codecs, vec!["aac", "mp3"]);
        assert_eq!(caps.hls_packaging, CapabilityState::Available);
        assert_eq!(caps.tone_map_sdr, CapabilityState::Available);
        assert_eq!(caps.hardware_acceleration, CapabilityState::Available);
        assert_eq!(caps.subtitle_burn_in, CapabilityState::Missing);

        let probe_only = FakeCapabilityProvider::probe_only();
        assert_eq!(probe_only.capabilities().probe, CapabilityState::Available);
        assert_eq!(probe_only.capabilities().remux, CapabilityState::Missing);
        assert_eq!(
            probe_only.capabilities().video_encoders.state,
            CapabilityState::Missing
        );

        let missing = FakeCapabilityProvider::missing();
        assert_eq!(missing.capabilities().probe, CapabilityState::Missing);
        assert_eq!(
            missing.capabilities().tone_map_sdr,
            CapabilityState::Missing
        );

        let partial = FakeCapabilityProvider::with_encoder_table(
            " V....D libx265 HEVC\n A....D aac AAC\n",
            TEST_FILTER_TABLE,
        );
        assert_eq!(
            partial.capabilities().video_encoders.state_of("h264"),
            CapabilityState::Missing
        );
        assert_eq!(
            partial.capabilities().audio_encoders.state_of("mp3"),
            CapabilityState::Missing
        );
        assert_eq!(
            partial.capabilities().hls_packaging,
            CapabilityState::Missing
        );

        // The trait object works for injectable diagnostics.
        let provider: &dyn MediaCapabilityProvider = &full;
        assert_eq!(provider.media_capabilities(), *full.capabilities());
    }

    #[test]
    fn target_encoder_resolution_uses_the_confirmed_table() {
        let set = EncoderSet::parse(TEST_ENCODER_TABLE);
        assert_eq!(encoder_for_video_codec("h264", &set), Some("libx264"));
        assert_eq!(encoder_for_video_codec("hevc", &set), Some("libx265"));
        assert_eq!(encoder_for_video_codec("libx265", &set), Some("libx265"));
        assert_eq!(encoder_for_audio_codec("aac", &set), Some("aac"));
        assert_eq!(encoder_for_audio_codec("mp3", &set), Some("libmp3lame"));
        // A build with only libshine still encodes MP3, via the fallback name.
        let shine = EncoderSet::parse(" A....D libshine MP3 (codec mp3)\n");
        assert_eq!(encoder_for_audio_codec("mp3", &shine), Some("libshine"));
        assert_eq!(encoder_for_audio_codec("aac", &shine), None);
        assert_eq!(encoder_for_video_codec("vp9", &set), None);
        assert_eq!(encoder_for_audio_codec("opus", &set), None);

        assert_eq!(normalize_target_codec("AVC"), "h264");
        assert_eq!(normalize_target_codec("h.265"), "hevc");
        assert_eq!(normalize_target_codec("libmp3lame"), "mp3");
        assert_eq!(normalize_target_codec("copy"), "copy");
    }

    #[test]
    fn plan_target_transcode_accepts_the_supported_matrix() {
        let caps = full_capabilities();
        let encoders = EncoderSet::parse(TEST_ENCODER_TABLE);

        // MP4 / H.264 / AAC, no constraints.
        let plan = plan_target_transcode(&caps, &encoders, &spec(Some("h264"), Some("aac")), false)
            .unwrap();
        let video = plan.video.as_ref().unwrap();
        assert_eq!(video.codec, "h264");
        assert_eq!(video.encoder, "libx264");
        assert_eq!(video.max_bitrate_bps, None);
        assert_eq!(plan.audio.as_ref().unwrap().encoder, "aac");
        assert!(!plan.tone_map);
        assert!(!plan.eight_bit);

        // Constraints + tone-map SDR: caps rounded down to even, tone-map only
        // applied to an HDR source, 8-bit output either way.
        let mut constrained = spec(Some("h264"), Some("aac"));
        constrained.video_bitrate_bps = Some(1_400_000);
        constrained.max_width = Some(1281);
        constrained.max_height = Some(720);
        constrained.max_bit_depth = Some(8);
        constrained.tone_map_sdr = true;
        let sdr = plan_target_transcode(&caps, &encoders, &constrained, false).unwrap();
        let video = sdr.video.as_ref().unwrap();
        assert_eq!(video.max_bitrate_bps, Some(1_400_000));
        assert_eq!(video.max_width, Some(1280));
        assert_eq!(video.max_height, Some(720));
        assert!(!sdr.tone_map, "an SDR source needs no tone-map chain");
        assert!(sdr.eight_bit);
        let hdr = plan_target_transcode(&caps, &encoders, &constrained, true).unwrap();
        assert!(hdr.tone_map);
        assert!(hdr.eight_bit);

        // HEVC target.
        let plan = plan_target_transcode(&caps, &encoders, &spec(Some("hevc"), Some("aac")), false)
            .unwrap();
        assert_eq!(plan.video.as_ref().unwrap().encoder, "libx265");

        // Audio-only target (video_codec = None): copy video is not involved.
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(None, Some("mp3")), false).unwrap();
        assert!(plan.video.is_none());
        assert_eq!(plan.audio.as_ref().unwrap().codec, "mp3");
        assert_eq!(plan.audio.as_ref().unwrap().encoder, "libmp3lame");

        // Video-only target: no audio stream in the output.
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(Some("copy"), None), false).unwrap();
        assert_eq!(plan.video.as_ref().unwrap().encoder, "copy");
        assert!(plan.audio.is_none());

        // Remux (copy/copy) and audio-transcode-only (copy + aac).
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(Some("copy"), Some("copy")), false)
                .unwrap();
        assert_eq!(plan.audio.as_ref().unwrap().encoder, "copy");
        let plan = plan_target_transcode(&caps, &encoders, &spec(Some("copy"), Some("aac")), false)
            .unwrap();
        assert_eq!(plan.video.as_ref().unwrap().encoder, "copy");
        assert_eq!(plan.audio.as_ref().unwrap().encoder, "aac");

        // Audio-only copy is still a container write, backed by ffmpeg.
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(None, Some("copy")), false).unwrap();
        assert!(plan.video.is_none());
        assert_eq!(plan.audio.as_ref().unwrap().encoder, "copy");
    }

    #[test]
    fn plan_target_transcode_rejects_unsupported_targets_and_missing_encoders() {
        let caps = full_capabilities();
        let encoders = EncoderSet::parse(TEST_ENCODER_TABLE);

        // Container: only MP4; HLS belongs to the hls_package job.
        for container in [Some("hls"), Some("mkv"), Some("webm"), None] {
            let mut target = spec(Some("h264"), Some("aac"));
            target.container = container.map(str::to_string);
            assert_eq!(
                rejection_code(&caps, &encoders, &target, false),
                "target-container-unsupported"
            );
        }

        // Empty target and empty codec strings.
        assert_eq!(
            rejection_code(&caps, &encoders, &spec(None, None), false),
            "empty-target"
        );

        // Copy cannot carry re-encode constraints.
        let mut copy_constrained = spec(Some("copy"), Some("aac"));
        copy_constrained.video_bitrate_bps = Some(1_000_000);
        assert_eq!(
            rejection_code(&caps, &encoders, &copy_constrained, false),
            "constraints-require-reencode"
        );
        let mut copy_tone_map = spec(Some("copy"), Some("copy"));
        copy_tone_map.tone_map_sdr = true;
        assert_eq!(
            rejection_code(&caps, &encoders, &copy_tone_map, true),
            "constraints-require-reencode"
        );

        // Audio-only targets cannot carry video constraints.
        let mut audio_only_constrained = spec(None, Some("aac"));
        audio_only_constrained.max_width = Some(640);
        assert_eq!(
            rejection_code(&caps, &encoders, &audio_only_constrained, false),
            "constraints-require-video"
        );
        let mut audio_only_tone_map = spec(None, Some("aac"));
        audio_only_tone_map.tone_map_sdr = true;
        assert_eq!(
            rejection_code(&caps, &encoders, &audio_only_tone_map, false),
            "constraints-require-video"
        );

        // Unsupported target codecs are rejected, never mapped to something
        // else or silently dropped.
        assert_eq!(
            rejection_code(&caps, &encoders, &spec(Some("vp9"), Some("aac")), false),
            "unsupported-video-target"
        );
        assert_eq!(
            rejection_code(&caps, &encoders, &spec(Some("h264"), Some("opus")), false),
            "unsupported-audio-target"
        );

        // Invalid limits.
        let mut zero_bitrate = spec(Some("h264"), Some("aac"));
        zero_bitrate.video_bitrate_bps = Some(0);
        assert_eq!(
            rejection_code(&caps, &encoders, &zero_bitrate, false),
            "invalid-target"
        );
        let mut one_pixel = spec(Some("h264"), Some("aac"));
        one_pixel.max_width = Some(1);
        assert_eq!(
            rejection_code(&caps, &encoders, &one_pixel, false),
            "invalid-target"
        );
        let mut shallow = spec(Some("hevc"), Some("aac"));
        shallow.max_bit_depth = Some(7);
        assert_eq!(
            rejection_code(&caps, &encoders, &shallow, false),
            "invalid-target"
        );

        // Missing encoder (libx264 absent): rejected with the concrete reason,
        // even though HEVC and AAC are present.
        let partial = describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::parse(" V....D libx265 HEVC\n A....D aac AAC\n"),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        let partial_encoders = EncoderSet::parse(" V....D libx265 HEVC\n A....D aac AAC\n");
        assert_eq!(
            rejection_code(
                &partial,
                &partial_encoders,
                &spec(Some("h264"), Some("aac")),
                false
            ),
            "video-encoder-missing"
        );
        assert_eq!(
            rejection_code(
                &partial,
                &partial_encoders,
                &spec(Some("hevc"), Some("mp3")),
                false
            ),
            "audio-encoder-missing"
        );
        // The same partial install can still run HEVC + AAC.
        assert!(plan_target_transcode(
            &partial,
            &partial_encoders,
            &spec(Some("hevc"), Some("aac")),
            false
        )
        .is_ok());

        // Unread encoder table: unconfirmed encoders reject as unknown.
        let unknown = describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::default(),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        assert_eq!(
            rejection_code(
                &unknown,
                &EncoderSet::default(),
                &spec(Some("h264"), Some("aac")),
                false
            ),
            "video-encoder-unknown"
        );
        assert_eq!(
            rejection_code(
                &unknown,
                &EncoderSet::default(),
                &spec(None, Some("aac")),
                false
            ),
            "audio-encoder-unknown"
        );
        // A copy-only target needs no encoder name, but the unread table still
        // does not make an encode available.
        assert!(plan_target_transcode(
            &unknown,
            &EncoderSet::default(),
            &spec(Some("copy"), Some("copy")),
            false
        )
        .is_ok());

        // Tone-map filters missing / unread.
        let no_filters = describe_capabilities(
            FfmpegCapability::Full,
            &EncoderSet::parse(TEST_ENCODER_TABLE),
            &FilterSet::parse(" TSC scale V->V scale\n"),
        );
        let mut tone_map = spec(Some("h264"), Some("aac"));
        tone_map.tone_map_sdr = true;
        assert_eq!(
            rejection_code(&no_filters, &encoders, &tone_map, true),
            "tone-map-unavailable"
        );
        let unknown_filters =
            describe_capabilities(FfmpegCapability::Full, &encoders, &FilterSet::default());
        assert_eq!(
            rejection_code(&unknown_filters, &encoders, &tone_map, true),
            "tone-map-unknown"
        );

        // Old pair capability stays authoritative.
        let probe_only = describe_capabilities(
            FfmpegCapability::ProbeOnly,
            &EncoderSet::parse(TEST_ENCODER_TABLE),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        assert_eq!(
            rejection_code(
                &probe_only,
                &encoders,
                &spec(Some("h264"), Some("aac")),
                false
            ),
            "backend-missing"
        );
        let missing = describe_capabilities(
            FfmpegCapability::Missing,
            &EncoderSet::parse(TEST_ENCODER_TABLE),
            &FilterSet::parse(TEST_FILTER_TABLE),
        );
        assert_eq!(
            rejection_code(
                &missing,
                &encoders,
                &spec(Some("copy"), Some("copy")),
                false
            ),
            "backend-missing"
        );
        let mut unknown_remux = caps.clone();
        unknown_remux.remux = CapabilityState::Unknown;
        assert_eq!(
            rejection_code(
                &unknown_remux,
                &encoders,
                &spec(Some("copy"), Some("copy")),
                false
            ),
            "backend-unknown"
        );
    }

    #[test]
    fn target_transcode_args_cover_every_supported_cell() {
        let caps = full_capabilities();
        let encoders = EncoderSet::parse(TEST_ENCODER_TABLE);

        // Default H.264/AAC target: exact argument snapshot.
        let plan = plan_target_transcode(&caps, &encoders, &spec(Some("h264"), Some("aac")), false)
            .unwrap();
        let expected = [
            "-y",
            "-v",
            "error",
            "-nostats",
            "-progress",
            "pipe:1",
            "-i",
            "in.mkv",
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-sn",
            "-dn",
            "-map_chapters",
            "-1",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
            "out.mp4",
        ];
        assert_eq!(target_args(&plan, None), expected);

        // HEVC target.
        let plan = plan_target_transcode(&caps, &encoders, &spec(Some("hevc"), Some("aac")), false)
            .unwrap();
        let args = target_args(&plan, None);
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx265"]));
        assert!(args.windows(2).any(|pair| pair == ["-crf", "26"]));
        assert!(!args.contains(&"libx264".to_string()));

        // Constraints + HDR tone-map: filter chain precedes the scale filter so
        // scaling runs on the SDR 8-bit frames; bitrate ceiling is maxrate and
        // bufsize is twice it; output is 8-bit yuv420p.
        let mut constrained = spec(Some("h264"), Some("aac"));
        constrained.video_bitrate_bps = Some(1_400_000);
        constrained.max_width = Some(1280);
        constrained.max_height = Some(720);
        constrained.max_bit_depth = Some(8);
        constrained.tone_map_sdr = true;
        let plan = plan_target_transcode(&caps, &encoders, &constrained, true).unwrap();
        let args = target_args(&plan, None);
        let vf_index = args.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(
            args[vf_index + 1],
            format!(
                "{TONE_MAP_SDR_FILTER},scale=w='min(iw,1280)':h='min(ih,720)':force_original_aspect_ratio=decrease:force_divisible_by=2"
            )
        );
        assert!(args.windows(2).any(|pair| pair == ["-maxrate", "1400000"]));
        assert!(args.windows(2).any(|pair| pair == ["-bufsize", "2800000"]));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));

        // Tone-map on an SDR/untagged source: 8-bit output, no filter chain
        // (the constrained target also has resolution caps; test a tone-map
        // target without them so the only possible filter would be the chain).
        let mut tone_only = spec(Some("h264"), Some("aac"));
        tone_only.tone_map_sdr = true;
        let plan = plan_target_transcode(&caps, &encoders, &tone_only, false).unwrap();
        let args = target_args(&plan, None);
        assert!(!args.contains(&"-vf".to_string()));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));

        // A bit-depth cap alone forces 8-bit output without a filter.
        let mut depth_only = spec(Some("hevc"), Some("aac"));
        depth_only.max_bit_depth = Some(10);
        let plan = plan_target_transcode(&caps, &encoders, &depth_only, false).unwrap();
        let args = target_args(&plan, None);
        assert!(!args.contains(&"-vf".to_string()));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));

        // Resolution caps: a single dimension keeps aspect via -2; both use
        // force_original_aspect_ratio=decrease and never upscale.
        let mut width_only = spec(Some("h264"), Some("aac"));
        width_only.max_width = Some(640);
        let plan = plan_target_transcode(&caps, &encoders, &width_only, false).unwrap();
        let args = target_args(&plan, None);
        let vf_index = args.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(args[vf_index + 1], "scale=w='min(iw,640)':h=-2");
        let mut height_only = spec(Some("h264"), Some("aac"));
        height_only.max_height = Some(360);
        let plan = plan_target_transcode(&caps, &encoders, &height_only, false).unwrap();
        let args = target_args(&plan, None);
        let vf_index = args.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(args[vf_index + 1], "scale=w=-2:h='min(ih,360)'");

        // Audio-only target: audio map only, no video map or video codec.
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(None, Some("mp3")), false).unwrap();
        let args = target_args(&plan, None);
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:a:0?"]));
        assert!(!args.windows(2).any(|pair| pair == ["-map", "0:v:0"]));
        assert!(!args.contains(&"-c:v".to_string()));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "libmp3lame"]));
        assert!(args.windows(2).any(|pair| pair == ["-b:a", "160k"]));
        assert!(args.windows(2).any(|pair| pair == ["-f", "mp4"]));

        // Audio-only copy: no encoder flags at all.
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(None, Some("copy")), false).unwrap();
        let args = target_args(&plan, None);
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "copy"]));
        assert!(!args.contains(&"-b:a".to_string()));

        // Video-only copy: video map only, no audio map or audio codec.
        let plan =
            plan_target_transcode(&caps, &encoders, &spec(Some("copy"), None), false).unwrap();
        let args = target_args(&plan, None);
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:v:0"]));
        assert!(!args.iter().any(|arg| arg.starts_with("0:a:")));
        assert!(!args.contains(&"-c:a".to_string()));
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "copy"]));
        assert!(!args.contains(&"-crf".to_string()));
        assert!(!args.contains(&"-preset".to_string()));
        assert!(!args.contains(&"-pix_fmt".to_string()));
        assert!(!args.contains(&"-vf".to_string()));

        // Selected audio stream is mapped; default stays the optional first track.
        let plan = plan_target_transcode(&caps, &encoders, &spec(Some("copy"), Some("aac")), false)
            .unwrap();
        let selected = target_args(&plan, Some(3));
        assert!(selected.windows(2).any(|pair| pair == ["-map", "0:3?"]));
        assert!(!selected.iter().any(|arg| arg == "0:a:0?"));
        let default = target_args(&plan, None);
        assert!(default.windows(2).any(|pair| pair == ["-map", "0:a:0?"]));
    }

    #[test]
    fn color_metadata_detection_treats_untagged_sdr_as_sdr() {
        assert!(is_hdr_color(Some("smpte2084"), Some("bt2020")));
        assert!(is_hdr_color(Some("arib-std-b67"), None));
        assert!(is_hdr_color(None, Some("bt2020")));
        assert!(is_hdr_color(Some("bt2020-10"), Some("bt709")));
        assert!(!is_hdr_color(Some("bt709"), Some("bt709")));
        assert!(!is_hdr_color(Some("unknown"), Some("unknown")));
        assert!(!is_hdr_color(None, None));
        assert!(color_metadata_is_hdr(
            "color_transfer=smpte2084\ncolor_primaries=bt2020\n"
        ));
        assert!(color_metadata_is_hdr("color_transfer=arib-std-b67\n"));
        assert!(!color_metadata_is_hdr(
            "color_transfer=unknown\ncolor_primaries=unknown\n"
        ));
        assert!(!color_metadata_is_hdr(""));
    }

    #[test]
    fn media_ops_capabilities_use_probed_binary_tables() {
        let dir = tempfile::tempdir().unwrap();
        // `ffmpeg -hide_banner -encoders` / `-filters`: the table switch is the
        // second argument (after `-hide_banner`).
        let ffmpeg = fake_binary(
            dir.path(),
            "cap_ffmpeg",
            "@echo off\r\nif \"%~1\"==\"-version\" exit /b 0\r\nif \"%~2\"==\"-encoders\" goto enc\r\nif \"%~2\"==\"-filters\" goto filt\r\nexit /b 1\r\n:enc\r\necho  V....D libx264 H.264\r\necho  A....D aac AAC\r\nexit /b 0\r\n:filt\r\necho  TSC zscale colorspace\r\necho  .S. tonemap dynamic-range\r\nexit /b 0\r\n",
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then exit 0; fi\nif [ \"$2\" = \"-encoders\" ]; then printf ' V....D libx264 H.264\\n A....D aac AAC\\n'; exit 0; fi\nif [ \"$2\" = \"-filters\" ]; then printf ' TSC zscale V->V\\n .S. tonemap V->V\\n'; exit 0; fi\nexit 1\n",
        );
        let ffprobe = fake_binary(
            dir.path(),
            "cap_ffprobe",
            "@echo off\r\nif \"%~1\"==\"-version\" exit /b 0\r\nexit /b 1\r\n",
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then exit 0; fi\nexit 1\n",
        );
        let ops = MediaOps::new(
            ffmpeg.clone(),
            ffprobe.clone(),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let caps = ops.capabilities();
        assert_eq!(caps.ffmpeg_capability, FfmpegCapability::Full);
        assert_eq!(caps.probe, CapabilityState::Available);
        assert_eq!(caps.remux, CapabilityState::Available);
        assert_eq!(caps.video_encoders.codecs, vec!["h264"]);
        assert_eq!(caps.audio_encoders.codecs, vec!["aac"]);
        assert_eq!(caps.hls_packaging, CapabilityState::Available);
        assert_eq!(caps.tone_map_sdr, CapabilityState::Available);
        assert_eq!(caps.hardware_acceleration, CapabilityState::Missing);
        assert_eq!(caps.subtitle_burn_in, CapabilityState::Missing);
        let provider: &dyn MediaCapabilityProvider = &ops;
        assert_eq!(provider.media_capabilities(), caps);

        // An ffmpeg whose `-encoders` run fails leaves encoders unconfirmed
        // (Unknown), never "no encoders" and never supported.
        let broken_ffmpeg = fake_binary(
            dir.path(),
            "cap_ffmpeg_noenc",
            "@echo off\r\nif \"%~1\"==\"-version\" exit /b 0\r\nif \"%~2\"==\"-filters\" goto filt\r\nexit /b 1\r\n:filt\r\necho  TSC zscale colorspace\r\nexit /b 0\r\n",
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then exit 0; fi\nif [ \"$2\" = \"-filters\" ]; then printf ' TSC zscale V->V\\n'; exit 0; fi\nexit 1\n",
        );
        let ops = MediaOps::new(
            broken_ffmpeg,
            ffprobe,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let caps = ops.capabilities();
        assert_eq!(caps.ffmpeg_capability, FfmpegCapability::Full);
        assert_eq!(caps.video_encoders.state, CapabilityState::Unknown);
        assert!(caps.video_encoders.codecs.is_empty());
        assert_eq!(caps.audio_encoders.state, CapabilityState::Unknown);
        assert_eq!(caps.hls_packaging, CapabilityState::Unknown);
        assert_eq!(caps.hardware_acceleration, CapabilityState::Unknown);
        // The filter table was read independently: tone-map still needs both
        // zscale and tonemap, and tonemap is absent here.
        assert_eq!(caps.tone_map_sdr, CapabilityState::Missing);
    }
}
