//! Distribution of declarative Android experience packages.
//!
//! Administrators upload a package; the server verifies it with
//! [`localreel_experience`] (legacy `.lrexp`) or [`localreel_package`] (unified
//! `.lrplug`) and records the result in a revisioned catalog. Every signed-in
//! account may then read the catalog and download an artifact; nobody but an
//! administrator may publish, withdraw or delete one.
//!
//! The catalog is a single JSON file under `<data>/extensions/`, written under a
//! process mutex. That is enough for a library on one machine and it keeps the
//! published state inspectable without opening the database.
//!
//! Legacy compatibility is deliberate (T11/11a):
//!
//! - `GET /api/v1/extensions/catalog` without `include=unified` is unchanged and
//!   never lists unified packages; legacy `.lrexp` endpoints (`/document`,
//!   `/assets/*path`, `/artifact`, `/events`, admin inspect/publish) keep their
//!   old fields and errors;
//! - unified packages are only visible through the opt-in `include=unified`
//!   catalog fields and the new endpoints (`POST /extensions/preview`,
//!   `/components/:component/document`, `/components/:component/assets/*path`);
//! - an unsigned unified package may be published by an administrator and is
//!   reported as `unverified`; when a detached signature is supplied
//!   (`X-LocalReel-Signature`) it must verify against the configured trusted
//!   publisher keys (`Config::publishers`, the `[[publishers]]` table) or the
//!   publish is refused;
//! - preview is a pure read: it never writes the catalog, installs, grants or
//!   records a device choice.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use localreel_experience::{ExperienceError, Package};
use localreel_kernel::config::PluginPublisherConfig;
use localreel_media::CurrentUser;
use localreel_package::{
    Environment, PackageFormat, Preview, Role as PackageRole, RuntimeKind, Trust,
    TrustedPublisherKey,
};

use crate::error::ApiError;
use crate::state::AppState;

/// How many revision events the catalog keeps. Old enough for a phone that was
/// offline for a week; bounded so the file cannot grow without limit.
const MAX_EVENTS: usize = 500;
/// Storage format marker for a legacy `.lrexp` catalog entry. Old
/// `catalog.json` files have no `format` field and read as this value.
const FORMAT_LEGACY: &str = "legacy";
/// Storage format marker for a unified `.lrplug` catalog entry: the package
/// manifest's `format` value.
const FORMAT_UNIFIED: &str = "localreel.package";
/// Largest accepted `POST /extensions/preview` request body (1 MiB).
const MAX_PREVIEW_BODY_BYTES: usize = 1024 * 1024;
/// Preview environment list limits (T11 contract §3.1.1 B).
const MAX_PREVIEW_HOST_CAPABILITIES: usize = 256;
const MAX_PREVIEW_PAIRED_SERVICES: usize = 256;
const MAX_PREVIEW_INSTALLED: usize = 256;
const MAX_PREVIEW_GRANTS: usize = 1024;
const MAX_PREVIEW_RUNTIMES: usize = 8;
const MAX_PREVIEW_DENIED: usize = 1024;
/// Largest package the unified inspector accepts (64 MiB, the library limit).
const UNIFIED_MAX_PACKAGE_BYTES: usize = localreel_package::MAX_PACKAGE_BYTES as usize;
/// Optional detached-signature request header on admin inspect/publish.
const SIGNATURE_HEADER: &str = "x-localreel-signature";

fn default_entry_format() -> String {
    FORMAT_LEGACY.to_string()
}

fn is_legacy_format(format: &str) -> bool {
    format == FORMAT_LEGACY
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub version: String,
    pub kind: String,
    pub digest: String,
    pub bytes: u64,
    /// The manifest as published, including the localized name and the
    /// capability and permission lists the phone shows before installing.
    pub manifest: Value,
    /// The parsed document, so the phone does not need a zip reader.
    pub document: Value,
    pub published_at: i64,
    pub published_by: String,
    /// `published` or `withdrawn`. A withdrawn package stays listed so a phone
    /// can tell "retracted" from "never existed" and stop offering it.
    pub status: String,
    #[serde(default)]
    pub withdrawn_at: Option<i64>,
    /// Storage format: absent/`legacy` for `.lrexp`, `localreel.package` for a
    /// unified `.lrplug`. Omitted when serialized for legacy entries so a
    /// legacy-only `catalog.json` stays byte-compatible.
    #[serde(
        default = "default_entry_format",
        skip_serializing_if = "is_legacy_format"
    )]
    pub format: String,
    /// Detached Ed25519 signature over the package digest, hex, for a signed
    /// unified package. Not a secret: it is only used to rebuild trust for
    /// previews and to report signature state. `None` for legacy and unsigned
    /// unified entries. Omitted from serialized legacy entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl Entry {
    pub fn is_published(&self) -> bool {
        self.status == "published"
    }

    /// Whether this catalog entry stores a unified `.lrplug` package.
    pub fn is_unified(&self) -> bool {
        self.format == FORMAT_UNIFIED
    }

    /// Whether this catalog entry stores a legacy `.lrexp` package.
    pub fn is_legacy(&self) -> bool {
        !self.is_unified()
    }

    /// The catalog record, without the document body. The phone fetches the
    /// document separately so the catalog stays small on a slow link.
    ///
    /// Legacy entries keep the exact old field set. Unified entries use
    /// [`Entry::unified_catalog_summary`] instead and never masquerade as a
    /// legacy entry for old clients.
    fn summary(&self) -> Value {
        if self.is_unified() {
            return self.unified_catalog_summary();
        }
        self.legacy_summary()
    }

    /// The legacy `.lrexp` catalog record: field set and values unchanged.
    fn legacy_summary(&self) -> Value {
        json!({
            "id": self.id,
            "version": self.version,
            "kind": self.kind,
            "digest": self.digest,
            "bytes": self.bytes,
            "name": self.manifest.get("name").cloned().unwrap_or(Value::Null),
            "description": self.manifest.get("description").cloned().unwrap_or(Value::Null),
            "publisher": self.manifest.get("publisher").cloned().unwrap_or(Value::Null),
            "license": self.manifest.get("license").cloned().unwrap_or(Value::Null),
            "capabilities": self.manifest.get("capabilities").cloned().unwrap_or(json!([])),
            "permissions": self.manifest.get("permissions").cloned().unwrap_or(json!([])),
            "requires": self.manifest.get("requires").cloned().unwrap_or(json!([])),
            "conflicts": self.manifest.get("conflicts").cloned().unwrap_or(json!([])),
            "platforms": self.manifest.get("platforms").cloned().unwrap_or(json!([])),
            "host": self.manifest.get("host").cloned().unwrap_or(Value::Null),
            "icon": self.manifest.get("icon").cloned().unwrap_or(Value::Null),
            "has_icon": self.manifest.get("icon").is_some(),
            "members": self
                .manifest
                .get("bundle")
                .and_then(|bundle| bundle.get("members"))
                .cloned()
                .unwrap_or(json!([])),
            "published_at": self.published_at,
            "published_by": self.published_by,
            "status": self.status,
            "artifact_url": format!("/api/v1/extensions/{}/{}/artifact", self.id, self.version),
            "document_url": format!("/api/v1/extensions/{}/{}/document", self.id, self.version),
        })
    }

    /// The public summary of a published unified package (opt-in catalog
    /// `unified[]`): public metadata and component declarations only, never a
    /// document body, server path or key.
    fn unified_catalog_summary(&self) -> Value {
        let Some(manifest) = entry_manifest(self) else {
            // A published entry always carries a validated manifest. Keep the
            // response honest and minimal if the catalog was edited by hand.
            return json!({
                "id": self.id,
                "version": self.version,
                "format": FORMAT_UNIFIED,
                "kind": self.kind,
                "digest": self.digest,
                "bytes": self.bytes,
                "status": self.status,
                "published_at": self.published_at,
                "published_by": self.published_by,
                "artifact_url": artifact_url(&self.id, &self.version),
                "preview_url": PREVIEW_URL,
                "components": [],
            });
        };
        let mut components: Vec<Value> = manifest
            .components
            .iter()
            .map(unified_component_summary)
            .collect();
        components.sort_by(|left, right| {
            left["id"]
                .as_str()
                .unwrap_or("")
                .cmp(right["id"].as_str().unwrap_or(""))
        });
        let mut roles: Vec<PackageRole> = manifest
            .components
            .iter()
            .flat_map(|component| component.roles.iter().copied())
            .collect();
        roles.sort();
        roles.dedup();
        let roles: Vec<&str> = roles.iter().map(PackageRole::as_str).collect();
        let mut permissions: Vec<String> = manifest
            .components
            .iter()
            .flat_map(|component| component.permissions.iter().map(|item| item.name.clone()))
            .collect();
        permissions.sort();
        permissions.dedup();
        let mut conflicts = manifest.conflicts.clone();
        conflicts.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.range.cmp(&right.range))
        });
        let conflicts: Vec<Value> = conflicts
            .iter()
            .map(|conflict| serde_json::to_value(conflict).unwrap_or(Value::Null))
            .collect();
        let kind = unified_kind(&manifest);
        let format = manifest.format.clone();
        let format_version = manifest.format_version;
        json!({
            "id": self.id,
            "version": self.version,
            "format": format,
            "format_version": format_version,
            "kind": kind,
            "digest": self.digest,
            "bytes": self.bytes,
            "name": manifest.name,
            "description": manifest.description,
            "publisher": manifest.publisher,
            "license": manifest.license,
            "roles": roles,
            "permissions": permissions,
            "conflicts": conflicts,
            "components": components,
            "status": self.status,
            "published_at": self.published_at,
            "published_by": self.published_by,
            "artifact_url": artifact_url(&self.id, &self.version),
            "preview_url": PREVIEW_URL,
        })
    }

    /// The administrator-facing summary of a unified entry: the public summary
    /// plus the old admin fields (filled sensibly) and the signature state.
    /// The returned object is also what publish/withdraw return as `entry`.
    fn unified_admin_summary(&self, signature_state: &str) -> Value {
        let manifest = entry_manifest(self);
        let mut summary = self.unified_catalog_summary();
        let (capabilities, platforms) = match &manifest {
            Some(manifest) => {
                let mut capabilities: Vec<String> = manifest
                    .components
                    .iter()
                    .flat_map(|component| {
                        component
                            .requires
                            .iter()
                            .map(|requirement| requirement.capability.clone())
                    })
                    .collect();
                capabilities.sort();
                capabilities.dedup();
                let mut platforms: Vec<String> = manifest
                    .components
                    .iter()
                    .filter_map(|component| component.platforms.as_ref())
                    .flatten()
                    .cloned()
                    .collect();
                platforms.sort();
                platforms.dedup();
                (capabilities, platforms)
            }
            None => (Vec::new(), Vec::new()),
        };
        let object = summary.as_object_mut().expect("summary is an object");
        object.insert("signature".to_string(), json!(signature_state));
        object.insert("capabilities".to_string(), json!(capabilities));
        object.insert("requires".to_string(), json!([]));
        object.insert("platforms".to_string(), json!(platforms));
        object.insert("host".to_string(), Value::Null);
        object.insert("icon".to_string(), Value::Null);
        object.insert("has_icon".to_string(), json!(false));
        object.insert("members".to_string(), json!([]));
        object.insert("withdrawn_at".to_string(), json!(self.withdrawn_at));
        summary
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub revision: u64,
    /// `published`, `withdrawn` or `removed`.
    pub kind: String,
    pub id: String,
    pub version: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub server_id: String,
    pub revision: u64,
    pub entries: Vec<Entry>,
    pub events: Vec<Event>,
}

