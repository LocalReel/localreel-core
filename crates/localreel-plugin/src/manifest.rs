//! Manifest and package rules for sidecar plugins.
//!
//! A plugin is a zip package whose root contains `manifest.json`. The manifest
//! is read and validated **before** any package content is extracted or any
//! process is started: the id, API version, entry point and permissions are
//! known up front, which is the property the vtx plugin system lacked.

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::capability::{validate_request, CapabilityRequest};

/// Protocol version a host understands. A plugin with any other value is
/// rejected, never best-effort interpreted.
pub const API_VERSION: &str = "localreel.plugin/v1";

pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// An icon is decoration; half a megabyte is already generous for one.
pub const MAX_ICON_BYTES: u64 = 512 * 1024;
pub const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_PACKAGE_ENTRIES: usize = 4096;

/// Permission a storage plugin needs to reach a remote server. Without it the
/// host proxy refuses to fetch anything on the plugin's behalf.
pub const PERMISSION_NETWORK: &str = "network";

/// Permission to read the media under the plugin's declared source roots.
///
/// Every storage plugin needs it; declaring it is what makes the installation
/// prompt meaningful — the host can say what a plugin will be able to do before
/// it runs.
pub const PERMISSION_STORAGE_READ: &str = "storage:read";

pub const ALLOWED_PERMISSIONS: &[&str] = &[PERMISSION_STORAGE_READ, PERMISSION_NETWORK];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: String,
    pub kind: PluginKind,
    pub entry: Entry,
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Capabilities the plugin asks for, with typed scopes. Old manifests keep
    /// using `permissions`; the host maps those to legacy requests for display.
    #[serde(default)]
    pub capabilities: Vec<CapabilityRequest>,
    #[serde(default)]
    pub description: Option<String>,
    /// Optional icon, as a path inside the package (`.svg`, `.png` or `.webp`).
    /// The UI shows it in the plugin list; without one it falls back to a
    /// monogram. Never an absolute path or a URL: the host reads it from the
    /// package it already verified.
    #[serde(default)]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// Adds a storage provider (`Storage` implementation).
    Storage,
    /// A versioned business service (for example accounts, favorites,
    /// history or share links) reached through the public
    /// `localreel-business-contract` RPC endpoint instead of a storage path.
    Service,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Program inside the package, relative to its root.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional interpreter used to run the program (for example `node` or
    /// `python3`). When absent the program itself is executed.
    #[serde(default)]
    pub runtime: Option<String>,
    /// `http` (default, loopback TCP) or `stdio` (newline-delimited JSON-RPC
    /// over stdin/stdout). The stdio mode removes the plugin's need to listen.
    #[serde(default = "default_transport")]
    pub transport: String,
}

