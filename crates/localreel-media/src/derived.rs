//! Legacy `DerivedStatePort` facade over the 18c processing owner.
//!
//! The SQL against `media_variants`/`media_tracks` moved to
//! `localreel-media-processing`; this module keeps the old constructor name
//! and the kernel-probe -> `ProbeSnapshot` translation. The library/scanner
//! still contain zero SQL against those tables and call this seam inside their
//! own transaction.

use localreel_kernel::error::Result;
use localreel_kernel::media_ops::ProbeResult;
use localreel_media_contract::v1::{ProbeSnapshot, ProbeTrack};
use localreel_media_library::ports::{DerivedStatePort, InvalidationScope};
use rusqlite::Connection;

/// Legacy compatibility name for the stateless port used by old assemblies.
#[derive(Debug, Default, Clone, Copy)]
pub struct MediaDerivedState;

impl DerivedStatePort for MediaDerivedState {
    fn invalidate_media(
        &self,
        tx: &Connection,
        media_id: i64,
        scope: InvalidationScope,
    ) -> Result<()> {
        match scope {
            InvalidationScope::Variants => {
                localreel_media_processing::invalidate_variants_in(tx, media_id)
            }
            InvalidationScope::EmbeddedTracks => {
                localreel_media_processing::delete_embedded_tracks_in(tx, media_id)
            }
        }
    }

    fn replace_embedded_tracks(
        &self,
        tx: &Connection,
        media_id: i64,
        probe: &ProbeSnapshot,
    ) -> Result<usize> {
        localreel_media_processing::replace_embedded_tracks_in(tx, media_id, probe)
    }
}

/// Translate the kernel `ProbeResult` into the contract's [`ProbeSnapshot`].
///
/// The kernel adapter stays in the compatibility layer; the processing owner
/// receives pure contract data and has no FFmpeg/kernel dependency.
pub fn probe_snapshot(probe: &ProbeResult) -> ProbeSnapshot {
    ProbeSnapshot {
        duration: probe.duration,
        width: probe.width,
        height: probe.height,
        video_codec: probe.video_codec.clone(),
        audio_codec: probe.audio_codec.clone(),
        bitrate: probe.bitrate,
        tracks: probe
            .streams
            .iter()
            .filter(|stream| stream.codec_type == "audio")
            .map(|stream| ProbeTrack {
                stream_index: stream.index,
                format: stream.codec_name.clone(),
                language: stream.language.clone(),
                title: stream.title.clone(),
                channels: stream.channels,
                is_default: stream.is_default,
                is_forced: stream.is_forced,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localreel_kernel::media_ops::ProbeStream;

    #[test]
    fn snapshot_keeps_audio_streams_in_order() {
        let probe = ProbeResult {
            duration: Some(42.0),
            streams: vec![
                ProbeStream {
                    index: 0,
                    codec_type: "video".into(),
                    ..ProbeStream::default()
                },
                ProbeStream {
                    index: 2,
                    codec_type: "audio".into(),
                    codec_name: Some("aac".into()),
                    language: Some("eng".into()),
                    is_default: true,
                    ..ProbeStream::default()
                },
                ProbeStream {
                    index: 3,
                    codec_type: "audio".into(),
                    codec_name: Some("ac3".into()),
                    ..ProbeStream::default()
                },
            ],
            ..ProbeResult::default()
        };
        let snapshot = probe_snapshot(&probe);
        assert_eq!(snapshot.duration, Some(42.0));
        assert_eq!(snapshot.tracks.len(), 2);
        assert_eq!(snapshot.tracks[0].stream_index, 2);
        assert_eq!(snapshot.tracks[0].format.as_deref(), Some("aac"));
        assert!(snapshot.tracks[0].is_default);
        assert_eq!(snapshot.tracks[1].stream_index, 3);
        assert!(!snapshot.tracks[1].is_default);
    }
}
