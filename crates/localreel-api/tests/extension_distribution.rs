//! T11/11a: HTTP-level tests for unified experience distribution.
//!
//! Covers the legacy compatibility boundary (no `include=unified` response is
//! unchanged and never lists unified packages), unified admin
//! inspect/publish/replace/withdraw/remove, the opt-in catalog, the pure
//! preview endpoint, component documents/assets, viewer 403s, optional
//! detached signatures, uploaded-package rejection and no media/database side
//! effects.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use localreel_api::extensions::Catalog;
use localreel_api::router;
use localreel_api::state::{AppState, AppStateParts};
use localreel_kernel::config::{Config, PluginPublisherConfig};
use localreel_kernel::db::Database;
use localreel_kernel::events::EventBus;
use localreel_kernel::jobs::JobQueue;
use localreel_kernel::migrations;
use localreel_media::{AccountService, MediaService, TranscodeGate};
use localreel_plugin::PluginHost;
use serde_json::{json, Value};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Session {
    id: String,
    csrf: String,
}

struct Harness {
    dir: tempfile::TempDir,
    state: Arc<AppState>,
    app: Router,
    admin: Session,
    viewer: Session,
}

fn build_state(dir: &Path, publishers: Vec<PluginPublisherConfig>) -> Arc<AppState> {
    let db = Database::open(dir.join("api.db").to_str().unwrap(), 1).unwrap();
    migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
    migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    migrations::apply(&db, "plugin", localreel_plugin::audit::migrations()).unwrap();
    let events = EventBus::new(16);
    let jobs = JobQueue::new(db.clone(), events.clone());
    let mut config = Config::default();
    config.set_data_dir(dir.to_path_buf());
    config.auth.require_sign_in = true;
    config.publishers = publishers;
    let media = MediaService::new(db.clone());
    let accounts = AccountService::new(db.clone());
    let transcodes = Arc::new(TranscodeGate::new(2, std::time::Duration::from_secs(900)));
    let plugins = Arc::new(PluginHost::with_options(
        db.clone(),
        dir.join("plugins"),
        std::time::Duration::from_secs(5),
    ));
    AppState::new(AppStateParts {
        config,
        db,
        events,
        jobs,
        media,
        accounts,
        transcodes,
        plugins,
        config_source: None,
        metadata_provider: None,
        ffmpeg_capability: localreel_kernel::media_ops::FfmpegCapability::Missing,
        hwaccel: localreel_kernel::media_ops::HwAccel::None,
        media_backends: localreel_media::backends::MediaBackends::from_ffmpeg_capability(
            localreel_kernel::media_ops::FfmpegCapability::Missing,
        ),
        processing: None,
    })
}

impl Harness {
    fn new(publishers: Vec<PluginPublisherConfig>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = build_state(dir.path(), publishers);
        let app = router(state.clone());
        let owner = state
            .accounts
            .setup_owner("owner", "correct horse")
            .unwrap();
        let admin_session = state.accounts.create_session(owner.id).unwrap();
        let viewer = state
            .accounts
            .create_user("viewer-a", "viewer password", localreel_media::Role::User)
            .unwrap();
        let viewer_session = state.accounts.create_session(viewer.id).unwrap();
        Self {
            dir,
            state,
            app,
            admin: Session {
                id: admin_session.id,
                csrf: admin_session.csrf,
            },
            viewer: Session {
                id: viewer_session.id,
                csrf: viewer_session.csrf,
            },
        }
    }

    fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    async fn send(&self, request: Request<Body>) -> Response {
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn get(&self, uri: &str, session: &Session) -> Response {
        self.send(get_request(uri, session)).await
    }

    async fn inspect(&self, bytes: Vec<u8>, signature: Option<&str>) -> Response {
        self.send(raw_request(
            "POST",
            "/api/v1/admin/extensions/inspect",
            &self.admin,
            bytes,
            signature,
        ))
        .await
    }

    async fn publish(&self, bytes: Vec<u8>, replace: bool, signature: Option<&str>) -> Response {
        let uri = if replace {
            "/api/v1/admin/extensions/publish?replace=true"
        } else {
            "/api/v1/admin/extensions/publish"
        };
        self.send(raw_request("POST", uri, &self.admin, bytes, signature))
            .await
    }

    async fn publish_ok(&self, bytes: Vec<u8>, replace: bool, signature: Option<&str>) -> Value {
        let response = self.publish(bytes, replace, signature).await;
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "publish failed: {body}");
        body["entry"].clone()
    }

    async fn preview(&self, session: &Session, body: &Value) -> Response {
        self.send(json_request(
            "POST",
            "/api/v1/extensions/preview",
            session,
            body,
        ))
        .await
    }

    async fn preview_ok(
        &self,
        session: &Session,
        id: &str,
        version: &str,
        environment: Value,
    ) -> Value {
        let response = self
            .preview(
                session,
                &json!({ "id": id, "version": version, "environment": environment }),
            )
            .await;
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "preview failed: {body}");
        body
    }

    async fn admin_withdraw(&self, id: &str, version: &str) -> Response {
        self.send(empty_request(
            "POST",
            &format!("/api/v1/admin/extensions/{id}/{version}/withdraw"),
            &self.admin,
        ))
        .await
    }

    async fn admin_remove(&self, id: &str, version: &str) -> Response {
        self.send(empty_request(
            "DELETE",
            &format!("/api/v1/admin/extensions/{id}/{version}"),
            &self.admin,
        ))
        .await
    }

    fn catalog(&self) -> Catalog {
        self.state.extensions.read().unwrap()
    }
}

fn get_request(uri: &str, session: &Session) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("host", "127.0.0.1:3001")
        .header("cookie", format!("localreel_session={}", session.id))
        .body(Body::empty())
        .unwrap()
}

fn empty_request(method: &str, uri: &str, session: &Session) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:3001")
        .header("cookie", format!("localreel_session={}", session.id))
        .header("x-localreel-csrf", session.csrf.as_str())
        .body(Body::empty())
        .unwrap()
}

fn json_request(method: &str, uri: &str, session: &Session, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:3001")
        .header("cookie", format!("localreel_session={}", session.id))
        .header("x-localreel-csrf", session.csrf.as_str())
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

fn raw_request(
    method: &str,
    uri: &str,
    session: &Session,
    body: Vec<u8>,
    signature: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:3001")
        .header("cookie", format!("localreel_session={}", session.id))
        .header("x-localreel-csrf", session.csrf.as_str())
        .header("content-type", "application/octet-stream");
    if let Some(signature) = signature {
        builder = builder.header("x-localreel-signature", signature);
    }
    builder.body(Body::from(body)).unwrap()
}

async fn body_bytes(response: Response) -> Vec<u8> {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

async fn body_json(response: Response) -> Value {
    let bytes = body_bytes(response).await;
    serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        panic!(
            "response body is not JSON: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

async fn expect_error(response: Response, status: StatusCode, code: &str) -> Value {
    let actual = response.status();
    let body = body_json(response).await;
    assert_eq!(actual, status, "unexpected status: {body}");
    assert_eq!(body["error"]["code"], code, "unexpected error: {body}");
    body
}

fn sha256(bytes: &[u8]) -> String {
    localreel_package::digest_bytes(bytes)
}

// ---------------------------------------------------------------------------
// Package fixtures (built in memory with the same zip options as the CLI).
// ---------------------------------------------------------------------------

fn write_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            .unix_permissions(0o644);
        for (name, bytes) in entries {
            writer.start_file(name.as_str(), options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }
    buffer.into_inner()
}

fn experience_document(component_id: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec_pretty(&json!({
        "schema": "localreel.experience/v1",
        "id": component_id,
        "api": 1,
        "pages": {
            "home": {
                "node": {
                    "type": "stack",
                    "children": [
                        { "type": "text", "text": { "en": text } }
                    ]
                }
            }
        },
        "tabs": [
            { "key": "home", "label": { "en": "Home" }, "icon": "clapperboard", "page": "home" }
        ]
    }))
    .unwrap()
}

const ASSET_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png";

/// A valid unified Android experience: declarative component, one permission,
/// two host capability requirements and (optionally) one asset.
fn unified_experience_with(
    id: &str,
    version: &str,
    publisher: &str,
    text: &str,
    permissions: &[&str],
    requires: &[&str],
    with_asset: bool,
) -> Vec<u8> {
    unified_experience_full(
        (id, version, publisher),
        text,
        permissions,
        requires,
        &[],
        with_asset,
    )
}

/// Same package, with optional provided capabilities (`provides`). A component
/// that provides a capability the device reports as host-provided is what
/// triggers T15 `capability_reserved` during preview.
fn unified_experience_full(
    (id, version, publisher): (&str, &str, &str),
    text: &str,
    permissions: &[&str],
    requires: &[&str],
    provides: &[&str],
    with_asset: bool,
) -> Vec<u8> {
    let component_id = format!("{id}.exp");
    let document = experience_document(&component_id, text);
    let mut files = vec![json!({
        "path": "experience.json",
        "bytes": document.len(),
        "sha256": sha256(&document)
    })];
    let mut entries: Vec<(String, Vec<u8>)> = vec![("experience.json".to_string(), document)];
    if with_asset {
        files.push(json!({
            "path": "assets/logo.png",
            "bytes": ASSET_BYTES.len(),
            "sha256": sha256(ASSET_BYTES)
        }));
        entries.push(("assets/logo.png".to_string(), ASSET_BYTES.to_vec()));
    }
    let mut manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": id,
        "version": version,
        "publisher": publisher,
        "name": { "en": format!("Unified {id}") },
        "description": { "en": format!("Test package {id}") },
        "files": files,
        "components": [{
            "id": component_id,
            "group": "experience",
            "required": true,
            "roles": ["android"],
            "runtime": "declarative",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["android"],
            "entry": { "path": "experience.json" },
            "requires": requires
                .iter()
                .map(|capability| json!({
                    "capability": capability,
                    "range": "^1.0.0",
                    "source": "local"
                }))
                .collect::<Vec<_>>(),
            "permissions": permissions
                .iter()
                .map(|permission| json!({ "name": permission }))
                .collect::<Vec<_>>()
        }]
    });
    if !provides.is_empty() {
        manifest["components"][0]["provides"] = json!(provides
            .iter()
            .map(|capability| json!({ "capability": capability, "version": "1.0.0" }))
            .collect::<Vec<_>>());
    }
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let mut all = vec![("manifest.json".to_string(), manifest_bytes)];
    all.extend(entries);
    write_zip(&all)
}

fn unified_experience(id: &str, version: &str, publisher: &str, text: &str) -> Vec<u8> {
    unified_experience_with(
        id,
        version,
        publisher,
        text,
        &["history.record"],
        &["media.read", "library.browse"],
        true,
    )
}

/// A unified package carrying a Web/Electron route and page document.
fn unified_web_experience(id: &str, version: &str, publisher: &str) -> (Vec<u8>, Vec<u8>) {
    let component_id = format!("{id}.web");
    let document = serde_json::to_vec_pretty(&json!({
        "id": component_id,
        "routes": ["home", "library"],
        "start": "home",
        "pages": {
            "home": { "sections": ["continue"], "desktopSections": ["continue"] },
            "library": { "sections": ["header", "results"] }
        }
    }))
    .unwrap();
    let manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": id,
        "version": version,
        "publisher": publisher,
        "name": { "en": format!("Unified Web {id}") },
        "description": { "en": "Test web experience" },
        "files": [{
            "path": "web.json",
            "bytes": document.len(),
            "sha256": sha256(&document)
        }],
        "components": [{
            "id": component_id,
            "group": "experience",
            "required": true,
            "roles": ["web", "desktop"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "1.0.0" },
            "entry": { "path": "web.json" },
            "permissions": []
        }]
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let archive = write_zip(&[
        ("manifest.json".to_string(), manifest_bytes),
        ("web.json".to_string(), document.clone()),
    ]);
    (archive, document)
}

/// A valid unified package with a single server-side `process` component (no
/// declarative document), used to prove component routes only serve
/// declarative components and that `kind` becomes `plugin`.
fn unified_server_plugin(id: &str, version: &str, publisher: &str) -> Vec<u8> {
    let program: &[u8] = b"fake-plugin-binary";
    let manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": id,
        "version": version,
        "publisher": publisher,
        "name": { "en": "Unified server plugin" },
        "files": [{
            "path": "bin/plugin.exe",
            "bytes": program.len(),
            "sha256": sha256(program)
        }],
        "components": [{
            "id": format!("{id}.server"),
            "group": "service",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "bin/plugin.exe", "transport": "stdio" },
            "permissions": [{ "name": "storage:read" }]
        }]
    });
    write_zip(&[
        (
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        ),
        ("bin/plugin.exe".to_string(), program.to_vec()),
    ])
}

