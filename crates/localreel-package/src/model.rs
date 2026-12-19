//! Unified package schema (`localreel.package` format version 1).
//!
//! Unknown fields are rejected everywhere in the unified format so a typo can
//! never silently drop a permission or a dependency. Legacy `.lrplug`
//! (`localreel.plugin/v1`) and `.lrexp` (`localreel.experience/v1`) manifests
//! are read through read-only adapters in [`crate::inspect`] and keep their
//! old parsers' behavior.

use serde::{Deserialize, Serialize};

use crate::error::{PackageError, Result};

/// Root `format` value of the unified package.
pub const PACKAGE_FORMAT: &str = "localreel.package";
/// The only `format_version` accepted by this build.
pub const PACKAGE_FORMAT_VERSION: u32 = 1;
/// Root manifest path inside the archive.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Maximum size of the unified root manifest.
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Maximum package (zip) size in bytes.
pub const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum total uncompressed bytes in the package.
pub const MAX_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum number of archive entries.
pub const MAX_PACKAGE_ENTRIES: usize = 4096;
/// Maximum number of files listed in one manifest.
pub const MAX_FILES: usize = 4096;
/// Maximum number of arguments for a process entry.
pub const MAX_ENTRY_ARGS: usize = 32;
/// Maximum icon file size (512 KiB).
pub const MAX_ICON_BYTES: u64 = 512 * 1024;
/// Maximum declarative document size (512 KiB).
pub const MAX_DOCUMENT_BYTES: u64 = 512 * 1024;
/// Host API version this permission/capability catalog is bound to.
pub const HOST_API_VERSION: &str = "1.0.0";

/// Permissions allowed for `process` components (v1 catalog §2.3).
///
/// `storage:read` and `network` are the legacy baseline; the rest are
/// host-brokered capabilities with a scope. New packages do not get
/// `storage:read` implicitly.
pub const PROCESS_PERMISSIONS: &[&str] = &[
    "storage:read",
    "network",
    "fs.read",
    "net.fetch",
    "secret.use",
    "schedule.request",
    "catalog.write",
    "blob.read",
    "blob.write",
];

/// Permissions allowed for `declarative` and `web` components (consent-only,
/// from `localreel.experience`).
pub const EXPERIENCE_PERMISSIONS: &[&str] = &[
    "history.record",
    "likes.write",
    "favorites.write",
    "progress.write",
    "notifications",
];

/// Names that can never be declared as a permission or service capability.
pub const FORBIDDEN_PERMISSIONS: &[&str] = &[
    "net.listen",
    "net.socket",
    "process.spawn",
    "host.database",
    "host.config",
    "host.filesystem",
    "plugin.install",
    "ui.inject",
    "audit.disable",
];

/// A localized text value. `en` is required, `zh` optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalizedText {
    /// English text.
    pub en: String,
    /// Optional Chinese text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zh: Option<String>,
}

/// One file entry in the manifest's complete file list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// Relative path inside the package, `/`-separated, safe.
    pub path: String,
    /// Exact byte length.
    pub bytes: u64,
    /// Lowercase hex SHA-256 of the file bytes.
    pub sha256: String,
}

/// Where a package runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    /// Sidecar process (legacy HTTP/stdio protocol): `entry.program`.
    Process,
    /// Declarative document interpreted by the host: `entry.path`.
    Declarative,
    /// Web component declaration and assets: `entry.path` (loading is out of
    /// scope for format v1).
    Web,
}

/// A host role a component targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Headless server.
    Server,
    /// Desktop host (Electron product).
    Desktop,
    /// Browser host.
    Web,
    /// Android host.
    Android,
    /// Reserved iOS role (no product host yet).
    Ios,
}

impl Role {
    /// Parse a role string (used by environments and legacy adapters).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "server" => Some(Self::Server),
            "desktop" => Some(Self::Desktop),
            "web" => Some(Self::Web),
            "android" => Some(Self::Android),
            "ios" => Some(Self::Ios),
            _ => None,
        }
    }

    /// Stable string form used in hints and diagnostics.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Android => "android",
            Self::Ios => "ios",
        }
    }
}

/// Inclusive range of host interface versions supported by a component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostApi {
    /// Minimum host API version (inclusive).
    pub min: String,
    /// Maximum host API version (inclusive).
    pub max: String,
}

