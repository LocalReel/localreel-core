//! Pure capability/descriptor seam for replaceable media processing providers.
//!
//! FFmpeg is the compatibility provider through the legacy `MediaBackends`
//! adapter; alternative or missing providers use the same trait/registry. No
//! FFmpeg type appears in this contract and a missing provider never turns a
//! requested processing operation into a silent direct-play claim.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{CAPABILITY, MEDIA_PROCESSING_UNAVAILABLE, PROVIDER_FFMPEG_COMPAT, SLOT, VERSION};

/// Operations a media processing provider can declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingOperation {
    Probe,
    Thumbnail,
    Preview,
    Remux,
    AudioTranscode,
    VideoTranscode,
    HlsPackage,
    BurnIn,
    ToneMap,
    HardwareAcceleration,
}

impl ProcessingOperation {
    pub const ALL: [Self; 10] = [
        Self::Probe,
        Self::Thumbnail,
        Self::Preview,
        Self::Remux,
        Self::AudioTranscode,
        Self::VideoTranscode,
        Self::HlsPackage,
        Self::BurnIn,
        Self::ToneMap,
        Self::HardwareAcceleration,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Thumbnail => "thumbnail",
            Self::Preview => "preview",
            Self::Remux => "remux",
            Self::AudioTranscode => "audio_transcode",
            Self::VideoTranscode => "video_transcode",
            Self::HlsPackage => "hls_package",
            Self::BurnIn => "burn_in",
            Self::ToneMap => "tone_map",
            Self::HardwareAcceleration => "hardware_acceleration",
        }
    }
}

impl fmt::Display for ProcessingOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Confirmed / missing / unconfirmed state of one processing operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Available,
    Missing,
    Unknown,
}

impl OperationState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
        }
    }
}

/// Complete capability statement of a provider, mirroring the T04/T08 matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessingCapabilities {
    pub probe: OperationState,
    pub thumbnail: OperationState,
    pub preview: OperationState,
    pub remux: OperationState,
    pub audio_transcode: OperationState,
    pub video_transcode: OperationState,
    pub hls_package: OperationState,
    pub burn_in: OperationState,
    pub tone_map: OperationState,
    pub hardware_acceleration: OperationState,
}

impl ProcessingCapabilities {
    pub const fn all_missing() -> Self {
        Self {
            probe: OperationState::Missing,
            thumbnail: OperationState::Missing,
            preview: OperationState::Missing,
            remux: OperationState::Missing,
            audio_transcode: OperationState::Missing,
            video_transcode: OperationState::Missing,
            hls_package: OperationState::Missing,
            burn_in: OperationState::Missing,
            tone_map: OperationState::Missing,
            hardware_acceleration: OperationState::Missing,
        }
    }

    pub fn state(&self, operation: ProcessingOperation) -> OperationState {
        match operation {
            ProcessingOperation::Probe => self.probe,
            ProcessingOperation::Thumbnail => self.thumbnail,
            ProcessingOperation::Preview => self.preview,
            ProcessingOperation::Remux => self.remux,
            ProcessingOperation::AudioTranscode => self.audio_transcode,
            ProcessingOperation::VideoTranscode => self.video_transcode,
            ProcessingOperation::HlsPackage => self.hls_package,
            ProcessingOperation::BurnIn => self.burn_in,
            ProcessingOperation::ToneMap => self.tone_map,
            ProcessingOperation::HardwareAcceleration => self.hardware_acceleration,
        }
    }
}

/// Minimal provider descriptor for evidence and capability inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProcessingProviderDescriptor {
    pub capability: &'static str,
    pub version: &'static str,
    pub provider: &'static str,
    pub slot: &'static str,
}

pub const FFMPEG_PROVIDER_DESCRIPTOR: ProcessingProviderDescriptor = ProcessingProviderDescriptor {
    capability: CAPABILITY,
    version: VERSION,
    provider: PROVIDER_FFMPEG_COMPAT,
    slot: SLOT,
};

/// Stable fail-closed error when an operation cannot be provided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessingUnavailable {
    pub code: &'static str,
    pub operation: ProcessingOperation,
    pub provider: Option<&'static str>,
    pub message: String,
}

impl ProcessingUnavailable {
    pub fn missing_provider(operation: ProcessingOperation) -> Self {
        Self {
            code: MEDIA_PROCESSING_UNAVAILABLE,
            operation,
            provider: None,
            message: format!(
                "no active media processing provider is installed for {}",
                operation.as_str()
            ),
        }
    }

