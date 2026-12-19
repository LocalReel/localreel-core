//! `localreel-media-processing` — the 18c owner of `media_variants` and
//! `media_tracks` (`media.processing`).
//!
//! It is the single DML writer for those two tables and implements the
//! library's `DerivedStatePort` so invalidation/track replacement runs inside
//! the library transaction; it retains T02/embedded-track semantics and records
//! variant provenance against the current media fingerprint. `delete_source`
//! keeps one read-only JOIN over `media_variants` until that legacy flow moves
//! (T19), so this is not "all SQL". Direct dependencies contain no kernel, jobs,
//! HTTP, tokio or FFmpeg; the complete dependency tree reaches tokio only
//! transitively through `localreel-foundation`. The legacy service converts
//! kernel probe types to [`ProbeSnapshot`] and delegates here.

pub mod lang;
pub mod migrations;
pub mod provider;
pub mod tracks;
pub mod variants;

pub use lang::{is_chinese, normalize_language};
pub use migrations::{
    list as migration_list, LATEST_VERSION as MIGRATION_VERSION, SCOPE as MIGRATION_SCOPE,
};
pub use provider::{
    MediaProcessingProvider, OperationState, ProcessingCapabilities, ProcessingOperation,
    ProcessingProviderDescriptor, ProcessingProviderRegistry, ProcessingUnavailable,
    FFMPEG_PROVIDER_DESCRIPTOR,
};
pub use tracks::{delete_embedded_tracks_in, replace_embedded_tracks_in};
pub use variants::invalidate_variants_in;

use std::sync::Arc;

use localreel_db::Database;
use localreel_foundation::error::Result;
use localreel_media_contract::v1::ProbeSnapshot;
use localreel_media_library::ports::{DerivedStatePort, InvalidationScope};
use rusqlite::Connection;

/// `media.processing` capability/version for assemblies and evidence.
pub const CAPABILITY: &str = "media.processing";
pub const VERSION: &str = "1.0.0";
pub const PROVIDER_FFMPEG_COMPAT: &str = "media.processing.ffmpeg";
pub const SLOT: &str = "media-processing";
/// Fail-closed reason when no processing provider can handle a requested
/// operation.
pub const MEDIA_PROCESSING_UNAVAILABLE: &str = "media_processing_unavailable";

pub type SharedMediaProcessing = Arc<MediaProcessing>;

/// Database-backed 18c owner. Cloning shares the same single-writer database.
#[derive(Clone)]
pub struct MediaProcessing {
    db: Database,
}

impl MediaProcessing {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub fn database(&self) -> &Database {
        &self.db
    }
}

impl From<Database> for MediaProcessing {
    fn from(db: Database) -> Self {
        Self::new(db)
    }
}

impl DerivedStatePort for MediaProcessing {
    fn invalidate_media(
        &self,
        tx: &Connection,
        media_id: i64,
        scope: InvalidationScope,
    ) -> Result<()> {
        match scope {
            InvalidationScope::Variants => invalidate_variants_in(tx, media_id),
            InvalidationScope::EmbeddedTracks => delete_embedded_tracks_in(tx, media_id),
        }
    }

    fn replace_embedded_tracks(
        &self,
        tx: &Connection,
        media_id: i64,
        probe: &ProbeSnapshot,
    ) -> Result<usize> {
        replace_embedded_tracks_in(tx, media_id, probe)
    }
}

/// The old name is kept as a type alias for source compatibility with 18b
/// callers; new code should use [`MediaProcessing`] as the port owner.
pub type MediaDerivedState = MediaProcessing;
