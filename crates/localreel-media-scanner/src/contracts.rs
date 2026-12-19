//! Capability/data-contract declarations for `localreel-media-scanner`.

use localreel_media_contract::contracts::{
    CapabilityDescriptor, CapabilityRequirement, DataContract, MEDIA_SCANNER, MEDIA_SCANNER_DATA,
    MEDIA_SCANNER_VERSION,
};

/// `media.scanner@1.0.0` capability descriptor.
pub const CAPABILITY: CapabilityDescriptor = MEDIA_SCANNER;
/// `media.scanner` / `localreel.media.scan` / 1.
pub const DATA_CONTRACT: DataContract = MEDIA_SCANNER_DATA;
/// The capability version this crate implements.
pub const IMPLEMENTED_VERSION: &str = MEDIA_SCANNER_VERSION;

/// Tables the scanner writes; the only SQL in this crate.
pub const OWNED_TABLES: &[&str] = &["scan_runs", "scan_issues"];
/// Tables the scanner must never touch in SQL (enforced by the static audit and
/// the runtime snapshot in the harness).
pub const FORBIDDEN_WRITE_TABLES: &[&str] = &[
    "media",
    "media_fts",
    "media_state",
    "media_variants",
    "media_tracks",
];

/// Capabilities the scanner requires.
pub fn required_capabilities() -> &'static [CapabilityRequirement] {
    CAPABILITY.requires
}

/// A compact JSON-ready summary of the scanner's boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ScannerBoundary {
    pub capability: &'static str,
    pub version: &'static str,
    pub provider: &'static str,
    pub slot: &'static str,
    pub data_owner: &'static str,
    pub data_format: &'static str,
    pub data_version: u32,
    pub owned_tables: &'static [&'static str],
    pub forbidden_write_tables: &'static [&'static str],
}

/// The scanner's declared boundary, frozen for 18b evidence.
pub const BOUNDARY: ScannerBoundary = ScannerBoundary {
    capability: CAPABILITY.capability,
    version: CAPABILITY.version,
    provider: CAPABILITY.provider,
    slot: CAPABILITY.slot,
    data_owner: DATA_CONTRACT.owner,
    data_format: DATA_CONTRACT.format,
    data_version: DATA_CONTRACT.version,
    owned_tables: OWNED_TABLES,
    forbidden_write_tables: FORBIDDEN_WRITE_TABLES,
};
