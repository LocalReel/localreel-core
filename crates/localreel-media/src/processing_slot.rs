//! Production selection and execution seam for media processing providers.
//!
//! `MediaProcessingSlot` is the single live slot shared by `AppState` (route
//! negotiation/authorization) and `MediaJobs` (actual handlers). It owns a
//! `ProcessingProviderRegistry` for the capability gate and the matching
//! execution adapter. Replacing/disabling the provider updates both under one
//! lock, so a handler can never authorize one provider and execute another.
//!
//! The FFmpeg implementation wraps the existing `MediaOps` compatibility
//! engine. An alternate capability profile (`ffmpeg-probe-only`) uses the same
//! verified probe but refuses every other operation. A missing slot refuses all
//! operations with `media_processing_unavailable` before touching output.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::media_ops::{
    FfmpegCapability, HlsRequest, HwAccel, MediaInput, MediaOps, ProbeFailure, ProbeFailureKind,
    ProbeResult, TargetRejection, TargetTranscodePlan, TranscodePreset, TranscodeRequest,
};
use localreel_media_processing::{
    MediaProcessingProvider, OperationState, ProcessingCapabilities, ProcessingOperation,
    ProcessingProviderRegistry, ProcessingUnavailable,
};

use crate::backends::MediaBackends;
use crate::playback::{BackendState, ProcessingBackends, SupportList};

/// Operation-level execution adapter used by job handlers. Implementations
/// must be selected through [`MediaProcessingSlot`] (never called directly from
/// a handler); the default methods fail before producing output.
pub trait MediaExecutionProvider: MediaProcessingProvider + Send + Sync + 'static {
    fn hwaccel(&self) -> HwAccel {
        HwAccel::None
    }

    fn probe_classified(
        &self,
        _input: &MediaInput,
        _cancel: &AtomicBool,
    ) -> std::result::Result<ProbeResult, ProbeFailure> {
        Err(ProbeFailure::new(
            ProbeFailureKind::InvalidOutput,
            format!(
                "processing provider '{}' does not implement probe",
                self.provider()
            ),
        ))
    }

    fn thumbnail(
        &self,
        _input: &MediaInput,
        _output: &Path,
        _at_secs: f64,
        _width: u32,
        _cancel: &AtomicBool,
    ) -> Result<()> {
        Err(unsupported(self.provider(), "thumbnail"))
    }

    fn preview_sprite(
        &self,
        _input: &MediaInput,
        _output: &Path,
        _interval: f64,
        _cancel: &AtomicBool,
    ) -> Result<()> {
        Err(unsupported(self.provider(), "preview_sprite"))
    }

    fn transcode(
        &self,
        _input: &MediaInput,
        _output: &Path,
        _preset: &TranscodePreset,
        _request: &TranscodeRequest<'_>,
        _on_progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        Err(unsupported(self.provider(), "transcode"))
    }

    fn transcode_target(
        &self,
        _input: &MediaInput,
        _output: &Path,
        _plan: &TargetTranscodePlan,
        _audio_stream: Option<usize>,
        _request: &TranscodeRequest<'_>,
        _on_progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        Err(unsupported(self.provider(), "transcode_target"))
    }

    fn plan_target_transcode(
        &self,
        _target: &crate::playback::PlaybackTarget,
        _source_is_hdr: bool,
    ) -> std::result::Result<TargetTranscodePlan, TargetRejection> {
        Err(TargetRejection::new(
            "processing-provider-unsupported",
            format!(
                "processing provider '{}' cannot plan a target transcode",
                self.provider()
            ),
        ))
    }

    fn package_hls(
        &self,
        _input: &MediaInput,
        _output_dir: &Path,
        _request: &HlsRequest<'_>,
        _on_progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        Err(unsupported(self.provider(), "package_hls"))
    }

    fn source_is_hdr(&self, _input: &MediaInput, _cancel: &AtomicBool) -> bool {
        false
    }
}

fn unsupported(provider: &str, operation: &str) -> KernelError {
    KernelError::Media(format!(
        "processing provider '{}' does not implement {operation}",
        provider
    ))
}

