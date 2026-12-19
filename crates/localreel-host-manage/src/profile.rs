//! Explicit, non-default persistence profile switch for the T18/18a harness.
//!
//! The profile is **only** an assembly switch for `localreel-host-manage`'s
//! harness and tests. It never writes the production configuration, never
//! changes the server or API, and never hot-switches a running host: a switch
//! is a stop -> start transition inside the harness process. The default is
//! [`PersistenceProfile::Legacy`], which keeps the old assembly semantics.
//!
//! * `legacy` - old path: `localreel_kernel::{db,jobs,storage}` re-exports and
//!   the DB `plugin_grants` store.
//! * `candidate` - 18a in-process candidate crates (`localreel_db`,
//!   `localreel_jobs`, `localreel_storage_local`) and the host file ledger.
//!   Today the implementation underneath is the same SQLite driver, moved out
//!   of the kernel.
//! * `alt` - an alternate test-double jobs provider over the same `sys_jobs`
//!   table, used to prove stop/start replacement, single-active provider and
//!   failure recovery.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Persistence assembly profile (explicit harness switch; default `legacy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PersistenceProfile {
    #[default]
    Legacy,
    Candidate,
    Alt,
}

impl PersistenceProfile {
    pub const ALL: &'static [PersistenceProfile] = &[
        PersistenceProfile::Legacy,
        PersistenceProfile::Candidate,
        PersistenceProfile::Alt,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PersistenceProfile::Legacy => "legacy",
            PersistenceProfile::Candidate => "candidate",
            PersistenceProfile::Alt => "alt",
        }
    }

    /// Human-readable description of what the profile assembles.
    pub fn description(self) -> &'static str {
        match self {
            PersistenceProfile::Legacy => {
                "old path: localreel_kernel::{db,jobs,storage} re-exports + DB GrantStore"
            }
            PersistenceProfile::Candidate => {
                "18a candidates: localreel_db + localreel_jobs + localreel_storage_local + host file ledger"
            }
            PersistenceProfile::Alt => {
                "test double: alternate jobs provider over the same sys_jobs rows (not production)"
            }
        }
    }
}

impl fmt::Display for PersistenceProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for PersistenceProfile {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "legacy" => Ok(Self::Legacy),
            "candidate" => Ok(Self::Candidate),
            "alt" => Ok(Self::Alt),
            other => Err(format!(
                "unknown persistence profile {other:?}; expected legacy, candidate or alt"
            )),
        }
    }
}

/// The harness transition matrix for a requested starting profile.
///
/// The default (`legacy`) produces the contract sequence
/// `legacy -> candidate -> alt -> candidate`. Other start profiles rotate the
/// same three providers so every explicit `--profile` exercises a real switch.
pub fn sequence_for(start: PersistenceProfile) -> Vec<PersistenceProfile> {
    match start {
        PersistenceProfile::Legacy => vec![
            PersistenceProfile::Legacy,
            PersistenceProfile::Candidate,
            PersistenceProfile::Alt,
            PersistenceProfile::Candidate,
        ],
        PersistenceProfile::Candidate => vec![
            PersistenceProfile::Candidate,
            PersistenceProfile::Alt,
            PersistenceProfile::Candidate,
            PersistenceProfile::Legacy,
        ],
        PersistenceProfile::Alt => vec![
            PersistenceProfile::Alt,
            PersistenceProfile::Candidate,
            PersistenceProfile::Legacy,
            PersistenceProfile::Candidate,
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_legacy_and_parsing_is_strict() {
        assert_eq!(PersistenceProfile::default(), PersistenceProfile::Legacy);
        assert_eq!(
            "candidate".parse::<PersistenceProfile>().unwrap(),
            PersistenceProfile::Candidate
        );
        assert!("production".parse::<PersistenceProfile>().is_err());
    }

    #[test]
    fn default_sequence_is_the_contract_sequence() {
        assert_eq!(
            sequence_for(PersistenceProfile::Legacy),
            vec![
                PersistenceProfile::Legacy,
                PersistenceProfile::Candidate,
                PersistenceProfile::Alt,
                PersistenceProfile::Candidate
            ]
        );
        for profile in PersistenceProfile::ALL {
            let sequence = sequence_for(*profile);
            assert_eq!(sequence[0], *profile);
            assert_eq!(sequence.len(), 4);
        }
    }
}
