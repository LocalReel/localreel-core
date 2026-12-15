//! Read-only classification of an existing LocalReel installation.
//!
//! The Windows collector (a read-only PowerShell script run in an isolated VM)
//! gathers registry entries, install directories, services, running processes
//! and data roots into [`LegacyInventory`]. This module turns that inventory
//! into one explicit flow decision. It never edits the machine, never trusts a
//! path by name alone and never treats an old MSI as the new desktop identity.

use serde::{Deserialize, Serialize};

use crate::model::InstallIdentity;

/// UpgradeCode of the historical single `LocalReel` MSI family.
pub const LEGACY_UPGRADE_CODE: &str = "58a5c330-4bbb-475f-b6d2-58c0699b7551";
/// UpgradeCode of the historical `LocalReel Desktop` MSI family.
pub const LEGACY_DESKTOP_UPGRADE_CODE: &str = "8f1c5b52-6c3e-4a0d-9a64-0c7b6d2e9f31";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyInventory {
    /// Identity of a new-contract installation at the chosen root, when present.
    pub new_identity: Option<InstallIdentity>,
    pub uninstall_entries: Vec<UninstallEntry>,
    pub install_dirs: Vec<InstallDirProbe>,
    pub data_roots: Vec<DataRootProbe>,
    pub services: Vec<ServiceProbe>,
    pub running_processes: Vec<String>,
    pub markers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UninstallEntry {
    pub product_name: String,
    pub product_version: String,
    pub product_code: String,
    pub upgrade_code: String,
    /// `user` or `machine`.
    pub scope: String,
    pub uninstall_string: String,
    pub install_location: String,
    pub display_icon: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstallDirProbe {
    pub path: String,
    pub exists: bool,
    pub is_reparse: bool,
    /// Relative files found under the directory (a bounded sample is enough).
    pub files: Vec<String>,
    /// The collector matched the installed product code/owner to this directory.
    pub owner_verified: bool,
    /// The old self-made setup has a known, verified uninstall implementation.
    pub self_setup_verified: bool,
}

impl InstallDirProbe {
    pub fn normalized_path(&self) -> String {
        normalize_path(&self.path)
    }

    pub fn has_desktop_component(&self) -> bool {
        self.files.iter().any(|file| {
            let lower = file.replace('\\', "/").to_ascii_lowercase();
            lower == "desktop/localreel.exe" || lower == "localreel-desktop.exe"
        })
    }

    pub fn has_server_component(&self) -> bool {
        self.files.iter().any(|file| {
            file.replace('\\', "/")
                .eq_ignore_ascii_case("localreel.exe")
        })
    }

    pub fn has_self_setup(&self) -> bool {
        self.files.iter().any(|file| {
            file.replace('\\', "/")
                .eq_ignore_ascii_case("localreel-setup.exe")
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DataRootProbe {
    pub path: String,
    pub exists: bool,
    pub is_reparse: bool,
    pub database_present: bool,
    pub database_bytes: u64,
    /// Existing profile/library identifiers found; never credentials.
    pub profiles: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceProbe {
    pub name: String,
    pub display_name: String,
    pub binary_path: String,
    pub running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyDiscovery {
    NoInstall,
    NewInstall,
    LegacySingleMsiDesktop,
    LegacyDesktopMsi,
    LegacySelfSetup,
    ServiceOnly,
    DataOnly,
    UnknownResidual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyDecision {
    pub discovery: LegacyDiscovery,
    /// The design flow this inventory must enter: I01, I05, M01, M04, M06, R04.
    pub required_flow: String,
    /// Only verified, compatible legacy installs may migrate automatically.
    pub can_auto_migrate: bool,
    pub detected_version: Option<String>,
    pub install_dir: Option<String>,
    pub data_roots: Vec<String>,
    pub backup_required: bool,
    pub stop_running_required: bool,
    pub preserve: Vec<String>,
    pub reasons: Vec<String>,
}

fn normalize_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn decision(
    discovery: LegacyDiscovery,
    flow: &str,
    can_auto: bool,
    reasons: Vec<String>,
) -> LegacyDecision {
    LegacyDecision {
        discovery,
        required_flow: flow.to_string(),
        can_auto_migrate: can_auto,
        detected_version: None,
        install_dir: None,
        data_roots: Vec::new(),
        backup_required: can_auto,
        stop_running_required: false,
        preserve: Vec::new(),
        reasons,
    }
}

/// Classify what is installed for the current user.
///
/// The function is pure: all observations arrive in `inventory`. Unknown or
/// contradictory observations always downgrade to a manual/diagnostic flow
/// rather than guessing at ownership.
pub fn classify_legacy(inventory: &LegacyInventory) -> LegacyDecision {
    let preserve = vec![
        "settings".to_string(),
        "layout".to_string(),
        "library_index".to_string(),
        "users".to_string(),
        "progress".to_string(),
        "favorites".to_string(),
        "history".to_string(),
        "authorized_extensions".to_string(),
    ];
    let data_roots: Vec<String> = inventory
        .data_roots
        .iter()
        .filter(|root| root.exists && root.database_present)
        .map(|root| root.path.clone())
        .collect();
    let running = !inventory.running_processes.is_empty();

    if let Some(identity) = &inventory.new_identity {
        let mut d = decision(
            LegacyDiscovery::NewInstall,
            "I05",
            false,
            vec!["identity.new_installed".into()],
        );
        d.preserve = preserve;
        d.detected_version = Some(identity.packaged_version.clone());
        d.install_dir = Some(identity.install_root.clone());
        d.data_roots = data_roots;
        d.stop_running_required = running;
        return d;
    }

    let entries: Vec<&UninstallEntry> = inventory
        .uninstall_entries
        .iter()
        .filter(|entry| {
            let name = entry.product_name.to_ascii_lowercase();
            let code = entry.upgrade_code.to_ascii_lowercase();
            let product_code = entry.product_code.to_ascii_lowercase();
            name.contains("localreel")
                || code == LEGACY_UPGRADE_CODE
                || code == LEGACY_DESKTOP_UPGRADE_CODE
                || product_code.contains("localreel")
        })
        .collect();

    let find_probe = |entry: &UninstallEntry| -> Option<&InstallDirProbe> {
        let wanted = normalize_path(&entry.install_location);
        if wanted.is_empty() {
            return None;
        }
        inventory
            .install_dirs
            .iter()
            .find(|probe| probe.normalized_path() == wanted)
    };

    let machine_wide = entries.iter().any(|entry| {
        entry.scope.eq_ignore_ascii_case("machine")
            || entry
                .install_location
                .to_ascii_lowercase()
                .contains("program files")
    });

    if machine_wide {
        let mut d = decision(
            LegacyDiscovery::UnknownResidual,
            "M06",
            false,
            vec!["legacy.machine_wide_or_cross_user".into()],
        );
        d.data_roots = data_roots;
        d.stop_running_required = running;
        d.preserve = preserve;
        return d;
    }

    // A new-contract identity is not present, so any matching entries are
    // historical MSI/self-setup registrations.
    if entries.len() > 1 {
        let distinct_codes = {
            let mut codes: Vec<String> = entries
                .iter()
                .map(|entry| entry.product_code.to_ascii_lowercase())
                .filter(|code| !code.is_empty())
                .collect();
            codes.sort();
            codes.dedup();
            codes.len()
        };
        if distinct_codes > 1
            || entries
                .iter()
                .any(|entry| entry.product_code.trim().is_empty())
        {
            let mut d = decision(
                LegacyDiscovery::UnknownResidual,
                "M06",
                false,
                vec!["legacy.duplicate_or_inconsistent_registration".into()],
            );
            d.data_roots = data_roots;
            d.stop_running_required = running;
            d.preserve = preserve;
            return d;
        }
    }

    if let Some(entry) = entries.first() {
        let upgrade = entry.upgrade_code.to_ascii_lowercase();
        let name = entry.product_name.to_ascii_lowercase();
        let Some(probe) = find_probe(entry) else {
            let mut d = decision(
                LegacyDiscovery::UnknownResidual,
                "M06",
                false,
                vec!["legacy.install_path_mismatch_or_missing".into()],
            );
            d.data_roots = data_roots;
            d.detected_version = Some(entry.product_version.clone());
            d.install_dir = Some(entry.install_location.clone());
            d.stop_running_required = running;
            d.preserve = preserve;
            return d;
        };
        if !probe.exists || probe.is_reparse || !probe.owner_verified {
            let mut d = decision(
                LegacyDiscovery::UnknownResidual,
                "M06",
                false,
                vec!["legacy.owner_not_verified_or_reparse".into()],
            );
            d.data_roots = data_roots;
            d.detected_version = Some(entry.product_version.clone());
            d.install_dir = Some(probe.path.clone());
            d.stop_running_required = running;
            d.preserve = preserve;
            return d;
        }

        let desktop_family = upgrade == LEGACY_DESKTOP_UPGRADE_CODE || name == "localreel desktop";
        if desktop_family {
            if !probe.has_desktop_component() {
                let mut d = decision(
                    LegacyDiscovery::UnknownResidual,
                    "M06",
                    false,
                    vec!["legacy.desktop_entry_missing_or_incomplete".into()],
                );
                d.data_roots = data_roots;
                d.detected_version = Some(entry.product_version.clone());
                d.install_dir = Some(probe.path.clone());
                d.stop_running_required = running;
                d.preserve = preserve;
                return d;
            }
            let mut d = decision(
                LegacyDiscovery::LegacyDesktopMsi,
                "M01",
                true,
                vec!["legacy.desktop_msi_verified".into()],
            );
            d.detected_version = Some(entry.product_version.clone());
            d.install_dir = Some(probe.path.clone());
            d.data_roots = data_roots;
            d.stop_running_required = running;
            d.preserve = preserve;
            return d;
        }

        if !probe.has_desktop_component() {
            let mut d = decision(
                LegacyDiscovery::ServiceOnly,
                "M04",
                false,
                vec!["legacy.server_only_or_service_msi".into()],
            );
            d.detected_version = Some(entry.product_version.clone());
            d.install_dir = Some(probe.path.clone());
            d.data_roots = data_roots;
            d.stop_running_required = running;
            d.preserve = preserve;
            return d;
        }
        let mut d = decision(
            LegacyDiscovery::LegacySingleMsiDesktop,
            "M01",
            true,
            vec!["legacy.single_msi_desktop_verified".into()],
        );
        d.detected_version = Some(entry.product_version.clone());
        d.install_dir = Some(probe.path.clone());
        d.data_roots = data_roots;
        d.stop_running_required = running;
        d.preserve = preserve;
        return d;
    }

    // No MSI/uninstall entry matched. Check self-made setup directories.
    let self_setup_dirs: Vec<&InstallDirProbe> = inventory
        .install_dirs
        .iter()
        .filter(|probe| probe.exists && !probe.is_reparse && probe.has_self_setup())
        .collect();
    if !self_setup_dirs.is_empty() {
        let verified = self_setup_dirs.iter().all(|probe| {
            probe.owner_verified && probe.self_setup_verified && probe.has_desktop_component()
        });
        let mut d = decision(
            if verified {
                LegacyDiscovery::LegacySelfSetup
            } else {
                LegacyDiscovery::UnknownResidual
            },
            if verified { "M01" } else { "M06" },
            verified,
            vec![if verified {
                "legacy.self_setup_verified".into()
            } else {
                "legacy.self_setup_unverified".into()
            }],
        );
        d.install_dir = Some(self_setup_dirs[0].path.clone());
        d.data_roots = data_roots;
        d.stop_running_required = running;
        d.preserve = preserve;
        return d;
    }

    // Independent server/services or standalone ZIP deployments are never
    // taken over by the desktop install.
    let has_service = !inventory.services.is_empty()
        || inventory.markers.iter().any(|marker| {
            let lower = marker.to_ascii_lowercase();
            lower.contains("service")
                || lower.contains("server-zip")
                || lower.contains("self-managed")
        });
    if has_service {
        let mut d = decision(
            LegacyDiscovery::ServiceOnly,
            "M04",
            false,
            vec!["legacy.independent_server_or_zip".into()],
        );
        d.data_roots = data_roots;
        d.stop_running_required = running;
        d.preserve = preserve;
        return d;
    }

    if !data_roots.is_empty() {
        let mut d = decision(
            LegacyDiscovery::DataOnly,
            "R04",
            false,
            vec!["data.only_existing_library".into()],
        );
        d.data_roots = data_roots;
        d.stop_running_required = running;
        d.preserve = preserve;
        return d;
    }

    if !inventory.markers.is_empty() {
        let mut d = decision(
            LegacyDiscovery::UnknownResidual,
            "M06",
            false,
            vec!["legacy.unrecognised_markers".into()],
        );
        d.stop_running_required = running;
        d.preserve = preserve;
        return d;
    }

    let mut d = decision(
        LegacyDiscovery::NoInstall,
        "I01",
        false,
        vec!["install.none_and_no_legacy_data".into()],
    );
    d.preserve = preserve;
    d.stop_running_required = running;
    d
}