/// The executable/document entry of a component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Program path inside the package (process runtime only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// Document/web asset path inside the package (declarative/web only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Arguments for the sidecar process (process runtime only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional interpreter command name (process runtime only; the old
    /// `runtime` field maps here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
    /// Transport for the sidecar process: `http` (default) or `stdio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

/// A capability a component provides at a version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedCapability {
    /// Capability name (for example `storage.provider`).
    pub capability: String,
    /// Provided version (semver subset).
    pub version: String,
}

/// A capability a component requires, with a version range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    /// Capability name.
    pub capability: String,
    /// Version range (semver subset, `*` allows any).
    pub range: String,
    /// Optional requirement: missing providers only degrade.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// Where providers may come from: `any` (default), `local` or `paired`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A permission a component asks for, with an optional scope object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permission {
    /// Permission name.
    pub name: String,
    /// Optional scope (opaque JSON validated by the owning subsystem).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<serde_json::Value>,
}

/// One component of a unified package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    /// Stable component id, unique inside the package.
    pub id: String,
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<LocalizedText>,
    /// Optional description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    /// Mutually exclusive variant group.
    pub group: String,
    /// Whether the group is required on every role the component declares.
    pub required: bool,
    /// Roles this component targets; non-empty, unique.
    pub roles: Vec<Role>,
    /// Runtime kind (explicit; never inferred from a suffix).
    pub runtime: RuntimeKind,
    /// Host API range (inclusive).
    pub host_api: HostApi,
    /// Allowed platforms (empty/absent means any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<String>>,
    /// Allowed architectures (empty/absent means any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Vec<String>>,
    /// Entry program/document path and transport.
    pub entry: Entry,
    /// Capabilities this component provides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provides: Vec<ProvidedCapability>,
    /// Capabilities this component requires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,
    /// Permissions this component asks for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<Permission>,
    /// Optional component-level conflicts against other package ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<Conflict>,
    /// Optional icon path (must be in `files`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// A package-level conflict against another package id/range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conflict {
    /// Conflicting package id.
    pub id: String,
    /// Version range of the conflicting package.
    pub range: String,
}

/// The root unified manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Must equal [`PACKAGE_FORMAT`].
    pub format: String,
    /// Must equal [`PACKAGE_FORMAT_VERSION`].
    pub format_version: u32,
    /// Stable package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Publisher identity (required in unified packages; unsigned is reported
    /// separately, never trusted by declaration).
    pub publisher: String,
    /// Optional license identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Display name.
    pub name: LocalizedText,
    /// Optional description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    /// Complete file list (all archive files except `manifest.json`).
    pub files: Vec<FileEntry>,
    /// Non-empty component list.
    pub components: Vec<Component>,
    /// Optional package-level conflicts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<Conflict>,
}