impl Catalog {
    fn empty(server_id: String) -> Self {
        Self {
            server_id,
            revision: 0,
            entries: Vec::new(),
            events: Vec::new(),
        }
    }

    fn find(&self, id: &str, version: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.id == id && entry.version == version)
    }

    fn bump(&mut self, kind: &str, id: &str, version: &str, at: i64) {
        self.revision += 1;
        self.events.push(Event {
            revision: self.revision,
            kind: kind.to_string(),
            id: id.to_string(),
            version: version.to_string(),
            at,
        });
        if self.events.len() > MAX_EVENTS {
            let drop = self.events.len() - MAX_EVENTS;
            self.events.drain(0..drop);
        }
    }
}

/// The published package catalog for one server data directory.
pub struct Store {
    root: PathBuf,
    lock: Mutex<()>,
    changes: tokio::sync::watch::Sender<u64>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Store")
            .field("root", &self.root)
            .finish()
    }
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("extensions"),
            lock: Mutex::new(()),
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn catalog_path(&self) -> PathBuf {
        self.root.join("catalog.json")
    }

    fn packages_dir(&self) -> PathBuf {
        self.root.join("packages")
    }

    pub fn package_path(&self, id: &str, version: &str) -> PathBuf {
        self.packages_dir()
            .join(id)
            .join(format!("{version}.lrexp"))
    }

    /// On-disk path of a unified `.lrplug` package.
    pub fn unified_package_path(&self, id: &str, version: &str) -> PathBuf {
        self.packages_dir()
            .join(id)
            .join(format!("{version}.lrplug"))
    }

    /// On-disk path of the stored bytes for an entry, chosen by its format.
    fn entry_package_path(&self, entry: &Entry) -> PathBuf {
        if entry.is_unified() {
            self.unified_package_path(&entry.id, &entry.version)
        } else {
            self.package_path(&entry.id, &entry.version)
        }
    }

    /// Read the catalog, creating the server's stable identity on first use.
    pub fn read(&self) -> Result<Catalog, ApiError> {
        let path = self.catalog_path();
        if !path.exists() {
            let server_id = self.ensure_server_id()?;
            return Ok(Catalog::empty(server_id));
        }
        let bytes = std::fs::read(&path).map_err(|error| {
            ApiError::internal(format!("cannot read the extension catalog: {error}"))
        })?;
        serde_json::from_slice(&bytes).map_err(|error| {
            ApiError::internal(format!("the extension catalog is damaged: {error}"))
        })
    }

    fn write(&self, catalog: &Catalog) -> Result<(), ApiError> {
        std::fs::create_dir_all(&self.root).map_err(|error| {
            ApiError::internal(format!("cannot create the extension directory: {error}"))
        })?;
        let temporary = self.root.join("catalog.json.tmp");
        let body = serde_json::to_vec_pretty(catalog)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        std::fs::write(&temporary, body).map_err(|error| {
            ApiError::internal(format!("cannot write the extension catalog: {error}"))
        })?;
        std::fs::rename(&temporary, self.catalog_path()).map_err(|error| {
            ApiError::internal(format!("cannot replace the extension catalog: {error}"))
        })?;
        self.changes.send_replace(catalog.revision);
        Ok(())
    }

    fn ensure_server_id(&self) -> Result<String, ApiError> {
        let path = self.root.join("server-id");
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        std::fs::create_dir_all(&self.root).map_err(|error| {
            ApiError::internal(format!("cannot create extensions dir: {error}"))
        })?;
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::write(&path, format!("{id}\n"))
            .map_err(|error| ApiError::internal(format!("cannot write server id: {error}")))?;
        Ok(id)
    }

    /// Verify and publish a package body (legacy-compatible entry point: no
    /// detached signature and no trusted publisher keys).
    pub fn publish(&self, bytes: &[u8], actor: &str, replace: bool) -> Result<Entry, ApiError> {
        self.publish_with_signature(
            bytes,
            actor,
            replace,
            None,
            &[],
            localreel_kernel::time::now_secs(),
        )
    }

    /// Verify and publish a package body, dispatching on the package format.
    ///
    /// Legacy `.lrexp` uploads keep the old loader and error text; unified
    /// `.lrplug` uploads are fully validated by `localreel_package::inspect_bytes`
    /// and, when a detached signature is supplied, it must verify against
    /// `publishers` before anything is written. `now` is the evaluation time
    /// for publisher key expiry.
    pub fn publish_with_signature(
        &self,
        bytes: &[u8],
        actor: &str,
        replace: bool,
        signature: Option<&str>,
        publishers: &[PluginPublisherConfig],
        now: i64,
    ) -> Result<Entry, ApiError> {
        if bytes.is_empty() {
            return Err(ApiError::bad_request("the request body is empty"));
        }
        let format = upload_format(bytes);
        let limit = match format {
            UploadFormat::Unified => localreel_package::MAX_PACKAGE_BYTES,
            UploadFormat::Legacy => localreel_experience::manifest::MAX_PACKAGE_BYTES,
        };
        if bytes.len() as u64 > limit {
            return Err(ApiError::payload_too_large(
                "the package is larger than the limit",
            ));
        }
        std::fs::create_dir_all(self.root.join(".uploads"))
            .map_err(|error| ApiError::internal(format!("cannot create upload dir: {error}")))?;
        let temporary = self
            .root
            .join(".uploads")
            .join(format!("{}.upload", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, bytes)
            .map_err(|error| ApiError::internal(format!("cannot store the upload: {error}")))?;
        let result = match format {
            UploadFormat::Unified => {
                self.publish_unified_file(&temporary, actor, replace, signature, publishers, now)
            }
            UploadFormat::Legacy => self.publish_file(&temporary, actor, replace),
        };
        let _ = std::fs::remove_file(&temporary);
        result
    }

    fn publish_file(&self, path: &Path, actor: &str, replace: bool) -> Result<Entry, ApiError> {
        let package: Package = localreel_experience::load(path).map_err(invalid)?;
        let manifest = serde_json::to_value(&package.manifest)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let document = serde_json::to_value(&package.document)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let size = std::fs::metadata(path)
            .map_err(|error| ApiError::internal(error.to_string()))?
            .len();

        let _guard = self.lock.lock().expect("extension catalog mutex");
        let mut catalog = self.read()?;
        let previous = catalog
            .find(&package.manifest.id, &package.manifest.version)
            .cloned();
        if let Some(existing) = &previous {
            match existing_decision(existing, FORMAT_LEGACY, &package.digest, replace)? {
                ExistingAction::ReturnExisting => return Ok(existing.clone()),
                ExistingAction::Replace => {}
            }
        }

        let destination = self.package_path(&package.manifest.id, &package.manifest.version);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                ApiError::internal(format!("cannot create the package directory: {error}"))
            })?;
        }
        // Copy rather than rename: the upload may be on another volume.
        std::fs::copy(path, &destination)
            .map_err(|error| ApiError::internal(format!("cannot store the package: {error}")))?;

        let now = localreel_kernel::time::now_secs();
        let entry = Entry {
            id: package.manifest.id.clone(),
            version: package.manifest.version.clone(),
            kind: format!("{:?}", package.manifest.kind).to_lowercase(),
            digest: package.digest.clone(),
            bytes: size,
            manifest,
            document,
            published_at: now,
            published_by: actor.to_string(),
            status: "published".to_string(),
            withdrawn_at: None,
            format: FORMAT_LEGACY.to_string(),
            signature: None,
        };
        catalog
            .entries
            .retain(|item| !(item.id == entry.id && item.version == entry.version));
        catalog.entries.push(entry.clone());
        catalog.entries.sort_by(|a, b| {
            a.id.cmp(&b.id).then_with(|| {
                localreel_experience::semver::Version::parse(&a.version)
                    .cmp(&localreel_experience::semver::Version::parse(&b.version))
            })
        });
        catalog.bump("published", &entry.id, &entry.version, now);
        self.write(&catalog)?;
        // A replaced unified file is removed only after the catalog points at
        // the legacy package, so a failed write never leaves a dangling entry.
        if let Some(previous) = previous {
            if previous.is_unified() {
                let old_path = self.unified_package_path(&previous.id, &previous.version);
                let _ = std::fs::remove_file(old_path);
            }
        }
        Ok(entry)
    }

    fn publish_unified_file(
        &self,
        path: &Path,
        actor: &str,
        replace: bool,
        signature: Option<&str>,
        publishers: &[PluginPublisherConfig],
        now: i64,
    ) -> Result<Entry, ApiError> {
        let bytes = std::fs::read(path).map_err(|error| {
            tracing::error!(error = %error, "cannot read the uploaded unified package");
            ApiError::internal("cannot read the uploaded package")
        })?;
        let parsed = localreel_package::inspect_bytes(&bytes).map_err(unified_invalid)?;
        if parsed.format != PackageFormat::Unified {
            return Err(unified_invalid(localreel_package::PackageError::new(
                "format_unsupported",
                "the upload is not a unified package",
            )));
        }
        let manifest = parsed
            .manifest
            .clone()
            .ok_or_else(|| ApiError::internal("the validated unified package has no manifest"))?;
        let signature_hex = signature
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);
        if let Some(signature) = &signature_hex {
            let state = signature_state_for_digest(
                &parsed.digest,
                &manifest.publisher,
                Some(signature),
                publishers,
                now,
            );
            if state != "verified" {
                return Err(unified_signature_rejected(state));
            }
        }
        let manifest_value = serde_json::to_value(&manifest)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let size = bytes.len() as u64;

        let _guard = self.lock.lock().expect("extension catalog mutex");
        let mut catalog = self.read()?;
        let previous = catalog.find(&manifest.id, &manifest.version).cloned();
        if let Some(existing) = &previous {
            match existing_decision(existing, FORMAT_UNIFIED, &parsed.digest, replace)? {
                ExistingAction::ReturnExisting => return Ok(existing.clone()),
                ExistingAction::Replace => {}
            }
        }

        let destination = self.unified_package_path(&manifest.id, &manifest.version);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                ApiError::internal(format!("cannot create the package directory: {error}"))
            })?;
        }
        // Copy rather than rename: the upload may be on another volume.
        std::fs::copy(path, &destination).map_err(|error| {
            tracing::error!(error = %error, "cannot store the unified package");
            ApiError::internal("cannot store the package")
        })?;

        let entry = Entry {
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            kind: unified_kind(&manifest).to_string(),
            digest: parsed.digest.clone(),
            bytes: size,
            manifest: manifest_value,
            document: Value::Null,
            published_at: now,
            published_by: actor.to_string(),
            status: "published".to_string(),
            withdrawn_at: None,
            format: FORMAT_UNIFIED.to_string(),
            signature: signature_hex,
        };
        catalog
            .entries
            .retain(|item| !(item.id == entry.id && item.version == entry.version));
        catalog.entries.push(entry.clone());
        catalog.entries.sort_by(|a, b| {
            a.id.cmp(&b.id).then_with(|| {
                localreel_experience::semver::Version::parse(&a.version)
                    .cmp(&localreel_experience::semver::Version::parse(&b.version))
            })
        });
        catalog.bump("published", &entry.id, &entry.version, now);
        self.write(&catalog)?;
        // A replaced legacy file is removed only after the catalog points at
        // the unified package, so a failed write never leaves a dangling entry.
        if let Some(previous) = previous {
            if previous.format != FORMAT_UNIFIED {
                let old_path = self.package_path(&previous.id, &previous.version);
                let _ = std::fs::remove_file(old_path);
            }
        }
        Ok(entry)
    }

    pub fn withdraw(&self, id: &str, version: &str) -> Result<Entry, ApiError> {
        let _guard = self.lock.lock().expect("extension catalog mutex");
        let mut catalog = self.read()?;
        let now = localreel_kernel::time::now_secs();
        let Some(entry) = catalog
            .entries
            .iter_mut()
            .find(|entry| entry.id == id && entry.version == version)
        else {
            return Err(ApiError::not_found(format!("extension {id} {version}")));
        };
        if entry.status == "withdrawn" {
            return Ok(entry.clone());
        }
        entry.status = "withdrawn".to_string();
        entry.withdrawn_at = Some(now);
        let withdrawn = entry.clone();
        catalog.bump("withdrawn", id, version, now);
        self.write(&catalog)?;
        Ok(withdrawn)
    }

    pub fn remove(&self, id: &str, version: &str) -> Result<(), ApiError> {
        let _guard = self.lock.lock().expect("extension catalog mutex");
        let mut catalog = self.read()?;
        let before = catalog.entries.len();
        catalog
            .entries
            .retain(|entry| !(entry.id == id && entry.version == version));
        if catalog.entries.len() == before {
            return Err(ApiError::not_found(format!("extension {id} {version}")));
        }
        let now = localreel_kernel::time::now_secs();
        catalog.bump("removed", id, version, now);
        self.write(&catalog)?;
        // One `(id, version)` key can only have one stored format at a time;
        // remove both candidate files so a replaced format never leaves an
        // orphan behind.
        for path in [
            self.package_path(id, version),
            self.unified_package_path(id, version),
        ] {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    pub fn artifact_path(&self, id: &str, version: &str) -> Result<PathBuf, ApiError> {
        let catalog = self.read()?;
        let Some(entry) = catalog.find(id, version) else {
            return Err(ApiError::not_found(format!("extension {id} {version}")));
        };
        if !entry.is_published() {
            return Err(ApiError::not_found(format!(
                "extension {id} {version} was withdrawn"
            )));
        }
        let path = self.entry_package_path(entry);
        if !path.exists() {
            return Err(ApiError::internal(format!(
                "the published package {id} {version} is missing from disk"
            )));
        }
        Ok(path)
    }

    pub fn document(&self, id: &str, version: &str) -> Result<Value, ApiError> {
        let catalog = self.read()?;
        let Some(entry) = catalog.find(id, version) else {
            return Err(ApiError::not_found(format!("extension {id} {version}")));
        };
        if !entry.is_published() {
            return Err(ApiError::not_found(format!(
                "extension {id} {version} was withdrawn"
            )));
        }
        if entry.is_unified() {
            // Old clients must not mistake a unified package for a legacy one;
            // the legacy `/document` route only serves `.lrexp` entries.
            return Err(ApiError::not_found(format!(
                "extension {id} {version} has no legacy document"
            )));
        }
        Ok(entry.document.clone())
    }

    pub fn asset(
        &self,
        id: &str,
        version: &str,
        path: &str,
    ) -> Result<(Vec<u8>, String), ApiError> {
        let catalog = self.read()?;
        let Some(entry) = catalog.find(id, version) else {
            return Err(ApiError::not_found(format!("extension {id} {version}")));
        };
        if !entry.is_published() {
            return Err(ApiError::not_found(format!(
                "extension {id} {version} was withdrawn"
            )));
        }
        if entry.is_unified() {
            // Legacy assets are resources of an `.lrexp`; unified assets are
            // served per component under `/components/:component/assets/*path`.
            return Err(ApiError::not_found(format!(
                "extension {id} {version} has no legacy assets"
            )));
        }
        let package_path = self.package_path(id, version);
        let bytes = localreel_experience::read_resource(&package_path, path)
            .map_err(|_| ApiError::not_found(format!("asset {path}")))?;
        Ok((bytes, mime_of(path)))
    }

    /// A published entry by key: 404 when it does not exist or was withdrawn.
    fn published_entry(&self, id: &str, version: &str) -> Result<Entry, ApiError> {
        let catalog = self.read()?;
        let Some(entry) = catalog.find(id, version) else {
            return Err(ApiError::not_found(format!("extension {id} {version}")));
        };
        if !entry.is_published() {
            return Err(ApiError::not_found(format!(
                "extension {id} {version} was withdrawn"
            )));
        }
        Ok(entry.clone())
    }

    /// Read and re-verify the stored bytes of a published unified entry.
    ///
    /// The catalog digest is authoritative: bytes on disk that no longer match
    /// it (or no longer inspect as a unified package) are a server-side
    /// inconsistency and never get served.
    fn read_published_unified(
        &self,
        entry: &Entry,
    ) -> Result<(Vec<u8>, localreel_package::ParsedPackage), ApiError> {
        let path = self.entry_package_path(entry);
        let bytes = std::fs::read(&path).map_err(|error| {
            tracing::error!(error = %error, id = %entry.id, version = %entry.version, "the published unified package is missing");
            ApiError::internal("the published package is unavailable")
        })?;
        let parsed = localreel_package::inspect_bytes(&bytes).map_err(|error| {
            tracing::error!(error = %error, id = %entry.id, version = %entry.version, "the published unified package no longer validates");
            ApiError::internal("the published package is damaged")
        })?;
        if parsed.format != PackageFormat::Unified || parsed.digest != entry.digest {
            tracing::error!(id = %entry.id, version = %entry.version, "the published unified package does not match its catalog digest");
            return Err(ApiError::internal(
                "the published package does not match its recorded digest",
            ));
        }
        Ok((bytes, parsed))
    }

    /// The declarative document of one component of a published unified package.
    ///
    /// Only unified packages, only published entries and only declarative
    /// components are served. The bytes are the component's `entry.path` member
    /// as published; the document was validated against the old experience
    /// document rules at publish time and is checked again here.
    pub fn component_document(
        &self,
        id: &str,
        version: &str,
        component: &str,
    ) -> Result<Vec<u8>, ApiError> {
        let entry = self.published_entry(id, version)?;
        if !entry.is_unified() {
            return Err(ApiError::not_found(format!(
                "extension {id} {version} has no unified components"
            )));
        }
        let (bytes, parsed) = self.read_published_unified(&entry)?;
        let manifest = parsed
            .manifest
            .as_ref()
            .ok_or_else(|| ApiError::internal("the published package has no manifest"))?;
        let Some(definition) = manifest
            .components
            .iter()
            .find(|candidate| candidate.id == component)
        else {
            return Err(ApiError::not_found(format!(
                "component {component} of extension {id} {version}"
            )));
        };
        if !matches!(
            definition.runtime,
            RuntimeKind::Declarative | RuntimeKind::Web
        ) {
            return Err(ApiError::not_found(format!(
                "component {component} of extension {id} {version} has no document"
            )));
        }
        let Some(path) = definition.entry.path.as_deref() else {
            return Err(ApiError::internal(
                "the declarative component has no document entry",
            ));
        };
        let document_bytes =
        localreel_package::read_member_bytes(&bytes, path).map_err(|error| {
            tracing::error!(error = %error, id = %id, version = %version, component = %component, "cannot read the published component document");
            ApiError::internal("the published component document is unavailable")
        })?;
        if path.ends_with(".flow.json") {
            localreel_package::flow::validate_flow(&document_bytes, &definition.id)
                .map_err(|_| ApiError::internal("the published media flow is invalid"))?;
            return Ok(document_bytes);
        }
        if definition.runtime == RuntimeKind::Web {
            Self::validate_web_document(&document_bytes, &definition.id).map_err(|reason| {
            tracing::error!(reason = reason, id = %id, version = %version, component = %component, "the published web component document is invalid");
            ApiError::internal("the published component document is invalid")
        })?;
            return Ok(document_bytes);
        }
        let document = localreel_experience::Document::parse(&document_bytes).map_err(|error| {
            tracing::error!(error = %error.wire(), id = %id, version = %version, component = %component, "the published component document no longer validates");
            ApiError::internal("the published component document is invalid")
        })?;
        if document.id != definition.id {
            return Err(ApiError::internal(
                "the published component document does not match its component id",
            ));
        }
        Ok(document_bytes)
    }

    /// Validate the declarative route/page document consumed by Web and Electron
    /// hosts. Only the fields the host interprets are accepted; executable URLs or
    /// arbitrary component code are never part of this format.
    fn validate_web_document(bytes: &[u8], expected_id: &str) -> Result<(), &'static str> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|_| "web document is not valid JSON")?;
        let object = value.as_object().ok_or("web document must be an object")?;
        if object.get("id").and_then(Value::as_str) != Some(expected_id) {
            return Err("web document id does not match its component");
        }
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "id" | "routes" | "start" | "pages"))
        {
            return Err("web document declares an unknown top-level field");
        }
        let routes = object
            .get("routes")
            .and_then(Value::as_array)
            .ok_or("web document routes must be an array")?;
        let route_names: Vec<&str> = routes
            .iter()
            .map(|route| route.as_str())
            .collect::<Option<Vec<_>>>()
            .ok_or("web document routes must be strings")?;
        let unique: std::collections::HashSet<&str> = route_names.iter().copied().collect();
        if route_names.is_empty() || unique.len() != route_names.len() {
            return Err("web document routes must be non-empty and unique");
        }
        let extension = route_names
            .iter()
            .all(|route| matches!(*route, "plugins" | "plugin"));
        if extension {
            if object.contains_key("start") {
                return Err("an extension center document must not declare start");
            }
        } else {
            if !route_names.iter().all(|route| {
                matches!(
                    *route,
                    "home" | "library" | "show" | "watch" | "reels" | "settings"
                )
            }) {
                return Err("web document declares an unknown route");
            }
            let start = object
                .get("start")
                .and_then(Value::as_str)
                .ok_or("main web document start must be a string")?;
            if !matches!(start, "home" | "library" | "reels") || !route_names.contains(&start) {
                return Err("web document start must be home/library/reels in its routes");
            }
        }
        if let Some(pages) = object.get("pages") {
            let pages = pages
                .as_object()
                .ok_or("web document pages must be an object")?;
            if pages.is_empty() {
                return Err("web document pages must not be empty");
            }
            fn valid_sections(value: &Value, allowed: &[&str]) -> bool {
                let Some(items) = value.as_array() else {
                    return false;
                };
                if items.is_empty() {
                    return false;
                }
                let mut seen = std::collections::HashSet::new();
                items.iter().all(|item| {
                    item.as_str()
                        .is_some_and(|section| allowed.contains(&section) && seen.insert(section))
                })
            }
            for (name, page) in pages {
                let allowed_page = if extension {
                    name == "plugins"
                } else {
                    matches!(
                        name.as_str(),
                        "home" | "library" | "reels" | "settings" | "show" | "watch"
                    )
                };
                if !allowed_page || !route_names.contains(&name.as_str()) {
                    return Err("web document declares an unknown page");
                }
                let page = page.as_object().ok_or("web page must be an object")?;
                let allowed_sections = match name.as_str() {
                    "home" => &["continue", "shows", "newest", "reels"][..],
                    "library" => &["header", "filters", "results"][..],
                    "reels" => &["feed", "navigation"][..],
                    "settings" => &["playback", "appearance", "shortcuts", "account", "about"][..],
                    "show" => &["details", "episodes"][..],
                    "watch" => &["player", "meta", "rail"][..],
                    "plugins" => &["installed", "trust", "experiences", "collections"][..],
                    _ => return Err("web document declares an unknown page"),
                };
                let expected_fields: &[&str] = if name == "home" {
                    &["sections", "desktopSections"]
                } else {
                    &["sections"]
                };
                if page.len() != expected_fields.len()
                    || !expected_fields
                        .iter()
                        .all(|field| page.contains_key(*field))
                {
                    return Err("web page declares unexpected or missing fields");
                }
                let Some(sections) = page.get("sections") else {
                    return Err("web page is missing sections");
                };
                if !valid_sections(sections, allowed_sections) {
                    return Err("web page sections are invalid");
                }
                let section_names: Vec<&str> = sections
                    .as_array()
                    .map(|items| items.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if name == "watch" && !section_names.contains(&"player") {
                    return Err("a watch page must keep its player section");
                }
                if name == "reels" && !section_names.contains(&"feed") {
                    return Err("a reels page must keep its feed section");
                }
                if name == "home" {
                    let Some(desktop) = page.get("desktopSections") else {
                        return Err("a home page must declare desktopSections");
                    };
                    if !valid_sections(desktop, &["spotlight", "continue", "recent"]) {
                        return Err("web page desktopSections are invalid");
                    }
                }
            }
        }
        Ok(())
    }

    /// One manifest-listed member of a declarative component of a published
    /// unified package.
    ///
    /// `path` is the package-relative member path verbatim (for example
    /// `assets/logo.png`). It must be a safe relative path listed in
    /// `manifest.files`; unlisted or unsafe paths are a plain 404 so the route
    /// never confirms what else exists inside the archive. The member is read
    /// in memory and never extracted to disk.
    pub fn component_asset(
        &self,
        id: &str,
        version: &str,
        component: &str,
        path: &str,
    ) -> Result<(Vec<u8>, String), ApiError> {
        let entry = self.published_entry(id, version)?;
        if !entry.is_unified() {
            return Err(ApiError::not_found(format!(
                "extension {id} {version} has no unified components"
            )));
        }
        let (bytes, parsed) = self.read_published_unified(&entry)?;
        let manifest = parsed
            .manifest
            .as_ref()
            .ok_or_else(|| ApiError::internal("the published package has no manifest"))?;
        let Some(definition) = manifest
            .components
            .iter()
            .find(|candidate| candidate.id == component)
        else {
            return Err(ApiError::not_found(format!(
                "component {component} of extension {id} {version}"
            )));
        };
        if definition.runtime != RuntimeKind::Declarative {
            return Err(ApiError::not_found(format!(
                "component {component} of extension {id} {version} has no declarative assets"
            )));
        }
        let member = localreel_package::read_member_bytes(&bytes, path).map_err(|error| {
            if matches!(error.code, "file_not_listed" | "unsafe_path") {
                ApiError::not_found(format!("asset {path}"))
            } else {
                tracing::error!(error = %error, id = %id, version = %version, component = %component, "cannot read a published component asset");
                ApiError::internal("the published asset is unavailable")
            }
        })?;
        Ok((member, member_mime_of(path)))
    }

    /// Versions of one package, newest first, including withdrawn ones.
    pub fn versions(&self, id: &str) -> Result<Vec<Entry>, ApiError> {
        let catalog = self.read()?;
        let mut entries: Vec<Entry> = catalog
            .entries
            .into_iter()
            .filter(|entry| entry.id == id)
            .collect();
        entries.sort_by(|a, b| {
            localreel_experience::semver::Version::parse(&b.version)
                .cmp(&localreel_experience::semver::Version::parse(&a.version))
        });
        if entries.is_empty() {
            return Err(ApiError::not_found(format!("extension {id}")));
        }
        Ok(entries)
    }
}