const LEGACY_ICON: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";

/// A valid legacy `.lrexp` package with one resource (`icon.svg`), so the old
/// `/document`, `/assets/*path` and `/artifact` routes are exercised too.
fn legacy_experience(id: &str, version: &str, text: &str) -> Vec<u8> {
    let document = experience_document(id, text);
    let manifest = json!({
        "schema": "localreel.experience/v1",
        "id": id,
        "version": version,
        "kind": "experience",
        "platforms": ["android"],
        "host": { "min": "1.0.0", "max": "2.0.0" },
        "name": { "en": format!("Legacy {id}"), "zh": "旧体验" },
        "publisher": "tests",
        "capabilities": ["media.read", "library.browse"],
        "permissions": [],
        "entry": "experience.json",
        "icon": "icon.svg",
        "resources": [
            { "path": "experience.json", "bytes": document.len(), "sha256": sha256(&document) },
            { "path": "icon.svg", "bytes": LEGACY_ICON.len(), "sha256": sha256(LEGACY_ICON) }
        ]
    });
    write_zip(&[
        (
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        ),
        ("experience.json".to_string(), document),
        ("icon.svg".to_string(), LEGACY_ICON.to_vec()),
    ])
}

fn android_environment() -> Value {
    json!({
        "role": "android",
        "platform": "android",
        "arch": "arm64",
        "host_api": "1.0.0",
        "host_capabilities": [
            { "capability": "media.read", "version": "1.0.0" },
            { "capability": "library.browse", "version": "1.0.0" }
        ]
    })
}

/// The environment `android-t11` actually sends (`buildDeviceEnvironment`): the
/// full 12 host capabilities as `{name, version}`, declarative runtime, and no
/// subject/source/device identity. Used to prove a package that provides one of
/// those capabilities is refused as an environment conflict, not a server 500.
fn android_full_environment() -> Value {
    let capabilities = [
        "media.read",
        "library.browse",
        "playback.prepare",
        "state.read",
        "state.write",
        "series.read",
        "discovery.read",
        "history.read",
        "history.write",
        "account.read",
        "preferences.read",
        "preferences.write",
    ];
    json!({
        "role": "android",
        "platform": "android",
        "arch": "arm64",
        "host_api": "1.0.0",
        "supported_runtimes": ["declarative"],
        "host_capabilities": capabilities
            .iter()
            .map(|name| json!({ "name": name, "version": "1.0.0" }))
            .collect::<Vec<_>>(),
        "paired_services": [],
        "installed": [],
        "grants": [],
        "preferences": {},
        "permission_decisions": { "denied": [] }
    })
}

fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                // SQLite's shared-memory index (`-shm`) records read marks, so a
                // read-only session lookup changes its bytes even though nothing
                // is written. It is not application state; skip it so the
                // snapshots track real writes only.
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("-shm"))
                {
                    continue;
                }
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn seed(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

/// Sign `bytes` with Ed25519 seed `byte`; returns `(public_key_hex, signature_hex)`.
fn sign_bytes(bytes: &[u8], byte: u8) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("package.lrplug");
    std::fs::write(&path, bytes).unwrap();
    localreel_plugin::package::sign_package(&path, &seed(byte)).unwrap()
}