impl Manifest {
    /// Parse and structurally validate a unified manifest from JSON bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(PackageError::new(
                "manifest_too_large",
                format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
            ));
        }
        let manifest: Manifest = serde_json::from_slice(bytes).map_err(|error| {
            let text = error.to_string();
            let code = if text.contains("unknown field") {
                "unknown_field"
            } else {
                "manifest_json"
            };
            PackageError::new(code, text)
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validate format, fields, IDs, paths, versions, ranges and consistency
    /// rules. File contents are checked by the archive inspector, not here.
    pub fn validate(&self) -> Result<()> {
        if self.format != PACKAGE_FORMAT {
            return Err(PackageError::new(
                "format_unsupported",
                format!(
                    "expected format {PACKAGE_FORMAT:?}, found {:?}",
                    self.format
                ),
            ));
        }
        if self.format_version != PACKAGE_FORMAT_VERSION {
            return Err(PackageError::new(
                "format_unsupported",
                format!(
                    "unsupported format_version {} (expected {PACKAGE_FORMAT_VERSION})",
                    self.format_version
                ),
            ));
        }
        valid_id("package", &self.id)?;
        if localreel_experience::semver::Version::parse(&self.version).is_none() {
            return Err(PackageError::new(
                "version_invalid",
                format!("package version {:?} is not a valid version", self.version),
            ));
        }
        let publisher = self.publisher.trim();
        if publisher.is_empty() || self.publisher.chars().count() > 80 {
            return Err(PackageError::new(
                "invalid_field",
                "publisher must be 1..=80 non-blank characters",
            ));
        }
        if self
            .publisher
            .chars()
            .any(|ch| ch.is_control() || (ch.is_whitespace() && ch != ' '))
        {
            return Err(PackageError::new(
                "invalid_field",
                "publisher contains control or non-space whitespace characters",
            ));
        }
        validate_text("name", &self.name, 80, true)?;
        if let Some(description) = &self.description {
            validate_text("description", description, 600, false)?;
        }
        if let Some(license) = &self.license {
            if license.trim().is_empty() || license.chars().count() > 64 {
                return Err(PackageError::new(
                    "invalid_field",
                    "license must be 1..=64 non-blank characters",
                ));
            }
        }
        if self.files.len() > MAX_FILES {
            return Err(PackageError::new(
                "limit_exceeded",
                format!("manifest lists more than {MAX_FILES} files"),
            ));
        }
        let mut seen_files = std::collections::BTreeSet::new();
        let mut file_index = std::collections::BTreeMap::new();
        for file in &self.files {
            if !safe_relative_path(&file.path) {
                return Err(PackageError::new(
                    "unsafe_path",
                    format!("file path {:?} is not a safe relative path", file.path),
                ));
            }
            if file.path == MANIFEST_FILE {
                return Err(PackageError::new(
                    "files_mismatch",
                    "manifest.json must not list itself in files",
                ));
            }
            if !seen_files.insert(file.path.as_str()) {
                return Err(PackageError::new(
                    "duplicate_entry",
                    format!("duplicate file path {:?}", file.path),
                ));
            }
            file_index.insert(file.path.as_str(), file);
            if !is_hex64(&file.sha256) {
                return Err(PackageError::new(
                    "invalid_field",
                    format!("file {:?} has a malformed sha256", file.path),
                ));
            }
        }
        if self.components.is_empty() {
            return Err(PackageError::new(
                "invalid_field",
                "a unified package must declare at least one component",
            ));
        }
        let mut seen_components = std::collections::BTreeSet::new();
        let mut group_required = std::collections::BTreeMap::<(&str, Role), bool>::new();
        for component in &self.components {
            if !seen_components.insert(component.id.as_str()) {
                return Err(PackageError::new(
                    "duplicate_component",
                    format!("duplicate component id {:?}", component.id),
                ));
            }
            valid_id("component", &component.id)?;
            valid_id("group", &component.group)?;
            if let Some(title) = &component.title {
                validate_text("component title", title, 80, false)?;
            }
            if let Some(description) = &component.description {
                validate_text("component description", description, 600, false)?;
            }
            if component.roles.is_empty() {
                return Err(PackageError::new(
                    "invalid_field",
                    format!("component {:?} declares no roles", component.id),
                ));
            }
            let mut roles = std::collections::BTreeSet::new();
            for role in &component.roles {
                if !roles.insert(*role) {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!("component {:?} repeats a role", component.id),
                    ));
                }
                let expected = component.required;
                if let Some(previous) =
                    group_required.insert((component.group.as_str(), *role), expected)
                {
                    if previous != expected {
                        return Err(PackageError::new(
                            "group_required_mismatch",
                            format!(
                                "components in group {:?} declare different required values for role {role:?}",
                                component.group
                            ),
                        ));
                    }
                }
            }
            let _ = &group_required;
            let api_min = localreel_experience::semver::Version::parse(&component.host_api.min)
                .ok_or_else(|| {
                    PackageError::new(
                        "version_invalid",
                        format!(
                            "component {:?} host_api.min is not a valid version",
                            component.id
                        ),
                    )
                })?;
            let api_max = localreel_experience::semver::Version::parse(&component.host_api.max)
                .ok_or_else(|| {
                    PackageError::new(
                        "version_invalid",
                        format!(
                            "component {:?} host_api.max is not a valid version",
                            component.id
                        ),
                    )
                })?;
            if api_min > api_max {
                return Err(PackageError::new(
                    "version_invalid",
                    format!("component {:?} has host_api.min > max", component.id),
                ));
            }
            validate_entry(component, &file_index)?;
            if let Some(platforms) = &component.platforms {
                if platforms.is_empty() {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!("component {:?} has an empty platforms list", component.id),
                    ));
                }
                for platform in platforms {
                    if !matches!(
                        platform.as_str(),
                        "windows" | "linux" | "macos" | "android" | "ios"
                    ) {
                        return Err(PackageError::new(
                            "invalid_field",
                            format!(
                                "component {:?} has unknown platform {platform:?}",
                                component.id
                            ),
                        ));
                    }
                }
            }
            if component.runtime == RuntimeKind::Declarative {
                if component
                    .roles
                    .iter()
                    .any(|role| !matches!(role, Role::Android | Role::Ios))
                {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "declarative component {:?} may only target android/ios roles",
                            component.id
                        ),
                    ));
                }
                if let Some(platforms) = &component.platforms {
                    let declared: std::collections::BTreeSet<&str> =
                        platforms.iter().map(String::as_str).collect();
                    let expected: std::collections::BTreeSet<&str> =
                        component.roles.iter().map(Role::as_str).collect();
                    if declared != expected {
                        return Err(PackageError::new(
                            "invalid_field",
                            format!(
                                "declarative component {:?} platforms must match its roles",
                                component.id
                            ),
                        ));
                    }
                }
            }
            if let Some(arch) = &component.arch {
                if arch.is_empty() {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!("component {:?} has an empty arch list", component.id),
                    ));
                }
                for arch in arch {
                    if !matches!(arch.as_str(), "x64" | "arm64" | "x86") {
                        return Err(PackageError::new(
                            "invalid_field",
                            format!("component {:?} has unknown arch {arch:?}", component.id),
                        ));
                    }
                }
            }
            let mut provided_names = std::collections::BTreeSet::new();
            for provided in &component.provides {
                if !valid_capability_name(&provided.capability) {
                    return Err(PackageError::new(
                        "capability_invalid",
                        format!(
                            "component {:?} has an invalid provided capability {:?}",
                            component.id, provided.capability
                        ),
                    ));
                }
                if !provided_names.insert(provided.capability.as_str()) {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} repeats provided capability {:?}",
                            component.id, provided.capability
                        ),
                    ));
                }
                if localreel_experience::semver::Version::parse(&provided.version).is_none() {
                    return Err(PackageError::new(
                        "version_invalid",
                        format!(
                            "component {:?} provides {:?} with an invalid version",
                            component.id, provided.capability
                        ),
                    ));
                }
            }
            let mut required_names = std::collections::BTreeSet::new();
            for requirement in &component.requires {
                if !valid_capability_name(&requirement.capability) {
                    return Err(PackageError::new(
                        "capability_invalid",
                        format!(
                            "component {:?} has an invalid required capability {:?}",
                            component.id, requirement.capability
                        ),
                    ));
                }
                if !required_names.insert(requirement.capability.as_str()) {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} repeats required capability {:?}",
                            component.id, requirement.capability
                        ),
                    ));
                }
                if localreel_experience::semver::Range::parse(&requirement.range).is_none() {
                    return Err(PackageError::new(
                        "range_invalid",
                        format!(
                            "component {:?} requires {:?} with an invalid range {:?}",
                            component.id, requirement.capability, requirement.range
                        ),
                    ));
                }
                if let Some(source) = &requirement.source {
                    if !matches!(source.as_str(), "any" | "local" | "paired") {
                        return Err(PackageError::new(
                            "invalid_field",
                            format!(
                                "component {:?} has unknown requirement source {source:?}",
                                component.id
                            ),
                        ));
                    }
                }
            }
            let mut names = std::collections::BTreeSet::new();
            for permission in &component.permissions {
                if permission.name.trim().is_empty() || permission.name.len() > 128 {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} has an invalid permission name",
                            component.id
                        ),
                    ));
                }
                if !names.insert(permission.name.as_str()) {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} repeats permission {:?}",
                            component.id, permission.name
                        ),
                    ));
                }
                validate_permission(component, permission)?;
            }
            for conflict in &component.conflicts {
                valid_id("conflict", &conflict.id)?;
                if conflict.id == self.id {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} must not declare a conflict with its own package",
                            component.id
                        ),
                    ));
                }
                if localreel_experience::semver::Range::parse(&conflict.range).is_none() {
                    return Err(PackageError::new(
                        "range_invalid",
                        format!(
                            "component {:?} conflict {:?} has an invalid range",
                            component.id, conflict.id
                        ),
                    ));
                }
            }
            if let Some(icon) = &component.icon {
                let Some(entry) = file_index.get(icon.as_str()) else {
                    return Err(PackageError::new(
                        "entry_not_in_files",
                        format!(
                            "component {:?} icon {:?} is not in files",
                            component.id, icon
                        ),
                    ));
                };
                if !safe_relative_path(icon) {
                    return Err(PackageError::new(
                        "unsafe_path",
                        format!("component {:?} icon path is not safe", component.id),
                    ));
                }
                let extension = icon.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                if !matches!(extension.as_str(), "svg" | "png" | "webp") {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} icon {:?} must be .svg, .png or .webp",
                            component.id, icon
                        ),
                    ));
                }
                if entry.bytes > MAX_ICON_BYTES {
                    return Err(PackageError::new(
                        "limit_exceeded",
                        format!(
                            "component {:?} icon {:?} exceeds {MAX_ICON_BYTES} bytes",
                            component.id, icon
                        ),
                    ));
                }
            }
        }
        let mut conflict_ids = std::collections::BTreeSet::new();
        for conflict in &self.conflicts {
            valid_id("conflict", &conflict.id)?;
            if conflict.id == self.id {
                return Err(PackageError::new(
                    "invalid_field",
                    "a package must not declare a conflict with itself",
                ));
            }
            if !conflict_ids.insert(conflict.id.as_str()) {
                return Err(PackageError::new(
                    "invalid_field",
                    format!("duplicate conflict target {:?}", conflict.id),
                ));
            }
            if localreel_experience::semver::Range::parse(&conflict.range).is_none() {
                return Err(PackageError::new(
                    "range_invalid",
                    format!("conflict {:?} has an invalid range", conflict.id),
                ));
            }
        }
        Ok(())
    }
}

