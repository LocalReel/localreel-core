//! Media contract v1 DTOs.
//!
//! Everything in this module is data: plain `serde` shapes, no behaviour that
//! touches a database, the filesystem or the network. The legacy rows moved
//! here verbatim (`Source`, `Media`, `Track`, `MediaMetadata`, `MediaState`,
//! `SeriesSummary`, `FeedItem`, `ScanRun`, `ScanIssue`, `MediaVariant`,
//! `MediaFilter`, `CacheStats`, `CacheGcReport`, `RemapReport`,
//! `DeleteSourceReport`) so their JSON shape and field names are unchanged.
//!
//! The discovery/probe contracts are new in 18b: the scanner only produces
//! [`DiscoveryCandidate`] facts and a [`DiscoveryBatch`]; the library owns the
//! transactional [`DiscoveryApplyReport`] and [`ProbeApplyReport`].

use serde::{Deserialize, Serialize};

/// Schema identifier of this contract (`media.contract`).
pub const MEDIA_CONTRACT_SCHEMA: &str = "localreel.media.contract/v1";

/// Version of the contracts in this module. `v1` is append-only.
pub const MEDIA_CONTRACT_VERSION: u32 = 1;

/// Whether this build can interpret the given contract version.
///
/// Old consumers pin `v1`: they return `false` for unknown/newer versions
/// instead of guessing at fields they do not know.
pub fn supports_version(version: u32) -> bool {
    version == MEDIA_CONTRACT_VERSION
}

/// Structured job failure code when the media scanner component is absent
/// (`media.scanner` disabled/uninstalled in the candidate assembly).
pub const MEDIA_SCANNER_UNAVAILABLE: &str = "media_scanner_unavailable";

/// Structured failure code when the media library component is absent; the
/// scanner cannot be constructed or run without it.
pub const MEDIA_LIBRARY_UNAVAILABLE: &str = "media_library_unavailable";

/// Library view filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaFilter {
    All,
    Favorites,
    Liked,
    Continue,
}

impl MediaFilter {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "" | "all" => Some(Self::All),
            "favorites" | "favorite" => Some(Self::Favorites),
            "liked" | "like" => Some(Self::Liked),
            "continue" | "continue_watching" => Some(Self::Continue),
            _ => None,
        }
    }
}

/// One playable track of a media item.
///
/// Today only audio tracks are produced; `kind` is the discriminator subtitles
/// will use, so the player can already be written against a stable shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: i64,
    pub media_id: i64,
    /// `audio` (subtitle is reserved).
    pub kind: String,
    /// `embedded` (in the container) or `sidecar` (a file next to it).
    pub source: String,
    /// ffmpeg stream index; `None` for sidecar tracks.
    pub stream_index: Option<i64>,
    /// Sidecar path; `None` for embedded tracks.
    pub path: Option<String>,
    /// Codec name: `aac`, `ac3`, `eac3`, `flac`, ...
    pub format: Option<String>,
    /// Normalized language tag (`zh`, `en`, `ja`), when the container names one.
    pub language: Option<String>,
    /// Container title, when it has one.
    pub title: Option<String>,
    pub channels: Option<i64>,
    pub is_default: bool,
    pub is_forced: bool,
}

/// External metadata for one media item.
///
/// Present only when a provider is configured and a match cleared the confidence
/// threshold; the library works without it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaMetadata {
    pub media_id: i64,
    pub provider: String,
    pub provider_id: String,
    pub title: Option<String>,
    pub overview: Option<String>,
    /// File name under `<data>/cache/posters`.
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub release_date: Option<String>,
    pub vote_average: Option<f64>,
    pub confidence: f64,
    pub fetched_at: i64,
}

/// A configured media source (a local directory or an HLS endpoint).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub id: i64,
    pub uri: String,
    pub kind: String,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived_at: Option<i64>,
}