// ---------------------------------------------------------------------------
// 1. Legacy compatibility and opt-in catalog
// ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_catalog_document_and_artifact_are_unchanged_without_include_unified() {
    let harness = Harness::new(Vec::new());
    let legacy_bytes = legacy_experience("lr.test.legacy", "1.0.0", "Legacy home");
    let unified_bytes = unified_experience("lr.test.unified", "1.0.0", "lr.test", "Unified home");

    let entry = harness.publish_ok(legacy_bytes.clone(), false, None).await;
    assert_eq!(entry["id"], "lr.test.legacy");
    let legacy_digest = sha256(&legacy_bytes);
    assert_eq!(entry["digest"], legacy_digest);

    // The legacy response shape before a unified package exists.
    let response = harness
        .get("/api/v1/extensions/catalog", &harness.viewer)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let before = body_json(response).await;
    let old_keys: Vec<&str> = before
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        old_keys,
        vec![
            "entries",
            "host_api",
            "incompatible",
            "platform",
            "revision",
            "server_id",
            "withdrawn"
        ]
    );
    assert_eq!(before["platform"], "android");
    assert_eq!(before["host_api"], "1.0.0");
    let legacy_entry_keys: Vec<&str> = before["entries"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        legacy_entry_keys,
        vec![
            "artifact_url",
            "bytes",
            "capabilities",
            "conflicts",
            "description",
            "digest",
            "document_url",
            "has_icon",
            "host",
            "icon",
            "id",
            "kind",
            "license",
            "members",
            "name",
            "permissions",
            "platforms",
            "published_at",
            "published_by",
            "publisher",
            "requires",
            "status",
            "version"
        ],
        "legacy catalog entry fields must not change"
    );
    assert_eq!(before["entries"][0]["id"], "lr.test.legacy");

    // Publishing a unified package must not change the legacy fields at all
    // (only the catalog revision moves).
    harness.publish_ok(unified_bytes.clone(), false, None).await;
    let response = harness
        .get("/api/v1/extensions/catalog", &harness.viewer)
        .await;
    let after = body_json(response).await;
    let after_keys: Vec<&str> = after
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        after_keys, old_keys,
        "no new fields without include=unified"
    );
    assert_eq!(after["entries"], before["entries"]);
    assert_eq!(after["incompatible"], before["incompatible"]);
    assert_eq!(after["withdrawn"], before["withdrawn"]);
    assert_eq!(after["server_id"], before["server_id"]);
    assert!(after["revision"].as_u64().unwrap() > before["revision"].as_u64().unwrap());
    assert!(
        !after.to_string().contains("lr.test.unified"),
        "a unified package must not appear in the legacy catalog"
    );

    // Legacy `/document`, `/assets/*path` and `/artifact` keep serving `.lrexp`.
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.legacy/1.0.0/document",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let document = body_json(response).await;
    assert_eq!(document["id"], "lr.test.legacy");
    assert_eq!(
        document["pages"]["home"]["node"]["children"][0]["text"]["en"],
        "Legacy home"
    );

    let response = harness
        .get(
            "/api/v1/extensions/lr.test.legacy/1.0.0/assets/icon.svg",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "image/svg+xml"
    );
    assert_eq!(body_bytes(response).await, LEGACY_ICON);

    let response = harness
        .get(
            "/api/v1/extensions/lr.test.legacy/1.0.0/artifact",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/zip"
    );
    assert_eq!(
        response.headers().get("x-localreel-digest").unwrap(),
        legacy_digest.as_str()
    );
    assert_eq!(
        response.headers().get("etag").unwrap(),
        legacy_digest.as_str()
    );
    assert_eq!(body_bytes(response).await, legacy_bytes);

    // Old endpoints never serve the unified package; the old client cannot
    // mistake it for a legacy package.
    for uri in [
        "/api/v1/extensions/lr.test.unified/1.0.0/document",
        "/api/v1/extensions/lr.test.unified/1.0.0/assets/assets/logo.png",
    ] {
        let response = harness.get(uri, &harness.viewer).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }

    // The unified artifact is served on the same route (new clients only).
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.unified/1.0.0/artifact",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-localreel-digest").unwrap(),
        sha256(&unified_bytes).as_str()
    );
    assert_eq!(body_bytes(response).await, unified_bytes);

    // Opt-in catalog: same legacy fields plus unified lists.
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified&role=android&platform=android&arch=arm64&host_api=1.0.0",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let catalog = body_json(response).await;
    for key in [
        "entries",
        "host_api",
        "incompatible",
        "platform",
        "revision",
        "server_id",
        "withdrawn",
    ] {
        assert_eq!(catalog[key], after[key], "legacy field {key} changed");
    }
    assert_eq!(catalog["unified"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["unified_withdrawn"], json!([]));
    let unified = &catalog["unified"][0];
    let unified_keys: Vec<&str> = unified
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        unified_keys,
        vec![
            "artifact_url",
            "bytes",
            "components",
            "conflicts",
            "description",
            "digest",
            "format",
            "format_version",
            "id",
            "kind",
            "license",
            "name",
            "permissions",
            "preview_url",
            "published_at",
            "published_by",
            "publisher",
            "roles",
            "status",
            "version"
        ]
    );
    assert_eq!(unified["id"], "lr.test.unified");
    assert_eq!(unified["version"], "1.0.0");
    assert_eq!(unified["format"], "localreel.package");
    assert_eq!(unified["format_version"], 1);
    assert_eq!(unified["kind"], "experience");
    assert_eq!(unified["digest"], sha256(&unified_bytes));
    assert_eq!(unified["bytes"], unified_bytes.len());
    assert_eq!(unified["publisher"], "lr.test");
    assert_eq!(unified["roles"], json!(["android"]));
    assert_eq!(unified["permissions"], json!(["history.record"]));
    assert_eq!(unified["conflicts"], json!([]));
    assert_eq!(unified["status"], "published");
    assert_eq!(unified["published_by"], "owner");
    assert!(unified["published_at"].is_i64());
    assert_eq!(
        unified["artifact_url"],
        "/api/v1/extensions/lr.test.unified/1.0.0/artifact"
    );
    assert_eq!(unified["preview_url"], "/api/v1/extensions/preview");
    assert_eq!(unified["name"]["en"], "Unified lr.test.unified");
    let component = &unified["components"][0];
    assert_eq!(component["id"], "lr.test.unified.exp");
    assert_eq!(component["runtime"], "declarative");
    assert_eq!(component["required"], true);
    assert_eq!(component["group"], "experience");
    assert_eq!(component["roles"], json!(["android"]));
    assert_eq!(component["permissions"], json!(["history.record"]));
    assert_eq!(
        component["capabilities"],
        json!(["library.browse", "media.read"])
    );
    assert_eq!(
        component["requires"],
        json!([
            { "capability": "library.browse", "range": "^1.0.0", "source": "local" },
            { "capability": "media.read", "range": "^1.0.0", "source": "local" }
        ])
    );
    assert_eq!(component["provides"], json!([]));
    assert!(
        component.get("entry").is_none(),
        "catalog must not expose entry paths"
    );
    assert!(component.get("title").is_none());
    for forbidden in [
        "\"document\"",
        "\"manifest\"",
        "\"signature\"",
        "\"token\"",
        "experience.json",
        "assets/logo.png",
        harness.data_dir().to_str().unwrap(),
    ] {
        assert!(
            !catalog.to_string().contains(forbidden),
            "catalog leaked {forbidden}: {catalog}"
        );
    }

    // Only include=unified is accepted.
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=everything",
            &harness.viewer,
        )
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("include=unified"));
}

#[tokio::test]
async fn events_still_report_publications_for_both_formats() {
    let harness = Harness::new(Vec::new());
    harness
        .publish_ok(
            unified_experience("lr.test.events", "1.0.0", "lr.test", "Events"),
            false,
            None,
        )
        .await;
    let response = harness
        .get("/api/v1/extensions/events?since=0", &harness.viewer)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let events = body_json(response).await;
    assert_eq!(events["revision"], 1);
    assert_eq!(events["events"][0]["kind"], "published");
    assert_eq!(events["events"][0]["id"], "lr.test.events");
    assert_eq!(events["events"][0]["version"], "1.0.0");
}

