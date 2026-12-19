//! First-party LocalReel media domain.
//!
//! This crate owns the media schema and the scan/probe/thumbnail/transcode
//! handlers that the kernel job worker executes. It must not know about HTTP,
//! static file serving or the web UI.

pub mod account;
pub mod audit;
pub mod backends;
pub mod backup;
pub mod capability;
pub mod derived;
pub mod gate;
pub mod history;
pub mod jobs;
pub mod legacy;
pub mod metadata;
pub mod migrations;
pub mod model;
pub mod playback;
pub mod preview;
pub mod processing_slot;
pub mod restore;
pub mod scan;
pub mod series;
pub mod service;
pub mod share;
pub mod state_migration;
pub mod storage;
pub mod tracks;
pub mod watch;
pub mod works;

pub use account::{
    session_public_id, AccountService, CurrentUser, Role, Session, SessionInfo, User, UserPatch,
};
pub use audit::AdminAuditEntry;
pub use backends::{MediaBackends, TargetRejection};
pub use backup::{
    export_backup, import_backup, parse_backup, read_backup, read_backup_with_limit, Backup,
    BackupImportReport, BackupState, BackupUser, BACKUP_VERSION, MAX_BACKUP_BYTES,
    MAX_BACKUP_RESTORE_BYTES, MAX_BACKUP_USERS, MIN_BACKUP_FORMAT_VERSION,
};
pub use capability::{
    register_builtin_storage, register_storage_provider, replace_storage_provider, storage_binding,
    storage_provider_declaration, CatalogStorage, StorageProviderSpec, STORAGE_CAPABILITY,
    STORAGE_CAPABILITY_VERSION,
};
pub use derived::{probe_snapshot, MediaDerivedState};
pub use gate::{memory_pressure, ReapReport, TranscodeGate, TranscodeStatus};
pub use history::{HistoryEntry, HistoryQuery, HistoryService, RecordInput, WatchEvent};
pub use jobs::{negotiated_variant_key, MediaJobs};
pub use legacy::{import_legacy, ImportReport};
pub use metadata::{
    clean_title, confidence, provider_from_config, MetadataCandidate, MetadataProvider,
    MetadataQuery, CONFIDENCE_THRESHOLD,
};
pub use model::{
    CacheGcReport, CacheStats, DeleteSourceReport, FeedItem, Media, MediaFilter, MediaMetadata,
    MediaState, MediaVariant, RemapReport, ScanIssue, ScanRun, Source, Track,
};
pub use playback::transcode_variant_key;
pub use preview::{preview_cues, preview_vtt, tile_size, PreviewCue};
pub use processing_slot::{FfmpegProcessingProvider, MediaExecutionProvider, MediaProcessingSlot};
pub use restore::{restore_backup, RestoreReport};
pub use scan::{discover_source, discover_source_with_cancel, ScanDiscovery};
pub use service::{MediaPageQuery, MediaService};
pub use share::{new_token, Share};
pub use state_migration::{
    episode_key, migrate_legacy_state, StateMigrationDetail, StateMigrationReport,
};
pub use storage::StorageRegistry;
pub use tracks::{is_chinese, normalize_language};
pub use watch::{WatcherManager, WatcherStatus};
pub use works::{DiscoveryQuery, Work, WorksService};
