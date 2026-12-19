//! `localreel-media-scanner` — the in-process candidate for
//! `media.scanner@1.0.0`.
//!
//! The scanner is the only writer of `scan_runs`/`scan_issues` and has **zero
//! SQL** against `media`, `media_fts`, `media_state`, `media_variants` or
//! `media_tracks`. It walks a source through the `Storage` trait, turns walk
//! entries into [`DiscoveryCandidate`](localreel_media_contract::v1::DiscoveryCandidate)
//! facts plus traversal completeness, and hands the batch to the media
//! library's transactional `DiscoveryApply`.
//!
//! What stays outside this crate:
//!
//! * storage-provider lookup (`storage_for_source`, `StorageRegistry`) — the
//!   compatibility layer resolves the provider and passes `&dyn Storage`;
//! * job dispatch (`scan_source` handler, probe enqueueing) — the compatibility
//!   layer's `MediaJobs` adapter, which can be assembled **without** a scanner
//!   to prove the stop-scanning path (`media_scanner_unavailable`);
//! * source rows and series/title derivation — the media library.
//!
//! Dependencies: `localreel-db`, `localreel-foundation`,
//! `localreel-media-contract`, `localreel-media-library` (traits/DTOs),
//! `localreel-storage-local` and `rusqlite`. No kernel, jobs, HTTP client,
//! `notify` or FFmpeg.

pub mod contracts;
pub mod scanner;
pub mod store;

pub use contracts::{
    ScannerBoundary, BOUNDARY as SCANNER_BOUNDARY, CAPABILITY as SCANNER_CAPABILITY,
    DATA_CONTRACT as SCANNER_DATA_CONTRACT, FORBIDDEN_WRITE_TABLES as SCANNER_FORBIDDEN_TABLES,
    IMPLEMENTED_VERSION as SCANNER_IMPLEMENTED_VERSION, OWNED_TABLES as SCANNER_OWNED_TABLES,
};
pub use scanner::{scanner_tag, MediaScanner, Scanner, ScannerUnavailable};
pub use store::{ScanCounts, ScanStore};