// ---------------------------------------------------------------------------
// 2. Admin inspect/publish, preview, withdraw/remove
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unified_packages_are_inspected_published_previewed_and_withdrawn() {
    let harness = Harness::new(Vec::new());
    let bytes = unified_experience("lr.test.unified", "1.0.0", "lr.test", "Unified home");
    let digest = sha256(&bytes);

    // Before any publish: opt-in catalog lists nothing, legacy fields unchanged.
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    let empty_catalog = body_json(response).await;
    assert_eq!(empty_catalog["entries"], json!([]));
    assert_eq!(empty_catalog["unified"], json!([]));
    assert_eq!(empty_catalog["unified_withdrawn"], json!([]));

    // Inspect: full validation, no catalog write.
    let response = harness.inspect(bytes.clone(), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let inspection = body_json(response).await;
    assert_eq!(inspection["format"], "localreel.package");
    assert_eq!(inspection["format_version"], 1);
    assert_eq!(inspection["origin"], "localreel.package/v1");
    assert_eq!(inspection["id"], "lr.test.unified");
    assert_eq!(inspection["version"], "1.0.0");
    assert_eq!(inspection["kind"], "experience");
    assert_eq!(inspection["publisher"], "lr.test");
    assert_eq!(inspection["license"], Value::Null);
    assert_eq!(inspection["digest"], digest);
    assert_eq!(inspection["bytes"], bytes.len());
    assert_eq!(inspection["signature"], "unverified");
    assert_eq!(inspection["document"], Value::Null);
    assert_eq!(inspection["manifest"]["format"], "localreel.package");
    assert_eq!(
        inspection["manifest"]["components"][0]["id"],
        "lr.test.unified.exp"
    );
    assert_eq!(
        inspection["components"][0]["permissions"][0]["name"],
        "history.record"
    );
    let mut required: Vec<&str> = inspection["components"][0]["requires"]
        .as_array()
        .unwrap()
        .iter()
        .map(|requirement| requirement["capability"].as_str().unwrap())
        .collect();
    required.sort_unstable();
    assert_eq!(required, vec!["library.browse", "media.read"]);
    assert_eq!(inspection["files"][0]["path"], "assets/logo.png");
    assert_eq!(inspection["files"][1]["path"], "experience.json");
    assert!(
        harness.catalog().entries.is_empty(),
        "inspect must not publish"
    );
    assert!(harness.catalog().revision == 0);
    assert!(!harness
        .data_dir()
        .join("extensions/packages/lr.test.unified")
        .exists());

    // Publish: entry summary, storage and catalog record.
    let entry = harness.publish_ok(bytes.clone(), false, None).await;
    assert_eq!(entry["id"], "lr.test.unified");
    assert_eq!(entry["version"], "1.0.0");
    assert_eq!(entry["format"], "localreel.package");
    assert_eq!(entry["format_version"], 1);
    assert_eq!(entry["kind"], "experience");
    assert_eq!(entry["digest"], digest);
    assert_eq!(entry["signature"], "unverified");
    assert_eq!(entry["status"], "published");
    assert_eq!(
        entry["capabilities"],
        json!(["library.browse", "media.read"])
    );
    assert_eq!(entry["permissions"], json!(["history.record"]));
    assert_eq!(entry["requires"], json!([]));
    assert_eq!(entry["platforms"], json!(["android"]));
    assert_eq!(entry["host"], Value::Null);
    assert_eq!(entry["icon"], Value::Null);
    assert_eq!(entry["has_icon"], false);
    assert_eq!(entry["members"], json!([]));
    assert_eq!(entry["components"][0]["id"], "lr.test.unified.exp");
    assert_eq!(
        entry["artifact_url"],
        "/api/v1/extensions/lr.test.unified/1.0.0/artifact"
    );
    assert_eq!(entry["preview_url"], "/api/v1/extensions/preview");
    assert!(entry.get("document_url").is_none());
    assert!(entry.get("document").is_none());
    assert!(entry.get("manifest").is_none());

    let package_path = harness
        .data_dir()
        .join("extensions/packages/lr.test.unified/1.0.0.lrplug");
    assert_eq!(std::fs::read(&package_path).unwrap(), bytes);
    let catalog_text =
        std::fs::read_to_string(harness.data_dir().join("extensions/catalog.json")).unwrap();
    assert!(catalog_text.contains("\"format\": \"localreel.package\""));
    assert_eq!(harness.catalog().revision, 1);
    assert_eq!(harness.catalog().entries[0].format, "localreel.package");

    // Publishing the same bytes again is idempotent (no new revision).
    let again = harness.publish_ok(bytes.clone(), false, None).await;
    assert_eq!(again["digest"], digest);
    assert_eq!(harness.catalog().revision, 1);

    // Viewer catalog includes the unified summary.
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified&role=android&platform=android&arch=arm64&host_api=1.0.0",
            &harness.viewer,
        )
        .await;
    let catalog = body_json(response).await;
    assert_eq!(catalog["entries"], json!([]));
    assert_eq!(catalog["unified"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["unified"][0]["id"], "lr.test.unified");

    // Pure preview for a viewer: exactly the T15 report shape.
    let snapshot_before = snapshot(harness.data_dir());
    let response = harness
        .preview(
            &harness.viewer,
            &json!({
                "id": "lr.test.unified",
                "version": "1.0.0",
                "environment": android_environment()
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let preview = body_json(response).await;
    let preview_keys: Vec<&str> = preview
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        preview_keys,
        vec![
            "blocked_reasons",
            "conflicts",
            "dependencies",
            "environment",
            "groups",
            "package",
            "permissions",
            "rejected",
            "selected",
            "skipped",
            "status",
            "would_activate"
        ],
        "preview must match the CLI/T15 report shape"
    );
    assert_eq!(preview["status"], "applicable");
    assert_eq!(preview["blocked_reasons"], json!([]));
    assert_eq!(preview["package"]["format"], "localreel.package");
    assert_eq!(preview["package"]["origin"], "localreel.package/v1");
    assert_eq!(preview["package"]["id"], "lr.test.unified");
    assert_eq!(preview["package"]["digest"], digest);
    assert_eq!(preview["package"]["signature"], "unverified");
    assert_eq!(preview["package"]["legacy"], Value::Null);
    assert_eq!(
        preview["environment"],
        json!({ "role": "android", "platform": "android", "arch": "arm64", "host_api": "1.0.0" })
    );
    assert_eq!(
        preview["selected"],
        json!([{
            "component": "lr.test.unified.exp",
            "group": "experience",
            "runtime": "declarative",
            "match": "exact",
            "required": true
        }])
    );
    assert_eq!(preview["would_activate"], json!(["lr.test.unified.exp"]));
    assert_eq!(
        preview["permissions"],
        json!({
            "added": ["history.record"],
            "existing": [],
            "removed": [],
            "requires_confirmation": true
        })
    );
    let preview_text = preview.to_string();
    for forbidden in [
        harness.data_dir().to_str().unwrap(),
        "experience.json",
        "assets/logo.png",
    ] {
        assert!(
            !preview_text.contains(forbidden),
            "preview leaked {forbidden}: {preview_text}"
        );
    }
    assert!(
        snapshot(harness.data_dir()) == snapshot_before,
        "preview must not write anything"
    );
    assert_eq!(harness.catalog().revision, 1);

    // Administrator may preview too.
    let admin_preview = harness
        .preview_ok(
            &harness.admin,
            "lr.test.unified",
            "1.0.0",
            android_environment(),
        )
        .await;
    assert_eq!(admin_preview, preview);

    // A recorded grant moves the permission to `existing`.
    let mut granted_environment = android_environment();
    granted_environment["grants"] = json!(["history.record"]);
    let granted = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unified",
            "1.0.0",
            granted_environment,
        )
        .await;
    assert_eq!(granted["status"], "applicable");
    assert_eq!(
        granted["permissions"],
        json!({
            "added": [],
            "existing": ["history.record"],
            "removed": [],
            "requires_confirmation": false
        })
    );

    // Explicit denial blocks activation.
    let mut denied_environment = android_environment();
    denied_environment["permission_decisions"] = json!({ "denied": ["history.record"] });
    let denied = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unified",
            "1.0.0",
            denied_environment,
        )
        .await;
    assert_eq!(denied["status"], "blocked");
    assert!(denied["blocked_reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("permission_denied")));

    // Missing required capabilities block activation with the T15 reason.
    let mut missing_capabilities = android_environment();
    missing_capabilities["host_capabilities"] = json!([]);
    let blocked = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unified",
            "1.0.0",
            missing_capabilities,
        )
        .await;
    assert_eq!(blocked["status"], "blocked");
    assert!(blocked["blocked_reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("missing_required_capability")));
    // Nothing would be activated when a required dependency is missing, so no
    // permission is requested either.
    assert_eq!(blocked["would_activate"], json!([]));
    assert_eq!(blocked["permissions"]["added"], json!([]));

    // An installed same-version package with another digest blocks as changed.
    let mut changed_environment = android_environment();
    changed_environment["installed"] = json!([{
        "id": "lr.test.unified",
        "version": "1.0.0",
        "publisher": "lr.test",
        "digest": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
    }]);
    let changed = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unified",
            "1.0.0",
            changed_environment,
        )
        .await;
    assert_eq!(changed["status"], "blocked");
    assert!(changed["blocked_reasons"]
        .as_array()
        .unwrap()
        .contains(&json!("digest_changed")));

    // Preview keeps no device state: everything still matches the snapshot.
    assert!(
        snapshot(harness.data_dir()) == snapshot_before,
        "preview must not write anything"
    );

    // Withdraw: stops serving, stays visible as withdrawn in the opt-in list.
    let response = harness.admin_withdraw("lr.test.unified", "1.0.0").await;
    assert_eq!(response.status(), StatusCode::OK);
    let withdrawn = body_json(response).await;
    assert_eq!(withdrawn["entry"]["status"], "withdrawn");
    assert_eq!(withdrawn["entry"]["format"], "localreel.package");
    assert_eq!(withdrawn["entry"]["signature"], "unverified");
    assert!(withdrawn["entry"]["withdrawn_at"].is_i64());

    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    let catalog = body_json(response).await;
    assert_eq!(catalog["unified"], json!([]));
    assert_eq!(catalog["unified_withdrawn"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["unified_withdrawn"][0]["id"], "lr.test.unified");
    assert_eq!(catalog["unified_withdrawn"][0]["version"], "1.0.0");
    assert!(catalog["unified_withdrawn"][0]["at"].is_i64());
    assert_eq!(
        catalog["entries"],
        json!([]),
        "withdrawn unified stays out of legacy lists"
    );

    let response = harness
        .preview(
            &harness.viewer,
            &json!({
                "id": "lr.test.unified",
                "version": "1.0.0",
                "environment": android_environment()
            }),
        )
        .await;
    expect_error(response, StatusCode::NOT_FOUND, "not_found").await;
    for uri in [
        "/api/v1/extensions/lr.test.unified/1.0.0/artifact",
        "/api/v1/extensions/lr.test.unified/1.0.0/components/lr.test.unified.exp/document",
        "/api/v1/extensions/lr.test.unified/1.0.0/components/lr.test.unified.exp/assets/assets/logo.png",
    ] {
        let response = harness.get(uri, &harness.viewer).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }

    // Republishing the same bytes restores the withdrawn version.
    let restored = harness.publish_ok(bytes.clone(), false, None).await;
    assert_eq!(restored["status"], "published");
    assert_eq!(harness.catalog().revision, 3);
    let preview = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unified",
            "1.0.0",
            android_environment(),
        )
        .await;
    assert_eq!(preview["status"], "applicable");

    // Remove: entry and stored bytes are gone; media/database files untouched.
    let media_dir = harness.data_dir().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    std::fs::write(media_dir.join("keep.mkv"), b"user media must survive").unwrap();
    let media_before = snapshot(&media_dir);
    let db_before = std::fs::read(harness.data_dir().join("api.db")).unwrap();

    let response = harness.admin_remove("lr.test.unified", "1.0.0").await;
    assert_eq!(response.status(), StatusCode::OK);
    let removed = body_json(response).await;
    assert_eq!(
        removed,
        json!({ "removed": { "id": "lr.test.unified", "version": "1.0.0" } })
    );
    assert!(!package_path.exists());
    assert!(harness.catalog().entries.is_empty());
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    let catalog = body_json(response).await;
    assert_eq!(catalog["unified"], json!([]));
    assert_eq!(catalog["unified_withdrawn"], json!([]));
    assert!(
        snapshot(&media_dir) == media_before,
        "remove must not touch media"
    );
    assert!(
        std::fs::read(harness.data_dir().join("api.db")).unwrap() == db_before,
        "remove must not touch the database"
    );
}

// ---------------------------------------------------------------------------
// 3. Components, documents and assets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unified_component_document_and_assets_are_served_only_for_published_packages() {
    let harness = Harness::new(Vec::new());
    let id = "lr.test.assets";
    let version = "1.0.0";
    let text = "Asset experience";
    let bytes = unified_experience_with(
        id,
        version,
        "lr.test",
        text,
        &["history.record"],
        &["media.read"],
        true,
    );
    harness.publish_ok(bytes, false, None).await;
    harness
        .publish_ok(
            unified_server_plugin("lr.test.server", "1.0.0", "lr.test"),
            false,
            None,
        )
        .await;
    let legacy_bytes = legacy_experience("lr.test.legacy", "1.0.0", "Legacy");
    harness.publish_ok(legacy_bytes, false, None).await;
    let (web_bytes, web_document) = unified_web_experience("lr.test.web", "1.0.0", "lr.test");
    harness.publish_ok(web_bytes, false, None).await;

    // Component document: raw validated document bytes.
    let document_uri = format!("/api/v1/extensions/{id}/{version}/components/{id}.exp/document");
    let response = harness.get(&document_uri, &harness.viewer).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        body_bytes(response).await,
        experience_document(&format!("{id}.exp"), text)
    );

    // Component asset: manifest-listed member path verbatim, sensible MIME.
    let asset_uri =
        format!("/api/v1/extensions/{id}/{version}/components/{id}.exp/assets/assets/logo.png");
    let response = harness.get(&asset_uri, &harness.viewer).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("content-type").unwrap(), "image/png");
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(body_bytes(response).await, ASSET_BYTES);

    // Web component documents are served raw to browser/Electron hosts after
    // validating the declarative route/page subset they may interpret.
    let web_document_uri =
        "/api/v1/extensions/lr.test.web/1.0.0/components/lr.test.web.web/document";
    let response = harness.get(web_document_uri, &harness.viewer).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(body_bytes(response).await, web_document);

    // Unlisted or unsafe asset paths are plain 404s.
    for uri in [
        format!("/api/v1/extensions/{id}/{version}/components/{id}.exp/assets/assets/missing.png"),
        format!("/api/v1/extensions/{id}/{version}/components/{id}.exp/assets/assets/..%2F..%2Fcatalog.json"),
        format!("/api/v1/extensions/{id}/{version}/components/{id}.exp/assets/../secret"),
        format!("/api/v1/extensions/{id}/{version}/components/{id}.exp/assets/"),
    ] {
        let response = harness.get(&uri, &harness.viewer).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }

    // Unknown component or a non-declarative component: 404 on both routes.
    for uri in [
        format!("/api/v1/extensions/{id}/{version}/components/nope/document"),
        format!("/api/v1/extensions/{id}/{version}/components/nope/assets/assets/logo.png"),
        "/api/v1/extensions/lr.test.server/1.0.0/components/lr.test.server.server/document".to_string(),
        "/api/v1/extensions/lr.test.server/1.0.0/components/lr.test.server.server/assets/bin/plugin.exe".to_string(),
        "/api/v1/extensions/lr.test.legacy/1.0.0/components/lr.test.legacy/document".to_string(),
        "/api/v1/extensions/lr.test.legacy/1.0.0/components/lr.test.legacy/assets/icon.svg".to_string(),
    ] {
        let response = harness.get(&uri, &harness.viewer).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }

    // The server plugin is a valid unified package but not an experience kind.
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    let catalog = body_json(response).await;
    let plugin = catalog["unified"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "lr.test.server")
        .expect("server plugin listed");
    assert_eq!(plugin["kind"], "plugin");
    let experience = catalog["unified"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == id)
        .expect("experience listed");
    assert_eq!(experience["kind"], "experience");

    // Legacy `/document` and `/assets` still serve the legacy package only.
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.legacy/1.0.0/document",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness
        .get(
            &format!("/api/v1/extensions/{id}/{version}/document"),
            &harness.viewer,
        )
        .await;
    expect_error(response, StatusCode::NOT_FOUND, "not_found").await;

    // Withdrawal stops both routes.
    let response = harness.admin_withdraw(id, version).await;
    assert_eq!(response.status(), StatusCode::OK);
    for uri in [document_uri, asset_uri] {
        let response = harness.get(&uri, &harness.viewer).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

// ---------------------------------------------------------------------------
// 4. Permissions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn viewer_cannot_inspect_publish_withdraw_or_remove_extensions() {
    let harness = Harness::new(Vec::new());
    let bytes = unified_experience("lr.test.unified", "1.0.0", "lr.test", "Guarded");
    let publish_uri = "/api/v1/admin/extensions/publish";
    let inspect_uri = "/api/v1/admin/extensions/inspect";

    // Viewer attempts to inspect/publish a unified package: 403, no side effects.
    let response = harness
        .send(raw_request(
            "POST",
            inspect_uri,
            &harness.viewer,
            bytes.clone(),
            None,
        ))
        .await;
    expect_error(response, StatusCode::FORBIDDEN, "forbidden").await;
    let response = harness
        .send(raw_request(
            "POST",
            publish_uri,
            &harness.viewer,
            bytes.clone(),
            None,
        ))
        .await;
    expect_error(response, StatusCode::FORBIDDEN, "forbidden").await;
    assert!(harness.catalog().entries.is_empty());
    assert_eq!(harness.catalog().revision, 0);
    assert!(!harness
        .data_dir()
        .join("extensions/packages/lr.test.unified")
        .exists());

    // A viewer can read the catalog and preview once an admin published.
    harness.publish_ok(bytes, false, None).await;
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let preview = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unified",
            "1.0.0",
            android_environment(),
        )
        .await;
    assert_eq!(preview["status"], "applicable");

    // Viewer attempts to withdraw/remove/list admin: 403; catalog unchanged.
    let response = harness
        .send(empty_request(
            "POST",
            "/api/v1/admin/extensions/lr.test.unified/1.0.0/withdraw",
            &harness.viewer,
        ))
        .await;
    expect_error(response, StatusCode::FORBIDDEN, "forbidden").await;
    let response = harness
        .send(empty_request(
            "DELETE",
            "/api/v1/admin/extensions/lr.test.unified/1.0.0",
            &harness.viewer,
        ))
        .await;
    expect_error(response, StatusCode::FORBIDDEN, "forbidden").await;
    let response = harness
        .get("/api/v1/admin/extensions", &harness.viewer)
        .await;
    expect_error(response, StatusCode::FORBIDDEN, "forbidden").await;

    let catalog = harness.catalog();
    assert_eq!(catalog.entries.len(), 1);
    assert_eq!(catalog.revision, 1);
    assert!(catalog.entries[0].is_published());

    // Viewer attempts on a legacy package are still 403 too.
    harness
        .publish_ok(
            legacy_experience("lr.test.legacy", "1.0.0", "Old"),
            false,
            None,
        )
        .await;
    let response = harness
        .send(empty_request(
            "POST",
            "/api/v1/admin/extensions/lr.test.legacy/1.0.0/withdraw",
            &harness.viewer,
        ))
        .await;
    expect_error(response, StatusCode::FORBIDDEN, "forbidden").await;
}