/// One indexed media item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub id: i64,
    pub uid: String,
    pub source_id: i64,
    pub uri: String,
    pub canonical_path: String,
    pub filename: String,
    pub title: Option<String>,
    pub duration: Option<f64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub file_size: i64,
    pub modified_at: i64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate: Option<i64>,
    pub thumbnail_path: Option<String>,
    pub missing_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Normalized parent directory shared by the episodes of one show.
    pub series_key: Option<String>,
    /// Human-readable show title, when the scanner could derive one.
    pub series_title: Option<String>,
    /// Episode number parsed from the filename; `None` for movies and specials.
    pub episode: Option<i64>,
    /// Stable short identifier for `series_key` (16 lowercase hex chars).
    pub series_id: Option<String>,
}

/// One show of the library, grouped by `media.series_key`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeriesSummary {
    pub id: String,
    pub key: String,
    pub title: String,
    pub episode_count: i64,
    /// Episodes of this show the calling account has watched (>=95%).
    pub watched_count: i64,
    /// The episode this account touched most recently (else the first one).
    pub last_media_id: i64,
    pub last_position: f64,
    pub last_duration: f64,
    /// An episode that has a thumbnail, used as the show poster.
    pub poster_media_id: i64,
    pub thumbnail_path: Option<String>,
    pub updated_at: i64,
}

/// One item of the scrollable feed.
///
/// The feed is a ranked view over the library, not a raw page: the server
/// decides what plays next (continue-watching first, then unwatched episodes in
/// series order, then already-watched items).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedItem {
    pub id: i64,
    pub title: Option<String>,
    pub filename: String,
    pub series_key: Option<String>,
    pub series_title: Option<String>,
    pub episode: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: f64,
    pub position: f64,
    pub finished: bool,
    pub favorite: bool,
    pub liked: bool,
    /// Next episode in the same series, for autoplay; `None` for movies or the
    /// last episode.
    /// "direct" | "remux" | "transcode" from the server playback policy.
    pub playback: String,
    pub next_id: Option<i64>,
    pub created_at: i64,
    pub thumbnail_path: Option<String>,
}

/// Per-media user state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaState {
    /// Account this progress belongs to. State is per user; the library is not.
    pub user_id: i64,
    pub media_id: i64,
    pub liked: bool,
    pub favorite: bool,
    pub position: f64,
    pub duration: f64,
    pub updated_at: i64,
}

/// Scan history for one source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanRun {
    pub id: i64,
    pub source_id: i64,
    pub source_uri: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub status: String,
    pub discovered: i64,
    pub added: i64,
    pub updated: i64,
    pub unchanged: i64,
    pub removed: i64,
    pub failed: i64,
}

/// A per-run issue (unreadable file, failed probe, ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanIssue {
    pub id: i64,
    pub run_id: i64,
    pub source_id: i64,
    pub path: String,
    pub message: String,
    pub created_at: i64,
}