fn default_transport() -> String {
    "http".to_string()
}

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("invalid manifest: {0}")]
    Manifest(String),
    #[error("unsupported plugin api version {0} (expected {API_VERSION})")]
    ApiVersion(String),
    #[error("plugin manifest is too large (max {MAX_MANIFEST_BYTES} bytes)")]
    ManifestTooLarge,
    #[error("plugin package is too large (max {MAX_PACKAGE_BYTES} bytes)")]
    PackageTooLarge,
    #[error("plugin package has too many entries")]
    TooManyEntries,
    #[error("plugin package expands beyond the size limit")]
    ExtractedTooLarge,
    #[error("unsafe package entry: {0}")]
    UnsafeEntry(String),
    #[error("plugin package is missing {0}")]
    Missing(String),
    #[error("plugin io error: {0}")]
    Io(String),
    #[error("plugin package error: {0}")]
    Archive(String),
    #[error("plugin signature error: {0}")]
    Signature(String),
    #[error("plugin did not become ready: {0}")]
    NotReady(String),
    #[error("plugin request failed: {0}")]
    Request(String),
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, PluginError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(PluginError::ManifestTooLarge);
        }
        let manifest: Manifest = serde_json::from_slice(bytes)
            .map_err(|error| PluginError::Manifest(error.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), PluginError> {
        if self.api_version != API_VERSION {
            return Err(PluginError::ApiVersion(self.api_version.clone()));
        }
        validate_id(&self.id)?;
        if self.name.trim().is_empty() || self.name.chars().count() > 80 {
            return Err(PluginError::Manifest(
                "name must be 1..=80 characters".into(),
            ));
        }
        if self.version.trim().is_empty()
            || self.version.chars().count() > 32
            || self.version.chars().any(|ch| ch.is_control())
            || !safe_artifact_segment(&self.version)
        {
            return Err(PluginError::Manifest(
                "version is invalid: it must be a path-safe segment (letters, digits, '.', '_', \
                 '+' or '-'; max 32 chars; no '..', separators, leading/trailing '.' or reserved \
                 device names)"
                    .into(),
            ));
        }
        if self
            .description
            .as_ref()
            .is_some_and(|text| text.len() > 2000)
        {
            return Err(PluginError::Manifest(
                "description is too long (max 2000 bytes)".into(),
            ));
        }
        validate_relative_program(&self.entry.program)?;
        if let Some(icon) = &self.icon {
            validate_icon(icon)?;
        }
        if let Some(runtime) = &self.entry.runtime {
            let valid = !runtime.is_empty()
                && runtime.len() <= 64
                && runtime
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
                && runtime
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));
            if !valid {
                return Err(PluginError::Manifest(
                    "entry runtime must be a bare command name (no path separators)".into(),
                ));
            }
        }
        if !matches!(self.entry.transport.as_str(), "http" | "stdio") {
            return Err(PluginError::Manifest(
                "entry transport must be 'http' or 'stdio'".into(),
            ));
        }
        if self.entry.args.len() > 32 || self.entry.args.iter().any(|arg| arg.contains('\0')) {
            return Err(PluginError::Manifest(
                "entry args are invalid (max 32, no NUL)".into(),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for permission in &self.permissions {
            if !ALLOWED_PERMISSIONS.contains(&permission.as_str()) {
                return Err(PluginError::Manifest(format!(
                    "unknown permission {permission:?}"
                )));
            }
            if !seen.insert(permission) {
                return Err(PluginError::Manifest(format!(
                    "duplicate permission {permission:?}"
                )));
            }
        }
        let mut capabilities = std::collections::BTreeSet::new();
        for capability in &self.capabilities {
            validate_request(capability)?;
            if !capabilities.insert(capability.name.clone()) {
                return Err(PluginError::Manifest(format!(
                    "duplicate capability {:?}",
                    capability.name
                )));
            }
        }
        // A storage plugin that cannot read its roots cannot do its job, but
        // the permission is implied by the kind: a package written before the
        // permission existed keeps loading. `network` is never implied.
        Ok(())
    }

    /// Capabilities the manifest explicitly declares.
    pub fn declared_capabilities(&self) -> &[CapabilityRequest] {
        &self.capabilities
    }

    pub fn has_declared_capability(&self, name: &str) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability.name == name)
    }

    /// Old `permissions` mapped to the capability vocabulary, for display.
    ///
    /// These are not validated as manifest requests: an old package may ask
    /// for `network` without knowing about scopes, so the host shows them as
    /// `legacy` and does not treat the mapping as an administrator grant.
    pub fn legacy_capability_requests(&self) -> Vec<CapabilityRequest> {
        let mut requests = Vec::new();
        if self.kind == PluginKind::Storage && !self.has_declared_capability("fs.read") {
            requests.push(CapabilityRequest {
                name: "fs.read".into(),
                scope: serde_json::json!({}),
            });
        }
        if self.has_permission(PERMISSION_NETWORK) && !self.has_declared_capability("net.fetch") {
            requests.push(CapabilityRequest {
                name: "net.fetch".into(),
                scope: serde_json::json!({}),
            });
        }
        requests
    }

    /// The permissions that actually apply to this plugin.
    ///
    /// A storage plugin always has read access to its declared roots — that is
    /// what the permission means — so the host reports it even when an older
    /// manifest only listed `network`. The installer prompt and the admin page
    /// show this list, not the raw one.
    pub fn effective_permissions(&self) -> Vec<String> {
        let mut permissions: Vec<String> = Vec::new();
        if self.kind == PluginKind::Storage {
            permissions.push(PERMISSION_STORAGE_READ.to_string());
        }
        for permission in &self.permissions {
            if !permissions.contains(permission) {
                permissions.push(permission.clone());
            }
        }
        permissions
    }

    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions.iter().any(|value| value == permission)
    }
}

