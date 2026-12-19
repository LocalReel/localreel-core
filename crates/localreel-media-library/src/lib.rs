//! `localreel-media-library` — the in-process candidate for
//! `media.library@1.0.0`.
//!
//! The library is the **sole writer** of `sources`, `media`, `media_fts`
//! (through the `media` triggers) and `media_metadata`. It owns:
//!
//! * the read models: library page/list, series list/detail, ranked feed,
//!   folder summary, single-row lookups and metadata store ([`read`],
//!   [`library`]);
//! * the transactional discovery apply the scanner calls
//!   ([`discovery::DiscoveryApply`], [`discovery::LibraryForScanner`]);
//! * the guarded probe publication and the [`ports::DerivedStatePort`] seam for
//!   `media_variants` / `media_tracks` invalidation and embedded-track
//!   replacement;
//! * series/episode derivation ([`series`]), works grouping ([`works`]) and
//!   metadata matching ([`metadata`]);
//! * the frozen legacy `media` migration scope 1..12
//!   ([`legacy_media_scope`]).
//!
//! It **never writes** `media_state` (T19; read-only join via [`state_read`]),
//! `media_variants`/`media_tracks` (18c; reached only through the derived-state
//! port) or `scan_runs`/`scan_issues` (the scanner). It has no kernel,
//! `media_ops`, HTTP client, `notify` or FFmpeg dependency; `Error`/`Result` and
//! `now_secs` come from `localreel-foundation`, the DB handle from
//! `localreel-db`, and the `Storage`/URI types from `localreel-storage-local`.
//!
//! The legacy `localreel-media` crate keeps every old path working as a facade
//! and re-exports these modules (`series`, `works`, model DTOs through the
//! contract, and the migration list through `migrations`).

pub mod contracts;
pub mod discovery;
pub mod feed;
pub mod legacy_media_scope;
pub mod library;
pub mod metadata;
pub mod ports;
pub mod read;
pub mod series;
pub mod state_read;
pub mod works;

pub use discovery::{DiscoveryApply, LibraryForScanner, SERIES_REV};
pub use feed::{
    folder_key, folder_of, rank_feed, rank_feed_with_strategy, FeedCandidate, LibraryFolder,
};
pub use library::{MediaLibrary, MediaPageQuery};
pub use metadata::{
    clean_title, confidence, MetadataCandidate, MetadataProvider, MetadataQuery,
    CONFIDENCE_THRESHOLD,
};
pub use ports::{DerivedStatePort, InvalidationScope, NoDerivedState};
pub use series::{derive, parse_episode, series_id, SeriesInfo};
pub use state_read::{
    state_left_join, STATE_READ_COLUMNS, STATE_READ_CONTRACT, STATE_READ_FORMAT, STATE_READ_OWNER,
    STATE_READ_VERSION,
};
pub use works::{DiscoveryQuery, Work, WorksService};
