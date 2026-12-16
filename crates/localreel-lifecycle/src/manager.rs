//! The lifecycle state machine: install, upgrade, repair, recovery and
//! uninstall all share one lock, one journal and one active pointer.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{io_error, LifecycleError};
use crate::lock::MaintenanceLock;
use crate::model::*;
use crate::pathguard::{
    is_inside, join_under, normalize_install_root, reject_reparse_chain, validate_relative_path,
};
use crate::store::*;

/// Test-only deterministic crash points. Production callers never set these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPoint {
    AfterPrepared,
    AfterReleaseRename,
    AfterActiveSwitch,
    AfterVerifyBeforeCommit,
    AfterCommit,
}

impl FaultPoint {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "after-prepared" => Some(Self::AfterPrepared),
            "after-release-rename" => Some(Self::AfterReleaseRename),
            "after-active-switch" => Some(Self::AfterActiveSwitch),
            "after-verify-before-commit" => Some(Self::AfterVerifyBeforeCommit),
            "after-commit" => Some(Self::AfterCommit),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::AfterPrepared => "after-prepared",
            Self::AfterReleaseRename => "after-release-rename",
            Self::AfterActiveSwitch => "after-active-switch",
            Self::AfterVerifyBeforeCommit => "after-verify-before-commit",
            Self::AfterCommit => "after-commit",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub shortcut: bool,
    pub data_root_id: String,
    /// Simulates a new version that passes file verification but fails its
    /// health probe, so rollback can be exercised deterministically.
    pub fail_health: bool,
    pub fault: Option<FaultPoint>,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            shortcut: false,
            data_root_id: "local-default".to_string(),
            fail_health: false,
            fault: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyOutcome {
    pub transaction_id: String,
    pub operation: String,
    pub version: String,
    pub release_id: String,
    pub previous_good: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    NoPending,
    FinalizedCommitted,
    RolledBack,
    DiscardedUncommitted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryOutcome {
    pub action: RecoveryAction,
    pub transaction_id: Option<String>,
    pub current_release: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UninstallReport {
    pub removed_files: usize,
    pub removed_releases: Vec<String>,
    pub kept_unknown: Vec<String>,
    pub data_untouched: bool,
}

/// A verified release package on disk (`release.json` + payload files).
#[derive(Debug, Clone)]
pub struct ReleasePackage {
    pub directory: PathBuf,
    pub manifest: ReleaseManifest,
}

impl ReleasePackage {
    pub fn release_ref(&self) -> ReleaseRef {
        self.manifest.release_ref()
    }
}

/// An installation root. All mutating methods take the maintenance lock.
pub struct Installation {
    root: PathBuf,
}

impl Installation {
    /// Open (and create if needed) a per-user install root.
    pub fn open(root: &Path) -> Result<Self, LifecycleError> {
        for parent in root.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(meta) = fs::symlink_metadata(parent) {
                if crate::pathguard::is_reparse(&meta) {
                    return Err(LifecycleError::UnsafePath(parent.display().to_string()));
                }
            }
        }
        fs::create_dir_all(root).map_err(|error| {
            io_error(format!("creating install root {}", root.display()), error)
        })?;
        let canonical = normalize_install_root(root)?;
        for child in [
            IDENTITY_FILE,
            ACTIVE_FILE,
            JOURNAL_FILE,
            PREVIOUS_ACTIVE_FILE,
            LAST_RECOVERY_FILE,
            "state/maintenance.lock",
            "state/desktop.lock",
            "maintenance/localreel-maintenance.exe",
            "maintenance/LICENSE.rtf",
            "releases/.staging",
            "LocalReel.exe",
        ] {
            reject_reparse_chain(&canonical, Path::new(child))?;
        }
        Ok(Self { root: canonical })
    }

    /// A journal alone is not evidence that Setup owns this directory.
    /// Explicit recovery remains available for an interrupted first install.
    pub fn recover_for_setup(&self) -> Result<(), LifecycleError> {
        let Some(journal) = self.read_journal()? else {
            return Ok(());
        };
        let identity = self.read_identity()?.ok_or_else(|| {
            LifecycleError::InvalidIdentity("journal without installation identity".into())
        })?;
        if identity.install_id != journal.install_id
            || self
                .read_active()?
                .is_some_and(|active| active.install_id != identity.install_id)
        {
            return Err(LifecycleError::InvalidIdentity(
                "transaction belongs to another installation".into(),
            ));
        }
        self.recover()?;
        Ok(())
    }

    /// Check ownership and ordering before Setup replaces any stable binaries.
    pub fn preflight(&self, incoming: Option<&ReleaseManifest>) -> Result<(), LifecycleError> {
        let identity = self.read_identity()?;
        let active = self.read_active()?;
        if self.read_journal()?.is_some() {
            return Err(LifecycleError::InvalidIdentity(
                "recover pending transaction first".into(),
            ));
        }
        match (identity, active) {
            (None, None) if incoming.is_some() => {
                let mut entries = fs::read_dir(&self.root)
                    .map_err(|e| io_error("checking installation directory", e))?;
                if entries.next().is_some() {
                    return Err(LifecycleError::InvalidIdentity(
                        "choose an empty directory".into(),
                    ));
                }
            }
            (Some(id), Some(active)) if id.install_id == active.install_id => {
                if let Some(package) = incoming {
                    if id.channel != package.channel {
                        return Err(LifecycleError::InvalidManifest("channel mismatch".into()));
                    }
                    let current = &active.current;
                    match Version::parse(&package.version)?.cmp(&Version::parse(&current.version)?)
                    {
                        std::cmp::Ordering::Less => {
                            return Err(LifecycleError::VersionRegression {
                                installed: current.version.clone(),
                                incoming: package.version.clone(),
                            })
                        }
                        std::cmp::Ordering::Equal if package.release_id() != current.release_id => {
                            return Err(LifecycleError::SameVersionDifferentDigest {
                                version: package.version.clone(),
                            })
                        }
                        _ => {}
                    }
                }
            }
            (Some(_), None) if incoming.is_none() => {} // retry an interrupted removal
            _ => {
                return Err(LifecycleError::InvalidIdentity(
                    "installation ownership mismatch".into(),
                ))
            }
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    fn releases_dir(&self) -> PathBuf {
        self.root.join(RELEASES_DIR)
    }

    fn staging_root(&self) -> PathBuf {
        install_dir(&self.root, STAGING_DIR)
    }

    fn release_dir(&self, reference: &ReleaseRef) -> PathBuf {
        self.releases_dir().join(&reference.release_id)
    }

    fn read_identity(&self) -> Result<Option<InstallIdentity>, LifecycleError> {
        let identity: Option<InstallIdentity> = read_json(&install_dir(&self.root, IDENTITY_FILE))?;
        if let Some(identity) = &identity {
            identity.validate()?;
            let recorded = Path::new(&identity.install_root);
            let recorded = fs::canonicalize(recorded).map_err(|_| {
                LifecycleError::InvalidIdentity(format!(
                    "recorded install root {} does not exist",
                    identity.install_root
                ))
            })?;
            if recorded != self.root {
                return Err(LifecycleError::InvalidIdentity(format!(
                    "identity belongs to {} but this root is {}",
                    recorded.display(),
                    self.root.display()
                )));
            }
        }
        Ok(identity)
    }

    fn read_active(&self) -> Result<Option<ActiveState>, LifecycleError> {
        let active: Option<ActiveState> = read_json(&install_dir(&self.root, ACTIVE_FILE))?;
        if let Some(active) = &active {
            active.validate()?;
        }
        Ok(active)
    }

    fn read_journal(&self) -> Result<Option<Journal>, LifecycleError> {
        let journal: Option<Journal> = read_json(&install_dir(&self.root, JOURNAL_FILE))?;
        if let Some(journal) = &journal {
            journal.validate()?;
        }
        Ok(journal)
    }

    fn write_journal(&self, journal: &Journal) -> Result<(), LifecycleError> {
        journal.validate()?;
        write_json_atomic(
            &install_dir(&self.root, JOURNAL_FILE),
            journal,
            "persisting transaction journal",
        )
    }

    fn write_active(&self, active: &ActiveState) -> Result<(), LifecycleError> {
        active.validate()?;
        write_json_atomic(
            &install_dir(&self.root, ACTIVE_FILE),
            active,
            "switching active release pointer",
        )
    }

    fn write_last_recovery(&self, outcome: &RecoveryOutcome) -> Result<(), LifecycleError> {
        write_json_atomic(
            &install_dir(&self.root, LAST_RECOVERY_FILE),
            outcome,
            "recording last recovery",
        )
    }

    /// Read-only status. A pending journal is reported, never acted on.
    pub fn status(&self) -> Result<InstallStatus, LifecycleError> {
        let identity = self.read_identity()?;
        let active = self.read_active()?;
        let pending = self.read_journal()?;
        let mut active_release_valid = false;
        let mut active_release_error = None;
        if let Some(active) = &active {
            match self.verify_release(&active.current) {
                Ok(_) => active_release_valid = true,
                Err(error) => active_release_error = Some(error.to_string()),
            }
        }
        Ok(InstallStatus {
            installed: identity.is_some() && active.is_some(),
            root: self.root.display().to_string(),
            identity,
            active,
            pending_transaction: pending,
            active_release_valid,
            active_release_error,
        })
    }

    /// Verify an installed release directory against its own manifest.
    pub fn verify_release(
        &self,
        reference: &ReleaseRef,
    ) -> Result<ReleaseManifest, LifecycleError> {
        let dir = self.release_dir(reference);
        let manifest = read_release_manifest(&dir)?;
        if manifest.release_id() != reference.release_id {
            return Err(LifecycleError::InvalidManifest(format!(
                "release directory {} holds manifest {}",
                reference.release_id,
                manifest.release_id()
            )));
        }
        verify_release_dir(&dir, &manifest)?;
        Ok(manifest)
    }

    /// Read and verify a package directory without touching the install root.
    pub fn read_package(package_dir: &Path) -> Result<ReleasePackage, LifecycleError> {
        read_package(package_dir)
    }

    /// Create a package directory (manifest + verified payload copy) from a
    /// staged product directory.
    pub fn build_package(
        source_dir: &Path,
        out_dir: &Path,
        version: &str,
        channel: &str,
        entry: &str,
    ) -> Result<ReleaseManifest, LifecycleError> {
        build_package(source_dir, out_dir, version, channel, entry)
    }

    pub fn apply(
        &self,
        package_dir: &Path,
        options: &ApplyOptions,
    ) -> Result<ApplyOutcome, LifecycleError> {
        let _lock = MaintenanceLock::acquire(&self.state_dir())?;
        ensure_layout(&self.root)?;
        self.recover_locked()?;
        let package = read_package(package_dir)?;
        let identity = self.read_identity()?;
        let active = self.read_active()?;
        match (identity, active) {
            (None, None) => self.apply_fresh(&package, options),
            (Some(identity), Some(active)) => {
                if identity.install_id != active.install_id {
                    return Err(LifecycleError::InvalidIdentity(
                        "active pointer belongs to another installation".into(),
                    ));
                }
                if identity.channel != package.manifest.channel {
                    return Err(LifecycleError::InvalidManifest(format!(
                        "package channel {:?} does not match installed channel {:?}",
                        package.manifest.channel, identity.channel
                    )));
                }
                let installed = Version::parse(&active.current.version)?;
                let incoming = Version::parse(&package.manifest.version)?;
                match incoming.cmp(&installed) {
                    std::cmp::Ordering::Less => Err(LifecycleError::VersionRegression {
                        installed: active.current.version.clone(),
                        incoming: package.manifest.version.clone(),
                    }),
                    std::cmp::Ordering::Equal => {
                        if package.manifest.release_id() == active.current.release_id {
                            self.apply_repair(&identity, &active, &package, options)
                        } else {
                            Err(LifecycleError::SameVersionDifferentDigest {
                                version: package.manifest.version.clone(),
                            })
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        self.apply_upgrade(&identity, &active, &package, options)
                    }
                }
            }
            _ => Err(LifecycleError::InvalidIdentity(
                "install identity and active pointer disagree; recover or repair first".into(),
            )),
        }
    }

    fn apply_fresh(
        &self,
        package: &ReleasePackage,
        options: &ApplyOptions,
    ) -> Result<ApplyOutcome, LifecycleError> {
        let manifest = &package.manifest;
        let reference = manifest.release_ref();
        let txid = Uuid::new_v4().to_string();
        let install_id = Uuid::new_v4().to_string();
        let mut journal = Journal {
            schema: SCHEMA,
            transaction_id: txid.clone(),
            install_id: install_id.clone(),
            operation: LifecycleOperation::Install,
            from: None,
            to: reference.clone(),
            phase: JournalPhase::Prepared,
            started_at: now_millis(),
            completed_side_effects: Vec::new(),
            error_code: None,
        };
        self.write_journal(&journal)?;
        self.stage_and_install(package, &txid, &mut journal, options)?;

        journal.phase = JournalPhase::Switching;
        journal
            .completed_side_effects
            .push("release_installed".into());
        self.write_journal(&journal)?;

        let identity = InstallIdentity {
            schema: SCHEMA,
            install_id: install_id.clone(),
            product: PRODUCT.to_string(),
            channel: manifest.channel.clone(),
            scope: "user".to_string(),
            arch: manifest.arch.clone(),
            install_root: self.root.display().to_string(),
            data_root_id: options.data_root_id.clone(),
            shortcut: options.shortcut,
            packaged_version: manifest.version.clone(),
        };
        identity.validate()?;
        write_json_atomic(
            &install_dir(&self.root, IDENTITY_FILE),
            &identity,
            "writing install identity",
        )?;
        let _ = remove_file_if_exists(&install_dir(&self.root, PREVIOUS_ACTIVE_FILE))?;

        let active = ActiveState {
            schema: SCHEMA,
            install_id: install_id.clone(),
            current: reference.clone(),
            previous_good: None,
            data_generation: DATA_GENERATION_DEFAULT.to_string(),
            transaction_id: Some(txid.clone()),
            committed_at: now_millis(),
        };
        self.write_active(&active)?;
        if let Some(point) = options.fault {
            if point == FaultPoint::AfterActiveSwitch {
                return Err(LifecycleError::FaultInjected(point.name().into()));
            }
        }

        journal.phase = JournalPhase::Verifying;
        journal
            .completed_side_effects
            .push("pointer_switched".into());
        self.write_journal(&journal)?;
        if let Err(reason) = health_check(&self.root, manifest, options.fail_health) {
            return self.fail_and_rollback(&journal, &identity, &active, &reason);
        }
        if let Some(point) = options.fault {
            if point == FaultPoint::AfterVerifyBeforeCommit {
                return Err(LifecycleError::FaultInjected(point.name().into()));
            }
        }
        journal.phase = JournalPhase::Committed;
        journal.completed_side_effects.push("health_passed".into());
        self.write_journal(&journal)?;
        if let Some(point) = options.fault {
            if point == FaultPoint::AfterCommit {
                return Err(LifecycleError::FaultInjected(point.name().into()));
            }
        }
        self.finalize_commit(&identity, &active, &reference)?;
        Ok(ApplyOutcome {
            transaction_id: txid,
            operation: "install".into(),
            version: reference.version.clone(),
            release_id: reference.release_id.clone(),
            previous_good: None,
        })
    }

    fn apply_upgrade(
        &self,
        identity: &InstallIdentity,
        active: &ActiveState,
        package: &ReleasePackage,
        options: &ApplyOptions,
    ) -> Result<ApplyOutcome, LifecycleError> {
        let manifest = &package.manifest;
        let reference = manifest.release_ref();
        let from = active.current.clone();
        let txid = Uuid::new_v4().to_string();
        let mut journal = Journal {
            schema: SCHEMA,
            transaction_id: txid.clone(),
            install_id: identity.install_id.clone(),
            operation: LifecycleOperation::Upgrade,
            from: Some(from.clone()),
            to: reference.clone(),
            phase: JournalPhase::Prepared,
            started_at: now_millis(),
            completed_side_effects: Vec::new(),
            error_code: None,
        };
        self.write_journal(&journal)?;
        self.stage_and_install(package, &txid, &mut journal, options)?;

        journal.phase = JournalPhase::Switching;
        journal
            .completed_side_effects
            .push("release_installed".into());
        self.write_journal(&journal)?;

        write_json_atomic(
            &install_dir(&self.root, PREVIOUS_ACTIVE_FILE),
            active,
            "saving previous active pointer",
        )?;
        let snapshot = ActiveState {
            schema: SCHEMA,
            install_id: identity.install_id.clone(),
            current: reference.clone(),
            previous_good: Some(from.clone()),
            data_generation: active.data_generation.clone(),
            transaction_id: Some(txid.clone()),
            committed_at: now_millis(),
        };
        self.write_active(&snapshot)?;
        if let Some(point) = options.fault {
            if point == FaultPoint::AfterActiveSwitch {
                return Err(LifecycleError::FaultInjected(point.name().into()));
            }
        }

        journal.phase = JournalPhase::Verifying;
        journal
            .completed_side_effects
            .push("pointer_switched".into());
        self.write_journal(&journal)?;
        if let Err(reason) = health_check(&self.root, manifest, options.fail_health) {
            return self.fail_and_rollback(&journal, identity, &snapshot, &reason);
        }
        if let Some(point) = options.fault {
            if point == FaultPoint::AfterVerifyBeforeCommit {
                return Err(LifecycleError::FaultInjected(point.name().into()));
            }
        }
        journal.phase = JournalPhase::Committed;
        journal.completed_side_effects.push("health_passed".into());
        self.write_journal(&journal)?;
        if let Some(point) = options.fault {
            if point == FaultPoint::AfterCommit {
                return Err(LifecycleError::FaultInjected(point.name().into()));
            }
        }
        self.finalize_commit(identity, &snapshot, &reference)?;
        Ok(ApplyOutcome {
            transaction_id: txid,
            operation: "upgrade".into(),
            version: reference.version.clone(),
            release_id: reference.release_id.clone(),
            previous_good: Some(from.version),
        })
    }

    fn apply_repair(
        &self,
        identity: &InstallIdentity,
        active: &ActiveState,
        package: &ReleasePackage,
        options: &ApplyOptions,
    ) -> Result<ApplyOutcome, LifecycleError> {
        let manifest = &package.manifest;
        let reference = active.current.clone();
        let txid = Uuid::new_v4().to_string();
        let mut journal = Journal {
            schema: SCHEMA,
            transaction_id: txid.clone(),
            install_id: identity.install_id.clone(),
            operation: LifecycleOperation::Repair,
            from: Some(reference.clone()),
            to: reference.clone(),
            phase: JournalPhase::Prepared,
            started_at: now_millis(),
            completed_side_effects: Vec::new(),
            error_code: None,
        };
        self.write_journal(&journal)?;

        // Stage the verified replacement under the transaction id.
        let staging = self.staging_root().join(&txid);
        if staging.exists() {
            fs::remove_dir_all(&staging).map_err(|error| {
                io_error(format!("cleaning staging {}", staging.display()), error)
            })?;
        }
        copy_package_into(package, &staging)?;
        journal.completed_side_effects.push("staged".into());
        self.write_journal(&journal)?;
        self.inject(options, FaultPoint::AfterPrepared)?;

        let final_dir = self.release_dir(&reference);
        let backup = self.staging_root().join(format!("{txid}-old"));
        if backup.exists() {
            fs::remove_dir_all(&backup).map_err(|error| {
                io_error(format!("cleaning backup {}", backup.display()), error)
            })?;
        }
        if final_dir.exists() {
            fs::rename(&final_dir, &backup)
                .map_err(|error| io_error(format!("backing up {}", final_dir.display()), error))?;
        }
        journal.completed_side_effects.push("old_moved".into());
        self.write_journal(&journal)?;
        fs::rename(&staging, &final_dir).map_err(|error| {
            io_error(
                format!("installing repaired release at {}", final_dir.display()),
                error,
            )
        })?;
        self.inject(options, FaultPoint::AfterReleaseRename)?;

        journal.phase = JournalPhase::Verifying;
        journal
            .completed_side_effects
            .push("release_installed".into());
        self.write_journal(&journal)?;
        if let Err(reason) = health_check(&self.root, manifest, options.fail_health) {
            return self.fail_and_rollback(&journal, identity, active, &reason);
        }
        self.inject(options, FaultPoint::AfterVerifyBeforeCommit)?;
        journal.phase = JournalPhase::Committed;
        journal.completed_side_effects.push("health_passed".into());
        self.write_journal(&journal)?;
        self.inject(options, FaultPoint::AfterCommit)?;
        self.finalize_commit(identity, active, &reference)?;
        let kept = cleanup_owned_dir(&backup)?;
        if !kept.is_empty() && backup.exists() {
            // Keep files the repair did not own. They move out of the staging
            // area so a later update cannot mistake them for a candidate.
            let quarantine = self.state_dir().join("quarantine");
            fs::create_dir_all(&quarantine)
                .map_err(|error| io_error(format!("creating {}", quarantine.display()), error))?;
            let target = quarantine.join(format!("{txid}-repair-backup"));
            if !target.exists() {
                fs::rename(&backup, &target).map_err(|error| {
                    io_error(
                        format!("moving kept repair backup to {}", target.display()),
                        error,
                    )
                })?;
            }
        }
        Ok(ApplyOutcome {
            transaction_id: txid,
            operation: "repair".into(),
            version: reference.version.clone(),
            release_id: reference.release_id.clone(),
            previous_good: active.previous_good.as_ref().map(|p| p.version.clone()),
        })
    }

    fn inject(&self, options: &ApplyOptions, point: FaultPoint) -> Result<(), LifecycleError> {
        if options.fault == Some(point) {
            return Err(LifecycleError::FaultInjected(point.name().into()));
        }
        Ok(())
    }

    /// Copy and verify the staged release, then move it to its final release
    /// directory after the journal records the intent.
    fn stage_and_install(
        &self,
        package: &ReleasePackage,
        txid: &str,
        journal: &mut Journal,
        options: &ApplyOptions,
    ) -> Result<(), LifecycleError> {
        let staging = self.staging_root().join(txid);
        if staging.exists() {
            fs::remove_dir_all(&staging).map_err(|error| {
                io_error(format!("cleaning staging {}", staging.display()), error)
            })?;
        }
        copy_package_into(package, &staging)?;
        journal.completed_side_effects.push("staged".into());
        self.write_journal(journal)?;
        self.inject(options, FaultPoint::AfterPrepared)?;

        let final_dir = self.release_dir(&package.release_ref());
        if final_dir.exists() {
            // A verified identical release directory may be reused; anything
            // else is refused rather than overwritten in place.
            verify_release_dir(&final_dir, &package.manifest).map_err(|error| {
                LifecycleError::InvalidManifest(format!(
                    "release directory {} already exists and does not verify: {error}",
                    final_dir.display()
                ))
            })?;
            fs::remove_dir_all(&staging).map_err(|error| {
                io_error(
                    format!("removing redundant staging {}", staging.display()),
                    error,
                )
            })?;
        } else {
            fs::rename(&staging, &final_dir).map_err(|error| {
                io_error(
                    format!("installing release at {}", final_dir.display()),
                    error,
                )
            })?;
        }
        self.inject(options, FaultPoint::AfterReleaseRename)?;
        Ok(())
    }

    /// Commit: clear the transaction marker, record the new packaged version
    /// in the identity, and remove the recovery journal.
    fn finalize_commit(
        &self,
        identity: &InstallIdentity,
        active: &ActiveState,
        reference: &ReleaseRef,
    ) -> Result<(), LifecycleError> {
        let mut committed = active.clone();
        committed.current = reference.clone();
        committed.transaction_id = None;
        if committed.current.version != reference.version {
            committed.current = reference.clone();
        }
        committed.committed_at = now_millis();
        if let Some(previous) = &active.previous_good {
            committed.previous_good = Some(previous.clone());
        }
        self.write_active(&committed)?;
        let mut new_identity = identity.clone();
        new_identity.packaged_version = reference.version.clone();
        write_json_atomic(
            &install_dir(&self.root, IDENTITY_FILE),
            &new_identity,
            "updating packaged version in identity",
        )?;
        let _ = remove_file_if_exists(&install_dir(&self.root, JOURNAL_FILE))?;
        let _ = remove_file_if_exists(&install_dir(&self.root, PREVIOUS_ACTIVE_FILE))?;
        Ok(())
    }

    /// Live failure after the pointer moved: roll back once, or leave the
    /// journal as failed so the next start/recovery can retry read-only.
    fn fail_and_rollback(
        &self,
        journal: &Journal,
        identity: &InstallIdentity,
        active: &ActiveState,
        reason: &str,
    ) -> Result<ApplyOutcome, LifecycleError> {
        let mut rolling = journal.clone();
        rolling.phase = JournalPhase::RollingBack;
        rolling.error_code = Some("health.failed".into());
        let _ = self.write_journal(&rolling);
        match self.rollback_locked(&rolling) {
            Ok(outcome) => {
                let _ = self.write_last_recovery(&outcome);
                Err(LifecycleError::HealthFailed(reason.to_string()))
            }
            Err(error) => {
                let mut failed = rolling;
                failed.phase = JournalPhase::Failed;
                failed.error_code = Some("recovery.failed".into());
                let _ = self.write_journal(&failed);
                let _ = identity;
                let _ = active;
                Err(LifecycleError::RecoveryFailed(format!(
                    "{reason}; rollback failed: {error}"
                )))
            }
        }
    }

    /// Public recovery entry point (used by the stable launcher and by setup).
    pub fn recover(&self) -> Result<RecoveryOutcome, LifecycleError> {
        let _lock = MaintenanceLock::acquire(&self.state_dir())?;
        ensure_layout(&self.root)?;
        let outcome = self.recover_locked()?;
        if outcome.action != RecoveryAction::NoPending {
            self.write_last_recovery(&outcome)?;
        }
        Ok(outcome)
    }

    fn recover_locked(&self) -> Result<RecoveryOutcome, LifecycleError> {
        let Some(journal) = self.read_journal()? else {
            return Ok(RecoveryOutcome {
                action: RecoveryAction::NoPending,
                transaction_id: None,
                current_release: self.read_active()?.map(|active| active.current.release_id),
                message: "no unfinished transaction".into(),
            });
        };
        match journal.phase {
            JournalPhase::Committed => self.finalize_recovered_commit(&journal),
            _ => self.rollback_locked(&journal),
        }
    }

    fn finalize_recovered_commit(
        &self,
        journal: &Journal,
    ) -> Result<RecoveryOutcome, LifecycleError> {
        let active = self.read_active()?.ok_or_else(|| {
            LifecycleError::RecoveryFailed(
                "a committed journal exists but the active pointer is missing".into(),
            )
        })?;
        if active.install_id != journal.install_id {
            return Err(LifecycleError::RecoveryFailed(
                "committed journal belongs to another installation".into(),
            ));
        }
        if active.current.release_id != journal.to.release_id {
            return Err(LifecycleError::RecoveryFailed(format!(
                "committed journal points to {} but active pointer is {}",
                journal.to.release_id, active.current.release_id
            )));
        }
        self.verify_release(&journal.to)?;
        let identity = self
            .read_identity()?
            .ok_or_else(|| LifecycleError::InvalidIdentity("missing identity".into()))?;
        self.finalize_commit(&identity, &active, &journal.to)?;
        Ok(RecoveryOutcome {
            action: RecoveryAction::FinalizedCommitted,
            transaction_id: Some(journal.transaction_id.clone()),
            current_release: Some(journal.to.release_id.clone()),
            message: "unfinished commit finalized; new release stayed active".into(),
        })
    }

    fn rollback_locked(&self, journal: &Journal) -> Result<RecoveryOutcome, LifecycleError> {
        let (action, message) = match &journal.from {
            None => {
                // Fresh install aborted before commit: leave no installed product.
                if let Some(active) = self.read_active()? {
                    if active.current.release_id == journal.to.release_id {
                        let _ = remove_file_if_exists(&install_dir(&self.root, ACTIVE_FILE))?;
                    } else {
                        return Err(LifecycleError::RecoveryFailed(
                            "fresh-install rollback found an unexpected active release".into(),
                        ));
                    }
                }
                if let Some(identity) = self.read_identity()? {
                    if identity.packaged_version == journal.to.version {
                        let _ = remove_file_if_exists(&install_dir(&self.root, IDENTITY_FILE))?;
                    }
                }
                self.discard_candidate(journal)?;
                (
                    RecoveryAction::DiscardedUncommitted,
                    "uncommitted fresh install discarded; nothing is installed".to_string(),
                )
            }
            Some(from) => {
                if from.release_id == journal.to.release_id {
                    self.rollback_repair(journal, from)?;
                } else {
                    self.rollback_upgrade(journal, from)?;
                }
                (
                    RecoveryAction::RolledBack,
                    format!("restored previous verified release {}", from.release_id),
                )
            }
        };
        let _ = remove_file_if_exists(&install_dir(&self.root, PREVIOUS_ACTIVE_FILE))?;
        let _ = remove_file_if_exists(&install_dir(&self.root, JOURNAL_FILE))?;
        Ok(RecoveryOutcome {
            action,
            transaction_id: Some(journal.transaction_id.clone()),
            current_release: self.read_active()?.map(|active| active.current.release_id),
            message,
        })
    }

    fn rollback_upgrade(&self, journal: &Journal, from: &ReleaseRef) -> Result<(), LifecycleError> {
        self.verify_release(from).map_err(|error| {
            LifecycleError::RecoveryFailed(format!(
                "previous release {} cannot be verified: {error}",
                from.release_id
            ))
        })?;
        let snapshot_path = install_dir(&self.root, PREVIOUS_ACTIVE_FILE);
        let snapshot: Option<ActiveState> = read_json(&snapshot_path)?;
        let current = self.read_active()?;
        match (current, snapshot) {
            (Some(current), _) if current.current == *from => {
                let mut cleaned = current;
                if cleaned.transaction_id.is_some() {
                    cleaned.transaction_id = None;
                    self.write_active(&cleaned)?;
                }
            }
            (_, Some(snapshot))
                if snapshot.current == *from && snapshot.install_id == journal.install_id =>
            {
                let mut restored = snapshot;
                restored.transaction_id = None;
                self.write_active(&restored)?;
            }
            _ => {
                return Err(LifecycleError::RecoveryFailed(
                    "previous active pointer snapshot is missing; refusing to guess".into(),
                ));
            }
        }
        self.discard_candidate(journal)?;
        Ok(())
    }

    fn rollback_repair(&self, journal: &Journal, from: &ReleaseRef) -> Result<(), LifecycleError> {
        let final_dir = self.release_dir(from);
        let backup = self
            .staging_root()
            .join(format!("{}-old", journal.transaction_id));
        let final_ok = self.verify_release(from).is_ok();
        if final_ok {
            // The replacement verified; since the pointer never changed, the
            // same release identity can stay.
            if backup.exists() {
                let kept = cleanup_owned_dir(&backup)?;
                if !kept.is_empty() {
                    return Err(LifecycleError::RecoveryFailed(format!(
                        "backup directory {} still holds unknown files: {}",
                        backup.display(),
                        kept.join(", ")
                    )));
                }
            }
        } else if backup.exists() {
            let backup_manifest = read_release_manifest(&backup).map_err(|error| {
                LifecycleError::RecoveryFailed(format!("backup manifest unreadable: {error}"))
            })?;
            verify_release_dir(&backup, &backup_manifest).map_err(|error| {
                LifecycleError::RecoveryFailed(format!("backup release unverifiable: {error}"))
            })?;
            if final_dir.exists() {
                let _ = cleanup_owned_dir(&final_dir)?;
                if final_dir.exists() {
                    return Err(LifecycleError::RecoveryFailed(format!(
                        "failed repair directory {} holds unknown files; refusing to overwrite",
                        final_dir.display()
                    )));
                }
            }
            fs::rename(&backup, &final_dir).map_err(|error| {
                io_error(
                    format!("restoring backup to {}", final_dir.display()),
                    error,
                )
            })?;
        } else {
            return Err(LifecycleError::RecoveryFailed(
                "repair rollback has neither a valid replacement nor a backup".into(),
            ));
        }
        if let Some(mut active) = self.read_active()? {
            if active.current != *from {
                return Err(LifecycleError::RecoveryFailed(
                    "repair rollback changed the active pointer unexpectedly".into(),
                ));
            }
            if active.transaction_id.is_some() {
                active.transaction_id = None;
                self.write_active(&active)?;
            }
        }
        Ok(())
    }

    /// Remove an uncommitted candidate release's own manifest files and its
    /// staging directory. Unknown files are retained.
    fn discard_candidate(&self, journal: &Journal) -> Result<(), LifecycleError> {
        let staging = self.staging_root().join(&journal.transaction_id);
        if staging.exists() {
            let _ = cleanup_owned_dir(&staging)?;
            let _ = fs::remove_dir(&staging);
        }
        let candidate = self.release_dir(&journal.to);
        let active = self.read_active()?;
        let is_active = active
            .as_ref()
            .map(|a| a.current == journal.to)
            .unwrap_or(false);
        if !is_active && candidate.exists() {
            let _ = cleanup_owned_dir(&candidate)?;
        }
        Ok(())
    }

    /// Resolve the verified entry point the stable launcher should start.
    pub fn resolve_active_entry(&self) -> Result<PathBuf, LifecycleError> {
        let _lock = MaintenanceLock::acquire(&self.state_dir())?;
        ensure_layout(&self.root)?;
        let outcome = self.recover_locked()?;
        if outcome.action != RecoveryAction::NoPending {
            self.write_last_recovery(&outcome)?;
        }
        let identity = self
            .read_identity()?
            .ok_or_else(|| LifecycleError::NotInstalled(self.root.clone()))?;
        let active = self
            .read_active()?
            .ok_or_else(|| LifecycleError::NotInstalled(self.root.clone()))?;
        if identity.install_id != active.install_id {
            return Err(LifecycleError::InvalidIdentity(
                "identity and active pointer disagree".into(),
            ));
        }
        self.verify_release(&active.current)?;
        let manifest = read_release_manifest(&self.release_dir(&active.current))?;
        let entry = join_under(&self.release_dir(&active.current), &manifest.entry)?;
        reject_reparse_chain(
            &self.release_dir(&active.current),
            Path::new(&manifest.entry),
        )?;
        if !entry.is_file() {
            return Err(LifecycleError::PayloadMismatch {
                path: manifest.entry.clone(),
                expected: "regular file".into(),
                actual: "missing".into(),
            });
        }
        Ok(entry)
    }

    /// Default uninstall: remove only manifest-owned program files. User data
    /// and unknown files are never touched.
    pub fn uninstall(&self) -> Result<UninstallReport, LifecycleError> {
        let _lock = MaintenanceLock::acquire(&self.state_dir())?;
        if self.state_dir().join("identity.json").exists()
            || self.state_dir().join("active.json").exists()
        {
            let recovered = self.recover_locked()?;
            if recovered.action != RecoveryAction::NoPending {
                let _ = self.write_last_recovery(&recovered);
            }
        }
        if let Some(journal) = self.read_journal()? {
            return Err(LifecycleError::UninstallRefused(format!(
                "unfinished transaction {} could not be recovered (phase {:?})",
                journal.transaction_id, journal.phase
            )));
        }
        let identity = self.read_identity()?;
        let active = self.read_active()?;
        if identity.is_none() {
            return Err(LifecycleError::NotInstalled(self.root.clone()));
        }
        if let (Some(identity), Some(active)) = (&identity, &active) {
            if identity.install_id != active.install_id {
                return Err(LifecycleError::UninstallRefused(
                    "identity and active pointer disagree".into(),
                ));
            }
        }

        for parent in [self.releases_dir(), self.staging_root()] {
            if !parent.exists() {
                continue;
            }
            for item in fs::read_dir(&parent).map_err(|e| io_error("checking release roots", e))? {
                let item = item.map_err(|e| io_error("checking release entry", e))?;
                reject_reparse_chain(&parent, Path::new(&item.file_name()))?;
            }
        }
        // Disable the launcher first so a partially removed tree is never
        // resolved as runnable.
        let _ = remove_file_if_exists(&install_dir(&self.root, ACTIVE_FILE))?;

        let mut report = UninstallReport {
            removed_files: 0,
            removed_releases: Vec::new(),
            kept_unknown: Vec::new(),
            data_untouched: true,
        };
        let releases = self.releases_dir();
        if releases.is_dir() {
            let mut entries: Vec<PathBuf> = fs::read_dir(&releases)
                .map_err(|error| io_error(format!("reading {}", releases.display()), error))?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            entries.sort();
            for entry in entries {
                let name = entry
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                if name == ".staging" {
                    continue;
                }
                if !entry.is_dir() {
                    report.kept_unknown.push(entry.display().to_string());
                    continue;
                }
                match cleanup_owned_dir(&entry) {
                    Ok(kept) if kept.is_empty() => report.removed_releases.push(name),
                    Ok(kept) => report.kept_unknown.extend(kept),
                    Err(error) => {
                        report
                            .kept_unknown
                            .push(format!("{}: {error}", entry.display()));
                    }
                }
            }
        }
        // Own staging directories are cleaned the same way as releases.
        let staging_root = self.staging_root();
        if staging_root.is_dir() {
            let mut entries: Vec<PathBuf> = fs::read_dir(&staging_root)
                .map_err(|error| io_error(format!("reading {}", staging_root.display()), error))?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            entries.sort();
            for entry in entries {
                if entry.is_dir() {
                    match cleanup_owned_dir(&entry) {
                        Ok(kept) => report.kept_unknown.extend(kept),
                        Err(error) => report
                            .kept_unknown
                            .push(format!("{}: {error}", entry.display())),
                    }
                } else {
                    report.kept_unknown.push(entry.display().to_string());
                }
            }
        }
        for relative in [PREVIOUS_ACTIVE_FILE, LAST_RECOVERY_FILE] {
            let _ = remove_file_if_exists(&install_dir(&self.root, relative))?;
        }
        // Identity goes last, so an interrupted uninstall can be retried.
        let _ = remove_file_if_exists(&install_dir(&self.root, IDENTITY_FILE))?;
        report.removed_files = report.removed_releases.len();
        Ok(report)
    }
}

// ---------------------------------------------------------------------------
// Package helpers
// ---------------------------------------------------------------------------

pub(crate) fn sha256_file(path: &Path) -> Result<String, LifecycleError> {
    let mut file = fs::File::open(path)
        .map_err(|error| io_error(format!("opening {}", path.display()), error))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| io_error(format!("reading {}", path.display()), error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn walk_files(base: &Path) -> Result<Vec<(String, PathBuf)>, LifecycleError> {
    fn walk(
        base: &Path,
        directory: &Path,
        output: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), LifecycleError> {
        let mut entries: Vec<_> = fs::read_dir(directory)
            .map_err(|error| io_error(format!("reading {}", directory.display()), error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| io_error(format!("reading {}", directory.display()), error))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| io_error(format!("checking {}", path.display()), error))?;
            if crate::pathguard::is_reparse(&metadata) {
                return Err(LifecycleError::UnsafePath(format!(
                    "{} is a symlink/junction/reparse point",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                walk(base, &path, output)?;
            } else if metadata.is_file() {
                let relative = path
                    .strip_prefix(base)
                    .map_err(|_| {
                        LifecycleError::UnsafePath(format!(
                            "{} is outside {}",
                            path.display(),
                            base.display()
                        ))
                    })?
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("/");
                validate_relative_path(&relative)?;
                output.push((relative, path));
            } else {
                return Err(LifecycleError::UnsafePath(format!(
                    "{} is not a regular file or directory",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    walk(base, base, &mut files)?;
    Ok(files)
}

pub fn read_release_manifest(dir: &Path) -> Result<ReleaseManifest, LifecycleError> {
    let path = dir.join(RELEASE_MANIFEST_FILE);
    let manifest: ReleaseManifest = read_json(&path)?
        .ok_or_else(|| LifecycleError::InvalidManifest(format!("{} is missing", path.display())))?;
    manifest.validate()?;
    Ok(manifest)
}

pub fn verify_release_dir(dir: &Path, manifest: &ReleaseManifest) -> Result<(), LifecycleError> {
    manifest.validate()?;
    for file in &manifest.files {
        reject_reparse_chain(dir, Path::new(&file.path))?;
        let path = join_under(dir, &file.path)?;
        let metadata = fs::symlink_metadata(&path).map_err(|error| LifecycleError::Io {
            context: format!("checking payload {}", file.path),
            source: error,
        })?;
        if !metadata.is_file() {
            return Err(LifecycleError::PayloadMismatch {
                path: file.path.clone(),
                expected: "regular file".into(),
                actual: "not a regular file".into(),
            });
        }
        if metadata.len() != file.bytes {
            return Err(LifecycleError::PayloadMismatch {
                path: file.path.clone(),
                expected: format!("{} bytes", file.bytes),
                actual: format!("{} bytes", metadata.len()),
            });
        }
        let actual = sha256_file(&path)?;
        if actual != file.sha256 {
            return Err(LifecycleError::PayloadMismatch {
                path: file.path.clone(),
                expected: file.sha256.clone(),
                actual,
            });
        }
    }
    reject_reparse_chain(dir, Path::new(RELEASE_MANIFEST_FILE))?;
    let stored = read_release_manifest(dir)?;
    if stored != *manifest {
        return Err(LifecycleError::InvalidManifest(format!(
            "{} does not match the verified manifest",
            dir.join(RELEASE_MANIFEST_FILE).display()
        )));
    }
    Ok(())
}

fn read_package(package_dir: &Path) -> Result<ReleasePackage, LifecycleError> {
    let directory = fs::canonicalize(package_dir)
        .map_err(|error| io_error(format!("opening package {}", package_dir.display()), error))?;
    if !directory.is_dir() {
        return Err(LifecycleError::InvalidManifest(format!(
            "{} is not a directory",
            directory.display()
        )));
    }
    let manifest = read_release_manifest(&directory)?;
    verify_release_dir(&directory, &manifest)?;

    let listed: std::collections::HashSet<String> = manifest
        .files
        .iter()
        .map(|file| file.path.to_ascii_lowercase())
        .collect();
    for (relative, _) in walk_files(&directory)? {
        if relative.eq_ignore_ascii_case(RELEASE_MANIFEST_FILE) {
            continue;
        }
        if !listed.contains(&relative.to_ascii_lowercase()) {
            return Err(LifecycleError::InvalidManifest(format!(
                "package contains unlisted payload file {relative:?}"
            )));
        }
    }
    Ok(ReleasePackage {
        directory,
        manifest,
    })
}

fn copy_package_into(package: &ReleasePackage, destination: &Path) -> Result<(), LifecycleError> {
    if destination.exists() {
        return Err(LifecycleError::UnsafePath(format!(
            "staging destination {} already exists",
            destination.display()
        )));
    }
    fs::create_dir_all(destination)
        .map_err(|error| io_error(format!("creating staging {}", destination.display()), error))?;
    for file in &package.manifest.files {
        let source = join_under(&package.directory, &file.path)?;
        let target = join_under(destination, &file.path)?;
        reject_reparse_chain(destination, Path::new(&file.path))?;
        copy_file_durable(&source, &target)?;
        let metadata = fs::metadata(&target)
            .map_err(|error| io_error(format!("checking {}", target.display()), error))?;
        let actual_hash = sha256_file(&target)?;
        if metadata.len() != file.bytes || actual_hash != file.sha256 {
            return Err(LifecycleError::PayloadMismatch {
                path: file.path.clone(),
                expected: format!("{} bytes / {}", file.bytes, file.sha256),
                actual: format!("{} bytes / {}", metadata.len(), actual_hash),
            });
        }
    }
    write_bytes_atomic(
        &destination.join(RELEASE_MANIFEST_FILE),
        &serde_json::to_vec_pretty(&package.manifest).map_err(|error| LifecycleError::Json {
            path: destination.display().to_string(),
            message: error.to_string(),
        })?,
        "writing staged manifest",
    )?;
    verify_release_dir(destination, &package.manifest)?;
    Ok(())
}

fn build_package(
    source_dir: &Path,
    out_dir: &Path,
    version: &str,
    channel: &str,
    entry: &str,
) -> Result<ReleaseManifest, LifecycleError> {
    let source = fs::canonicalize(source_dir)
        .map_err(|error| io_error(format!("opening source {}", source_dir.display()), error))?;
    if !source.is_dir() {
        return Err(LifecycleError::UnsafePath(format!(
            "{} is not a directory",
            source.display()
        )));
    }
    if out_dir.exists() {
        let empty = fs::read_dir(out_dir)
            .map_err(|error| io_error(format!("reading {}", out_dir.display()), error))?
            .next()
            .is_none();
        if !empty {
            return Err(LifecycleError::UnsafePath(format!(
                "package output {} is not empty",
                out_dir.display()
            )));
        }
    }
    fs::create_dir_all(out_dir)
        .map_err(|error| io_error(format!("creating {}", out_dir.display()), error))?;

    let mut files = Vec::new();
    for (relative, path) in walk_files(&source)? {
        if relative.eq_ignore_ascii_case(RELEASE_MANIFEST_FILE) {
            return Err(LifecycleError::UnsafePath(format!(
                "source contains {RELEASE_MANIFEST_FILE}, which is reserved for the generated manifest"
            )));
        }
        let target = join_under(out_dir, &relative)?;
        copy_file_durable(&path, &target)?;
        let metadata = fs::metadata(&target)
            .map_err(|error| io_error(format!("checking {}", target.display()), error))?;
        files.push(ReleaseFile {
            path: relative,
            bytes: metadata.len(),
            sha256: sha256_file(&target)?,
            owner: PRODUCT.to_string(),
            class: "immutable".to_string(),
        });
    }
    let entry_relative = entry.replace('\\', "/");
    let manifest = ReleaseManifest {
        schema: SCHEMA,
        product: PRODUCT.to_string(),
        channel: channel.to_string(),
        version: version.to_string(),
        arch: current_arch().to_string(),
        entry: entry_relative.clone(),
        files,
    };
    manifest.validate()?;
    if !manifest
        .files
        .iter()
        .any(|file| file.path.eq_ignore_ascii_case(&entry_relative))
    {
        return Err(LifecycleError::InvalidManifest(format!(
            "entrypoint {entry_relative:?} is not in the staged source"
        )));
    }
    write_json_atomic(
        &out_dir.join(RELEASE_MANIFEST_FILE),
        &manifest,
        "writing package manifest",
    )?;
    Ok(manifest)
}

fn health_check(root: &Path, manifest: &ReleaseManifest, fail: bool) -> Result<(), String> {
    let dir = root.join(RELEASES_DIR).join(manifest.release_id());
    if let Err(error) = verify_release_dir(&dir, manifest) {
        return Err(format!("release verification failed: {error}"));
    }
    let entry = join_under(&dir, &manifest.entry).map_err(|error| error.to_string())?;
    if !entry.is_file() {
        return Err(format!(
            "entrypoint {} is missing after switch",
            entry.display()
        ));
    }
    if fail {
        return Err("simulated health-check failure (test option)".into());
    }
    Ok(())
}

/// Delete only files listed in the directory's own verified manifest whose
/// current bytes still match the manifest. Remove empty directories; keep
/// unknown or modified files and report them.
fn cleanup_owned_dir(dir: &Path) -> Result<Vec<String>, LifecycleError> {
    let mut kept = Vec::new();
    let manifest = match read_release_manifest(dir) {
        Ok(manifest) => manifest,
        Err(_) => {
            // Not a recognised owned release directory; never recurse.
            for entry in fs::read_dir(dir)
                .map_err(|error| io_error(format!("reading {}", dir.display()), error))?
            {
                let entry =
                    entry.map_err(|error| io_error(format!("reading {}", dir.display()), error))?;
                kept.push(entry.path().display().to_string());
            }
            return Ok(kept);
        }
    };
    for file in &manifest.files {
        let path = match join_under(dir, &file.path) {
            Ok(path) => path,
            Err(_) => {
                kept.push(format!("{} (unsafe path)", file.path));
                continue;
            }
        };
        if reject_reparse_chain(dir, Path::new(&file.path)).is_err() {
            kept.push(path.display().to_string());
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    kept.push(path.display().to_string());
                    continue;
                }
                let matches = metadata.len() == file.bytes
                    && sha256_file(&path)
                        .map(|hash| hash == file.sha256)
                        .unwrap_or(false);
                if matches {
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            kept.push(format!("{} ({error})", path.display()));
                        }
                    }
                } else {
                    kept.push(path.display().to_string());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => kept.push(format!("{} ({error})", path.display())),
        }
    }
    // Remove empty subdirectories bottom-up, then collect every file that is
    // not a manifest-owned file we just removed. Unknown files are retained
    // and reported; they are never recursed over or deleted.
    remove_empty_subdirectories(dir);
    if !dir.exists() {
        return Ok(kept);
    }
    collect_remaining_files(dir, &mut kept);
    let manifest_path = dir.join(RELEASE_MANIFEST_FILE);
    if kept.is_empty() {
        let _ = remove_file_if_exists(&manifest_path)?;
        let _ = fs::remove_dir(dir);
    } else {
        kept.retain(|path| path != &manifest_path.display().to_string());
    }
    Ok(kept)
}

fn collect_remaining_files(dir: &Path, kept: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .map(|name| name == RELEASE_MANIFEST_FILE)
            .unwrap_or(false)
            && path.parent() == Some(dir)
        {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if crate::pathguard::is_reparse(&metadata) {
                    kept.push(path.display().to_string());
                } else if metadata.is_dir() {
                    collect_remaining_files(&path, kept);
                } else {
                    kept.push(path.display().to_string());
                }
            }
            Err(_) => kept.push(path.display().to_string()),
        }
    }
}

fn remove_empty_subdirectories(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_empty_subdirectories(&path);
            let _ = fs::remove_dir(&path);
        }
    }
}

/// True when `candidate` would be contained by `root` after canonicalisation.
pub fn ensure_inside(root: &Path, candidate: &Path) -> Result<(), LifecycleError> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let candidate = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    if is_inside(&root, &candidate) {
        Ok(())
    } else {
        Err(LifecycleError::UnsafePath(format!(
            "{} is outside {}",
            candidate.display(),
            root.display()
        )))
    }
}