fn invalid(error: ExperienceError) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "extension_invalid", error.wire())
        .with_message_key("apiError.extensionInvalid")
}

fn mime_of(path: &str) -> String {
    match path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "json" => "application/json",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Public URL of the unified preview endpoint, advertised in unified summaries.
const PREVIEW_URL: &str = "/api/v1/extensions/preview";

fn artifact_url(id: &str, version: &str) -> String {
    format!("/api/v1/extensions/{id}/{version}/artifact")
}

fn entry_manifest(entry: &Entry) -> Option<localreel_package::Manifest> {
    serde_json::from_value::<localreel_package::Manifest>(entry.manifest.clone()).ok()
}

/// Classification used in unified summaries: a package with any declarative
/// component is an experience, anything else is a plugin package.
fn unified_kind(manifest: &localreel_package::Manifest) -> &'static str {
    if manifest
        .components
        .iter()
        .any(|component| component.runtime == RuntimeKind::Declarative)
    {
        "experience"
    } else {
        "plugin"
    }
}

fn runtime_label(runtime: RuntimeKind) -> &'static str {
    match runtime {
        RuntimeKind::Process => "process",
        RuntimeKind::Declarative => "declarative",
        RuntimeKind::Web => "web",
    }
}

/// One component in a unified summary: public declaration data only. The
/// `entry` (relative file paths) is deliberately not exposed in catalog or
/// admin summaries; component documents/assets have their own routes.
fn unified_component_summary(component: &localreel_package::Component) -> Value {
    let mut roles: Vec<PackageRole> = component.roles.clone();
    roles.sort();
    roles.dedup();
    let roles: Vec<&str> = roles.iter().map(PackageRole::as_str).collect();
    let mut permissions: Vec<String> = component
        .permissions
        .iter()
        .map(|permission| permission.name.clone())
        .collect();
    permissions.sort();
    permissions.dedup();
    // `capabilities` is the required capability names, the same meaning the
    // legacy catalog gives that field; `requires` carries the full ranges.
    let mut capabilities: Vec<String> = component
        .requires
        .iter()
        .map(|requirement| requirement.capability.clone())
        .collect();
    capabilities.sort();
    capabilities.dedup();
    let mut requires: Vec<&localreel_package::Requirement> = component.requires.iter().collect();
    requires.sort_by(|left, right| {
        left.capability
            .cmp(&right.capability)
            .then_with(|| left.range.cmp(&right.range))
    });
    let requires: Vec<Value> = requires
        .iter()
        .map(|requirement| serde_json::to_value(requirement).unwrap_or(Value::Null))
        .collect();
    let mut provides: Vec<&localreel_package::ProvidedCapability> =
        component.provides.iter().collect();
    provides.sort_by(|left, right| {
        left.capability
            .cmp(&right.capability)
            .then_with(|| left.version.cmp(&right.version))
    });
    let provides: Vec<Value> = provides
        .iter()
        .map(|provided| serde_json::to_value(provided).unwrap_or(Value::Null))
        .collect();
    let mut conflicts: Vec<&localreel_package::Conflict> = component.conflicts.iter().collect();
    conflicts.sort_by(|left, right| {
        left.id
            .cmp(&right.id)
            .then_with(|| left.range.cmp(&right.range))
    });
    let conflicts: Vec<Value> = conflicts
        .iter()
        .map(|conflict| serde_json::to_value(conflict).unwrap_or(Value::Null))
        .collect();
    let mut summary = json!({
        "id": component.id,
        "group": component.group,
        "required": component.required,
        "roles": roles,
        "runtime": runtime_label(component.runtime),
        "host_api": { "min": component.host_api.min, "max": component.host_api.max },
        "permissions": permissions,
        "capabilities": capabilities,
        "requires": requires,
        "provides": provides,
        "conflicts": conflicts,
    });
    if let Some(title) = &component.title {
        summary["title"] = serde_json::to_value(title).unwrap_or(Value::Null);
    }
    if let Some(description) = &component.description {
        summary["description"] = serde_json::to_value(description).unwrap_or(Value::Null);
    }
    if let Some(platforms) = &component.platforms {
        summary["platforms"] = json!(platforms);
    }
    if let Some(arch) = &component.arch {
        summary["arch"] = json!(arch);
    }
    summary
}

