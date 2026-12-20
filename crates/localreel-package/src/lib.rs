//! Unified LocalReel package format: schema, legacy read-only adaptation,
//! selection and side-effect-free preview (T15).
//!
//! A unified package is a zip with a root `manifest.json` carrying
//! `format: "localreel.package"` and `format_version: 1`. The manifest lists
//! every other file with its byte length and SHA-256; components declare
//! explicit roles, runtimes, host API ranges, capabilities and permissions.
//! Legacy `.lrplug` (`localreel.plugin/v1`) and `.lrexp`
//! (`localreel.experience/v1`) manifests are adapted read-only and never
//! rewritten.
//!
//! Inspection reads the archive in memory and never extracts it to disk. The
//! preview only computes what a host would select; it never executes,
//! installs, grants or writes anything.

#![forbid(unsafe_code)]

pub mod error;
pub mod flow;
pub mod model;
pub mod preview;
pub mod scope;
pub mod summary;
pub mod trust;
pub mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};
use std::path::Path;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub use error::{PackageError, Result};
pub use model::*;
pub use preview::{
    preview, preview_with_trust, CapabilityProvider, ConflictReport, DependencyReport,
    DependencyState, Environment, EnvironmentReport, Grant, GroupOutcome, GroupReport,
    InstalledComponent, InstalledPackage, LegacyBundleMemberReport, LegacyBundleReport,
    LegacyCapabilityReport, LegacyConflictReport, LegacyDependencyReport, LegacyReport,
    PackageReport, PermissionDecisions, PermissionsReport, Preferences, Preview, PreviewStatus,
    RejectedComponent, SelectedComponent, SignatureStatus, SkippedComponent, Trust,
    TrustedPublisherKey,
};
pub use scope::{
    canonical_scope_digest, capability_scope_digest, capability_scope_digest_in,
    is_scoped_capability, materialize_capability_scope, materialize_capability_scope_in,
    permission_scope_digest, permission_scope_digest_in, validate_capability_scope,
    SCOPED_CAPABILITIES,
};
pub use summary::{inspect_json, inspect_report, InspectReport};
pub use trust::{
    declared_permission_identity, declared_permission_matches, evaluate_trust_gate,
    revalidate_grant_scope, PermissionIdentity, RevalidatedGrant, TrustGateDecision,
    TrustGatePolicy,
};
pub use workspace::{
    validate_workspace, workspace_import_preview, PreferenceValue, Workspace, WorkspaceAvailable,
    WorkspaceDigestMismatch, WorkspaceError, WorkspaceExperience, WorkspaceHost,
    WorkspaceImportPreview, WorkspaceIncompatibleRef, WorkspaceLayout, WorkspaceRefView,
    WorkspaceResolvedRef, WorkspaceResult, WorkspaceTab, WORKSPACE_ARCHES, WORKSPACE_END_POLICIES,
    WORKSPACE_FORBIDDEN_KEYS, WORKSPACE_PLATFORMS, WORKSPACE_PREFERENCES, WORKSPACE_SCHEMA,
    WORKSPACE_STARTUP_MODES,
};

/// Detected package family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageFormat {
    /// Unified `localreel.package` v1.
    Unified,
    /// Legacy `.lrplug` (`localreel.plugin/v1`), adapted read-only.
    LegacyPlugin,
    /// Legacy `.lrexp` (`localreel.experience/v1`), adapted read-only.
    LegacyExperience,
}

impl PackageFormat {
    /// Stable string form used in evidence and the CLI.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::LegacyPlugin => "legacy_plugin",
            Self::LegacyExperience => "legacy_experience",
        }
    }
}

/// One raw legacy plugin capability request, kept with its scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyCapabilityRequest {
    /// Old capability name.
    pub name: String,
    /// Old raw scope object, when present.
    pub scope: Option<serde_json::Value>,
}

/// One old experience package-level dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDependency {
    /// Target package id.
    pub id: String,
    /// Declared range.
    pub range: String,
}

/// One old experience bundle member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBundleMember {
    /// Member package id.
    pub id: String,
    /// Member version.
    pub version: String,
}