// ---------------------------------------------------------------------------
// 5. Optional detached signatures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn optional_signature_if_present_is_verified_and_invalid_signature_is_refused() {
    // Three publisher keys: an active one, a revoked one and an expired one.
    let (active_public, _) = sign_bytes(b"probe", 0x11);
    let (revoked_public, _) = sign_bytes(b"probe", 0x22);
    let (expired_public, _) = sign_bytes(b"probe", 0x33);
    let publishers = vec![
        PluginPublisherConfig {
            id: "lr.test".to_string(),
            public_key: active_public,
            not_after: None,
            revoked: false,
        },
        PluginPublisherConfig {
            id: "lr.revoked".to_string(),
            public_key: revoked_public,
            not_after: None,
            revoked: true,
        },
        PluginPublisherConfig {
            id: "lr.expired".to_string(),
            public_key: expired_public,
            not_after: Some(1),
            revoked: false,
        },
    ];
    let harness = Harness::new(publishers);

    // Signed active package.
    let signed_bytes = unified_experience("lr.test.signed", "1.0.0", "lr.test", "Signed");
    let (_public, signature) = sign_bytes(&signed_bytes, 0x11);

    // Inspect without a header: unverified (unsigned is reported honestly).
    let response = harness.inspect(signed_bytes.clone(), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let inspection = body_json(response).await;
    assert_eq!(inspection["signature"], "unverified");

    // Inspect with the valid signature: verified, still 200 without side effects.
    let response = harness
        .inspect(signed_bytes.clone(), Some(signature.as_str()))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["signature"], "verified");

    // Publish with the valid signature: accepted and recorded.
    let entry = harness
        .publish_ok(signed_bytes.clone(), false, Some(signature.as_str()))
        .await;
    assert_eq!(entry["signature"], "verified");
    let stored = harness.catalog();
    assert_eq!(
        stored.entries[0].signature.as_deref(),
        Some(signature.as_str())
    );
    assert_eq!(stored.entries[0].format, "localreel.package");
    let catalog_text =
        std::fs::read_to_string(harness.data_dir().join("extensions/catalog.json")).unwrap();
    assert!(catalog_text.contains(&signature));
    let preview = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.signed",
            "1.0.0",
            android_environment(),
        )
        .await;
    assert_eq!(preview["package"]["signature"], "verified");
    assert_eq!(preview["blocked_reasons"], json!([]));

    // Admin list reports the signature state.
    let response = harness
        .get("/api/v1/admin/extensions", &harness.admin)
        .await;
    let list = body_json(response).await;
    let listed = list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "lr.test.signed")
        .unwrap();
    assert_eq!(listed["signature"], "verified");
    assert_eq!(listed["format"], "localreel.package");

    // Unsigned package from a publisher with a configured key is still allowed
    // and reported unverified (T11 policy: signatures are optional).
    let unsigned_bytes = unified_experience("lr.test.unsigned", "1.0.0", "lr.test", "Unsigned");
    let entry = harness
        .publish_ok(unsigned_bytes.clone(), false, None)
        .await;
    assert_eq!(entry["signature"], "unverified");
    let preview = harness
        .preview_ok(
            &harness.viewer,
            "lr.test.unsigned",
            "1.0.0",
            android_environment(),
        )
        .await;
    assert_eq!(preview["status"], "applicable");
    assert_eq!(preview["package"]["signature"], "unverified");

    // An invalid signature is refused at publish and never recorded.
    let other_signed = unified_experience("lr.test.invalid", "1.0.0", "lr.test", "Invalid");
    let (_other_public, other_signature) = sign_bytes(&other_signed, 0x44);
    let response = harness
        .publish(other_signed.clone(), false, Some(other_signature.as_str()))
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "extension_invalid").await;
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("signature_invalid"),
        "{error}"
    );
    assert!(harness
        .catalog()
        .entries
        .iter()
        .all(|entry| entry.id != "lr.test.invalid"));

    // A malformed signature is reported as invalid by inspect and refused by publish.
    let malformed = unified_experience("lr.test.malformed", "1.0.0", "lr.test", "Malformed");
    let response = harness.inspect(malformed.clone(), Some("not-hex")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["signature"], "invalid");
    let response = harness.publish(malformed, false, Some("not-hex")).await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "extension_invalid").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("signature_invalid"));

    // Unknown publisher key: inspect reports key_unknown, publish refuses.
    let unknown_bytes = unified_experience("lr.test.unknown", "1.0.0", "lr.other", "Unknown key");
    let (_unknown_public, unknown_signature) = sign_bytes(&unknown_bytes, 0x55);
    let response = harness
        .inspect(unknown_bytes.clone(), Some(unknown_signature.as_str()))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["signature"], "key_unknown");
    let response = harness
        .publish(unknown_bytes, false, Some(unknown_signature.as_str()))
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "extension_invalid").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("signature_key_unknown"));

    // Revoked publisher key.
    let revoked_bytes = unified_experience("lr.test.revoked", "1.0.0", "lr.revoked", "Revoked key");
    let (_revoked_public, revoked_signature) = sign_bytes(&revoked_bytes, 0x22);
    let response = harness
        .inspect(revoked_bytes.clone(), Some(revoked_signature.as_str()))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["signature"], "key_revoked");
    let response = harness
        .publish(revoked_bytes, false, Some(revoked_signature.as_str()))
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "extension_invalid").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("signature_key_revoked"));

    // Expired publisher key.
    let expired_bytes = unified_experience("lr.test.expired", "1.0.0", "lr.expired", "Expired key");
    let (_expired_public, expired_signature) = sign_bytes(&expired_bytes, 0x33);
    let response = harness
        .inspect(expired_bytes.clone(), Some(expired_signature.as_str()))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["signature"], "key_expired");
    let response = harness
        .publish(expired_bytes, false, Some(expired_signature.as_str()))
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "extension_invalid").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("signature_key_expired"));

    // Only the signed + unsigned packages were recorded.
    let ids: Vec<String> = harness
        .catalog()
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    assert_eq!(ids, vec!["lr.test.signed", "lr.test.unsigned"]);

    // Legacy `.lrexp` ignores detached signatures: no signature checks, old
    // response fields and format unchanged.
    let legacy_bytes = legacy_experience("lr.test.legacy", "1.0.0", "Legacy");
    let response = harness.inspect(legacy_bytes.clone(), Some("junk")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let legacy_inspection = body_json(response).await;
    assert!(legacy_inspection.get("format").is_none());
    assert!(legacy_inspection.get("signature").is_none());
    let entry = harness.publish_ok(legacy_bytes, false, Some("junk")).await;
    assert!(entry.get("format").is_none());
    assert!(entry.get("signature").is_none());
    assert_eq!(entry["kind"], "experience");
    let stored = harness.catalog();
    let legacy = stored
        .entries
        .iter()
        .find(|entry| entry.id == "lr.test.legacy")
        .unwrap();
    assert!(legacy.is_legacy());
    assert!(legacy.signature.is_none());
}