    pub fn unavailable(
        provider: &'static str,
        operation: ProcessingOperation,
        state: OperationState,
    ) -> Self {
        Self {
            code: MEDIA_PROCESSING_UNAVAILABLE,
            operation,
            provider: Some(provider),
            message: format!(
                "processing provider {provider} cannot provide {} ({})",
                operation.as_str(),
                state.as_str()
            ),
        }
    }
}

impl fmt::Display for ProcessingUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProcessingUnavailable {}

/// Replaceable provider seam. Implementors only describe/check capabilities;
/// execution adapters stay at the boundary (FFmpeg compatibility in legacy
/// media; future engines can implement the same trait).
pub trait MediaProcessingProvider: Send + Sync {
    fn provider(&self) -> &'static str;
    fn capabilities(&self) -> ProcessingCapabilities;

    fn operation_state(&self, operation: ProcessingOperation) -> OperationState {
        self.capabilities().state(operation)
    }

    fn require(&self, operation: ProcessingOperation) -> Result<(), ProcessingUnavailable> {
        let state = self.operation_state(operation);
        if state == OperationState::Available {
            Ok(())
        } else {
            Err(ProcessingUnavailable::unavailable(
                self.provider(),
                operation,
                state,
            ))
        }
    }
}

/// Single-active provider registry; replacing drops the old provider, never
/// fans out to two active providers.
#[derive(Clone, Default)]
pub struct ProcessingProviderRegistry {
    active: Option<Arc<dyn MediaProcessingProvider>>,
}

impl fmt::Debug for ProcessingProviderRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessingProviderRegistry")
            .field("active", &self.active_provider())
            .finish()
    }
}

impl ProcessingProviderRegistry {
    pub fn new(provider: Option<Arc<dyn MediaProcessingProvider>>) -> Self {
        Self { active: provider }
    }

    pub fn missing() -> Self {
        Self { active: None }
    }

    pub fn active_provider(&self) -> Option<&'static str> {
        self.active
            .as_deref()
            .map(MediaProcessingProvider::provider)
    }

    pub fn replace(&mut self, provider: Option<Arc<dyn MediaProcessingProvider>>) {
        self.active = provider;
    }

    pub fn operation_state(&self, operation: ProcessingOperation) -> OperationState {
        self.active
            .as_deref()
            .map(|provider| provider.operation_state(operation))
            .unwrap_or(OperationState::Missing)
    }

    pub fn require(&self, operation: ProcessingOperation) -> Result<(), ProcessingUnavailable> {
        match &self.active {
            Some(provider) => provider.require(operation),
            None => Err(ProcessingUnavailable::missing_provider(operation)),
        }
    }

    pub fn capabilities(&self) -> Option<ProcessingCapabilities> {
        self.active
            .as_deref()
            .map(MediaProcessingProvider::capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct ProbeOnly;

    impl MediaProcessingProvider for ProbeOnly {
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

    #[test]
    fn descriptor_is_the_ffmpeg_compatibility_provider_v1() {
        assert_eq!(FFMPEG_PROVIDER_DESCRIPTOR.capability, "media.processing");
        assert_eq!(FFMPEG_PROVIDER_DESCRIPTOR.version, "1.0.0");
        assert_eq!(
            FFMPEG_PROVIDER_DESCRIPTOR.provider,
            "media.processing.ffmpeg"
        );
        assert_eq!(FFMPEG_PROVIDER_DESCRIPTOR.slot, "media-processing");
        assert_eq!(ProcessingOperation::ALL.len(), 10);
    }

    #[test]
    fn missing_provider_fails_closed_for_every_operation() {
        let registry = ProcessingProviderRegistry::missing();
        assert_eq!(registry.active_provider(), None);
        assert!(registry.capabilities().is_none());
        for operation in ProcessingOperation::ALL {
            assert_eq!(registry.operation_state(operation), OperationState::Missing);
            let error = registry.require(operation).unwrap_err();
            assert_eq!(error.code, MEDIA_PROCESSING_UNAVAILABLE);
            assert_eq!(error.operation, operation);
        }
    }

    #[test]
    fn alternative_provider_is_single_active_and_authoritative() {
        let mut registry = ProcessingProviderRegistry::new(Some(Arc::new(ProbeOnly)));
        assert_eq!(
            registry.active_provider(),
            Some("media.processing.test-alt")
        );
        assert_eq!(registry.require(ProcessingOperation::Probe), Ok(()));
        assert_eq!(
            registry
                .require(ProcessingOperation::Remux)
                .unwrap_err()
                .operation,
            ProcessingOperation::Remux
        );
        assert_eq!(
            registry.capabilities().unwrap().probe,
            OperationState::Available
        );

        registry.replace(None);
        assert!(registry.require(ProcessingOperation::Probe).is_err());
    }
}
