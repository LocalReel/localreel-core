//! Distribution of declarative Android experience packages.
//!
//! Administrators upload a package; the server verifies it with
//! [`localreel_experience`] and records the result in a revisioned catalog.
//! Every signed-in account may then read the catalog and download an artifact;
//! nobody but an administrator may publish, withdraw or delete one.
//!
//! The catalog is a single JSON file under `<data>/extensions/`, written under a
//! process mutex. That is enough for a library on one machine and it keeps the
//! published state inspectable without opening the database.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use localreel_experience::{ExperienceError, Package};
use localreel_media::CurrentUser;

use crate::error::ApiError;
use crate::state::AppState;

/// How many revision events the catalog keeps. Old enough for a phone that was
/// offline for a week; bounded so the file cannot grow without limit.
const MAX_EVENTS: usize = 500;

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
}

impl Entry {
    pub fn is_published(&self) -> bool {
        self.status == "published"
    }

    /// The catalog record, without the document body. The phone fetches the
    /// document separately so the catalog stays small on a slow link.
    fn summary(&self) -> Value {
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

    /// Verify and publish a package body.
    pub fn publish(&self, bytes: &[u8], actor: &str, replace: bool) -> Result<Entry, ApiError> {
        if bytes.is_empty() {
            return Err(ApiError::bad_request("the request body is empty"));
        }
        if bytes.len() as u64 > localreel_experience::manifest::MAX_PACKAGE_BYTES {
            return Err(ApiError::payload_too_large(
                "the package is larger than the limit",
            ));
        }
        std::fs::create_dir_all(self.root.join(".uploads"))
            .map_err(|error| ApiError::internal(format!("cannot create upload dir: {error}")))?;
        let temporary = self
            .root
            .join(".uploads")
            .join(format!("{}.lrexp", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, bytes)
            .map_err(|error| ApiError::internal(format!("cannot store the upload: {error}")))?;
        let result = self.publish_file(&temporary, actor, replace);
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
        if let Some(existing) = catalog.find(&package.manifest.id, &package.manifest.version) {
            if existing.digest == package.digest {
                // Publishing the same bytes again is idempotent: the console can
                // retry a request whose answer it never saw. A withdrawn version
                // is the exception: the same bytes go back on the shelf, with a
                // new revision, so a phone that missed the withdrawal recovers.
                if existing.is_published() {
                    return Ok(existing.clone());
                }
            } else if !replace {
                return Err(ApiError::conflict(format!(
                    "{} {} is already published with a different digest; replace it explicitly",
                    existing.id, existing.version
                ))
                .with_message_key("apiError.extensionVersionConflict"));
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
        let path = self.package_path(id, version);
        if path.exists() {
            let _ = std::fs::remove_file(path);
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
        let path = self.package_path(id, version);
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
        let package_path = self.package_path(id, version);
        let bytes = localreel_experience::read_resource(&package_path, path)
            .map_err(|_| ApiError::not_found(format!("asset {path}")))?;
        Ok((bytes, mime_of(path)))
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

// ---------------------------------------------------------------------------
// Viewer routes: any signed-in account.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CatalogQuery {
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    host_api: Option<String>,
}

pub fn viewer_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/extensions/catalog", get(catalog))
        .route("/api/v1/extensions/events", get(events))
        .route("/api/v1/extensions/:id", get(versions))
        .route("/api/v1/extensions/:id/:version/artifact", get(artifact))
        .route("/api/v1/extensions/:id/:version/document", get(document))
        .route("/api/v1/extensions/:id/:version/assets/*path", get(asset))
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
    let catalog = state.extensions.read()?;
    let (platform, host_api) = platform_of(&query);
    let mut entries = Vec::new();
    let mut incompatible = Vec::new();
    for entry in catalog.entries.iter().filter(|entry| entry.is_published()) {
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
        .filter(|entry| !entry.is_published())
        .map(|entry| json!({ "id": entry.id, "version": entry.version, "at": entry.withdrawn_at }))
        .collect();
    Ok(Json(json!({
        "server_id": catalog.server_id,
        "revision": catalog.revision,
        "platform": platform,
        "host_api": host_api,
        "entries": entries,
        "incompatible": incompatible,
        "withdrawn": withdrawn,
    })))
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

// ---------------------------------------------------------------------------
// Administrator routes.
// ---------------------------------------------------------------------------

pub fn admin_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/admin/extensions", get(admin_list))
        .route("/api/v1/admin/extensions/inspect", post(inspect))
        .route("/api/v1/admin/extensions/publish", post(publish))
        .route(
            "/api/v1/admin/extensions/:id/:version/withdraw",
            post(withdraw),
        )
        .route("/api/v1/admin/extensions/:id/:version", delete(remove))
}

async fn admin_list(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    let catalog = state.extensions.read()?;
    Ok(Json(json!({
        "server_id": catalog.server_id,
        "revision": catalog.revision,
        "entries": catalog.entries.iter().map(Entry::summary).collect::<Vec<_>>(),
        "events": catalog.events.iter().rev().take(50).collect::<Vec<_>>(),
    })))
}

async fn inspect(body: Bytes) -> Result<Json<Value>, ApiError> {
    if body.is_empty() {
        return Err(ApiError::bad_request("the request body is empty"));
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
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = current.user.username.clone();
    let entry = state.extensions.publish(&body, &actor, query.replace)?;
    tracing::info!(
        id = %entry.id,
        version = %entry.version,
        digest = %entry.digest,
        "published an experience package"
    );
    Ok(Json(json!({ "entry": entry.summary() })))
}

async fn withdraw(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath((id, version)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let entry = state.extensions.withdraw(&id, &version)?;
    tracing::info!(id = %id, version = %version, actor = %current.user.username, "withdrew an experience package");
    Ok(Json(json!({ "entry": entry.summary() })))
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