/// How an uploaded package body should be routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadFormat {
    Unified,
    Legacy,
}

/// Classify an upload without trusting the file name.
///
/// Only a manifest that clearly declares the unified `format` goes through the
/// unified inspector; everything else keeps the old `.lrexp` loader so legacy
/// error text and behavior do not drift.
fn upload_format(bytes: &[u8]) -> UploadFormat {
    match localreel_package::detect_format(bytes) {
        Ok(PackageFormat::Unified) => UploadFormat::Unified,
        Ok(_) => UploadFormat::Legacy,
        // `format` combined with a legacy marker is a malformed unified
        // manifest: report the unified reason code, not a legacy schema error.
        Err(error) if error.code == "format_conflict" => UploadFormat::Unified,
        Err(_) => UploadFormat::Legacy,
    }
}

enum ExistingAction {
    ReturnExisting,
    Replace,
}

/// Decide what publishing `(id, version)` does when the key already exists.
///
/// The existing legacy rules are preserved: same bytes again is idempotent;
/// a different digest needs `replace=true`; a withdrawn version is restored.
/// A unified package never silently replaces a legacy entry (or the reverse):
/// crossing formats always needs `replace=true`.
fn existing_decision(
    existing: &Entry,
    format: &str,
    digest: &str,
    replace: bool,
) -> Result<ExistingAction, ApiError> {
    if existing.format != format {
        if replace {
            return Ok(ExistingAction::Replace);
        }
        return Err(ApiError::conflict(format!(
            "{} {} is already published as {}; replace it explicitly to publish it as {}",
            existing.id,
            existing.version,
            format_label(&existing.format),
            format_label(format),
        ))
        .with_message_key("apiError.extensionVersionConflict"));
    }
    if existing.digest == digest {
        // Publishing the same bytes again is idempotent: the console can retry
        // a request whose answer it never saw. A withdrawn version is the
        // exception: the same bytes go back on the shelf, with a new revision,
        // so a phone that missed the withdrawal recovers.
        if existing.is_published() {
            return Ok(ExistingAction::ReturnExisting);
        }
        return Ok(ExistingAction::Replace);
    }
    if replace {
        return Ok(ExistingAction::Replace);
    }
    Err(ApiError::conflict(format!(
        "{} {} is already published with a different digest; replace it explicitly",
        existing.id, existing.version
    ))
    .with_message_key("apiError.extensionVersionConflict"))
}