// ---------------------------------------------------------------------------
// 6. Broken / tampered packages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_broken_or_tampered_unified_package_is_rejected_and_catalog_is_unchanged() {
    let harness = Harness::new(Vec::new());

    // Manifest with a wrong digest for the document.
    let mut mismatch_manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": "lr.test.mismatch",
        "version": "1.0.0",
        "publisher": "lr.test",
        "name": { "en": "Mismatch" },
        "files": [{ "path": "experience.json", "bytes": 10, "sha256": "00".repeat(32) }],
        "components": [{
            "id": "lr.test.mismatch.exp",
            "group": "experience",
            "required": true,
            "roles": ["android"],
            "runtime": "declarative",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["android"],
            "entry": { "path": "experience.json" }
        }]
    });
    let mismatch_doc = experience_document("lr.test.mismatch.exp", "Mismatch");
    mismatch_manifest["files"][0]["bytes"] = json!(mismatch_doc.len());
    let mismatch_bytes = write_zip(&[
        (
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&mismatch_manifest).unwrap(),
        ),
        ("experience.json".to_string(), mismatch_doc),
    ]);

    // Manifest with an unknown field.
    let mut unknown_manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": "lr.test.unknown",
        "version": "1.0.0",
        "publisher": "lr.test",
        "name": { "en": "Unknown field" },
        "extra": true,
        "files": [],
        "components": []
    });
    unknown_manifest["files"] = json!([]);
    let unknown_bytes = write_zip(&[(
        "manifest.json".to_string(),
        serde_json::to_vec_pretty(&unknown_manifest).unwrap(),
    )]);

    // Manifest mixing `format` with the legacy `schema` marker.
    let conflict_bytes = write_zip(&[(
        "manifest.json".to_string(),
        serde_json::to_vec(&json!({
            "format": "localreel.package",
            "schema": "localreel.experience/v1",
            "format_version": 1,
            "id": "lr.test.conflict",
            "version": "1.0.0",
            "publisher": "lr.test",
            "name": { "en": "Conflict" },
            "files": [],
            "components": []
        }))
        .unwrap(),
    )]);

    // Wrong format version.
    let version_bytes = write_zip(&[(
        "manifest.json".to_string(),
        serde_json::to_vec(&json!({
            "format": "localreel.package",
            "format_version": 2,
            "id": "lr.test.v2",
            "version": "1.0.0",
            "publisher": "lr.test",
            "name": { "en": "V2" },
            "files": [],
            "components": []
        }))
        .unwrap(),
    )]);

    // Invalid package id.
    let bad_id_bytes = write_zip(&[(
        "manifest.json".to_string(),
        serde_json::to_vec(&json!({
            "format": "localreel.package",
            "format_version": 1,
            "id": "Bad ID",
            "version": "1.0.0",
            "publisher": "lr.test",
            "name": { "en": "Bad id" },
            "files": [],
            "components": []
        }))
        .unwrap(),
    )]);

    // Manifest references a document that is missing from the archive.
    let manifest_only = write_zip(&[(
        "manifest.json".to_string(),
        serde_json::to_vec(&json!({
            "format": "localreel.package",
            "format_version": 1,
            "id": "lr.test.missingfile",
            "version": "1.0.0",
            "publisher": "lr.test",
            "name": { "en": "Missing file" },
            "files": [{
                "path": "experience.json",
                "bytes": 10,
                "sha256": "00".repeat(32)
            }],
            "components": [{
                "id": "lr.test.missingfile.exp",
                "group": "experience",
                "required": true,
                "roles": ["android"],
                "runtime": "declarative",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "platforms": ["android"],
                "entry": { "path": "experience.json" }
            }]
        }))
        .unwrap(),
    )]);

    // Declarative document whose id does not match its component.
    let mismatched_doc = experience_document("lr.test.other.exp", "Wrong id");
    let doc_mismatch_manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": "lr.test.docmismatch",
        "version": "1.0.0",
        "publisher": "lr.test",
        "name": { "en": "Doc mismatch" },
        "files": [{
            "path": "experience.json",
            "bytes": mismatched_doc.len(),
            "sha256": sha256(&mismatched_doc)
        }],
        "components": [{
            "id": "lr.test.docmismatch.exp",
            "group": "experience",
            "required": true,
            "roles": ["android"],
            "runtime": "declarative",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["android"],
            "entry": { "path": "experience.json" }
        }]
    });
    let doc_mismatch_bytes = write_zip(&[
        (
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&doc_mismatch_manifest).unwrap(),
        ),
        ("experience.json".to_string(), mismatched_doc),
    ]);

    // Unsafe archive entry.
    let unsafe_doc = experience_document("lr.test.unsafe.exp", "Unsafe");
    let unsafe_manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": "lr.test.unsafe",
        "version": "1.0.0",
        "publisher": "lr.test",
        "name": { "en": "Unsafe" },
        "files": [{
            "path": "experience.json",
            "bytes": unsafe_doc.len(),
            "sha256": sha256(&unsafe_doc)
        }],
        "components": [{
            "id": "lr.test.unsafe.exp",
            "group": "experience",
            "required": true,
            "roles": ["android"],
            "runtime": "declarative",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["android"],
            "entry": { "path": "experience.json" }
        }]
    });
    let unsafe_bytes = write_zip(&[
        (
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&unsafe_manifest).unwrap(),
        ),
        ("experience.json".to_string(), unsafe_doc),
        ("../evil.txt".to_string(), b"escape".to_vec()),
    ]);

    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("wrong digest", mismatch_bytes, "digest_mismatch"),
        ("unknown field", unknown_bytes, "unknown_field"),
        ("format conflict", conflict_bytes, "format_conflict"),
        ("format version", version_bytes, "format_unsupported"),
        ("invalid id", bad_id_bytes, "invalid_id"),
        ("missing listed file", manifest_only, "files_mismatch"),
        (
            "document id mismatch",
            doc_mismatch_bytes,
            "document_id_mismatch",
        ),
        ("unsafe archive entry", unsafe_bytes, "unsafe_path"),
        (
            "not a zip",
            b"this is not a package".to_vec(),
            "archive_invalid",
        ),
    ];

    for (label, bytes, expected_code) in cases {
        let response = harness.inspect(bytes.clone(), None).await;
        let actual = response.status();
        let body = body_json(response).await;
        assert_eq!(actual, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(
            body["error"]["code"], "extension_invalid",
            "{label}: {body}"
        );
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(expected_code),
            "{label}: expected {expected_code} in {body}"
        );

        let response = harness.publish(bytes, false, None).await;
        let actual = response.status();
        let body = body_json(response).await;
        assert_eq!(actual, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(
            body["error"]["code"], "extension_invalid",
            "{label}: {body}"
        );
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(expected_code),
            "{label}: expected {expected_code} in {body}"
        );

        let catalog = harness.catalog();
        assert!(catalog.entries.is_empty(), "{label}: catalog changed");
        assert_eq!(catalog.revision, 0, "{label}: revision changed");
    }

    // Failed uploads leave no temp files behind.
    let uploads = harness.data_dir().join("extensions/.uploads");
    if uploads.exists() {
        assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 0);
    }

    // A broken legacy package is refused the old way and changes nothing.
    let legacy_broken = b"broken legacy bytes".to_vec();
    let response = harness.publish(legacy_broken, false, None).await;
    expect_error(response, StatusCode::BAD_REQUEST, "extension_invalid").await;
    assert!(harness.catalog().entries.is_empty());

    // The catalog is still healthy: a valid package publishes normally.
    let entry = harness
        .publish_ok(
            unified_experience("lr.test.good", "1.0.0", "lr.test", "Good"),
            false,
            None,
        )
        .await;
    assert_eq!(entry["id"], "lr.test.good");
    assert_eq!(harness.catalog().revision, 1);
}

