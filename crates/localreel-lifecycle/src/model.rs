//! Persistent records of the install contract.

use std::cmp::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::LifecycleError;

pub const SCHEMA: u32 = 1;
pub const PRODUCT: &str = "localreel";
pub const DATA_GENERATION_DEFAULT: &str = "gen-1";

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Product version with at most four numeric components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version([u64; 4]);

impl Version {
    pub fn parse(text: &str) -> Result<Self, LifecycleError> {
        let parts: Vec<&str> = text.trim().split('.').collect();
        if parts.is_empty() || parts.len() > 4 {
            return Err(LifecycleError::InvalidManifest(format!(
                "version {text:?} is not 1-4 numeric components"
            )));
        }
        let mut values = [0u64; 4];
        for (index, part) in parts.iter().enumerate() {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(LifecycleError::InvalidManifest(format!(
                    "version {text:?} contains a non-numeric component"
                )));
            }
            values[index] = part.parse::<u64>().map_err(|_| {
                LifecycleError::InvalidManifest(format!("version {text:?} is too large"))
            })?;
        }
        Ok(Self(values))
    }

    pub fn is_valid(text: &str) -> bool {
        Self::parse(text).is_ok()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Current build architecture as written into manifests: `x64` or `arm64`.
pub fn current_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallIdentity {
    pub schema: u32,
    pub install_id: String,
    pub product: String,
    pub channel: String,
    pub scope: String,
    pub arch: String,
    pub install_root: String,
    pub data_root_id: String,
    pub shortcut: bool,
    pub packaged_version: String,
}

impl InstallIdentity {
    pub fn validate(&self) -> Result<(), LifecycleError> {
        let invalid = |message: &str| LifecycleError::InvalidIdentity(message.to_string());
        if self.schema != SCHEMA {
            return Err(invalid("unsupported schema"));
        }
        if self.product != PRODUCT {
            return Err(invalid("product is not localreel"));
        }
        if self.scope != "user" {
            return Err(invalid("only per-user scope is supported"));
        }
        if self.channel.trim().is_empty() {
            return Err(invalid("channel is empty"));
        }
        if self.arch != current_arch() {
            return Err(invalid("architecture does not match this build"));
        }
        if self.install_root.trim().is_empty() || self.data_root_id.trim().is_empty() {
            return Err(invalid("install root or data root id is empty"));
        }
        if uuid::Uuid::parse_str(&self.install_id).is_err() {
            return Err(invalid("install id is not a UUID"));
        }
        if !Version::is_valid(&self.packaged_version) {
            return Err(invalid("packaged version is not numeric"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFile {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub owner: String,
    pub class: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema: u32,
    pub product: String,
    pub channel: String,
    pub version: String,
    pub arch: String,
    pub entry: String,
    pub files: Vec<ReleaseFile>,
}

impl ReleaseManifest {
    /// Validate the manifest shape and every relative path without touching
    /// the filesystem. Hash verification happens against files.
    pub fn validate(&self) -> Result<(), LifecycleError> {
        let invalid = |message: String| LifecycleError::InvalidManifest(message);
        if self.schema != SCHEMA {
            return Err(invalid(format!("unsupported schema {}", self.schema)));
        }
        if self.product != PRODUCT {
            return Err(invalid(format!(
                "product {:?} is not localreel",
                self.product
            )));
        }
        if self.channel.trim().is_empty() {
            return Err(invalid("channel is empty".into()));
        }
        if self.arch != current_arch() {
            return Err(invalid(format!(
                "release is for {} but this build is {}",
                self.arch,
                current_arch()
            )));
        }
        if !Version::is_valid(&self.version) {
            return Err(invalid(format!("bad version {:?}", self.version)));
        }
        if self.files.is_empty() {
            return Err(invalid("manifest lists no files".into()));
        }
        let mut seen_paths: Vec<String> = Vec::with_capacity(self.files.len());
        for file in &self.files {
            crate::pathguard::validate_relative_path(&file.path)?;
            let folded = file.path.to_ascii_lowercase();
            if seen_paths.iter().any(|existing| existing == &folded) {
                return Err(invalid(format!(
                    "manifest contains duplicate path {:?} (case-insensitive)",
                    file.path
                )));
            }
            seen_paths.push(folded);
            if file.owner != PRODUCT {
                return Err(invalid(format!(
                    "file {:?} has unknown owner {:?}",
                    file.path, file.owner
                )));
            }
            if file.class != "immutable" {
                return Err(invalid(format!(
                    "file {:?} has unsupported class {:?}",
                    file.path, file.class
                )));
            }
            if file.sha256.len() != 64
                || !file
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(invalid(format!(
                    "file {:?} has a malformed sha256",
                    file.path
                )));
            }
        }
        crate::pathguard::validate_relative_path(&self.entry)?;
        if !seen_paths.contains(&self.entry.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "entrypoint {:?} is not listed in files",
                self.entry
            )));
        }
        Ok(())
    }

    /// Stable release identity `<version>-<digest16>`.
    ///
    /// The digest covers the order-independent release content (sorted by
    /// path), not the pretty-printed manifest bytes, so re-serializing the
    /// same release does not create a second version directory.
    pub fn release_id(&self) -> String {
        let mut files: Vec<&ReleaseFile> = self.files.iter().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let mut hasher = Sha256::new();
        hasher.update(format!(
            "schema={}\nproduct={}\nchannel={}\nversion={}\narch={}\nentry={}\n",
            self.schema, self.product, self.channel, self.version, self.arch, self.entry
        ));
        for file in files {
            hasher.update(format!(
                "file={}\t{}\t{}\t{}\t{}\n",
                file.path, file.bytes, file.sha256, file.owner, file.class
            ));
        }
        let digest = hasher.finalize();
        let hex = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        format!("{}-{}", self.version, &hex[..16])
    }

    pub fn release_ref(&self) -> ReleaseRef {
        ReleaseRef {
            version: self.version.clone(),
            release_id: self.release_id(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRef {
    pub version: String,
    pub release_id: String,
}

impl ReleaseRef {
    pub fn validate(&self) -> Result<(), LifecycleError> {
        if !Version::is_valid(&self.version) {
            return Err(LifecycleError::InvalidIdentity(format!(
                "bad active version {:?}",
                self.version
            )));
        }
        crate::pathguard::validate_relative_path(&self.release_id)?;
        Ok(())
    }

    pub fn directory_rel(&self) -> String {
        format!("releases/{}", self.release_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveState {
    pub schema: u32,
    pub install_id: String,
    pub current: ReleaseRef,
    pub previous_good: Option<ReleaseRef>,
    pub data_generation: String,
    pub transaction_id: Option<String>,
    pub committed_at: u64,
}

impl ActiveState {
    pub fn validate(&self) -> Result<(), LifecycleError> {
        let invalid = |message: &str| LifecycleError::InvalidIdentity(message.to_string());
        if self.schema != SCHEMA {
            return Err(invalid("unsupported active-state schema"));
        }
        if uuid::Uuid::parse_str(&self.install_id).is_err() {
            return Err(invalid("active install id is not a UUID"));
        }
        self.current.validate()?;
        if let Some(previous) = &self.previous_good {
            previous.validate()?;
        }
        if self.data_generation.trim().is_empty() {
            return Err(invalid("data generation is empty"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleOperation {
    Install,
    Upgrade,
    Repair,
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalPhase {
    Prepared,
    Switching,
    Verifying,
    Committed,
    RollingBack,
    RolledBack,
    Failed,
}

impl JournalPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JournalPhase::Committed | JournalPhase::RolledBack | JournalPhase::Failed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub schema: u32,
    pub transaction_id: String,
    pub install_id: String,
    pub operation: LifecycleOperation,
    /// Generation that must survive this transaction. `None` on a fresh
    /// install, where an abort leaves no installed product.
    pub from: Option<ReleaseRef>,
    pub to: ReleaseRef,
    pub phase: JournalPhase,
    pub started_at: u64,
    pub completed_side_effects: Vec<String>,
    pub error_code: Option<String>,
}

impl Journal {
    pub fn validate(&self) -> Result<(), LifecycleError> {
        if self.schema != SCHEMA {
            return Err(LifecycleError::InvalidManifest(
                "unsupported journal schema".into(),
            ));
        }
        if uuid::Uuid::parse_str(&self.install_id).is_err() {
            return Err(LifecycleError::InvalidManifest(
                "journal install id is not a UUID".into(),
            ));
        }
        if uuid::Uuid::parse_str(&self.transaction_id).is_err() {
            return Err(LifecycleError::InvalidManifest(
                "journal transaction id is not a UUID".into(),
            ));
        }
        if let Some(from) = &self.from {
            from.validate()?;
        }
        self.to.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallStatus {
    pub installed: bool,
    pub root: String,
    pub identity: Option<InstallIdentity>,
    pub active: Option<ActiveState>,
    pub pending_transaction: Option<Journal>,
    pub active_release_valid: bool,
    pub active_release_error: Option<String>,
}