fn format_label(format: &str) -> &'static str {
    if format == FORMAT_UNIFIED {
        "a unified .lrplug package"
    } else {
        "a legacy .lrexp package"
    }
}

fn unified_invalid(error: localreel_package::PackageError) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "extension_invalid",
        error.to_string(),
    )
    .with_message_key("apiError.extensionInvalid")
}

/// Evaluate a detached signature over a catalog digest with the configured
/// trusted publisher keys, using the same precedence as `preview_with_trust`.
///
/// Returns one of `unverified`, `verified`, `invalid`, `key_unknown`,
/// `key_revoked` or `key_expired`. `None` (unsigned) is always `unverified`:
/// T11 allows administrator-published unsigned packages and reports the state
/// honestly; only a *supplied* signature that fails is rejected at publish.
fn signature_state_for_digest(
    digest: &str,
    publisher: &str,
    signature: Option<&str>,
    publishers: &[PluginPublisherConfig],
    now: i64,
) -> &'static str {
    let Some(signature) = signature else {
        return "unverified";
    };
    let mut any_active = false;
    let mut any_revoked = false;
    let mut any_expired = false;
    let mut valid_active = false;
    let mut valid_revoked = false;
    let mut valid_expired = false;
    for key in publishers.iter().filter(|key| key.id == publisher) {
        let expired = key.not_after.is_some_and(|not_after| not_after <= now);
        let active = !key.revoked && !expired;
        let valid =
            localreel_package::verify_digest_signature(digest, signature, &key.public_key).is_ok();
        if key.revoked {
            any_revoked = true;
            valid_revoked |= valid;
        }
        if expired {
            any_expired = true;
            valid_expired |= valid;
        }
        if active {
            any_active = true;
            valid_active |= valid;
        }
    }
    if valid_active {
        "verified"
    } else if valid_revoked {
        "key_revoked"
    } else if valid_expired {
        "key_expired"
    } else if any_active {
        "invalid"
    } else if any_revoked {
        "key_revoked"
    } else if any_expired {
        "key_expired"
    } else {
        "key_unknown"
    }
}