/// FFmpeg compatibility provider: the selected executor is the existing
/// `MediaOps` implementation, with capability reporting through `MediaBackends`.
pub struct FfmpegProcessingProvider {
    ops: Arc<MediaOps>,
    backends: MediaBackends,
    provider_id: &'static str,
    probe_only: bool,
}

impl FfmpegProcessingProvider {
    pub fn new(ops: Arc<MediaOps>) -> Self {
        let backends = MediaBackends::from_media_ops(&ops);
        Self {
            ops,
            backends,
            provider_id: localreel_media_processing::PROVIDER_FFMPEG_COMPAT,
            probe_only: false,
        }
    }

    /// Alternate provider profile used to prove real selection through the
    /// production handler path: only the verified FFmpeg probe is advertised;
    /// every other operation is refused before output is touched.
    pub fn probe_only(ops: Arc<MediaOps>) -> Self {
        let backends = MediaBackends::from_media_ops(&ops);
        Self {
            ops,
            backends,
            provider_id: "media.processing.ffmpeg-probe-only",
            probe_only: true,
        }
    }
}

impl MediaProcessingProvider for FfmpegProcessingProvider {
    fn provider(&self) -> &'static str {
        self.provider_id
    }

    fn capabilities(&self) -> ProcessingCapabilities {
        let mut capabilities = self.backends.capabilities();
        if self.probe_only {
            capabilities.thumbnail = OperationState::Missing;
            capabilities.preview = OperationState::Missing;
            capabilities.remux = OperationState::Missing;
            capabilities.audio_transcode = OperationState::Missing;
            capabilities.video_transcode = OperationState::Missing;
            capabilities.hls_package = OperationState::Missing;
            capabilities.burn_in = OperationState::Missing;
            capabilities.tone_map = OperationState::Missing;
            capabilities.hardware_acceleration = OperationState::Missing;
        }
        capabilities
    }

    fn require(
        &self,
        operation: ProcessingOperation,
    ) -> std::result::Result<(), ProcessingUnavailable> {
        // The FFmpeg compatibility provider always exists when selected; its
        // execution adapter reports the real binary/encoder failure exactly as
        // the legacy handler did (including an unread encoder table). Alternate
        // profiles and a Missing slot stay strict and are refused before work.
        let state = self.operation_state(operation);
        if self.provider_id == localreel_media_processing::PROVIDER_FFMPEG_COMPAT
            || state == OperationState::Available
        {
            Ok(())
        } else {
            Err(ProcessingUnavailable::unavailable(
                self.provider_id,
                operation,
                state,
            ))
        }
    }
}

impl MediaExecutionProvider for FfmpegProcessingProvider {
    fn hwaccel(&self) -> HwAccel {
        self.ops.hwaccel()
    }

    fn probe_classified(
        &self,
        input: &MediaInput,
        cancel: &AtomicBool,
    ) -> std::result::Result<ProbeResult, ProbeFailure> {
        self.ops.probe_classified(input, cancel)
    }

    fn thumbnail(
        &self,
        input: &MediaInput,
        output: &Path,
        at_secs: f64,
        width: u32,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.ops.thumbnail(input, output, at_secs, width, cancel)
    }

    fn preview_sprite(
        &self,
        input: &MediaInput,
        output: &Path,
        interval: f64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.ops.preview_sprite(input, output, interval, cancel)
    }

    fn transcode(
        &self,
        input: &MediaInput,
        output: &Path,
        preset: &TranscodePreset,
        request: &TranscodeRequest<'_>,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        self.ops
            .transcode(input, output, preset, request, on_progress)
    }

    fn transcode_target(
        &self,
        input: &MediaInput,
        output: &Path,
        plan: &TargetTranscodePlan,
        audio_stream: Option<usize>,
        request: &TranscodeRequest<'_>,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        self.ops
            .transcode_target(input, output, plan, audio_stream, request, |p| {
                on_progress(p)
            })
    }

    fn plan_target_transcode(
        &self,
        target: &crate::playback::PlaybackTarget,
        source_is_hdr: bool,
    ) -> std::result::Result<TargetTranscodePlan, TargetRejection> {
        let spec = crate::backends::target_spec(target)?;
        self.ops.plan_target_transcode(&spec, source_is_hdr)
    }

