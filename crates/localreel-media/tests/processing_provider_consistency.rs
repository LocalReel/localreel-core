//! T08's verified FFmpeg matrix remains authoritative through the 18c
//! replaceable processing-provider seam.

use std::sync::Arc;

use localreel_kernel::media_ops::FfmpegCapability;
use localreel_media::backends::MediaBackends;
use localreel_media_processing::{
    MediaProcessingProvider, OperationState, ProcessingCapabilities, ProcessingOperation,
    ProcessingProviderRegistry, MEDIA_PROCESSING_UNAVAILABLE,
};

#[test]
fn ffmpeg_compatibility_provider_preserves_the_verified_matrix() {
    let full = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Full);
    assert_eq!(
        full.provider(),
        localreel_media_processing::PROVIDER_FFMPEG_COMPAT
    );
    let capabilities = full.capabilities();
    assert_eq!(capabilities.probe, OperationState::Available);
    assert_eq!(capabilities.thumbnail, OperationState::Available);
    assert_eq!(capabilities.preview, OperationState::Available);
    assert_eq!(capabilities.remux, OperationState::Available);
    assert_eq!(capabilities.audio_transcode, OperationState::Unknown);
    assert_eq!(capabilities.video_transcode, OperationState::Unknown);
    assert_eq!(capabilities.hls_package, OperationState::Unknown);
    assert_eq!(capabilities.tone_map, OperationState::Unknown);
    assert_eq!(capabilities.burn_in, OperationState::Missing);
    assert_eq!(capabilities.hardware_acceleration, OperationState::Unknown);
    assert_eq!(full.require(ProcessingOperation::Probe), Ok(()));
    assert_eq!(full.require(ProcessingOperation::Remux), Ok(()));
    assert!(full.require(ProcessingOperation::AudioTranscode).is_err());

    let missing = MediaBackends::from_ffmpeg_capability(FfmpegCapability::Missing);
    assert_eq!(
        missing.capabilities(),
        ProcessingCapabilities::all_missing()
    );
    let registry = ProcessingProviderRegistry::new(Some(Arc::new(missing)));
    let error = registry.require(ProcessingOperation::Remux).unwrap_err();
    assert_eq!(error.code, MEDIA_PROCESSING_UNAVAILABLE);
    assert_eq!(error.operation, ProcessingOperation::Remux);
    assert_eq!(
        registry.operation_state(ProcessingOperation::Probe),
        OperationState::Missing
    );
}