fn entry_signature_state(
    entry: &Entry,
    publishers: &[PluginPublisherConfig],
    now: i64,
) -> &'static str {
    if !entry.is_unified() {
        return "not_applicable_legacy";
    }
    let publisher = entry_manifest(entry).map(|manifest| manifest.publisher);
    match publisher {
        Some(publisher) => signature_state_for_digest(
            &entry.digest,
            &publisher,
            entry.signature.as_deref(),
            publishers,
            now,
        ),
        None => "unverified",
    }
}

fn trust_keys(publishers: &[PluginPublisherConfig]) -> Vec<TrustedPublisherKey> {
    publishers
        .iter()
        .map(|key| TrustedPublisherKey {
            publisher: key.id.clone(),
            public_key: key.public_key.clone(),
            revoked: key.revoked,
            not_after: key.not_after,
        })
        .collect()
}

/// The optional detached signature header on admin inspect/publish.
fn normalized_signature(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get(SIGNATURE_HEADER) else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .map_err(|_| ApiError::bad_request("the detached signature header is not valid ASCII"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.to_ascii_lowercase()))
}

fn unified_signature_rejected(state: &'static str) -> ApiError {
    let (code, message) = match state {
        "key_unknown" => (
            "signature_key_unknown",
            "no trusted publisher key is configured for the package publisher",
        ),
        "key_revoked" => (
            "signature_key_revoked",
            "the publisher key that signed the package is revoked",
        ),
        "key_expired" => (
            "signature_key_expired",
            "the publisher key that signed the package has expired",
        ),
        _ => (
            "signature_invalid",
            "the detached signature does not verify against the package digest",
        ),
    };
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "extension_invalid",
        format!("{code}: {message}"),
    )
    .with_message_key("apiError.extensionInvalid")
}

/// Admin-facing summary for one catalog entry: legacy summaries stay exactly
/// as they were; unified summaries add the unified fields and signature state.
fn admin_summary(entry: &Entry, publishers: &[PluginPublisherConfig], now: i64) -> Value {
    if entry.is_unified() {
        entry.unified_admin_summary(entry_signature_state(entry, publishers, now))
    } else {
        entry.summary()
    }
}

/// Inspect a unified `.lrplug` upload without touching the catalog.
///
/// Full library validation runs (manifest, complete file list, digests,
/// declarative documents, limits). A supplied detached signature is evaluated
/// and reported as its state; invalid signatures are rejected by `publish`,
/// not by inspect, so the console can show the state before deciding.
fn inspect_unified(
    state: &AppState,
    bytes: &[u8],
    signature: Option<&str>,
) -> Result<Value, ApiError> {
    let parsed = localreel_package::inspect_bytes(bytes).map_err(unified_invalid)?;
    if parsed.format != PackageFormat::Unified {
        return Err(unified_invalid(localreel_package::PackageError::new(
            "format_unsupported",
            "the upload is not a unified package",
        )));
    }
    let manifest = parsed
        .manifest
        .clone()
        .ok_or_else(|| ApiError::internal("the validated unified package has no manifest"))?;
    let signature_hex = signature
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let now = localreel_kernel::time::now_secs();
    let signature_state = signature_state_for_digest(
        &parsed.digest,
        &manifest.publisher,
        signature_hex.as_deref(),
        &state.config.publishers,
        now,
    );
    let kind = unified_kind(&manifest);
    let mut components = manifest.components.clone();
    components.sort_by(|left, right| left.id.cmp(&right.id));
    let mut files = manifest.files.clone();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let manifest_value =
        serde_json::to_value(&manifest).map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(json!({
        "format": manifest.format,
        "format_version": manifest.format_version,
        "origin": "localreel.package/v1",
        "id": manifest.id,
        "version": manifest.version,
        "kind": kind,
        "publisher": manifest.publisher,
        "license": manifest.license,
        "digest": parsed.digest,
        "bytes": bytes.len(),
        "signature": signature_state,
        "manifest": manifest_value,
        "components": components,
        "files": files,
        "document": Value::Null,
    }))
}

/// Content types for unified component assets: media and fonts get a useful
/// type; everything else (including HTML and scripts) stays opaque so nothing
/// is ever served as active content from the API origin.
fn member_mime_of(path: &str) -> String {
    match path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "json" => "application/json",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "css" => "text/css",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Preview request body: exactly `{id, version, environment}`; unknown fields
/// (including a client-supplied digest, publisher, grants or token) are refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRequest {
    id: String,
    version: String,
    environment: Environment,
}

/// Upper bounds on the device-provided environment snapshot. The body size
/// limit already bounds raw memory; these keep the preview computation bounded
/// and make oversized snapshots a clear 400 instead of a slow request.
fn validate_preview_environment(environment: &Environment) -> Result<(), ApiError> {
    let checks = [
        (
            "host_capabilities",
            environment.host_capabilities.len(),
            MAX_PREVIEW_HOST_CAPABILITIES,
        ),
        (
            "paired_services",
            environment.paired_services.len(),
            MAX_PREVIEW_PAIRED_SERVICES,
        ),
        (
            "installed",
            environment.installed.len(),
            MAX_PREVIEW_INSTALLED,
        ),
        ("grants", environment.grants.len(), MAX_PREVIEW_GRANTS),
        (
            "permission_decisions.denied",
            environment.permission_decisions.denied.len(),
            MAX_PREVIEW_DENIED,
        ),
        (
            "supported_runtimes",
            environment.supported_runtimes.len(),
            MAX_PREVIEW_RUNTIMES,
        ),
    ];
    for (name, len, limit) in checks {
        if len > limit {
            return Err(ApiError::bad_request(format!(
                "preview environment {name} has {len} entries; the limit is {limit}"
            )));
        }
    }
    Ok(())
}

/// The pure preview computation: read the published unified package, rebuild
/// the trust input from the catalog (digest pin, stored optional signature,
/// configured publisher keys, current time) and evaluate it with T15
/// `preview_with_trust`. Nothing is written, installed, granted or persisted.
fn preview_report(
    state: &AppState,
    id: &str,
    version: &str,
    environment: Environment,
) -> Result<Preview, ApiError> {
    let catalog = state.extensions.read()?;
    let Some(entry) = catalog.find(id, version) else {
        return Err(ApiError::not_found(format!("extension {id} {version}")));
    };
    if !entry.is_published() {
        return Err(ApiError::not_found(format!(
            "extension {id} {version} was withdrawn"
        )));
    }
    if !entry.is_unified() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "extension_not_unified",
            format!(
                "extension {id} {version} is a legacy .lrexp package; unified preview only serves published unified packages"
            ),
        ));
    }
    let entry = entry.clone();
    let (_bytes, parsed) = state.extensions.read_published_unified(&entry)?;
    let manifest = parsed
        .manifest
        .as_ref()
        .ok_or_else(|| ApiError::internal("the published package has no manifest"))?;
    let now = localreel_kernel::time::now_secs();
    let trust = Trust {
        expected_digest: Some(entry.digest.clone()),
        signature: entry.signature.clone(),
        publisher: Some(manifest.publisher.clone()),
        keys: trust_keys(&state.config.publishers),
        now: Some(now),
    };
    localreel_package::preview_with_trust(&parsed, &environment, Some(&trust))
        .map_err(|error| preview_failure(&entry.id, &entry.version, error))
}

/// Map a T15 preview failure onto the HTTP contract.
///
/// Only failures caused by the request or the device-provided environment are
/// 4xx; a failure that means the server's own stored package cannot be
/// evaluated stays 500 and is logged. Keeping this mapping in one place means a
/// new T15 error code is classified deliberately instead of surfacing as an
/// internal error:
///
/// - `version_invalid`: the environment's `host_api` is not a version → 400
///   `bad_request`;
/// - `capability_reserved`: a component provides a capability the device
///   reports as host-provided (for example Android sends its full capability
///   set) → 409 `extension_capability_reserved`;
/// - anything else (for example a catalog digest that no longer matches the
///   stored package, or a permission scope that should have been rejected at
///   publish time) is a server/package inconsistency → 500 `internal`.
fn preview_failure(id: &str, version: &str, error: localreel_package::PackageError) -> ApiError {
    match error.code {
        "version_invalid" => ApiError::bad_request(format!(
            "the preview environment is invalid: {}",
            error.message
        )),
        "capability_reserved" => ApiError::new(
            StatusCode::CONFLICT,
            "extension_capability_reserved",
            format!("capability_reserved: {}", error.message),
        ),
        _ => {
            tracing::error!(error = %error, id = %id, version = %version, "the published package could not be previewed");
            ApiError::internal("the published package could not be previewed")
        }
    }
}

// ---------------------------------------------------------------------------
// Viewer routes: any signed-in account.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CatalogQuery {
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    host_api: Option<String>,
    /// Opt-in unified catalog: only `unified` is accepted.
    #[serde(default)]
    include: Option<String>,
}

