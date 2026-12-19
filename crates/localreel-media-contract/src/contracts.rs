//! Frozen capability and data-contract declarations for the 18b media split.
//!
//! These are **declarations**, not a catalog binding: 18b does not wire the T07
//! catalog into production. The names and versions follow the T15/T17 grammar
//! (`[a-z][a-z0-9-]*(\.[a-z0-9-]+)+` for capabilities, semver for versions) and
//! are asserted by tests.
//!
//! | capability | version | provider | slot | data contract |
//! |---|---|---|---|---|
//! | `media.library` | `1.0.0` | `media.library.sqlite` | `media-library` | `media.library` / `localreel.media` / 1 |
//! | `media.scanner` | `1.0.0` | `media.scanner.local` | `media-scanner` | `media.scanner` / `localreel.media.scan` / 1 |
//!
//! `account.state` (`localreel.media-state` / 1) is a **read-only** dependency
//! of the library (owner T19) and `media.processing` (`localreel.media.variants` /
//! `localreel.media.tracks` / 1) is the derived-state owner (18c), reached only
//! through the `DerivedStatePort`. The experience host capabilities
//! (`media.read`, `library.browse`, ...) are a different vocabulary and are not
//! touched by 18b.

use serde::Serialize;
use std::fmt;

/// `media.contract` data contract (this crate; v1 DTOs).
pub const MEDIA_CONTRACT_DATA_OWNER: &str = "media.contract";
pub const MEDIA_CONTRACT_DATA_FORMAT: &str = "localreel.media.contract";
pub const MEDIA_CONTRACT_DATA_VERSION: u32 = 1;

/// `media.library@1.0.0`.
pub const MEDIA_LIBRARY_CAPABILITY: &str = "media.library";
pub const MEDIA_LIBRARY_VERSION: &str = "1.0.0";
pub const MEDIA_LIBRARY_PROVIDER: &str = "media.library.sqlite";
pub const MEDIA_LIBRARY_SLOT: &str = "media-library";
pub const MEDIA_LIBRARY_DATA_OWNER: &str = "media.library";
pub const MEDIA_LIBRARY_DATA_FORMAT: &str = "localreel.media";
pub const MEDIA_LIBRARY_DATA_VERSION: u32 = 1;

/// `media.scanner@1.0.0`.
pub const MEDIA_SCANNER_CAPABILITY: &str = "media.scanner";
pub const MEDIA_SCANNER_VERSION: &str = "1.0.0";
pub const MEDIA_SCANNER_PROVIDER: &str = "media.scanner.local";
pub const MEDIA_SCANNER_SLOT: &str = "media-scanner";
pub const MEDIA_SCANNER_DATA_OWNER: &str = "media.scanner";
pub const MEDIA_SCANNER_DATA_FORMAT: &str = "localreel.media.scan";
pub const MEDIA_SCANNER_DATA_VERSION: u32 = 1;

/// `account.state` read contract (owner T19): the library joins `media_state`
/// read-only; it never writes it.
pub const ACCOUNT_STATE_READ_OWNER: &str = "account.state";
pub const ACCOUNT_STATE_READ_FORMAT: &str = "localreel.media-state";
pub const ACCOUNT_STATE_READ_VERSION: u32 = 1;

/// `media.processing` derived-state owner (18c): variants and tracks.
pub const MEDIA_PROCESSING_OWNER: &str = "media.processing";
pub const MEDIA_PROCESSING_VERSION: u32 = 1;
pub const MEDIA_PROCESSING_VARIANTS_FORMAT: &str = "localreel.media.variants";
pub const MEDIA_PROCESSING_TRACKS_FORMAT: &str = "localreel.media.tracks";

/// Owner of the `DerivedStatePort` implementations (18c); 18b keeps the seam
/// and the legacy compatibility implementation.
pub const DERIVED_STATE_PORT_OWNER: &str = "media.processing (18c tracks/variants owner)";

/// One owner/format/version triple for a table group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DataContract {
    pub owner: &'static str,
    pub format: &'static str,
    pub version: u32,
}

/// `media.contract` data contract.
pub const MEDIA_CONTRACT_DATA: DataContract = DataContract {
    owner: MEDIA_CONTRACT_DATA_OWNER,
    format: MEDIA_CONTRACT_DATA_FORMAT,
    version: MEDIA_CONTRACT_DATA_VERSION,
};