fn validate_id(id: &str) -> Result<(), PluginError> {
    let valid = !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && id
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric());
    if !valid {
        return Err(PluginError::Manifest(
            "id must be 1..=32 lowercase letters, digits or '-'".into(),
        ));
    }
    Ok(())
}

/// Whether `value` is a safe single path segment for a plugin id or version
/// that the host writes under its install root (`packages/<id>/<version>.lrplug`,
/// generation directories, sidecars, ...).
///
/// Accepted values are non-empty ASCII strings of at most 64 bytes that start
/// with an ASCII letter or digit and contain only letters, digits, `.`, `_`,
/// `+` or `-`; they must not contain `..`, end with `.` or name a Windows
/// reserved device (`CON`, `NUL`, `COM1`, ...). Path separators, `./`, `../`,
/// drive prefixes, empty segments, whitespace and control characters are
/// therefore rejected by construction.
///
/// This is deliberately stricter than "no control characters": plugin versions
/// such as `0.1.0+build.7` and `1.0.0-beta.1` remain valid, while anything that
/// could be interpreted as a directory component or an absolute path is not.
pub fn safe_artifact_segment(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 || value.trim() != value {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-')) {
        return false;
    }
    if value.ends_with('.') || value.contains("..") || is_reserved_windows_name(value) {
        return false;
    }
    true
}

fn is_reserved_windows_name(value: &str) -> bool {
    let stem = value
        .split('.')
        .next()
        .unwrap_or(value)
        .to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        name if name.len() == 4 && (name.starts_with("COM") || name.starts_with("LPT")) => {
            matches!(name.as_bytes()[3], b'1'..=b'9')
        }
        _ => false,
    }
}

pub fn validate_relative_program(program: &str) -> Result<(), PluginError> {
    if program.trim().is_empty() || program.len() > 255 || program.contains('\0') {
        return Err(PluginError::Manifest("entry program is invalid".into()));
    }
    // ZIP entries use '/'. A package must mean the same thing on every host, so
    // a backslash separator or a Windows drive prefix is rejected even on Unix,
    // where `C:/x` would otherwise be a relative file name.
    if program.contains('\\') {
        return Err(PluginError::Manifest(
            "entry program must use '/' separators".into(),
        ));
    }
    let bytes = program.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PluginError::Manifest(
            "entry program must not contain a drive prefix".into(),
        ));
    }
    if program.starts_with('/') {
        return Err(PluginError::Manifest(
            "entry program must be relative to the package".into(),
        ));
    }
    let path = Path::new(program);
    let mut components = path.components();
    let mut count = 0usize;
    for component in components.by_ref() {
        match component {
            Component::Normal(_) => count += 1,
            _ => {
                return Err(PluginError::Manifest(
                    "entry program must not contain '.', '..' or a drive prefix".into(),
                ))
            }
        }
    }
    if count == 0 {
        return Err(PluginError::Manifest("entry program is empty".into()));
    }
    Ok(())
}