pub fn viewer_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/extensions/catalog", get(catalog))
        .route(
            "/api/v1/extensions/preview",
            // The route allows a little slack over the documented 1 MiB limit so
            // the handler can answer a too-large request with the JSON error
            // envelope instead of axum's plain-text body-limit rejection.
            post(preview).layer(DefaultBodyLimit::max(MAX_PREVIEW_BODY_BYTES + 64 * 1024)),
        )
        .route("/api/v1/extensions/events", get(events))
        .route("/api/v1/extensions/:id", get(versions))
        .route("/api/v1/extensions/:id/:version/artifact", get(artifact))
        .route("/api/v1/extensions/:id/:version/document", get(document))
        .route("/api/v1/extensions/:id/:version/assets/*path", get(asset))
        .route(
            "/api/v1/extensions/:id/:version/components/:component/document",
            get(component_document),
        )
        .route(
            "/api/v1/extensions/:id/:version/components/:component/assets/*path",
            get(component_asset),
        )
}

fn platform_of(query: &CatalogQuery) -> (&str, String) {
    (
        query.platform.as_deref().unwrap_or("android"),
        query
            .host_api
            .clone()
            .unwrap_or_else(|| localreel_experience::HOST_API.to_string()),
    )
}

fn compatibility(entry: &Entry, platform: &str, host_api: &str) -> Option<String> {
    let manifest: localreel_experience::Manifest =
        match serde_json::from_value(entry.manifest.clone()) {
            Ok(manifest) => manifest,
            Err(_) => return Some("manifest_unreadable".to_string()),
        };
    match manifest.validate_for(host_api, platform) {
        Ok(()) => None,
        Err(error) => Some(error.code().as_str().to_string()),
    }
}

async fn catalog(
    State(state): State<Arc<AppState>>,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<Value>, ApiError> {
    let include_unified = match query.include.as_deref() {
        None => false,
        Some("unified") => true,
        Some(_) => {
            return Err(ApiError::bad_request(
                "unsupported include value; only include=unified is available",
            ));
        }
    };
    let catalog = state.extensions.read()?;
    let (platform, host_api) = platform_of(&query);
    let mut entries = Vec::new();
    let mut incompatible = Vec::new();
    // The legacy fields never list unified packages, with or without
    // `include=unified`: old clients cannot be handed a package they would
    // misinterpret. Unified packages only appear in `unified` /
    // `unified_withdrawn` below.
    for entry in catalog
        .entries
        .iter()
        .filter(|entry| entry.is_legacy() && entry.is_published())
    {
        match compatibility(entry, platform, &host_api) {
            None => entries.push(entry.summary()),
            Some(reason) => {
                let mut summary = entry.summary();
                summary["incompatible"] = json!(reason);
                incompatible.push(summary);
            }
        }
    }
    let withdrawn: Vec<Value> = catalog
        .entries
        .iter()
        .filter(|entry| entry.is_legacy() && !entry.is_published())
        .map(|entry| json!({ "id": entry.id, "version": entry.version, "at": entry.withdrawn_at }))
        .collect();
    let mut body = json!({
        "server_id": catalog.server_id,
        "revision": catalog.revision,
        "platform": platform,
        "host_api": host_api,
        "entries": entries,
        "incompatible": incompatible,
        "withdrawn": withdrawn,
    });
    if include_unified {
        let unified: Vec<Value> = catalog
            .entries
            .iter()
            .filter(|entry| entry.is_unified() && entry.is_published())
            .map(Entry::unified_catalog_summary)
            .collect();
        let unified_withdrawn: Vec<Value> = catalog
            .entries
            .iter()
            .filter(|entry| entry.is_unified() && !entry.is_published())
            .map(|entry| {
                json!({ "id": entry.id, "version": entry.version, "at": entry.withdrawn_at })
            })
            .collect();
        body["unified"] = json!(unified);
        body["unified_withdrawn"] = json!(unified_withdrawn);
    }
    Ok(Json(body))
}

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    since: Option<u64>,
    wait: Option<u64>,
}

async fn events(
    State(state): State<Arc<AppState>>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Value>, ApiError> {
    // Subscribe before reading so publication between the read and await cannot be lost.
    let mut changes = state.extensions.changes.subscribe();
    let mut catalog = state.extensions.read()?;
    let since = query.since.unwrap_or(0);
    let wait = query.wait.unwrap_or(0).min(25);
    if catalog.revision == since && wait > 0 {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(wait), changes.changed()).await;
        catalog = state.extensions.read()?;
    }
    let events: Vec<&Event> = catalog
        .events
        .iter()
        .filter(|event| event.revision > since)
        .collect();
    Ok(Json(json!({
        "revision": catalog.revision,
        "events": events,
    })))
}

async fn versions(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let entries = state.extensions.versions(&id)?;
    Ok(Json(json!({
        "id": id,
        "versions": entries.iter().map(Entry::summary).collect::<Vec<_>>(),
    })))
}

async fn artifact(
    State(state): State<Arc<AppState>>,
    AxumPath((id, version)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let path = state.extensions.artifact_path(&id, &version)?;
    let catalog = state.extensions.read()?;
    let digest = catalog
        .find(&id, &version)
        .map(|entry| entry.digest.clone())
        .unwrap_or_default();
    let bytes = std::fs::read(&path)
        .map_err(|error| ApiError::internal(format!("cannot read the package: {error}")))?;
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/zip"),
    );
    if let Ok(value) = header::HeaderValue::from_str(&digest) {
        response
            .headers_mut()
            .insert("x-localreel-digest", value.clone());
        response.headers_mut().insert("etag", value);
    }
    Ok(response)
}

async fn document(
    State(state): State<Arc<AppState>>,
    AxumPath((id, version)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.extensions.document(&id, &version)?))
}

