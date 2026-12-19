//! Versioned media contract shared by the media library, the scanner, the
//! compatibility facade and the plugin SDK.
//!
//! This crate is the `media.contract` domain contract (schema
//! `localreel.media.contract/v1`, version 1). It owns the v1 DTOs that the old
//! `localreel-media` model exposed (same field names and JSON shapes), the
//! discovery/probe contracts exchanged between the media library and the media
//! scanner, and the frozen capability/data-contract declarations.
//!
//! It has **no I/O**: no database, no filesystem, no network, no kernel, no
//! tokio, no HTTP client and no FFmpeg. `localreel-format` is re-exported under
//! [`format`] so domain consumers can reach the versioned backup/artifact format
//! through the contract; the old `localreel_media::backup` path keeps working.
//!
//! Versioning: `v1` is append-only. Existing field names and semantics do not
//! change; new optional fields must carry `#[serde(default)]`; breaking changes
//! go into a new `v2` module and the old SDK keeps consuming `v1`.

pub mod contracts;
pub mod v1;

/// The versioned backup/artifact format, reachable through the media contract.
pub use localreel_format as format;

pub use contracts::*;
pub use v1::*;