    fn package_hls(
        &self,
        input: &MediaInput,
        output_dir: &Path,
        request: &HlsRequest<'_>,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<()> {
        self.ops
            .package_hls(input, output_dir, request, on_progress)
    }

    fn source_is_hdr(&self, input: &MediaInput, cancel: &AtomicBool) -> bool {
        self.ops.source_is_hdr(input, cancel)
    }
}

/// Capability-only provider used by AppState tests and by the API when only a
/// capability snapshot is supplied. It authorizes negotiation from the snapshot
/// but cannot execute a handler operation.
struct CapabilityOnlyProvider {
    backends: MediaBackends,
}

impl MediaProcessingProvider for CapabilityOnlyProvider {
    fn provider(&self) -> &'static str {
        localreel_media_processing::PROVIDER_FFMPEG_COMPAT
    }

    fn capabilities(&self) -> ProcessingCapabilities {
        self.backends.capabilities()
    }
}

impl MediaExecutionProvider for CapabilityOnlyProvider {}

/// Capability handle stored in `ProcessingProviderRegistry` for an executor.
struct ExecutorCapabilities {
    inner: Arc<dyn MediaExecutionProvider>,
}

impl MediaProcessingProvider for ExecutorCapabilities {
    fn provider(&self) -> &'static str {
        self.inner.provider()
    }

    fn capabilities(&self) -> ProcessingCapabilities {
        self.inner.capabilities()
    }

    fn require(
        &self,
        operation: ProcessingOperation,
    ) -> std::result::Result<(), ProcessingUnavailable> {
        self.inner.require(operation)
    }
}

struct SlotInner {
    registry: ProcessingProviderRegistry,
    executor: Option<Arc<dyn MediaExecutionProvider>>,
}

/// Shared, replaceable single-active processing provider slot.
#[derive(Clone)]
pub struct MediaProcessingSlot {
    inner: Arc<RwLock<SlotInner>>,
}

impl MediaProcessingSlot {
    pub fn new(provider: Option<Arc<dyn MediaExecutionProvider>>) -> Self {
        let (registry, executor) = Self::parts(provider);
        Self {
            inner: Arc::new(RwLock::new(SlotInner { registry, executor })),
        }
    }

    fn parts(
        provider: Option<Arc<dyn MediaExecutionProvider>>,
    ) -> (
        ProcessingProviderRegistry,
        Option<Arc<dyn MediaExecutionProvider>>,
    ) {
        match provider {
            Some(provider) => {
                let capabilities: Arc<dyn MediaProcessingProvider> =
                    Arc::new(ExecutorCapabilities {
                        inner: provider.clone(),
                    });
                (
                    ProcessingProviderRegistry::new(Some(capabilities)),
                    Some(provider),
                )
            }
            None => (ProcessingProviderRegistry::missing(), None),
        }
    }

    pub fn ffmpeg(ops: Arc<MediaOps>) -> Self {
        Self::new(Some(Arc::new(FfmpegProcessingProvider::new(ops))))
    }

    pub fn probe_only(ops: Arc<MediaOps>) -> Self {
        Self::new(Some(Arc::new(FfmpegProcessingProvider::probe_only(ops))))
    }

    pub fn from_backends(backends: MediaBackends) -> Self {
        Self::new(Some(Arc::new(CapabilityOnlyProvider { backends })))
    }

    pub fn missing() -> Self {
        Self::new(None)
    }