/// `media.library` data contract (`sources`, `media`, `media_fts`,
/// `media_metadata`).
pub const MEDIA_LIBRARY_DATA: DataContract = DataContract {
    owner: MEDIA_LIBRARY_DATA_OWNER,
    format: MEDIA_LIBRARY_DATA_FORMAT,
    version: MEDIA_LIBRARY_DATA_VERSION,
};

/// `media.scanner` data contract (`scan_runs`, `scan_issues`).
pub const MEDIA_SCANNER_DATA: DataContract = DataContract {
    owner: MEDIA_SCANNER_DATA_OWNER,
    format: MEDIA_SCANNER_DATA_FORMAT,
    version: MEDIA_SCANNER_DATA_VERSION,
};

/// `account.state` read contract (T19).
pub const ACCOUNT_STATE_READ_CONTRACT: DataContract = DataContract {
    owner: ACCOUNT_STATE_READ_OWNER,
    format: ACCOUNT_STATE_READ_FORMAT,
    version: ACCOUNT_STATE_READ_VERSION,
};

/// `media.processing` data contract for variants (18c).
pub const MEDIA_PROCESSING_DATA: DataContract = DataContract {
    owner: MEDIA_PROCESSING_OWNER,
    format: MEDIA_PROCESSING_VARIANTS_FORMAT,
    version: MEDIA_PROCESSING_VERSION,
};

/// `media.processing` data contract for `media_tracks` (18c).
pub const MEDIA_TRACKS_DATA: DataContract = DataContract {
    owner: MEDIA_PROCESSING_OWNER,
    format: MEDIA_PROCESSING_TRACKS_FORMAT,
    version: MEDIA_PROCESSING_VERSION,
};

/// One declared requirement of a capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilityRequirement {
    pub capability: &'static str,
    /// Version range in the T17 manifest style, e.g. `>=1.0.0, <2.0.0`.
    pub range: &'static str,
    /// True for a read-only dependency (the provider is not required to be
    /// active; the reader only needs the columns).
    pub read_only: bool,
}

/// One frozen capability declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilityDescriptor {
    pub capability: &'static str,
    pub version: &'static str,
    /// Provider id (`<capability>.<backend>` style).
    pub provider: &'static str,
    /// Exclusive slot; only one active provider may hold it.
    pub slot: &'static str,
    /// Candidate crate that ships the provider.
    pub crate_name: &'static str,
    pub data_contract: DataContract,
    pub requires: &'static [CapabilityRequirement],
    /// Tables the component writes (the single-writer obligation).
    pub writes_tables: &'static [&'static str],
    /// Tables it may read but never write.
    pub reads_tables: &'static [&'static str],
    pub notes: &'static str,
}

const DATABASE_REQUIREMENT: CapabilityRequirement = CapabilityRequirement {
    capability: "persistence.database",
    range: ">=1.0.0, <2.0.0",
    read_only: false,
};

const JOBS_REQUIREMENT: CapabilityRequirement = CapabilityRequirement {
    capability: "persistence.jobs",
    range: ">=1.0.0, <2.0.0",
    read_only: false,
};

const STORAGE_REQUIREMENT: CapabilityRequirement = CapabilityRequirement {
    capability: "storage.provider",
    range: ">=1.0.0, <2.0.0",
    read_only: false,
};

const MEDIA_LIBRARY_REQUIREMENT: CapabilityRequirement = CapabilityRequirement {
    capability: MEDIA_LIBRARY_CAPABILITY,
    range: ">=1.0.0, <2.0.0",
    read_only: false,
};

const ACCOUNT_STATE_READ_REQUIREMENT: CapabilityRequirement = CapabilityRequirement {
    capability: ACCOUNT_STATE_READ_OWNER,
    range: ">=1.0.0, <2.0.0",
    read_only: true,
};

const LIBRARY_REQUIRES: &[CapabilityRequirement] =
    &[DATABASE_REQUIREMENT, ACCOUNT_STATE_READ_REQUIREMENT];

const LIBRARY_WRITES: &[&str] = &["sources", "media", "media_fts", "media_metadata"];
const LIBRARY_READS: &[&str] = &["media_state"];

