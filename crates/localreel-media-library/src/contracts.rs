//! Capability/data-contract declarations for `localreel-media-library`.
//!
//! The canonical declarations live in `localreel-media-contract::contracts`;
//! this module re-exports the library row plus the component's write/read
//! boundary so ownership evidence and the harness can assert it without parsing
//! prose.

use localreel_media_contract::contracts::{
    CapabilityDescriptor, CapabilityRequirement, DataContract, ACCOUNT_STATE_READ_CONTRACT,
    MEDIA_LIBRARY, MEDIA_LIBRARY_DATA, MEDIA_LIBRARY_VERSION,
};

/// `media.library@1.0.0` capability descriptor.
pub const CAPABILITY: CapabilityDescriptor = MEDIA_LIBRARY;
/// `media.library` / `localreel.media` / 1.
pub const DATA_CONTRACT: DataContract = MEDIA_LIBRARY_DATA;
/// `account.state` read contract (owner T19), read-only from this component.
pub const STATE_READ_CONTRACT: DataContract = ACCOUNT_STATE_READ_CONTRACT;
/// The capability version this crate implements.
pub const IMPLEMENTED_VERSION: &str = MEDIA_LIBRARY_VERSION;

/// Tables the library writes (`media.library` data contract).
pub const OWNED_TABLES: &[&str] = &["sources", "media", "media_fts", "media_metadata"];
/// Tables the library only reads.
pub const READ_ONLY_TABLES: &[&str] = &["media_state"];
/// Tables the library never writes in SQL (derived owner 18c, T19).
pub const FORBIDDEN_WRITE_TABLES: &[&str] = &["media_state", "media_variants", "media_tracks"];
/// Scanner-owned tables the library never writes.
pub const SCANNER_TABLES: &[&str] = &["scan_runs", "scan_issues"];
/// The frozen migration scope hosted by this crate.
pub const LEGACY_MEDIA_SCOPE: &str = crate::legacy_media_scope::SCOPE;
/// Number of migrations in the frozen scope.
pub const LEGACY_MEDIA_SCOPE_VERSIONS: i64 = crate::legacy_media_scope::LATEST_VERSION;
/// D2: the artifact/count orchestration around source deletion (`delete_source`) stays in the compatibility
/// layer through 18b (it cascades into T19 `media_state`, 18c `media_variants`
/// and artifact files) and moves to the library API in T19. The library itself
/// has no cross-owner delete.
pub const CROSS_OWNER_DELETE_REMAINS_IN_COMPAT: bool = true;

/// Capabilities the library requires (database + read-only account state).
pub fn required_capabilities() -> &'static [CapabilityRequirement] {
    CAPABILITY.requires
}

/// A compact JSON-ready summary of the library's boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct LibraryBoundary {
    pub capability: &'static str,
    pub version: &'static str,
    pub provider: &'static str,
    pub slot: &'static str,
    pub data_owner: &'static str,
    pub data_format: &'static str,
    pub data_version: u32,
    pub legacy_scope: &'static str,
    pub legacy_scope_versions: i64,
    pub owned_tables: &'static [&'static str],
    pub read_only_tables: &'static [&'static str],
    pub forbidden_write_tables: &'static [&'static str],
}

/// The library's declared boundary, frozen for 18b evidence.
pub const BOUNDARY: LibraryBoundary = LibraryBoundary {
    capability: CAPABILITY.capability,
    version: CAPABILITY.version,
    provider: CAPABILITY.provider,
    slot: CAPABILITY.slot,
    data_owner: DATA_CONTRACT.owner,
    data_format: DATA_CONTRACT.format,
    data_version: DATA_CONTRACT.version,
    legacy_scope: LEGACY_MEDIA_SCOPE,
    legacy_scope_versions: LEGACY_MEDIA_SCOPE_VERSIONS,
    owned_tables: OWNED_TABLES,
    read_only_tables: READ_ONLY_TABLES,
    forbidden_write_tables: FORBIDDEN_WRITE_TABLES,
};