fn validate_entry(
    component: &Component,
    files: &std::collections::BTreeMap<&str, &FileEntry>,
) -> Result<()> {
    match component.runtime {
        RuntimeKind::Process => {
            let Some(program) = &component.entry.program else {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} is a process but has no entry.program",
                        component.id
                    ),
                ));
            };
            if component.entry.path.is_some() {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} process entry must not use entry.path",
                        component.id
                    ),
                ));
            }
            if program.is_empty() || program.len() > 255 {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} entry.program must be 1..=255 characters",
                        component.id
                    ),
                ));
            }
            if !safe_relative_path(program) {
                return Err(PackageError::new(
                    "unsafe_path",
                    format!("component {:?} entry.program is not safe", component.id),
                ));
            }
            if !files.contains_key(program.as_str()) {
                return Err(PackageError::new(
                    "entry_not_in_files",
                    format!(
                        "component {:?} program {:?} is not in files",
                        component.id, program
                    ),
                ));
            }
            if component.entry.args.len() > MAX_ENTRY_ARGS {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} declares more than {MAX_ENTRY_ARGS} arguments",
                        component.id
                    ),
                ));
            }
            if component
                .entry
                .args
                .iter()
                .any(|argument| argument.contains('\0'))
            {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} has an argument containing NUL",
                        component.id
                    ),
                ));
            }
            if let Some(interpreter) = &component.entry.interpreter {
                if !valid_interpreter(interpreter) {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} has an invalid interpreter {interpreter:?}",
                            component.id
                        ),
                    ));
                }
            }
            if let Some(transport) = &component.entry.transport {
                if !matches!(transport.as_str(), "http" | "stdio") {
                    return Err(PackageError::new(
                        "invalid_field",
                        format!(
                            "component {:?} has unknown transport {transport:?}",
                            component.id
                        ),
                    ));
                }
            }
        }
        RuntimeKind::Declarative | RuntimeKind::Web => {
            let Some(path) = &component.entry.path else {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} must declare entry.path for its runtime",
                        component.id
                    ),
                ));
            };
            if component.entry.program.is_some()
                || !component.entry.args.is_empty()
                || component.entry.interpreter.is_some()
                || component.entry.transport.is_some()
            {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} may not declare a program, args, interpreter or transport",
                        component.id
                    ),
                ));
            }
            if !safe_relative_path(path) {
                return Err(PackageError::new(
                    "unsafe_path",
                    format!("component {:?} entry.path is not safe", component.id),
                ));
            }
            if component.runtime == RuntimeKind::Declarative
                && !path.to_ascii_lowercase().ends_with(".json")
            {
                return Err(PackageError::new(
                    "invalid_field",
                    format!(
                        "component {:?} declarative entry.path must be a .json document",
                        component.id
                    ),
                ));
            }
            if !files.contains_key(path.as_str()) {
                return Err(PackageError::new(
                    "entry_not_in_files",
                    format!(
                        "component {:?} entry.path {:?} is not in files",
                        component.id, path
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Validate a unified permission request against the v1 catalog and its
/// runtime domain. Legacy packages do not go through this function.
fn validate_permission(component: &Component, permission: &Permission) -> Result<()> {
    if FORBIDDEN_PERMISSIONS.contains(&permission.name.as_str()) {
        return Err(PackageError::new(
            "permission_forbidden",
            format!(
                "component {:?} requests forbidden permission {:?}",
                component.id, permission.name
            ),
        ));
    }
    let allowed = match component.runtime {
        RuntimeKind::Process => PROCESS_PERMISSIONS,
        RuntimeKind::Declarative | RuntimeKind::Web => EXPERIENCE_PERMISSIONS,
    };
    let other = match component.runtime {
        RuntimeKind::Process => EXPERIENCE_PERMISSIONS,
        RuntimeKind::Declarative | RuntimeKind::Web => PROCESS_PERMISSIONS,
    };
    if !allowed.contains(&permission.name.as_str()) {
        let code = if other.contains(&permission.name.as_str()) {
            "permission_domain_mismatch"
        } else {
            "permission_unknown"
        };
        return Err(PackageError::new(
            code,
            format!(
                "component {:?} ({:?}) cannot request permission {:?}",
                component.id, component.runtime, permission.name
            ),
        ));
    }
    // Host-brokered capabilities carry a typed scope (deep validation ported
    // from the sidecar capability vocabulary). Baseline/consent permissions do
    // not accept a scope at all. Knowledge that the name is a registered
    // capability comes from the v1 catalog; unknown names were rejected above.
    if crate::scope::is_scoped_capability(&permission.name) {
        crate::scope::validate_capability_scope(
            &permission.name,
            permission.scope.as_ref(),
            &format!(
                "component {:?} permission {:?}",
                component.id, permission.name
            ),
        )?;
    } else if permission.scope.is_some() {
        return Err(PackageError::new(
            "invalid_field",
            format!(
                "component {:?} permission {:?} does not accept a scope",
                component.id, permission.name
            ),
        ));
    }
    Ok(())
}

/// Service capability name: `[a-z][a-z0-9-]*(\.[a-z0-9-]+)+` (at least one
/// dot), at most 128 characters.
pub fn valid_capability_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut segments = name.split('.');
    let Some(first) = segments.next() else {
        return false;
    };
    let first_ok = first
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase())
        && first
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if !first_ok {
        return false;
    }
    let mut count = 0;
    for segment in segments {
        count += 1;
        if segment.is_empty()
            || !segment
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            return false;
        }
    }
    count >= 1
}

/// Bare interpreter command name for a process entry.
fn valid_interpreter(interpreter: &str) -> bool {
    if interpreter.is_empty() || interpreter.len() > 64 {
        return false;
    }
    let mut chars = interpreter.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn validate_text(what: &str, text: &LocalizedText, max_chars: usize, required: bool) -> Result<()> {
    let en = text.en.trim();
    if en.is_empty() && required {
        return Err(PackageError::new(
            "invalid_field",
            format!("{what}.en must not be empty"),
        ));
    }
    if text.en.chars().count() > max_chars {
        return Err(PackageError::new(
            "invalid_field",
            format!("{what}.en exceeds {max_chars} characters"),
        ));
    }
    if let Some(zh) = &text.zh {
        if zh.chars().count() > max_chars {
            return Err(PackageError::new(
                "invalid_field",
                format!("{what}.zh exceeds {max_chars} characters"),
            ));
        }
    }
    Ok(())
}

/// Validate an id: dot-separated segments of `[a-z0-9][a-z0-9-]*`, total
/// 1..=64 characters.
pub fn valid_id(what: &str, id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
                && segment
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        });
    if valid {
        Ok(())
    } else {
        Err(PackageError::new(
            "invalid_id",
            format!("{what} id {id:?} is not valid"),
        ))
    }
}

/// A safe archive member path: relative, `/`-separated, no empty/`.`/`..`
/// segments, no backslash, no drive prefix, no NUL or control characters.
pub fn safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 512 {
        return false;
    }
    if path.starts_with('/') || path.starts_with('\\') || path.contains('\\') {
        return false;
    }
    if path.contains(':') || path.contains('\0') {
        return false;
    }
    if path.chars().any(|ch| ch.is_control()) {
        return false;
    }
    path.split('/').all(|segment| {
        !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(':')
    })
}

/// Whether a string is exactly 64 lowercase hexadecimal characters.
pub fn is_hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