/// A generated artifact registered in the database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaVariant {
    pub id: i64,
    pub media_id: i64,
    pub kind: String,
    pub preset: String,
    pub path: String,
    pub size: i64,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheStats {
    pub transcode_count: i64,
    pub transcode_bytes: i64,
    pub thumbnail_count: i64,
    pub thumbnail_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheGcReport {
    pub removed: i64,
    pub freed_bytes: i64,
    pub kept: i64,
    pub remaining_bytes: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemapReport {
    pub source_id: i64,
    pub old_uri: String,
    pub new_uri: String,
    pub dry_run: bool,
    pub media_total: i64,
    pub remapped: i64,
    pub missing: i64,
    pub skipped: i64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeleteSourceReport {
    pub source_id: i64,
    pub source_uri: String,
    pub dry_run: bool,
    pub archived: bool,
    pub media_count: i64,
    pub state_count: i64,
    pub variant_count: i64,
    pub deleted_files: i64,
}

// ---------------------------------------------------------------------------
// Discovery contract (scanner -> library)
// ---------------------------------------------------------------------------

/// One discovery fact produced by a storage walk.
///
/// This is the only thing the scanner is allowed to know about a file: its URI
/// (identity), where it lives, its name and its size/mtime fingerprint. Series
/// derivation, title derivation and all row bookkeeping belong to the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryCandidate {
    /// Serialized `MediaUri`; the cross-database identity of the file.
    pub uri: String,
    /// Local path or remote URI, as the walk reported it.
    pub canonical_path: String,
    pub filename: String,
    /// `u64` saturating-converted to `i64`, same as the legacy scanner.
    pub file_size: i64,
    pub modified_at: i64,
}

/// Whether a walk saw the whole source root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraversalCompleteness {
    /// Every reachable entry was visited; the library may mark unseen rows
    /// missing.
    Complete,
    /// At least one directory entry could not be read; the library must not
    /// mark anything missing.
    Incomplete,
}

impl TraversalCompleteness {
    pub fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// One scan pass handed to the library's transactional apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryBatch {
    pub source_id: i64,
    /// Snapshot of the source URI at scan time; the library rejects the batch
    /// when `sources.uri` no longer matches.
    pub source_uri: String,
    /// Candidates in storage traversal order (order decides new row ids).
    pub candidates: Vec<DiscoveryCandidate>,
    pub traversal: TraversalCompleteness,
    /// Optional audit tag (`provider@version`); never used for behaviour.
    #[serde(default)]
    pub scanner: Option<String>,
}

/// A candidate URI that is already indexed by a different source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryConflict {
    pub uri: String,
    /// The source that already owns `uri` (not the scanned source).
    pub source_id: i64,
    pub message: String,
}

/// What [`crate::v1`]'s `DiscoveryApply` did in one transaction.
///
/// `invalidated_variants`/`invalidated_tracks` count changed media rows whose
/// derived state was handed to the `DerivedStatePort`; when no port is
/// installed they are 0 and `deferred_invalidation` is true.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryApplyReport {
    /// Unique candidates in the batch (duplicates excluded).
    pub discovered: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Rows newly marked missing (only possible for a complete traversal).
    pub missing: usize,
    pub conflicts: Vec<DiscoveryConflict>,
    /// Duplicate candidate entries skipped inside the batch.
    pub duplicates: usize,
    pub invalidated_variants: usize,
    pub invalidated_tracks: usize,
    pub deferred_invalidation: bool,
}

/// Contract name for the result of applying one discovery batch.
pub type DiscoveryReport = DiscoveryApplyReport;

/// Result of one discovery pass (no probe/thumbnail yet); same fields and JSON
/// shape as the legacy `scan::ScanDiscovery`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanDiscovery {
    pub run_id: i64,
    pub source_id: i64,
    pub status: String,
    pub discovered: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub missing: usize,
    pub failed: usize,
}

// ---------------------------------------------------------------------------
// Probe contract (probe owner -> library)
// ---------------------------------------------------------------------------

/// One audio track reported by a probe, decoupled from the kernel `ProbeStream`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeTrack {
    pub stream_index: i64,
    pub format: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<i32>,
    pub is_default: bool,
    pub is_forced: bool,
}

/// What a probe says about one file; the library owns the guarded `media`
/// update and hands the embedded-track replacement to the `DerivedStatePort` in
/// the same transaction.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeSnapshot {
    pub duration: Option<f64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate: Option<i64>,
    pub tracks: Vec<ProbeTrack>,
}

/// Result of applying one probe snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeApplyReport {
    /// True when the guarded `media` update matched the probed fingerprint and
    /// the row was not missing.
    pub applied: bool,
    /// Embedded tracks written through the derived-state port (0 when stale or
    /// when no port is installed).
    pub tracks_written: usize,
    /// True when the row was updated but no derived-state owner was installed,
    /// so embedded tracks were left untouched.
    pub deferred_invalidation: bool,
}

/// Contract name for the result of applying one probe snapshot.
pub type AppliedProbe = ProbeApplyReport;
