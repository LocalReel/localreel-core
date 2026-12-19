//! Frozen T18/18a capability and data-contract declarations.
//!
//! These are declarations only: 18a does **not** wire the T07 catalog into
//! production or ship real `.lrplug` infrastructure packages. The harness and
//! host management use these names/versions/slots/data contracts, and the
//! evidence records that the candidates are in-process crates.

use serde::Serialize;

/// T15/T17 capability name grammar: `^[a-z][a-z0-9-]*(\.[a-z0-9-]+)+$`.
pub fn valid_capability_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty()
        || !first.starts_with(|ch: char| ch.is_ascii_lowercase())
        || !first
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return false;
    }
    let mut segments = 0;
    for part in parts {
        segments += 1;
        if part.is_empty()
            || !part
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            return false;
        }
    }
    segments >= 1
}

/// Simple semantic version `major.minor.patch` (the frozen declarations are
/// plain versions; T15's full prerelease grammar is not needed here).
pub fn valid_semver(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
}

/// T17 data contract triple (`owner` / `format` / `version`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DataContract {
    pub owner: &'static str,
    pub format: &'static str,
    pub version: u32,
}

/// One capability requirement range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Requirement {
    pub capability: &'static str,
    pub range: &'static str,
}

/// A frozen in-process capability declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilityContract {
    pub capability: &'static str,
    pub version: &'static str,
    /// Component/provider id as it would appear in a T17 manifest.
    pub provider: &'static str,
    /// In-process crate that implements it in 18a (not a built `.lrplug`).
    pub crate_name: &'static str,
    pub provides: &'static [&'static str],
    pub requires: &'static [Requirement],
    pub data_contract: DataContract,
    /// Exclusive slot this provider occupies for single-active replacement.
    pub slot: &'static str,
    pub note: &'static str,
}

/// `persistence.database@1.0.0` - SQLite driver + migration runner.
pub const PERSISTENCE_DATABASE: CapabilityContract = CapabilityContract {
    capability: "persistence.database",
    version: "1.0.0",
    provider: "persistence.sqlite",
    crate_name: "localreel-db",
    provides: &["persistence.database"],
    requires: &[],
    data_contract: DataContract {
        owner: "core.persistence.database",
        format: "localreel.sqlite",
        version: 1,
    },
    slot: "primary-database",
    note: "one localreel.db file; single writer connection; owns runner + sys_migrations; in-process candidate, no cross-process SQL protocol",
};

/// `persistence.jobs@1.0.0` - durable queue + workers over `sys_jobs`.
pub const PERSISTENCE_JOBS: CapabilityContract = CapabilityContract {
    capability: "persistence.jobs",
    version: "1.0.0",
    provider: "persistence.jobs",
    crate_name: "localreel-jobs",
    provides: &["persistence.jobs"],
    requires: &[Requirement {
        capability: "persistence.database",
        range: ">=1.0.0, <2.0.0",
    }],
    data_contract: DataContract {
        owner: "core.persistence.jobs",
        format: "localreel.sys_jobs",
        version: 1,
    },
    slot: "primary-jobs",
    note: "one queue + one worker set; owns sys_jobs; migration file moved to localreel-jobs but historical scope/version remains kernel/1",
};

/// `storage.provider@1.0.0`, provider id `storage.local`.
pub const STORAGE_LOCAL: CapabilityContract = CapabilityContract {
    capability: "storage.provider",
    version: "1.0.0",
    provider: "storage.local",
    crate_name: "localreel-storage-local",
    provides: &["storage.provider"],
    requires: &[],
    data_contract: DataContract {
        owner: "storage.local",
        format: "localreel.local-files",
        version: 1,
    },
    slot: "local-storage",
    note: "LocalStorage/MediaUri/StorageRouter; no DB/network/FFmpeg; media StorageRegistry and T07 catalog production binding stay in 18b/18c",
};

/// Host authorization ledger data contract (not a T07 service capability).
pub const HOST_AUTHORIZATION_OWNER: &str = "host.authorization";
pub const HOST_AUTHORIZATION_FORMAT: &str = "localreel.grant-ledger";
pub const HOST_AUTHORIZATION_VERSION: u32 = 1;
pub const GRANT_LEDGER_SCHEMA: &str = "localreel.grant-ledger/v1";
pub const GRANT_METADATA_SCHEMA: &str = "localreel.grant-metadata/v1";

/// Every frozen 18a capability declaration, in replacement order.
pub fn catalog() -> &'static [CapabilityContract] {
    static CATALOG: [CapabilityContract; 3] =
        [PERSISTENCE_DATABASE, PERSISTENCE_JOBS, STORAGE_LOCAL];
    &CATALOG
}

/// Validate the frozen catalog (name/version grammar, unique slots, data
/// contract non-empty). Used by tests and the evidence report.
pub fn validate_catalog() -> Result<(), String> {
    let mut slots = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    for contract in catalog() {
        if !valid_capability_name(contract.capability) {
            return Err(format!("invalid capability name {:?}", contract.capability));
        }
        if !valid_semver(contract.version) {
            return Err(format!("invalid capability version {:?}", contract.version));
        }
        if !valid_capability_name(contract.provider) {
            return Err(format!("invalid provider id {:?}", contract.provider));
        }
        if contract.data_contract.owner.is_empty()
            || contract.data_contract.format.is_empty()
            || contract.data_contract.version == 0
        {
            return Err(format!(
                "incomplete data contract for {}",
                contract.capability
            ));
        }
        if !slots.insert(contract.slot) {
            return Err(format!("duplicate slot {:?}", contract.slot));
        }
        if !names.insert(contract.capability) {
            return Err(format!("duplicate capability {:?}", contract.capability));
        }
        for requirement in contract.requires {
            if !valid_capability_name(requirement.capability) {
                return Err(format!("invalid requirement {:?}", requirement.capability));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_contracts_are_valid_and_match_the_contract_document() {
        validate_catalog().unwrap();
        assert_eq!(PERSISTENCE_DATABASE.capability, "persistence.database");
        assert_eq!(PERSISTENCE_DATABASE.version, "1.0.0");
        assert_eq!(PERSISTENCE_DATABASE.slot, "primary-database");
        assert_eq!(
            PERSISTENCE_DATABASE.data_contract.format,
            "localreel.sqlite"
        );
        assert_eq!(PERSISTENCE_JOBS.capability, "persistence.jobs");
        assert_eq!(PERSISTENCE_JOBS.slot, "primary-jobs");
        assert_eq!(STORAGE_LOCAL.provider, "storage.local");
        assert_eq!(STORAGE_LOCAL.slot, "local-storage");
        assert_eq!(STORAGE_LOCAL.data_contract.format, "localreel.local-files");
        assert_eq!(GRANT_LEDGER_SCHEMA, "localreel.grant-ledger/v1");
    }

    #[test]
    fn capability_name_grammar_matches_t15() {
        assert!(valid_capability_name("persistence.database"));
        assert!(valid_capability_name("storage.provider"));
        assert!(valid_capability_name("media.processing"));
        assert!(!valid_capability_name("Persistence.Database"));
        assert!(!valid_capability_name("persistence"));
        assert!(!valid_capability_name("persistence..database"));
        assert!(!valid_capability_name("-bad.name"));
    }
}