// ---------------------------------------------------------------------------
// 7. Replace / cross-format rules / version sorting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn republishing_replacing_and_removing_unified_packages_follow_the_old_version_rules() {
    let harness = Harness::new(Vec::new());
    let id = "lr.test.replace";
    let first = unified_experience(id, "1.0.0", "lr.test", "First");
    let second = unified_experience(id, "1.0.0", "lr.test", "Second");
    let first_digest = sha256(&first);
    let second_digest = sha256(&second);

    harness.publish_ok(first.clone(), false, None).await;
    assert_eq!(harness.catalog().revision, 1);

    // Different bytes for the same version need an explicit replace.
    let response = harness.publish(second.clone(), false, None).await;
    let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
    assert_eq!(
        error["error"]["message_key"],
        "apiError.extensionVersionConflict"
    );
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("replace it explicitly"));
    let catalog = harness.catalog();
    assert_eq!(catalog.revision, 1);
    assert_eq!(catalog.entries[0].digest, first_digest);
    assert_eq!(
        std::fs::read(
            harness
                .data_dir()
                .join("extensions/packages/lr.test.replace/1.0.0.lrplug")
        )
        .unwrap(),
        first
    );

    // replace=true swaps the stored bytes and the catalog digest.
    let replaced = harness.publish_ok(second.clone(), true, None).await;
    assert_eq!(replaced["digest"], second_digest);
    assert_eq!(harness.catalog().revision, 2);
    assert_eq!(
        std::fs::read(
            harness
                .data_dir()
                .join("extensions/packages/lr.test.replace/1.0.0.lrplug")
        )
        .unwrap(),
        second
    );
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.replace/1.0.0/artifact",
            &harness.viewer,
        )
        .await;
    assert_eq!(body_bytes(response).await, second);

    // Cross-format publication never happens silently: a legacy `.lrexp` at the
    // same key needs replace=true, and the old file is replaced cleanly.
    let legacy = legacy_experience(id, "1.0.0", "Legacy replacement");
    let response = harness.publish(legacy.clone(), false, None).await;
    let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("already published as a unified .lrplug package"));

    let replaced_legacy = harness.publish_ok(legacy.clone(), true, None).await;
    assert_eq!(replaced_legacy["digest"], sha256(&legacy));
    assert!(
        replaced_legacy.get("format").is_none(),
        "legacy summary stays old-shaped"
    );
    assert!(replaced_legacy.get("signature").is_none());
    let package_dir = harness
        .data_dir()
        .join("extensions/packages/lr.test.replace");
    assert!(!package_dir.join("1.0.0.lrplug").exists());
    assert!(package_dir.join("1.0.0.lrexp").exists());
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.replace/1.0.0/document",
            &harness.viewer,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.replace/1.0.0/artifact",
            &harness.viewer,
        )
        .await;
    assert_eq!(body_bytes(response).await, legacy);
    let catalog = harness.catalog();
    assert_eq!(catalog.entries.len(), 1);
    assert!(catalog.entries[0].is_legacy());

    // Replacing the legacy entry with a unified package again removes the
    // `.lrexp` file and stops serving the old document.
    let third = unified_experience(id, "1.0.0", "lr.test", "Third");
    let replaced_unified = harness.publish_ok(third.clone(), true, None).await;
    assert_eq!(replaced_unified["format"], "localreel.package");
    assert!(!package_dir.join("1.0.0.lrexp").exists());
    assert!(package_dir.join("1.0.0.lrplug").exists());
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.replace/1.0.0/document",
            &harness.viewer,
        )
        .await;
    expect_error(response, StatusCode::NOT_FOUND, "not_found").await;

    // The same bytes again are idempotent.
    let revision = harness.catalog().revision;
    let again = harness.publish_ok(third.clone(), false, None).await;
    assert_eq!(again["digest"], sha256(&third));
    assert_eq!(harness.catalog().revision, revision);

    // A second version is listed next to the first, newest first in `/versions`
    // and both versions appear in the opt-in catalog.
    harness
        .publish_ok(
            unified_experience(id, "2.0.0", "lr.test", "Fourth"),
            false,
            None,
        )
        .await;
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    let catalog = body_json(response).await;
    assert_eq!(catalog["unified"].as_array().unwrap().len(), 2);
    assert_eq!(catalog["unified"][0]["version"], "1.0.0");
    assert_eq!(catalog["unified"][1]["version"], "2.0.0");
    let response = harness
        .get("/api/v1/extensions/lr.test.replace", &harness.viewer)
        .await;
    let versions = body_json(response).await;
    assert_eq!(versions["versions"][0]["version"], "2.0.0");
    assert_eq!(versions["versions"][1]["version"], "1.0.0");
    assert_eq!(versions["versions"][0]["format"], "localreel.package");

    // Remove both versions: catalog and files are cleaned up.
    for version in ["1.0.0", "2.0.0"] {
        let response = harness.admin_remove(id, version).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert!(harness.catalog().entries.is_empty());
    assert!(!package_dir.join("1.0.0.lrplug").exists());
    assert!(!package_dir.join("2.0.0.lrplug").exists());
    let response = harness.admin_remove(id, "1.0.0").await;
    expect_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

// ---------------------------------------------------------------------------
// 8. Preview validation and limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn preview_validates_input_and_enforces_limits() {
    let harness = Harness::new(Vec::new());
    harness
        .publish_ok(
            unified_experience("lr.test.unified", "1.0.0", "lr.test", "Preview"),
            false,
            None,
        )
        .await;
    harness
        .publish_ok(
            legacy_experience("lr.test.legacy", "1.0.0", "Legacy"),
            false,
            None,
        )
        .await;
    let snapshot_before = snapshot(harness.data_dir());

    let preview_uri = "/api/v1/extensions/preview";

    // Unknown top-level field.
    let response = harness
        .send(json_request(
            "POST",
            preview_uri,
            &harness.viewer,
            &json!({
                "id": "lr.test.unified",
                "version": "1.0.0",
                "environment": android_environment(),
                "token": "secret"
            }),
        ))
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unknown field"));

    // Unknown environment field.
    let mut environment = android_environment();
    environment["token"] = json!("secret");
    let response = harness
        .preview(
            &harness.viewer,
            &json!({ "id": "lr.test.unified", "version": "1.0.0", "environment": environment }),
        )
        .await;
    expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;

    // Missing required field.
    let response = harness
        .send(json_request(
            "POST",
            preview_uri,
            &harness.viewer,
            &json!({ "version": "1.0.0", "environment": android_environment() }),
        ))
        .await;
    expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;

    // Malformed JSON.
    let response = harness
        .send(raw_request(
            "POST",
            preview_uri,
            &harness.viewer,
            b"{".to_vec(),
            None,
        ))
        .await;
    expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;

    // Unknown package and legacy package semantics.
    let response = harness
        .preview(
            &harness.viewer,
            &json!({
                "id": "lr.test.nope",
                "version": "1.0.0",
                "environment": android_environment()
            }),
        )
        .await;
    expect_error(response, StatusCode::NOT_FOUND, "not_found").await;

    let response = harness
        .preview(
            &harness.viewer,
            &json!({
                "id": "lr.test.legacy",
                "version": "1.0.0",
                "environment": android_environment()
            }),
        )
        .await;
    let error = expect_error(response, StatusCode::CONFLICT, "extension_not_unified").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("legacy .lrexp"));

    // Invalid environment host_api is a clear 400.
    let mut bad_host_api = android_environment();
    bad_host_api["host_api"] = json!("not-a-version");
    let response = harness
        .preview(
            &harness.viewer,
            &json!({ "id": "lr.test.unified", "version": "1.0.0", "environment": bad_host_api }),
        )
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("preview environment is invalid"));

    // Environment list limits.
    let capabilities: Vec<Value> = (0..257)
        .map(|index| json!({ "capability": format!("cap{index}"), "version": "1.0.0" }))
        .collect();
    let mut too_many = android_environment();
    too_many["host_capabilities"] = json!(capabilities);
    let response = harness
        .preview(
            &harness.viewer,
            &json!({ "id": "lr.test.unified", "version": "1.0.0", "environment": too_many }),
        )
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("host_capabilities"));

    let grants: Vec<Value> = (0..1025)
        .map(|index| json!(format!("perm.{index}")))
        .collect();
    let mut too_many = android_environment();
    too_many["grants"] = json!(grants);
    let response = harness
        .preview(
            &harness.viewer,
            &json!({ "id": "lr.test.unified", "version": "1.0.0", "environment": too_many }),
        )
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("grants"));

    let mut too_many = android_environment();
    too_many["supported_runtimes"] = json!([
        "process",
        "declarative",
        "web",
        "process",
        "declarative",
        "web",
        "process",
        "declarative",
        "web"
    ]);
    let response = harness
        .preview(
            &harness.viewer,
            &json!({ "id": "lr.test.unified", "version": "1.0.0", "environment": too_many }),
        )
        .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("supported_runtimes"));

    // Body over 1 MiB is refused before parsing.
    let mut oversized = serde_json::to_vec(&json!({
        "id": "lr.test.unified",
        "version": "1.0.0",
        "environment": android_environment()
    }))
    .unwrap();
    oversized.resize(1024 * 1024 + 1, b' ');
    let response = harness
        .send(raw_request(
            "POST",
            preview_uri,
            &harness.viewer,
            oversized,
            None,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let error = body_json(response).await;
    assert_eq!(error["error"]["code"], "payload_too_large");

    // None of the rejected previews wrote anything.
    assert!(
        snapshot(harness.data_dir()) == snapshot_before,
        "rejected previews must not write anything"
    );
}

// ---------------------------------------------------------------------------
// 9. Preview error mapping: environment conflicts are 4xx, server faults 500
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unified_preview_maps_reserved_host_capability_to_conflict() {
    let harness = Harness::new(Vec::new());
    // `media.read` is host-provided on Android. A package component may declare
    // it as provided (manifest validation allows it; reservedness depends on the
    // device's reported capabilities), so inspect and publish must accept this
    // package. Preview used to turn the T15 `capability_reserved` error into a
    // 500 because every T15 error except `version_invalid` was treated as
    // internal.
    let reserved = unified_experience_full(
        ("lr.test.reserved", "1.0.0", "lr.test"),
        "Reserved capability",
        &[],
        &["library.browse"],
        &["media.read"],
        false,
    );
    let response = harness.inspect(reserved.clone(), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let inspection = body_json(response).await;
    assert_eq!(
        inspection["components"][0]["provides"][0]["capability"],
        "media.read"
    );
    let entry = harness.publish_ok(reserved, false, None).await;
    assert_eq!(
        entry["components"][0]["provides"][0]["capability"],
        "media.read"
    );
    let revision = harness.catalog().revision;
    let snapshot_before = snapshot(harness.data_dir());
    let data_dir = harness.data_dir().to_str().unwrap().to_string();

    // Android's full capability snapshot includes `media.read` → 409 with a
    // stable code and the T15 reason in the message (never a 500).
    let response = harness
        .preview(
            &harness.viewer,
            &json!({
                "id": "lr.test.reserved",
                "version": "1.0.0",
                "environment": android_full_environment()
            }),
        )
        .await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a reserved host capability is an environment conflict, not a server error: {body}"
    );
    assert_eq!(body["error"]["code"], "extension_capability_reserved");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("capability_reserved:"), "{message}");
    assert!(message.contains("media.read"), "{message}");
    assert!(message.contains("lr.test.reserved.exp"), "{message}");
    assert!(body["error"].get("detail").is_none(), "{body}");
    assert!(!body.to_string().contains(&data_dir), "{body}");

    // The same answer for an administrator (the mapping is not role-dependent).
    let response = harness
        .preview(
            &harness.admin,
            &json!({
                "id": "lr.test.reserved",
                "version": "1.0.0",
                "environment": android_full_environment()
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);

    // No side effects: nothing was installed/granted/written; catalog unchanged.
    assert_eq!(harness.catalog().revision, revision);
    assert_eq!(snapshot(harness.data_dir()), snapshot_before);

    // On a device that does not report `media.read` as host-provided, the same
    // package previews normally: `provides` only conflicts with host names.
    let mut limited = android_full_environment();
    limited["host_capabilities"] = json!([{ "name": "library.browse", "version": "1.0.0" }]);
    let preview = harness
        .preview_ok(&harness.viewer, "lr.test.reserved", "1.0.0", limited)
        .await;
    assert_eq!(preview["status"], "applicable");
    assert_eq!(preview["would_activate"], json!(["lr.test.reserved.exp"]));
    assert_eq!(preview["package"]["signature"], "unverified");
    assert_eq!(harness.catalog().revision, revision);
    assert_eq!(snapshot(harness.data_dir()), snapshot_before);

    // Server-side faults stay 500: a published package whose stored bytes are
    // damaged is not a client error, and the response leaks no path.
    harness
        .publish_ok(
            unified_experience("lr.test.damaged", "1.0.0", "lr.test", "Damaged"),
            false,
            None,
        )
        .await;
    let damaged_path = harness
        .data_dir()
        .join("extensions/packages/lr.test.damaged/1.0.0.lrplug");
    std::fs::write(&damaged_path, b"not the package the catalog pinned").unwrap();
    let response = harness
        .preview(
            &harness.viewer,
            &json!({
                "id": "lr.test.damaged",
                "version": "1.0.0",
                "environment": android_environment()
            }),
        )
        .await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"]["code"], "internal");
    assert!(!body.to_string().contains(&data_dir), "{body}");
}

// ---------------------------------------------------------------------------
// 10. No path/document leaks in the new outputs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unified_catalog_entries_do_not_leak_document_or_server_paths() {
    let harness = Harness::new(Vec::new());
    let id = "lr.test.private";
    harness
        .publish_ok(
            unified_experience_with(
                id,
                "1.0.0",
                "lr.test",
                "Private path check",
                &["history.record"],
                &["media.read"],
                true,
            ),
            false,
            None,
        )
        .await;
    let data_dir = harness.data_dir().to_str().unwrap().to_string();

    // Catalog with include=unified: no document, manifest, entry paths or
    // server paths.
    let response = harness
        .get(
            "/api/v1/extensions/catalog?include=unified",
            &harness.viewer,
        )
        .await;
    let catalog_body = body_bytes(response).await;
    let catalog_text = String::from_utf8_lossy(&catalog_body).to_string();
    for forbidden in [
        data_dir.as_str(),
        "experience.json",
        "assets/logo.png",
        "\"document\"",
        "\"manifest\"",
        "\"entry\"",
        "\"signature\"",
        "\"path\"",
    ] {
        assert!(
            !catalog_text.contains(forbidden),
            "catalog leaked {forbidden}: {catalog_text}"
        );
    }

    // Admin list: components, format and signature state, but no document body
    // or absolute server paths.
    let response = harness
        .get("/api/v1/admin/extensions", &harness.admin)
        .await;
    let admin_body = body_bytes(response).await;
    let admin_text = String::from_utf8_lossy(&admin_body).to_string();
    for forbidden in [
        data_dir.as_str(),
        "experience.json",
        "assets/logo.png",
        "\"document\"",
        "\"manifest\"",
        "\"entry\"",
    ] {
        assert!(
            !admin_text.contains(forbidden),
            "admin list leaked {forbidden}: {admin_text}"
        );
    }
    assert!(admin_text.contains("\"format\":\"localreel.package\""));
    assert!(admin_text.contains("\"components\""));
    assert!(admin_text.contains("\"signature\":\"unverified\""));

    // Inspect (admin-only) may show the manifest's relative file names, but
    // never the server data directory.
    let response = harness
        .inspect(
            unified_experience_with(
                "lr.test.private2",
                "1.0.0",
                "lr.test",
                "Private path check 2",
                &[],
                &[],
                true,
            ),
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let inspection_text = String::from_utf8_lossy(&body_bytes(response).await).to_string();
    assert!(inspection_text.contains("experience.json"));
    assert!(!inspection_text.contains(&data_dir));

    // Preview response has no file names or server paths.
    let preview = harness
        .preview_ok(&harness.viewer, id, "1.0.0", android_environment())
        .await;
    let preview_text = preview.to_string();
    for forbidden in [
        data_dir.as_str(),
        "experience.json",
        "assets/logo.png",
        "\"document\"",
        "\"manifest\"",
    ] {
        assert!(
            !preview_text.contains(forbidden),
            "preview leaked {forbidden}: {preview_text}"
        );
    }

    // Error messages never include the data directory either.
    let response = harness
        .get(
            "/api/v1/extensions/lr.test.none/1.0.0/components/x/document",
            &harness.viewer,
        )
        .await;
    let error = body_json(response).await;
    assert!(!error.to_string().contains(&data_dir));

    // Withdraw/remove responses echo only the key.
    let response = harness.admin_withdraw(id, "1.0.0").await;
    let withdrawn = body_json(response).await;
    assert!(!withdrawn.to_string().contains(&data_dir));
    let response = harness.admin_remove(id, "1.0.0").await;
    let removed = body_json(response).await;
    assert!(!removed.to_string().contains(&data_dir));
}

// ---------------------------------------------------------------------------
// 11. Withdraw/remove do not touch media or other user data
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unified_withdraw_and_remove_stop_distribution_without_touching_media() {
    let harness = Harness::new(Vec::new());
    let media_dir = harness.data_dir().join("media");
    std::fs::create_dir_all(media_dir.join("movies")).unwrap();
    std::fs::write(media_dir.join("movies/keep.mkv"), b"movie bytes").unwrap();
    std::fs::write(media_dir.join("keep.srt"), b"subtitle bytes").unwrap();
    let media_before = snapshot(&media_dir);
    let db_before = std::fs::read(harness.data_dir().join("api.db")).unwrap();

    let bytes = unified_experience("lr.test.media", "1.0.0", "lr.test", "Media safe");
    harness.publish_ok(bytes, false, None).await;
    let response = harness.admin_withdraw("lr.test.media", "1.0.0").await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness.admin_remove("lr.test.media", "1.0.0").await;
    assert_eq!(response.status(), StatusCode::OK);

    assert!(snapshot(&media_dir) == media_before);
    assert!(std::fs::read(harness.data_dir().join("api.db")).unwrap() == db_before);
    assert!(harness.catalog().entries.is_empty());
    assert!(!harness
        .data_dir()
        .join("extensions/packages/lr.test.media/1.0.0.lrplug")
        .exists());

    // Legacy withdraw/remove likewise leaves media/database alone.
    let legacy = legacy_experience("lr.test.legacy", "1.0.0", "Legacy media safe");
    harness.publish_ok(legacy, false, None).await;
    let response = harness.admin_withdraw("lr.test.legacy", "1.0.0").await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness.admin_remove("lr.test.legacy", "1.0.0").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(snapshot(&media_dir) == media_before);
    assert!(std::fs::read(harness.data_dir().join("api.db")).unwrap() == db_before);
}