/// Extra facts retained for legacy packages (for diagnostics and routing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyInfo {
    /// An old `.lrplug` sidecar manifest.
    Plugin {
        /// Old `kind` value (for example `storage`).
        kind: String,
        /// Old declared permissions plus the implied `storage:read` baseline.
        permissions: Vec<String>,
        /// Old raw capability requests, scopes preserved.
        capabilities: Vec<LegacyCapabilityRequest>,
    },
    /// An old `.lrexp` experience or bundle manifest.
    Experience {
        /// Old `kind` value (`experience` or `bundle`).
        kind: String,
        /// Old package-level dependencies.
        requires: Vec<LegacyDependency>,
        /// Old package-level conflict ids.
        conflicts: Vec<String>,
        /// Old bundle members, when `kind` is `bundle`.
        bundle: Option<Vec<LegacyBundleMember>>,
    },
}

/// A package already read and structurally validated, ready for preview.
///
/// For unified packages `manifest`, `components` and `conflicts` come from the
/// strict schema; for legacy packages `components` are read-only adaptations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPackage {
    /// Detected package family.
    pub format: PackageFormat,
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Publisher, when declared (legacy plugin manifests do not declare one).
    pub publisher: Option<String>,
    /// SHA-256 of the whole package file, lowercase hex (empty for manifest-only parses).
    pub digest: String,
    /// Components selected by preview.
    pub components: Vec<Component>,
    /// Package-level conflicts.
    pub conflicts: Vec<Conflict>,
    /// The validated unified manifest, when the package is unified.
    pub manifest: Option<Manifest>,
    /// Legacy adaptation facts, when the package is legacy.
    pub legacy: Option<LegacyInfo>,
}

/// Parse and validate a unified manifest without reading an archive.
///
/// This is for design tools and preview tests; it validates the manifest
/// structure, entry references against the declared `files` list and limits,
/// but cannot verify the actual file bytes, the declarative document or the
/// package digest.
pub fn parse_unified_manifest(bytes: &[u8]) -> Result<ParsedPackage> {
    let manifest = Manifest::parse(bytes)?;
    Ok(ParsedPackage {
        format: PackageFormat::Unified,
        id: manifest.id.clone(),
        version: manifest.version.clone(),
        publisher: Some(manifest.publisher.clone()),
        digest: String::new(),
        components: manifest.components.clone(),
        conflicts: manifest.conflicts.clone(),
        manifest: Some(manifest),
        legacy: None,
    })
}

/// SHA-256 of raw bytes, lowercase hexadecimal.
pub fn digest_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// SHA-256 of a package file, lowercase hexadecimal.
pub fn digest(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)
        .map_err(|error| PackageError::new("io", format!("cannot read package: {error}")))?;
    Ok(digest_bytes(&bytes))
}

fn decode_hex<const N: usize>(text: &str, what: &str) -> Result<[u8; N]> {
    let text = text.trim();
    let raw = text.as_bytes();
    if raw.len() != N * 2 {
        return Err(PackageError::new(
            "signature_invalid",
            format!("{what} must be {} hexadecimal characters", N * 2),
        ));
    }
    let mut output = [0u8; N];
    for index in 0..N {
        let pair = std::str::from_utf8(&raw[index * 2..index * 2 + 2])
            .map_err(|_| PackageError::new("signature_invalid", format!("{what} is not hex")))?;
        output[index] = u8::from_str_radix(pair, 16)
            .map_err(|_| PackageError::new("signature_invalid", format!("{what} is not hex")))?;
    }
    Ok(output)
}