    pub fn active_provider(&self) -> Option<&'static str> {
        self.read().registry.active_provider()
    }

    pub fn capabilities(&self) -> Option<ProcessingCapabilities> {
        self.read().registry.capabilities()
    }

    pub fn operation_state(&self, operation: ProcessingOperation) -> OperationState {
        self.read().registry.operation_state(operation)
    }

    /// Legacy playback compatibility: the FFmpeg compatibility provider (and
    /// the capability-only fallback used by old in-process API fixtures) keeps
    /// the pre-18d dispatch behavior, including lazy encoder checks. Every
    /// alternate profile and a truly Missing slot is gated by its declared
    /// capabilities.
    pub fn legacy_dispatch_allowed(
        &self,
        operation: ProcessingOperation,
    ) -> std::result::Result<(), ProcessingUnavailable> {
        if self.active_provider() == Some(localreel_media_processing::PROVIDER_FFMPEG_COMPAT) {
            Ok(())
        } else {
            self.require(operation)
        }
    }

    pub fn require(
        &self,
        operation: ProcessingOperation,
    ) -> std::result::Result<(), ProcessingUnavailable> {
        self.read().registry.require(operation)
    }

    /// Atomically authorize an operation and take the executor that belongs to
    /// the same provider snapshot. Handlers call this; they do not consult a
    /// second provider or the raw `MediaOps` for dispatch.
    pub fn acquire(
        &self,
        operation: ProcessingOperation,
    ) -> std::result::Result<Arc<dyn MediaExecutionProvider>, ProcessingUnavailable> {
        let inner = self.read();
        inner.registry.require(operation)?;
        inner
            .executor
            .clone()
            .ok_or_else(|| ProcessingUnavailable::missing_provider(operation))
    }

    /// Replace (or disable with `None`) the single active provider. Both the
    /// capability gate and the execution adapter change together.
    pub fn replace(&self, provider: Option<Arc<dyn MediaExecutionProvider>>) {
        let (registry, executor) = Self::parts(provider);
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.registry = registry;
        inner.executor = executor;
    }

    pub fn disable(&self) {
        self.replace(None);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, SlotInner> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Capability snapshot used by playback negotiation/target validation.
    /// For the FFmpeg compatibility provider the verified `MediaBackends`
    /// matrix from `MediaOps` is preserved exactly; alternate profiles and a
    /// missing provider are mapped conservatively from their declared states.
    pub fn backends_view(&self, fallback: &MediaBackends) -> MediaBackends {
        if self.active_provider() == Some(localreel_media_processing::PROVIDER_FFMPEG_COMPAT) {
            return fallback.clone();
        }
        let Some(capabilities) = self.capabilities() else {
            let mut missing = fallback.clone();
            missing.ffmpeg_capability = FfmpegCapability::Missing;
            missing.probe = BackendState::Missing;
            missing.thumbnail = BackendState::Missing;
            missing.preview = BackendState::Missing;
            missing.remux = BackendState::Missing;
            missing.audio_encoders = SupportList::Unsupported;
            missing.video_encoders = SupportList::Unsupported;
            missing.hls_packaging = BackendState::Missing;
            missing.subtitle_burn_in = BackendState::Missing;
            missing.hardware_acceleration = BackendState::Missing;
            missing.tone_map_sdr = BackendState::Missing;
            return missing;
        };
        let state = |state: OperationState| match state {
            OperationState::Available => BackendState::Available,
            OperationState::Missing => BackendState::Missing,
            OperationState::Unknown => BackendState::Unknown,
        };
        let list = |state: OperationState| match state {
            OperationState::Available => SupportList::Unknown,
            OperationState::Missing => SupportList::Unsupported,
            OperationState::Unknown => SupportList::Unknown,
        };
        let mut view = fallback.clone();
        view.ffmpeg_capability = if capabilities.remux == OperationState::Available
            || capabilities.thumbnail == OperationState::Available
            || capabilities.preview == OperationState::Available
        {
            FfmpegCapability::Full
        } else if capabilities.probe == OperationState::Available {
            FfmpegCapability::ProbeOnly
        } else {
            FfmpegCapability::Missing
        };
        view.probe = state(capabilities.probe);
        view.thumbnail = state(capabilities.thumbnail);
        view.preview = state(capabilities.preview);
        view.remux = state(capabilities.remux);
        view.audio_encoders = list(capabilities.audio_transcode);
        view.video_encoders = list(capabilities.video_transcode);
        view.hls_packaging = state(capabilities.hls_package);
        view.subtitle_burn_in = state(capabilities.burn_in);
        view.hardware_acceleration = state(capabilities.hardware_acceleration);
        view.tone_map_sdr = state(capabilities.tone_map);
        view
    }

    /// `ProcessingBackends` used by T04 negotiation.
    pub fn processing_backends(&self, fallback: &MediaBackends) -> ProcessingBackends {
        self.backends_view(fallback).to_processing_backends()
    }
}

impl Default for MediaProcessingSlot {
    fn default() -> Self {
        Self::missing()
    }
}