/// An icon is held to the same path rules as the entry program, plus an
/// extension allowlist: the host reads the file and serves it, so the extension
/// is what decides the content type the browser will trust.
pub fn validate_icon(icon: &str) -> Result<(), PluginError> {
    validate_relative_program(icon).map_err(|_| {
        PluginError::Manifest("icon must be a relative path inside the package".into())
    })?;
    let extension = Path::new(icon)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    match extension.as_deref() {
        Some("svg") | Some("png") | Some("webp") => Ok(()),
        _ => Err(PluginError::Manifest(
            "icon must be a .svg, .png or .webp file".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            id: "webdav".into(),
            name: "WebDAV storage".into(),
            version: "0.1.0".into(),
            api_version: API_VERSION.into(),
            kind: PluginKind::Storage,
            entry: Entry {
                program: "bin/webdav-plugin".into(),
                args: vec!["--serve".into()],
                runtime: None,
                transport: "http".into(),
            },
            permissions: vec![PERMISSION_NETWORK.into()],
            capabilities: Vec::new(),
            description: None,
            icon: None,
        }
    }

    #[test]
    fn accepts_an_icon_that_lives_inside_the_package() {
        let mut item = manifest();
        item.icon = Some("assets/icon.svg".into());
        assert!(item.validate().is_ok());
        item.icon = Some("icon.PNG".into());
        assert!(
            item.validate().is_ok(),
            "the extension check is case-insensitive"
        );
    }

    #[test]
    fn refuses_an_icon_that_escapes_the_package() {
        for icon in ["../icon.png", "/etc/icon.png", "C:/icon.png", "a\\b.png"] {
            let mut item = manifest();
            item.icon = Some(icon.into());
            assert!(item.validate().is_err(), "{icon} must be refused");
        }
    }

    #[test]
    fn refuses_an_icon_the_browser_would_not_render() {
        for icon in ["icon.exe", "icon.svg.html", "icon"] {
            let mut item = manifest();
            item.icon = Some(icon.into());
            assert!(item.validate().is_err(), "{icon} must be refused");
        }
    }

    #[test]
    fn accepts_a_valid_manifest() {
        let parsed = Manifest::parse(&serde_json::to_vec(&manifest()).unwrap()).unwrap();
        assert_eq!(parsed.id, "webdav");
        assert!(parsed.has_permission(PERMISSION_NETWORK));
        // The kind implies read access; the raw list stays as declared so the
        // manifest round-trips.
        assert!(!parsed.has_permission(PERMISSION_STORAGE_READ));
        assert_eq!(
            parsed.effective_permissions(),
            vec![
                PERMISSION_STORAGE_READ.to_string(),
                PERMISSION_NETWORK.to_string()
            ]
        );
    }

    #[test]
    fn effective_permissions_do_not_duplicate_a_declared_one() {
        let mut value = manifest();
        value.permissions = vec![PERMISSION_STORAGE_READ.into(), PERMISSION_NETWORK.into()];
        let parsed = Manifest::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            parsed.effective_permissions(),
            vec![
                PERMISSION_STORAGE_READ.to_string(),
                PERMISSION_NETWORK.to_string()
            ]
        );
        // Declaring only the baseline is fine too.
        value.permissions = vec![PERMISSION_STORAGE_READ.into()];
        let parsed = Manifest::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            parsed.effective_permissions(),
            vec![PERMISSION_STORAGE_READ.to_string()]
        );
        assert!(!parsed.has_permission(PERMISSION_NETWORK));
    }

    #[test]
    fn rejects_duplicate_permissions() {
        let mut value = manifest();
        value.permissions = vec![PERMISSION_NETWORK.into(), PERMISSION_NETWORK.into()];
        assert!(matches!(
            Manifest::parse(&serde_json::to_vec(&value).unwrap()),
            Err(PluginError::Manifest(_))
        ));
    }

    #[test]
    fn rejects_unknown_api_versions_and_permissions() {
        let mut newer = manifest();
        newer.api_version = "localreel.plugin/v2".into();
        assert!(matches!(
            Manifest::parse(&serde_json::to_vec(&newer).unwrap()),
            Err(PluginError::ApiVersion(_))
        ));

        let mut scary = manifest();
        scary.permissions.push("filesystem:all".into());
        assert!(matches!(
            Manifest::parse(&serde_json::to_vec(&scary).unwrap()),
            Err(PluginError::Manifest(_))
        ));
    }

    #[test]
    fn rejects_unsafe_entry_programs() {
        for program in ["../escape", "/abs", "C:/windows/x", "./x", ""] {
            let mut bad = manifest();
            bad.entry.program = program.into();
            assert!(
                Manifest::parse(&serde_json::to_vec(&bad).unwrap()).is_err(),
                "{program} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_bad_ids() {
        for id in ["", "-lead", "Upper", "with space", "x".repeat(33).as_str()] {
            let mut bad = manifest();
            bad.id = id.into();
            assert!(
                Manifest::parse(&serde_json::to_vec(&bad).unwrap()).is_err(),
                "{id} should be rejected"
            );
        }
    }

    #[test]
    fn accepts_an_interpreter_runtime() {
        let mut value = manifest();
        value.entry.program = "plugin.js".into();
        value.entry.args.clear();
        value.entry.runtime = Some("node".into());
        let parsed = Manifest::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(parsed.entry.runtime.as_deref(), Some("node"));
    }

    #[test]
    fn rejects_runtime_paths() {
        for runtime in ["/usr/bin/node", "node\\plugin", "..", "node script"] {
            let mut value = manifest();
            value.entry.runtime = Some(runtime.into());
            assert!(value.validate().is_err(), "{runtime} should be rejected");
        }
    }

    #[test]
    fn accepts_typed_capabilities_and_rejects_unknown_ones() {
        let mut value = manifest();
        value.capabilities = vec![CapabilityRequest {
            name: "net.fetch".into(),
            scope: serde_json::json!({"hosts": ["api.example.com"]}),
        }];
        let parsed = Manifest::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(parsed.declared_capabilities().len(), 1);

        let mut unknown = manifest();
        unknown.capabilities = vec![CapabilityRequest {
            name: "nope".into(),
            scope: serde_json::json!({}),
        }];
        assert!(Manifest::parse(&serde_json::to_vec(&unknown).unwrap()).is_err());

        let mut forbidden = manifest();
        forbidden.capabilities = vec![CapabilityRequest {
            name: "process.spawn".into(),
            scope: serde_json::json!({}),
        }];
        assert!(Manifest::parse(&serde_json::to_vec(&forbidden).unwrap()).is_err());
    }

    #[test]
    fn rejects_duplicate_and_malformed_capability_scopes() {
        let mut duplicate = manifest();
        duplicate.capabilities = vec![
            CapabilityRequest {
                name: "net.fetch".into(),
                scope: serde_json::json!({"hosts": ["a.example.com"]}),
            },
            CapabilityRequest {
                name: "net.fetch".into(),
                scope: serde_json::json!({"hosts": ["b.example.com"]}),
            },
        ];
        assert!(Manifest::parse(&serde_json::to_vec(&duplicate).unwrap()).is_err());

        let mut malformed = manifest();
        malformed.capabilities = vec![CapabilityRequest {
            name: "net.fetch".into(),
            scope: serde_json::json!({"hosts": ["api.example.com"], "unknown": 1}),
        }];
        assert!(Manifest::parse(&serde_json::to_vec(&malformed).unwrap()).is_err());
    }

    #[test]
    fn legacy_permissions_are_reported_as_legacy_requests() {
        let parsed = Manifest::parse(&serde_json::to_vec(&manifest()).unwrap()).unwrap();
        let legacy = parsed.legacy_capability_requests();
        assert!(legacy.iter().any(|request| request.name == "fs.read"));
        assert!(legacy.iter().any(|request| request.name == "net.fetch"));
    }

    #[test]
    fn artifact_segments_accept_semver_but_reject_path_traversal() {
        for valid in [
            "0.1.0",
            "0.2.0",
            "1.0.0-beta.1",
            "0.1.0+build.7",
            "0.1.0_build",
            "webdav",
            "com.webdav-2",
        ] {
            assert!(safe_artifact_segment(valid), "{valid:?} should be safe");
        }
        for invalid in [
            "",
            ".",
            "..",
            "./0.2.0",
            "../escape",
            "./../../../escape",
            "a/b",
            "a\\b",
            "/abs",
            "C:\\evil",
            "C:evil",
            "0.2.0.",
            "0.1..0",
            "CON",
            "NUL.txt",
            "COM1",
            " leading",
            "trailing ",
            "0.1.0\n",
            "0.1.0\0",
            "0.1.0 with space",
        ] {
            assert!(
                !safe_artifact_segment(invalid),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn manifest_rejects_unsafe_versions() {
        for version in [
            "./../../../escape",
            "../escape",
            "./0.2.0",
            "a/b",
            "a\\b",
            "..",
            "0.2.0.",
            "0.1..0",
        ] {
            let mut unsafe_manifest = manifest();
            unsafe_manifest.version = version.into();
            assert!(
                Manifest::parse(&serde_json::to_vec(&unsafe_manifest).unwrap()).is_err(),
                "version {version:?} must be rejected by manifest validation"
            );
        }

        for version in ["0.1.0+build.7", "1.0.0-beta.1", "0.1.0_build"] {
            let mut safe_manifest = manifest();
            safe_manifest.version = version.into();
            assert!(
                Manifest::parse(&serde_json::to_vec(&safe_manifest).unwrap()).is_ok(),
                "version {version:?} should stay valid"
            );
        }
    }
}