/// Verify an Ed25519 detached signature over the 32-byte package SHA-256.
///
/// The scheme matches the legacy plugin signer: the signature and public key
/// are lowercase hexadecimal; the signed message is the raw SHA-256 digest of
/// the whole package file. This crate never holds a private key.
pub fn verify_signature_bytes(
    bytes: &[u8],
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<()> {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    verify_signature_digest(&digest, signature_hex, public_key_hex)
}

fn verify_signature_digest(
    digest: &[u8; 32],
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<()> {
    let signature_bytes = decode_hex::<64>(signature_hex, "signature")?;
    let key_bytes = decode_hex::<32>(public_key_hex, "publisher public key")?;
    let signature = Signature::from_bytes(&signature_bytes);
    let key = VerifyingKey::from_bytes(&key_bytes).map_err(|error| {
        PackageError::new(
            "signature_invalid",
            format!("invalid publisher key: {error}"),
        )
    })?;
    key.verify(digest, &signature)
        .map_err(|_| PackageError::new("signature_invalid", "signature does not match the package"))
}

/// Verify an Ed25519 detached signature over an already computed whole-package
/// SHA-256 digest (64 hexadecimal characters).
///
/// This is the form stored in a published catalog entry: `digest` is the
/// catalog pin, so verification does not need to re-read the package file.
/// The scheme is identical to [`verify_signature_bytes`] (signature and public
/// key are hexadecimal; the signed message is the raw 32-byte SHA-256 digest).
pub fn verify_digest_signature(
    digest_hex: &str,
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<()> {
    let digest = decode_hex::<32>(digest_hex, "package digest")?;
    verify_signature_digest(&digest, signature_hex, public_key_hex)
}

/// Verify a detached signature over a package file.
pub fn verify_signature(path: &Path, signature_hex: &str, public_key_hex: &str) -> Result<()> {
    let bytes = std::fs::read(path)
        .map_err(|error| PackageError::new("io", format!("cannot read package: {error}")))?;
    verify_signature_bytes(&bytes, signature_hex, public_key_hex)
}

/// Read one listed member of a unified package without extracting anything to
/// disk.
///
/// The package is validated in full first (format, manifest, complete file
/// list, lengths and SHA-256, declarative documents, limits). `member` must be
/// a safe relative path (no absolute path, drive prefix, backslash, `.`/`..`
/// segment, NUL or control character), must not be the root `manifest.json`,
/// and must appear in `manifest.files`. The member bytes are read from the
/// in-memory archive and verified again against the manifest length and digest.
pub fn read_member_bytes(bytes: &[u8], member: &str) -> Result<Vec<u8>> {
    if !safe_relative_path(member) || member == MANIFEST_FILE {
        return Err(PackageError::new(
            "unsafe_path",
            format!("member {member:?} is not a safe package-relative path"),
        ));
    }
    let parsed = inspect_bytes(bytes)?;
    if parsed.format != PackageFormat::Unified {
        return Err(PackageError::new(
            "format_unsupported",
            "member access is only defined for unified packages",
        ));
    }
    let manifest = parsed.manifest.as_ref().ok_or_else(|| {
        PackageError::new("invalid_field", "unified package has no validated manifest")
    })?;
    let Some(entry_meta) = manifest.files.iter().find(|file| file.path == member) else {
        return Err(PackageError::new(
            "file_not_listed",
            format!("member {member:?} is not listed in the manifest files"),
        ));
    };
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
    let mut entry = archive.by_name(member).map_err(|_| {
        PackageError::new(
            "file_not_listed",
            format!("member {member:?} is listed but missing from the archive"),
        )
    })?;
    if let Some(mode) = entry.unix_mode() {
        if mode & 0o170000 == 0o120000 {
            return Err(PackageError::new(
                "unsafe_path",
                format!("archive entry {member:?} is a symlink"),
            ));
        }
    }
    let mut buffer = Vec::with_capacity(entry_meta.bytes.min(1024 * 1024) as usize);
    entry
        .by_ref()
        .take(entry_meta.bytes.saturating_add(1))
        .read_to_end(&mut buffer)
        .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
    if buffer.len() as u64 != entry_meta.bytes {
        return Err(PackageError::new(
            "digest_mismatch",
            format!("member {member:?} does not match its manifest length"),
        ));
    }
    if !digest_bytes(&buffer).eq_ignore_ascii_case(&entry_meta.sha256) {
        return Err(PackageError::new(
            "digest_mismatch",
            format!("member {member:?} does not match its manifest sha256"),
        ));
    }
    Ok(buffer)
}

/// Read one listed member of a unified package file without extracting it.
pub fn read_member(path: &Path, member: &str) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)
        .map_err(|error| PackageError::new("io", format!("cannot read package: {error}")))?;
    read_member_bytes(&bytes, member)
}

/// Read and validate a package from a file path.
pub fn inspect(path: &Path) -> Result<ParsedPackage> {
    let bytes = std::fs::read(path)
        .map_err(|error| PackageError::new("io", format!("cannot read package: {error}")))?;
    inspect_bytes(&bytes)
}

/// Classify a package by its root manifest without full validation.
///
/// Tooling that must preserve legacy behavior for old packages (for example
/// the CLI's old `inspect` output) can use this to route a unified package to
/// [`inspect`]/[`preview`] and hand everything else to its existing parser.
pub fn detect_format(bytes: &[u8]) -> Result<PackageFormat> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
    let mut entry = archive.by_name(MANIFEST_FILE).map_err(|_| {
        PackageError::new("manifest_missing", "the package has no root manifest.json")
    })?;
    let mut buffer = Vec::new();
    entry
        .by_ref()
        .take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
    if buffer.len() > MAX_MANIFEST_BYTES {
        return Err(PackageError::new(
            "manifest_too_large",
            format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&buffer)
        .map_err(|error| PackageError::new("manifest_json", error.to_string()))?;
    let Some(object) = value.as_object() else {
        return Err(PackageError::new(
            "manifest_json",
            "manifest.json is not a JSON object",
        ));
    };
    let has_format = object.contains_key("format");
    let has_schema = object.contains_key("schema");
    let has_api_version = object.contains_key("api_version");
    if has_format {
        if has_schema || has_api_version {
            return Err(PackageError::new(
                "format_conflict",
                "manifest mixes the unified format with a legacy schema/api_version",
            ));
        }
        if object.get("format").and_then(serde_json::Value::as_str) != Some(PACKAGE_FORMAT) {
            return Err(PackageError::new(
                "format_unsupported",
                "unknown package format value",
            ));
        }
        return Ok(PackageFormat::Unified);
    }
    if has_schema && has_api_version {
        return Err(PackageError::new(
            "format_conflict",
            "manifest has both schema and api_version",
        ));
    }
    if has_schema {
        Ok(PackageFormat::LegacyExperience)
    } else if has_api_version {
        Ok(PackageFormat::LegacyPlugin)
    } else {
        Err(PackageError::new(
            "format_unsupported",
            "manifest declares no recognised format, schema or api_version",
        ))
    }
}

/// Read and validate a package from raw bytes (never extracts to disk).
pub fn inspect_bytes(bytes: &[u8]) -> Result<ParsedPackage> {
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(PackageError::new(
            "package_too_large",
            format!("package exceeds {MAX_PACKAGE_BYTES} bytes"),
        ));
    }
    let digest = digest_bytes(bytes);
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
    if archive.len() > MAX_PACKAGE_ENTRIES {
        return Err(PackageError::new(
            "limit_exceeded",
            format!("package has more than {MAX_PACKAGE_ENTRIES} entries"),
        ));
    }
    let mut names: Vec<String> = Vec::with_capacity(archive.len());
    let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut total: u64 = 0;
    let mut seen = BTreeSet::new();
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
        let name = entry.name().replace('\\', "/").to_string();
        if entry.is_dir() {
            continue;
        }
        if !safe_relative_path(&name) {
            return Err(PackageError::new(
                "unsafe_path",
                format!("archive entry {:?} is not a safe relative path", name),
            ));
        }
        if let Some(mode) = entry.unix_mode() {
            if mode & 0o170000 == 0o120000 {
                return Err(PackageError::new(
                    "unsafe_path",
                    format!("archive entry {:?} is a symlink", name),
                ));
            }
        }
        if !seen.insert(name.clone()) {
            return Err(PackageError::new(
                "duplicate_entry",
                format!("archive contains duplicate entry {:?}", name),
            ));
        }
        total = total.saturating_add(entry.size());
        if total > MAX_EXTRACTED_BYTES {
            return Err(PackageError::new(
                "limit_exceeded",
                "package expands beyond the extracted-size limit",
            ));
        }
        if name == MANIFEST_FILE {
            let mut buffer = Vec::new();
            entry
                .by_ref()
                .take(MAX_MANIFEST_BYTES as u64 + 1)
                .read_to_end(&mut buffer)
                .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
            if buffer.len() > MAX_MANIFEST_BYTES {
                return Err(PackageError::new(
                    "manifest_too_large",
                    format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
                ));
            }
            manifest_bytes = Some(buffer);
        } else {
            sizes.insert(name.clone(), entry.size());
            names.push(name);
        }
    }
    let Some(manifest_bytes) = manifest_bytes else {
        return Err(PackageError::new(
            "manifest_missing",
            "the package has no root manifest.json",
        ));
    };
    let value: serde_json::Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| PackageError::new("manifest_json", error.to_string()))?;
    let Some(object) = value.as_object() else {
        return Err(PackageError::new(
            "manifest_json",
            "manifest.json is not a JSON object",
        ));
    };
    let has_format = object.contains_key("format");
    let has_schema = object.contains_key("schema");
    let has_api_version = object.contains_key("api_version");
    if has_format {
        if has_schema || has_api_version {
            return Err(PackageError::new(
                "format_conflict",
                "manifest mixes the unified format with a legacy schema/api_version",
            ));
        }
        if object.get("format").and_then(serde_json::Value::as_str) != Some(PACKAGE_FORMAT) {
            return Err(PackageError::new(
                "format_unsupported",
                "unknown package format value",
            ));
        }
        if object
            .get("format_version")
            .and_then(serde_json::Value::as_u64)
            != Some(u64::from(PACKAGE_FORMAT_VERSION))
        {
            return Err(PackageError::new(
                "format_unsupported",
                format!("unsupported format_version (expected {PACKAGE_FORMAT_VERSION})"),
            ));
        }
        let manifest = Manifest::parse(&manifest_bytes)?;
        validate_archive_files(&mut archive, &manifest, &names)?;
        validate_declarative_documents(&mut archive, &manifest)?;
        return Ok(ParsedPackage {
            format: PackageFormat::Unified,
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            publisher: Some(manifest.publisher.clone()),
            digest,
            components: manifest.components.clone(),
            conflicts: manifest.conflicts.clone(),
            manifest: Some(manifest),
            legacy: None,
        });
    }
    if has_schema && has_api_version {
        return Err(PackageError::new(
            "format_conflict",
            "manifest has both schema and api_version",
        ));
    }
    if has_schema {
        return adapt_legacy_experience(&mut archive, &manifest_bytes, digest);
    }
    if has_api_version {
        return adapt_legacy_plugin(&manifest_bytes, digest, &sizes);
    }
    Err(PackageError::new(
        "format_unsupported",
        "manifest declares no recognised format, schema or api_version",
    ))
}