const SCANNER_REQUIRES: &[CapabilityRequirement] = &[
    MEDIA_LIBRARY_REQUIREMENT,
    DATABASE_REQUIREMENT,
    JOBS_REQUIREMENT,
    STORAGE_REQUIREMENT,
];

const SCANNER_WRITES: &[&str] = &["scan_runs", "scan_issues"];

/// `media.library@1.0.0`, provider `media.library.sqlite`, slot `media-library`.
pub const MEDIA_LIBRARY: CapabilityDescriptor = CapabilityDescriptor {
    capability: MEDIA_LIBRARY_CAPABILITY,
    version: MEDIA_LIBRARY_VERSION,
    provider: MEDIA_LIBRARY_PROVIDER,
    slot: MEDIA_LIBRARY_SLOT,
    crate_name: "localreel-media-library",
    data_contract: MEDIA_LIBRARY_DATA,
    requires: LIBRARY_REQUIRES,
    writes_tables: LIBRARY_WRITES,
    reads_tables: LIBRARY_READS,
    notes: "Sole writer of sources/media/media_fts/media_metadata; hosts the frozen legacy media scope 1..12; reads media_state read-only; never writes media_state/media_variants/media_tracks/scan_*.",
};

/// `media.scanner@1.0.0`, provider `media.scanner.local`, slot `media-scanner`.
pub const MEDIA_SCANNER: CapabilityDescriptor = CapabilityDescriptor {
    capability: MEDIA_SCANNER_CAPABILITY,
    version: MEDIA_SCANNER_VERSION,
    provider: MEDIA_SCANNER_PROVIDER,
    slot: MEDIA_SCANNER_SLOT,
    crate_name: "localreel-media-scanner",
    data_contract: MEDIA_SCANNER_DATA,
    requires: SCANNER_REQUIRES,
    writes_tables: SCANNER_WRITES,
    reads_tables: &[],
    notes: "Walks through the Storage trait, produces discovery candidates and applies them through the library's DiscoveryApply; sole writer of scan_runs/scan_issues; zero SQL against media/media_fts/media_state/media_variants/media_tracks.",
};

/// The two 18b service capabilities, in declaration order.
pub const MEDIA_CAPABILITIES: &[CapabilityDescriptor] = &[MEDIA_LIBRARY, MEDIA_SCANNER];

/// Contracts the library reads but does not own.
pub const MEDIA_READ_CONTRACTS: &[DataContract] = &[ACCOUNT_STATE_READ_CONTRACT];

/// Top-level frozen declaration for `media.contract`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MediaContractDescriptor {
    pub data_contract: DataContract,
    pub capabilities: &'static [CapabilityDescriptor],
    pub read_contracts: &'static [DataContract],
    pub derived_owner: DataContract,
    pub derived_tracks: DataContract,
    pub derived_state_port_owner: &'static str,
    pub notes: &'static str,
}

/// The complete 18b media contract declaration exposed to evidence/harness.
pub const MEDIA_CONTRACT_DESCRIPTOR: MediaContractDescriptor = MediaContractDescriptor {
    data_contract: MEDIA_CONTRACT_DATA,
    capabilities: MEDIA_CAPABILITIES,
    read_contracts: MEDIA_READ_CONTRACTS,
    derived_owner: MEDIA_PROCESSING_DATA,
    derived_tracks: MEDIA_TRACKS_DATA,
    derived_state_port_owner: DERIVED_STATE_PORT_OWNER,
    notes: "T07 catalog production wiring is out of 18b scope; in-process candidates only, no .lrplug packages claimed.",
};

/// T15/T17 capability-name grammar: `[a-z][a-z0-9-]*(\.[a-z0-9-]+)+`.
pub fn valid_capability_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment.chars().all(|character| {
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
            })
    };
    let first_ok =
        valid_segment(first) && first.starts_with(|character: char| character.is_ascii_lowercase());
    let rest: Vec<&str> = parts.collect();
    first_ok && !rest.is_empty() && rest.iter().all(|segment| valid_segment(segment))
}

/// T15/T17 semver grammar (`MAJOR.MINOR.PATCH`, numeric).
pub fn valid_semver(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty() && part.chars().all(|character| character.is_ascii_digit())
        })
}

impl fmt::Display for DataContract {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} / {} / {}",
            self.owner, self.format, self.version
        )
    }
}