async fn asset(
    State(state): State<Arc<AppState>>,
    AxumPath((id, version, path)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let (bytes, mime) = state.extensions.asset(&id, &version, &path)?;
    let mut response = bytes.into_response();
    if let Ok(value) = header::HeaderValue::from_str(&mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    Ok(response)
}

/// `POST /api/v1/extensions/preview`: pure device-environment evaluation of a
/// published unified package. Any signed-in account may call it (admin
/// included); it writes nothing and never records a device choice.
async fn preview(State(state): State<Arc<AppState>>, body: Bytes) -> Result<Response, ApiError> {
    if body.is_empty() {
        return Err(ApiError::bad_request("the request body is empty"));
    }
    if body.len() > MAX_PREVIEW_BODY_BYTES {
        return Err(ApiError::payload_too_large(format!(
            "the preview request is larger than {MAX_PREVIEW_BODY_BYTES} bytes"
        )));
    }
    let request: PreviewRequest = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("invalid preview request: {error}")))?;
    validate_preview_environment(&request.environment)?;
    let report = preview_report(&state, &request.id, &request.version, request.environment)?;
    let mut response = Json(report).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /api/v1/extensions/:id/:version/components/:component/document` for a
/// published unified package's declarative component.
async fn component_document(
    State(state): State<Arc<AppState>>,
    AxumPath((id, version, component)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let bytes = state
        .extensions
        .component_document(&id, &version, &component)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /api/v1/extensions/:id/:version/components/:component/assets/*path`
/// for a manifest-listed member of a published unified declarative component.
async fn component_asset(
    State(state): State<Arc<AppState>>,
    AxumPath((id, version, component, path)): AxumPath<(String, String, String, String)>,
) -> Result<Response, ApiError> {
    let (bytes, mime) = state
        .extensions
        .component_asset(&id, &version, &component, &path)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// ---------------------------------------------------------------------------
// Administrator routes.
// ---------------------------------------------------------------------------

pub fn admin_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/admin/extensions", get(admin_list))
        .route(
            "/api/v1/admin/extensions/inspect",
            post(inspect).layer(DefaultBodyLimit::max(UNIFIED_MAX_PACKAGE_BYTES)),
        )
        .route(
            "/api/v1/admin/extensions/publish",
            post(publish).layer(DefaultBodyLimit::max(UNIFIED_MAX_PACKAGE_BYTES)),
        )
        .route(
            "/api/v1/admin/extensions/:id/:version/withdraw",
            post(withdraw),
        )
        .route("/api/v1/admin/extensions/:id/:version", delete(remove))
}

async fn admin_list(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let catalog = state.extensions.read()?;
    let now = localreel_kernel::time::now_secs();
    Ok(Json(json!({
        "server_id": catalog.server_id,
        "revision": catalog.revision,
        "entries": catalog
            .entries
            .iter()
            .map(|entry| admin_summary(entry, &state.config.publishers, now))
            .collect::<Vec<_>>(),
        "events": catalog.events.iter().rev().take(50).collect::<Vec<_>>(),
    })))
}

async fn inspect(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    if body.is_empty() {
        return Err(ApiError::bad_request("the request body is empty"));
    }
    // Unified packages are inspected in memory by the library; the legacy
    // `.lrexp` path below is unchanged.
    if upload_format(&body) == UploadFormat::Unified {
        if body.len() > UNIFIED_MAX_PACKAGE_BYTES {
            return Err(ApiError::payload_too_large(
                "the package is larger than the limit",
            ));
        }
        let signature = normalized_signature(&headers)?;
        return Ok(Json(inspect_unified(&state, &body, signature.as_deref())?));
    }
    if body.len() as u64 > localreel_experience::manifest::MAX_PACKAGE_BYTES {
        return Err(ApiError::payload_too_large(
            "the package is larger than the limit",
        ));
    }
    // The same verification `publish` will run, without touching the catalog.
    // The caller gets the manifest, the document's shape and the digest, which
    // is what the confirmation screen shows.
    let directory =
        std::env::temp_dir().join(format!("localreel-inspect-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory)
        .map_err(|error| ApiError::internal(format!("cannot create temp dir: {error}")))?;
    let path = directory.join("inspect.lrexp");
    let mut file = std::fs::File::create(&path)
        .map_err(|error| ApiError::internal(format!("cannot write temp file: {error}")))?;
    file.write_all(&body)
        .map_err(|error| ApiError::internal(format!("cannot write temp file: {error}")))?;
    let result = localreel_experience::load(&path).map_err(invalid);
    let _ = std::fs::remove_dir_all(&directory);
    let package = result?;
    Ok(Json(json!({
        "id": package.manifest.id,
        "version": package.manifest.version,
        "kind": format!("{:?}", package.manifest.kind).to_lowercase(),
        "digest": package.digest,
        "manifest": serde_json::to_value(&package.manifest).unwrap_or(Value::Null),
        "document": serde_json::to_value(&package.document).unwrap_or(Value::Null),
    })))
}

#[derive(Debug, Deserialize)]
pub struct PublishQuery {
    #[serde(default)]
    replace: bool,
}

async fn publish(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<PublishQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = current.user.username.clone();
    let signature = normalized_signature(&headers)?;
    let now = localreel_kernel::time::now_secs();
    let entry = state.extensions.publish_with_signature(
        &body,
        &actor,
        query.replace,
        signature.as_deref(),
        &state.config.publishers,
        now,
    )?;
    tracing::info!(
        id = %entry.id,
        version = %entry.version,
        digest = %entry.digest,
        format = %entry.format,
        "published an experience package"
    );
    Ok(Json(json!({
        "entry": admin_summary(&entry, &state.config.publishers, now),
    })))
}

async fn withdraw(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath((id, version)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let entry = state.extensions.withdraw(&id, &version)?;
    tracing::info!(id = %id, version = %version, actor = %current.user.username, "withdrew an experience package");
    Ok(Json(json!({
        "entry": admin_summary(
            &entry,
            &state.config.publishers,
            localreel_kernel::time::now_secs(),
        ),
    })))
}

async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath((id, version)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    state.extensions.remove(&id, &version)?;
    tracing::info!(id = %id, version = %version, actor = %current.user.username, "removed an experience package");
    Ok(Json(json!({ "removed": { "id": id, "version": version } })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use localreel_experience::manifest::{HostRange, Kind, LocalizedText, Manifest};

    fn manifest(id: &str, version: &str) -> Manifest {
        Manifest {
            schema: localreel_experience::manifest::SCHEMA.to_string(),
            id: id.to_string(),
            version: version.to_string(),
            kind: Kind::Experience,
            platforms: vec!["android".into()],
            host: HostRange {
                min: "1.0.0".into(),
                max: "2.0.0".into(),
            },
            name: LocalizedText {
                en: "Test package".into(),
                zh: Some("测试包".into()),
            },
            description: None,
            publisher: Some("tests".into()),
            license: None,
            capabilities: vec!["media.read".into()],
            permissions: vec!["history.record".into()],
            requires: Vec::new(),
            conflicts: Vec::new(),
            entry: "experience.json".into(),
            icon: None,
            resources: Vec::new(),
            bundle: None,
        }
    }

    fn document(id: &str) -> Value {
        json!({
            "schema": localreel_experience::manifest::SCHEMA,
            "id": id,
            "api": 1,
            "pages": {
                "home": { "node": { "type": "stack", "children": [
                    { "type": "text", "text": { "en": "Hi" } }
                ] } }
            },
            "tabs": [{ "key": "home", "label": { "en": "Home" }, "icon": "clapperboard", "page": "home" }]
        })
    }

    fn build(path: &Path, manifest: &Manifest, document: &Value) {
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let manifest_bytes = serde_json::to_vec(manifest).unwrap();
        let document_bytes = serde_json::to_vec(document).unwrap();
        writer
            .start_file("manifest.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&manifest_bytes).unwrap();
        writer
            .start_file("experience.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&document_bytes).unwrap();
        writer.finish().unwrap();
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        (dir, store)
    }

    #[test]
    fn publishes_and_reports_a_catalog_with_a_stable_server_id() {
        let (dir, store) = store();
        let source = dir.path().join("one.lrexp");
        build(
            &source,
            &manifest("lr.test.one", "1.0.0"),
            &document("lr.test.one"),
        );
        let bytes = std::fs::read(&source).unwrap();
        let entry = store.publish(&bytes, "owner", false).unwrap();
        assert_eq!(entry.id, "lr.test.one");
        assert_eq!(entry.status, "published");
        assert_eq!(entry.digest.len(), 64);

        let catalog = store.read().unwrap();
        assert_eq!(catalog.revision, 1);
        assert_eq!(catalog.events.len(), 1);
        let server_id = catalog.server_id.clone();
        assert!(!server_id.is_empty());
        // A second read (a fresh process, in production) keeps the identity.
        let reopened = Store::new(dir.path());
        assert_eq!(reopened.read().unwrap().server_id, server_id);
    }

    #[test]
    fn publishing_the_same_bytes_again_is_idempotent() {
        let (dir, store) = store();
        let source = dir.path().join("one.lrexp");
        build(
            &source,
            &manifest("lr.test.one", "1.0.0"),
            &document("lr.test.one"),
        );
        let bytes = std::fs::read(&source).unwrap();
        let first = store.publish(&bytes, "owner", false).unwrap();
        let second = store.publish(&bytes, "owner", false).unwrap();
        assert_eq!(first.digest, second.digest);
        assert_eq!(store.read().unwrap().revision, 1, "no second event");
    }

    #[test]
    fn a_different_digest_for_the_same_version_needs_an_explicit_replace() {
        let (dir, store) = store();
        let first_path = dir.path().join("first.lrexp");
        build(
            &first_path,
            &manifest("lr.test.one", "1.0.0"),
            &document("lr.test.one"),
        );
        store
            .publish(&std::fs::read(&first_path).unwrap(), "owner", false)
            .unwrap();

        let mut changed_document = document("lr.test.one");
        changed_document["pages"]["home"]["node"]["children"][0]["text"]["en"] = json!("Changed");
        let second_path = dir.path().join("second.lrexp");
        build(
            &second_path,
            &manifest("lr.test.one", "1.0.0"),
            &changed_document,
        );
        let error = store
            .publish(&std::fs::read(&second_path).unwrap(), "owner", false)
            .unwrap_err();
        assert_eq!(error.into_response().status(), StatusCode::CONFLICT);

        let replaced = store
            .publish(&std::fs::read(&second_path).unwrap(), "owner", true)
            .unwrap();
        assert_ne!(replaced.digest, String::new());
        assert_eq!(store.read().unwrap().entries.len(), 1);
    }

    #[test]
    fn a_withdrawn_package_stays_listed_but_stops_serving() {
        let (dir, store) = store();
        let source = dir.path().join("one.lrexp");
        build(
            &source,
            &manifest("lr.test.one", "1.0.0"),
            &document("lr.test.one"),
        );
        store
            .publish(&std::fs::read(&source).unwrap(), "owner", false)
            .unwrap();
        store.withdraw("lr.test.one", "1.0.0").unwrap();
        assert_eq!(store.read().unwrap().revision, 2);
        assert_eq!(
            store
                .artifact_path("lr.test.one", "1.0.0")
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            store
                .document("lr.test.one", "1.0.0")
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::NOT_FOUND
        );
        let versions = store.versions("lr.test.one").unwrap();
        assert_eq!(versions[0].status, "withdrawn");
    }

    #[test]
    fn republishing_a_withdrawn_version_restores_it() {
        let (dir, store) = store();
        let source = dir.path().join("one.lrexp");
        build(
            &source,
            &manifest("lr.test.one", "1.0.0"),
            &document("lr.test.one"),
        );
        let bytes = std::fs::read(&source).unwrap();
        store.publish(&bytes, "owner", false).unwrap();
        store.withdraw("lr.test.one", "1.0.0").unwrap();
        let restored = store.publish(&bytes, "owner", false).unwrap();
        assert_eq!(restored.status, "published");
        assert_eq!(store.read().unwrap().revision, 3);
        assert!(store.artifact_path("lr.test.one", "1.0.0").is_ok());
    }

    #[test]
    fn a_broken_package_is_refused_and_leaves_the_catalog_untouched() {
        let (dir, store) = store();
        let broken = dir.path().join("broken.lrexp");
        std::fs::write(&broken, b"not a zip").unwrap();
        let error = store
            .publish(&std::fs::read(&broken).unwrap(), "owner", false)
            .unwrap_err();
        assert_eq!(error.into_response().status(), StatusCode::BAD_REQUEST);
        assert!(store.read().unwrap().entries.is_empty());
    }

    #[test]
    fn a_package_for_the_wrong_host_range_is_listed_as_incompatible() {
        let (dir, store) = store();
        let mut future = manifest("lr.test.future", "1.0.0");
        future.host = HostRange {
            min: "5.0.0".into(),
            max: "6.0.0".into(),
        };
        let source = dir.path().join("future.lrexp");
        build(&source, &future, &document("lr.test.future"));
        store
            .publish(&std::fs::read(&source).unwrap(), "owner", false)
            .unwrap();
        let catalog = store.read().unwrap();
        assert_eq!(
            compatibility(&catalog.entries[0], "android", "1.0.0"),
            Some("host_incompatible".to_string())
        );
        assert_eq!(compatibility(&catalog.entries[0], "android", "5.5.0"), None);
    }
}