fn read_archive_entry(archive: &mut zip::ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<Vec<u8>> {
    let mut entry = archive.by_name(name).map_err(|_| {
        PackageError::new(
            "archive_invalid",
            format!("archive entry {name:?} is listed but missing"),
        )
    })?;
    let mut buffer = Vec::with_capacity(entry.size().min(1024 * 1024) as usize);
    entry
        .by_ref()
        .take(MAX_EXTRACTED_BYTES + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
    Ok(buffer)
}

/// Verify that the manifest's `files` list exactly describes every regular
/// archive entry other than `manifest.json`, with matching bytes and SHA-256.
fn validate_archive_files(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    manifest: &Manifest,
    names: &[String],
) -> Result<()> {
    let listed: BTreeMap<&str, &FileEntry> = manifest
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let actual: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    if actual.len() != listed.len() || actual.iter().any(|name| !listed.contains_key(name)) {
        return Err(PackageError::new(
            "files_mismatch",
            "archive entries do not match the manifest files list",
        ));
    }
    for name in names {
        let entry_meta = listed.get(name.as_str()).expect("checked above");
        let mut entry = archive
            .by_name(name)
            .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
        let mut hasher = Sha256::new();
        let mut bytes: u64 = 0;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = entry
                .read(&mut buffer)
                .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            bytes += read as u64;
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        if bytes != entry_meta.bytes || !hex.eq_ignore_ascii_case(&entry_meta.sha256) {
            return Err(PackageError::new(
                "digest_mismatch",
                format!("file {name:?} does not match its manifest length or sha256"),
            ));
        }
    }
    Ok(())
}

/// Validate the declarative document of every `declarative` component with the
/// old experience document rules (closed node/action/binding set, limits) and
/// check `document.id == component.id`. The document is never executed.
fn validate_declarative_documents(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    manifest: &Manifest,
) -> Result<()> {
    for component in &manifest.components {
        let Some(path) = component.entry.path.as_deref() else {
            continue;
        };
        let flow = path.ends_with(".flow.json")
            && matches!(
                component.runtime,
                RuntimeKind::Declarative | RuntimeKind::Web
            );
        if !flow && component.runtime != RuntimeKind::Declarative {
            continue;
        }
        let mut entry = archive
            .by_name(path)
            .map_err(|_| PackageError::new("archive_invalid", "declarative entry is missing"))?;
        let mut bytes = Vec::new();
        entry
            .by_ref()
            .take(MAX_DOCUMENT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| PackageError::new("archive_invalid", error.to_string()))?;
        if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
            return Err(PackageError::new(
                "limit_exceeded",
                format!(
                    "declarative document {path:?} of component {:?} exceeds {MAX_DOCUMENT_BYTES} bytes",
                    component.id
                ),
            ));
        }
        if flow {
            flow::validate_flow(&bytes, &component.id)?;
            continue;
        }
        let document = localreel_experience::Document::parse(&bytes).map_err(|error| {
            PackageError::new(
                "document_invalid",
                format!(
                    "component {:?} declarative document is invalid ({}): {error}",
                    component.id,
                    error.wire()
                ),
            )
        })?;
        if document.id != component.id {
            return Err(PackageError::new(
                "document_id_mismatch",
                format!(
                    "document id {:?} does not match component id {:?}",
                    document.id, component.id
                ),
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct LegacyPluginManifest {
    id: String,
    name: String,
    version: String,
    api_version: String,
    #[serde(default = "default_legacy_kind")]
    kind: String,
    entry: LegacyPluginEntry,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    capabilities: Vec<LegacyCapabilityRequestWire>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    icon: Option<String>,
}

fn default_legacy_kind() -> String {
    "storage".to_string()
}

#[derive(Deserialize)]
struct LegacyPluginEntry {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    runtime: Option<String>,
    #[serde(default = "default_legacy_transport")]
    transport: String,
}

fn default_legacy_transport() -> String {
    "http".to_string()
}

#[derive(Deserialize)]
struct LegacyCapabilityRequestWire {
    name: String,
    #[serde(default)]
    scope: Option<serde_json::Value>,
}

fn legacy_invalid(message: impl Into<String>) -> PackageError {
    PackageError::new("legacy_plugin_invalid", message)
}

fn adapt_legacy_plugin(
    bytes: &[u8],
    digest: String,
    sizes: &BTreeMap<String, u64>,
) -> Result<ParsedPackage> {
    // Legacy manifest limit is 64 KiB; keep the old rule for legacy inputs.
    if bytes.len() > 64 * 1024 {
        return Err(legacy_invalid(
            "plugin manifest is too large (max 65536 bytes)",
        ));
    }
    let manifest: LegacyPluginManifest =
        serde_json::from_slice(bytes).map_err(|error| legacy_invalid(error.to_string()))?;
    if manifest.api_version != "localreel.plugin/v1" {
        return Err(PackageError::new(
            "format_unsupported",
            format!(
                "unsupported legacy plugin api_version {:?}",
                manifest.api_version
            ),
        ));
    }
    if manifest.kind != "storage" {
        return Err(legacy_invalid(format!(
            "unsupported legacy plugin kind {:?} (expected storage)",
            manifest.kind
        )));
    }
    if manifest.id.trim().is_empty()
        || manifest.id.chars().count() > 128
        || manifest
            .id
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(PackageError::new(
            "invalid_id",
            "legacy plugin id is not usable",
        ));
    }
    if manifest.entry.program.trim().is_empty() || !safe_relative_path(&manifest.entry.program) {
        return Err(PackageError::new(
            "unsafe_path",
            "legacy plugin entry.program is not a safe relative path",
        ));
    }
    if manifest.entry.args.len() > MAX_ENTRY_ARGS
        || manifest.entry.args.iter().any(|arg| arg.contains('\0'))
    {
        return Err(legacy_invalid("legacy plugin entry args are invalid"));
    }
    if !matches!(manifest.entry.transport.as_str(), "http" | "stdio") {
        return Err(legacy_invalid(
            "legacy plugin entry transport must be http or stdio",
        ));
    }
    if let Some(runtime) = &manifest.entry.runtime {
        if runtime.is_empty()
            || runtime.len() > 64
            || !runtime
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
            || !runtime
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        {
            return Err(legacy_invalid(
                "legacy plugin entry runtime must be a bare command name",
            ));
        }
    }
    if manifest
        .description
        .as_ref()
        .is_some_and(|text| text.len() > 2000)
    {
        return Err(legacy_invalid(
            "legacy plugin description is too long (max 2000 bytes)",
        ));
    }

    // Old effective permissions: declared `permissions` + implied `storage:read`
    // for storage plugins + old `capabilities` requests with their scopes.
    let mut declared = Vec::new();
    let mut names = BTreeSet::new();
    for permission in &manifest.permissions {
        if !matches!(permission.as_str(), "storage:read" | "network") {
            return Err(legacy_invalid(format!(
                "unknown legacy plugin permission {permission:?}"
            )));
        }
        if !names.insert(permission.clone()) {
            return Err(legacy_invalid(format!(
                "duplicate legacy plugin permission {permission:?}"
            )));
        }
        declared.push(permission.clone());
    }
    let mut capabilities = Vec::new();
    let mut capability_names = BTreeSet::new();
    for capability in &manifest.capabilities {
        if FORBIDDEN_PERMISSIONS.contains(&capability.name.as_str()) {
            return Err(legacy_invalid(format!(
                "legacy plugin capability {:?} is forbidden",
                capability.name
            )));
        }
        if !matches!(
            capability.name.as_str(),
            "fs.read"
                | "net.fetch"
                | "secret.use"
                | "schedule.request"
                | "catalog.write"
                | "blob.read"
                | "blob.write"
        ) {
            return Err(legacy_invalid(format!(
                "unknown legacy plugin capability {:?}",
                capability.name
            )));
        }
        // Same deep scope rules as the sidecar validator (read-only). This is
        // only reached by the unified `inspect`/`preview` adapter; the old CLI
        // inspect command keeps its own parser and error text.
        validate_capability_scope(
            &capability.name,
            capability.scope.as_ref(),
            &format!("legacy plugin capability {:?}", capability.name),
        )?;
        if !capability_names.insert(capability.name.clone()) {
            return Err(legacy_invalid(format!(
                "duplicate legacy plugin capability {:?}",
                capability.name
            )));
        }
        capabilities.push(LegacyCapabilityRequest {
            name: capability.name.clone(),
            scope: capability.scope.clone().filter(|scope| !scope.is_null()),
        });
    }
    let mut permissions: BTreeMap<String, Permission> = BTreeMap::new();
    for permission in &declared {
        permissions.insert(
            permission.clone(),
            Permission {
                name: permission.clone(),
                scope: None,
            },
        );
    }
    for capability in &capabilities {
        permissions.insert(
            capability.name.clone(),
            Permission {
                name: capability.name.clone(),
                scope: capability.scope.clone(),
            },
        );
    }
    permissions
        .entry("storage:read".to_string())
        .or_insert_with(|| Permission {
            name: "storage:read".to_string(),
            scope: None,
        });
    let mut effective_names: Vec<String> = permissions.keys().cloned().collect();
    effective_names.sort();

    let icon = match &manifest.icon {
        None => None,
        Some(icon) => {
            validate_legacy_icon(icon, sizes).map_err(legacy_invalid)?;
            Some(icon.clone())
        }
    };

    let component = Component {
        id: manifest.id.clone(),
        title: Some(LocalizedText {
            en: manifest.name.clone(),
            zh: None,
        }),
        description: manifest.description.as_ref().map(|text| LocalizedText {
            en: text.clone(),
            zh: None,
        }),
        group: "legacy".to_string(),
        required: true,
        roles: vec![Role::Server, Role::Desktop],
        runtime: RuntimeKind::Process,
        host_api: HostApi {
            min: "0.0.0".to_string(),
            max: "999.999.999".to_string(),
        },
        platforms: None,
        arch: None,
        entry: Entry {
            program: Some(manifest.entry.program.clone()),
            path: None,
            args: manifest.entry.args.clone(),
            interpreter: manifest.entry.runtime.clone(),
            transport: Some(manifest.entry.transport.clone()),
        },
        provides: vec![ProvidedCapability {
            capability: "storage.provider".to_string(),
            version: "1.0.0".to_string(),
        }],
        requires: Vec::new(),
        permissions: permissions.into_values().collect(),
        conflicts: Vec::new(),
        icon,
    };
    Ok(ParsedPackage {
        format: PackageFormat::LegacyPlugin,
        id: manifest.id,
        version: manifest.version,
        publisher: None,
        digest,
        components: vec![component],
        conflicts: Vec::new(),
        manifest: None,
        legacy: Some(LegacyInfo::Plugin {
            kind: manifest.kind,
            permissions: effective_names,
            capabilities,
        }),
    })
}

fn validate_legacy_icon(
    icon: &str,
    sizes: &BTreeMap<String, u64>,
) -> std::result::Result<(), String> {
    if !safe_relative_path(icon) {
        return Err(format!("legacy plugin icon {icon:?} is not a safe path"));
    }
    let extension = icon.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(extension.as_str(), "svg" | "png" | "webp") {
        return Err(format!(
            "legacy plugin icon {icon:?} must be .svg, .png or .webp"
        ));
    }
    let Some(size) = sizes.get(icon) else {
        return Err(format!("legacy plugin icon {icon:?} is not in the package"));
    };
    if *size > MAX_ICON_BYTES {
        return Err(format!(
            "legacy plugin icon {icon:?} exceeds {MAX_ICON_BYTES} bytes"
        ));
    }
    Ok(())
}

fn legacy_experience_invalid(message: impl Into<String>) -> PackageError {
    PackageError::new("legacy_experience_invalid", message)
}

fn adapt_legacy_experience(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    bytes: &[u8],
    digest: String,
) -> Result<ParsedPackage> {
    let manifest = localreel_experience::Manifest::parse(bytes)
        .map_err(|error| legacy_experience_invalid(error.wire()))?;
    // The old loader verifies resources and the entry document (for bundles
    // too) before anything is listed; keep that read-only behavior.
    for resource in &manifest.resources {
        let data = read_archive_entry(archive, &resource.path).map_err(|_| {
            legacy_experience_invalid(format!(
                "resource_missing: resource {:?} is missing",
                resource.path
            ))
        })?;
        if data.len() as u64 != resource.bytes {
            return Err(legacy_experience_invalid(format!(
                "bytes_mismatch: {} is {} bytes, the manifest says {}",
                resource.path,
                data.len(),
                resource.bytes
            )));
        }
        if !digest_bytes(&data).eq_ignore_ascii_case(&resource.sha256) {
            return Err(legacy_experience_invalid(format!(
                "resource_digest_mismatch: {} does not match its digest",
                resource.path
            )));
        }
    }
    let document_bytes = read_archive_entry(archive, &manifest.entry).map_err(|_| {
        legacy_experience_invalid(format!(
            "entry_missing: entry {:?} is missing",
            manifest.entry
        ))
    })?;
    let document = localreel_experience::Document::parse(&document_bytes)
        .map_err(|error| legacy_experience_invalid(error.wire()))?;
    if document.id != manifest.id {
        return Err(legacy_experience_invalid(format!(
            "document_json: document id {:?} does not match manifest id {:?}",
            document.id, manifest.id
        )));
    }

    let kind = match manifest.kind {
        localreel_experience::Kind::Experience => "experience",
        localreel_experience::Kind::Bundle => "bundle",
    };
    let mapped_conflicts: Vec<Conflict> = manifest
        .conflicts
        .iter()
        .map(|id| Conflict {
            id: id.clone(),
            range: "*".to_string(),
        })
        .collect();
    let legacy_requires: Vec<LegacyDependency> = manifest
        .requires
        .iter()
        .map(|dependency| LegacyDependency {
            id: dependency.id.clone(),
            range: dependency.range.clone(),
        })
        .collect();
    let legacy_bundle: Option<Vec<LegacyBundleMember>> = manifest.bundle.as_ref().map(|bundle| {
        bundle
            .members
            .iter()
            .map(|member| LegacyBundleMember {
                id: member.id.clone(),
                version: member.version.clone(),
            })
            .collect()
    });

    if manifest.kind == localreel_experience::Kind::Bundle {
        return Ok(ParsedPackage {
            format: PackageFormat::LegacyExperience,
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            publisher: manifest.publisher.clone(),
            digest,
            components: Vec::new(),
            conflicts: mapped_conflicts,
            manifest: None,
            legacy: Some(LegacyInfo::Experience {
                kind: kind.to_string(),
                requires: legacy_requires,
                conflicts: manifest.conflicts.clone(),
                bundle: legacy_bundle,
            }),
        });
    }

    let roles: Vec<Role> = manifest
        .platforms
        .iter()
        .filter_map(|platform| match platform.as_str() {
            "android" => Some(Role::Android),
            "ios" => Some(Role::Ios),
            _ => None,
        })
        .collect();
    let title = Some(LocalizedText {
        en: manifest.name.en.clone(),
        zh: manifest.name.zh.clone(),
    });
    let description = manifest.description.as_ref().map(|text| LocalizedText {
        en: text.en.clone(),
        zh: text.zh.clone(),
    });
    let component = Component {
        id: manifest.id.clone(),
        title,
        description,
        group: "legacy".to_string(),
        required: true,
        roles,
        runtime: RuntimeKind::Declarative,
        host_api: HostApi {
            min: manifest.host.min.clone(),
            max: manifest.host.max.clone(),
        },
        platforms: Some(manifest.platforms.clone()),
        arch: None,
        entry: Entry {
            program: None,
            path: Some(manifest.entry.clone()),
            args: Vec::new(),
            interpreter: None,
            transport: None,
        },
        provides: Vec::new(),
        requires: manifest
            .capabilities
            .iter()
            .map(|capability| Requirement {
                capability: capability.clone(),
                range: "*".to_string(),
                optional: false,
                source: Some("local".to_string()),
            })
            .collect(),
        permissions: manifest
            .permissions
            .iter()
            .map(|name| Permission {
                name: name.clone(),
                scope: None,
            })
            .collect(),
        conflicts: Vec::new(),
        icon: manifest.icon.clone(),
    };
    Ok(ParsedPackage {
        format: PackageFormat::LegacyExperience,
        id: manifest.id.clone(),
        version: manifest.version.clone(),
        publisher: manifest.publisher.clone(),
        digest,
        components: vec![component],
        conflicts: mapped_conflicts,
        manifest: None,
        legacy: Some(LegacyInfo::Experience {
            kind: kind.to_string(),
            requires: legacy_requires,
            conflicts: manifest.conflicts.clone(),
            bundle: legacy_bundle,
        }),
    })
}
