use std::convert::Infallible;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, patch, post, put},
    Extension, Json, Router,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio_stream::{wrappers::BroadcastStream, Stream, StreamExt};
use tower_http::services::ServeDir;

use localreel_kernel::jobs::JobRecord;
use localreel_kernel::storage::{MediaUri, Storage};
use localreel_kernel::time::now_secs;
use localreel_media::model::SeriesSummary;
use localreel_media::playback::{
    decide_playback, decide_processing_trial, direct_play_supported, is_hls, preferred_preset,
    AudioTrackFacts, ClientPlaybackCapabilities, DegradeAcceptance, HdrFormat, MediaFacts,
    NetworkConditions, PlaybackAction, PlaybackDecision, PlaybackDecisionInput,
    PlaybackEnvironment, PlaybackPreferences, PlaybackStatus, PlaybackTarget, ReasonCode,
    SubtitleSource, SubtitleTrackFacts,
};
use localreel_media::{
    BackupImportReport, CacheGcReport, CacheStats, CurrentUser, DeleteSourceReport, FeedItem,
    Media, MediaFilter, MediaState, RemapReport, ScanIssue, ScanRun, Source, Track,
};
use localreel_media_processing::ProcessingOperation;
use localreel_plugin::capability::SecretUseScope;
use localreel_plugin::{AuditEvent, BrokerRequest};

use crate::auth;
use crate::error::ApiError;
use crate::guard::{detail_scope, loopback_guard, security_headers};
use crate::state::AppState;

const MAX_RANGE_CHUNK: u64 = 8 * 1024 * 1024;

pub fn router(state: Arc<AppState>) -> Router {
    let thumbnails = ServeDir::new(state.config.media.thumbnail_dir.clone());
    let transcodes = ServeDir::new(state.config.media.transcode_dir.clone());
    let previews = ServeDir::new(state.config.media.preview_dir.clone());
    let posters = ServeDir::new(state.config.media.poster_dir.clone());
    let embedded = crate::web::is_embedded();
    let web_dir = state.config.resolved_web_dir();

    // Reachable without a session: the launcher's health probe and the sign-in
    // endpoints themselves.
    let public_api = Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/desktop/identity", get(desktop_identity))
        .route("/api/v1/auth/status", get(auth::status))
        .route("/api/v1/auth/setup", post(auth::setup))
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/device", post(auth::device_login))
        // The pairing code a phone scans or types: no password, one use.
        .route("/api/v1/auth/pair", post(pair_device))
        .route("/api/v1/auth/logout", post(auth::logout))
        // A share link is the only resource an unauthenticated request may
        // name; it grants read access to one item and nothing else.
        .route("/api/v1/share/:token", get(crate::shares::meta))
        .route("/api/v1/share/:token/stream", get(crate::shares::stream))
        .route(
            "/api/v1/share/:token/download",
            get(crate::shares::download),
        )
        // Plugins have no browser session; this one authenticates with the
        // token the host gave the sidecar when it started it.
        .route("/api/v1/plugin-proxy", post(plugin_proxy))
        .route("/api/v1/plugin-broker/fetch", post(plugin_broker_fetch))
        .route("/api/v1/plugin-broker/fs", post(plugin_broker_fs))
        .route("/api/v1/plugin-broker/catalog", post(plugin_broker_catalog))
        .route(
            "/api/v1/plugin-broker/schedule",
            post(plugin_broker_schedule),
        )
        .route(
            "/api/v1/plugin-broker/blob/:name",
            put(plugin_broker_blob_put)
                .get(plugin_broker_blob_get)
                .delete(plugin_broker_blob_delete),
        );

    // Any signed-in account: the shared library plus that account's own state.
    let user_api = Router::new()
        .route("/api/v1/auth/me", get(auth::me))
        .route(
            "/api/v1/auth/device/revoke",
            post(auth::revoke_current_device),
        )
        .route("/api/v1/media", get(list_media))
        .route("/api/v1/feed", get(feed))
        .route("/api/v1/series", get(list_series))
        // The folder list is part of browsing, not administration: a viewer
        // picks a folder in the media library. The handler is the same one the
        // console uses; it is already scoped to the requesting account.
        .route("/api/v1/library/folders", get(library_folders))
        .route("/api/v1/collections", get(list_collections))
        .route("/api/v1/series/:id", get(series_detail))
        .route("/api/v1/search", get(search_media))
        .route("/api/v1/media/:id", get(get_media))
        .route("/api/v1/media/:id/tracks", get(list_tracks))
        .route("/api/v1/media/:id/state", get(get_state).put(put_state))
        .route("/api/v1/media/:id/playback", post(prepare_playback))
        .route("/api/v1/media/:id/preview.vtt", get(preview_vtt))
        .route(
            "/api/v1/media/:id/stream",
            get(stream_media).head(head_media),
        )
        // Share links for one item: any signed-in account may make one, because
        // it can already watch the item itself.
        .route(
            "/api/v1/media/:id/share",
            post(crate::shares::create).get(crate::shares::list),
        )
        .route("/api/v1/shares/:token", delete(crate::shares::revoke))
        .route("/api/v1/events", get(events))
        .nest_service("/thumbnails", thumbnails)
        .nest_service("/transcodes", transcodes)
        .nest_service("/previews", previews)
        .nest_service("/posters", posters)
        .route("/hls/*path", get(serve_hls))
        // Published Android experience packages: any signed-in account reads,
        // only an administrator writes (see extensions.rs).
        .merge(crate::extensions::viewer_routes())
        .merge(crate::history_api::routes())
        .merge(crate::works_api::routes());

    // Administrators only: library structure, jobs, backups and accounts.
    let admin_api = Router::new()
        .route("/api/v1/admin/health", get(admin_health))
        .route("/api/v1/admin/update", get(admin_update))
        .route("/api/v1/admin/update/download", post(update_download))
        .route("/api/v1/admin/update/apply", post(update_apply))
        .route("/api/v1/admin/shutdown", post(shutdown_server))
        .route("/api/v1/admin/cache", get(cache_stats))
        .route("/api/v1/admin/audit", get(admin_audit))
        .route(
            "/api/v1/admin/config",
            get(admin_config).patch(patch_admin_config),
        )
        .route(
            "/api/v1/admin/autostart",
            get(autostart_status).patch(patch_autostart),
        )
        .route("/api/v1/admin/cache/gc", post(run_cache_gc))
        .route("/api/v1/plugins", get(list_plugins))
        // Uninstall: stop it, drop the config entry, delete the package
        // LocalReel installed. The id is in the path so a DELETE names exactly
        // one plugin.
        .route("/api/v1/plugins/:id", delete(plugin_uninstall))
        .route("/api/v1/plugins/sandbox-status", get(plugin_sandbox_status))
        .route("/api/v1/plugins/:id/icon", get(plugin_icon))
        .route(
            "/api/v1/plugins/packages/inspect",
            post(inspect_plugin_package),
        )
        .route("/api/v1/plugins/packages/stage", post(stage_plugin_package))
        .route(
            "/api/v1/plugins/packages/upload",
            post(upload_plugin_package).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/v1/plugins/packages", get(list_staged_packages))
        .route(
            "/api/v1/plugins/packages/install",
            post(install_staged_package),
        )
        .route(
            "/api/v1/plugins/packages/:id/:version",
            delete(delete_staged_package),
        )
        .route("/api/v1/plugins/audit", get(plugin_audit))
        .route("/api/v1/plugins/verifications", get(plugin_verifications))
        .route(
            "/api/v1/plugins/verifications/verify",
            get(plugin_verification_chain),
        )
        .route(
            "/api/v1/plugins/verifications/anchor",
            get(plugin_verification_anchor),
        )
        .route(
            "/api/v1/plugins/:id/capabilities",
            get(plugin_capabilities).post(grant_plugin_capability),
        )
        .route(
            "/api/v1/plugins/:id/capabilities/:capability",
            delete(revoke_plugin_capability),
        )
        .route("/api/v1/plugins/:id/secrets", get(list_plugin_secrets))
        .route(
            "/api/v1/plugins/:id/secrets/:handle",
            put(store_plugin_secret).delete(delete_plugin_secret),
        )
        .route("/api/v1/plugins/:id/restart", post(plugin_restart))
        .route("/api/v1/plugins/:id/enable", post(plugin_enable))
        .route("/api/v1/plugins/:id/disable", post(plugin_disable))
        .route("/api/v1/plugins/:id/logs", get(plugin_logs))
        .route("/api/v1/plugin-schedules", get(list_plugin_schedules))
        .route(
            "/api/v1/plugin-schedules/:plugin/:version",
            delete(delete_plugin_schedule),
        )
        .route("/api/v1/catalog/drafts", get(list_catalog_drafts))
        .route("/api/v1/admin/collections", get(list_admin_collections))
        .route(
            "/api/v1/admin/collections/:id",
            delete(delete_admin_collection).patch(patch_admin_collection),
        )
        .route("/api/v1/plugins/:id/blobs", get(list_plugin_blobs))
        .route("/api/v1/metadata", get(metadata_status))
        .route("/api/v1/metadata/match", post(match_metadata))
        .route("/api/v1/backup", get(download_backup).post(upload_backup))
        .route("/api/v1/backup/restore", post(enqueue_restore))
        .route("/api/v1/backup/restore/upload", post(upload_restore_file))
        .route("/api/v1/scan-runs", get(list_scan_runs))
        .route("/api/v1/scan-issues", get(list_scan_issues))
        .route("/api/v1/sources", get(list_sources).post(add_source))
        .route(
            "/api/v1/sources/:id",
            patch(patch_source).delete(delete_source),
        )
        .route("/api/v1/sources/:id/scan", post(scan_source))
        .route("/api/v1/sources/:id/remap", post(remap_source))
        .route("/api/v1/jobs", get(list_jobs))
        .route("/api/v1/jobs/:id", get(get_job))
        .route("/api/v1/jobs/:id/cancel", post(cancel_job))
        .route(
            "/api/v1/users",
            get(auth::list_users).post(auth::create_user),
        )
        .route(
            "/api/v1/users/:id",
            patch(auth::update_user).delete(auth::delete_user),
        )
        .route("/api/v1/pairing", post(create_pairing))
        .route("/api/v1/admin/sessions", get(auth::list_sessions))
        .route(
            "/api/v1/admin/sessions/:id/revoke",
            post(auth::revoke_session),
        )
        .route("/api/v1/admin/devices", get(auth::list_devices))
        .route(
            "/api/v1/admin/devices/:id/revoke",
            post(auth::revoke_device),
        )
        .merge(crate::extensions::admin_routes())
        .route_layer(axum::middleware::from_fn(auth::require_admin));

    let api = public_api
        .merge(user_api)
        .merge(admin_api)
        .layer(axum::middleware::from_fn(detail_scope))
        // Inside the authentication layer, so the actor is already known.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::audit_guard::audit_fallback,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::capabilities::gate,
        ));

    let mut router = Router::new().merge(api);

    if embedded {
        router = router
            .route("/", get(embedded_index))
            .route("/admin", get(embedded_index))
            .route("/watch", get(embedded_index))
            .route("/assets/*path", get(embedded_asset))
            .route("/manifest.webmanifest", get(embedded_manifest))
            .route("/favicon.ico", get(embedded_favicon))
            .route("/icons/*path", get(embedded_public_file));
    } else {
        router = router
            .route("/", get(index))
            .route("/admin", get(index))
            .route("/watch", get(index))
            .route("/manifest.webmanifest", get(embedded_manifest))
            .route("/favicon.ico", get(embedded_favicon))
            .route("/icons/*path", get(embedded_public_file));
        if let Some(web_dir) = web_dir {
            router = router.nest_service("/assets", ServeDir::new(web_dir.join("assets")));
        }
    }

    router
        .fallback(spa_fallback)
        .layer(DefaultBodyLimit::max(
            usize::try_from(localreel_media::MAX_BACKUP_BYTES).unwrap_or(32 * 1024 * 1024),
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            loopback_guard,
        ))
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

async fn embedded_index() -> Response {
    match crate::web::index() {
        Some((bytes, _)) => crate::html::document_bytes(bytes),
        None => crate::html::document(INDEX_HTML),
    }
}

async fn embedded_asset(Path(path): Path<String>) -> Response {
    let asset = format!("assets/{path}");
    match crate::web::get(&asset) {
        Some((bytes, mime)) => bytes_response(bytes, mime, "public, max-age=31536000, immutable"),
        None => (StatusCode::NOT_FOUND, "asset not found").into_response(),
    }
}

/// Root-level files the browser requests by fixed name (`manifest.webmanifest`,
/// `favicon.ico`). Without these a packaged build 404s and the UI cannot be
/// installed as a PWA even though the file is embedded.
async fn root_file(state: &AppState, name: &str) -> Response {
    if let Some((bytes, mime)) = crate::web::get(name) {
        return bytes_response(bytes, mime, "public, max-age=3600");
    }
    if let Some(web_dir) = state.config.resolved_web_dir() {
        if let Ok(bytes) = tokio::fs::read(web_dir.join(name)).await {
            let mime = mime_guess::from_path(name)
                .first_or_octet_stream()
                .to_string();
            return bytes_response_owned(bytes, mime, "public, max-age=3600");
        }
    }
    (StatusCode::NOT_FOUND, "file not found").into_response()
}

async fn embedded_manifest(State(state): State<Arc<AppState>>) -> Response {
    root_file(&state, "manifest.webmanifest").await
}

async fn embedded_favicon(State(state): State<Arc<AppState>>) -> Response {
    root_file(&state, "favicon.ico").await
}

/// Files under `public/` subdirectories (currently `icons/`).
async fn embedded_public_file(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
) -> Response {
    let asset = format!("public/{path}");
    let nested = format!("icons/{path}");
    for candidate in [asset.as_str(), nested.as_str()] {
        if let Some((bytes, mime)) = crate::web::get(candidate) {
            return bytes_response(bytes, mime, "public, max-age=86400");
        }
    }
    if let Some(web_dir) = state.config.resolved_web_dir() {
        for candidate in [asset.as_str(), nested.as_str()] {
            if let Ok(bytes) = tokio::fs::read(web_dir.join(candidate)).await {
                let mime = mime_guess::from_path(candidate)
                    .first_or_octet_stream()
                    .to_string();
                return bytes_response_owned(bytes, mime, "public, max-age=86400");
            }
        }
    }
    (StatusCode::NOT_FOUND, "file not found").into_response()
}

fn bytes_response_owned(bytes: Vec<u8>, mime: String, cache: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, cache)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn bytes_response(bytes: &'static [u8], mime: String, cache: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, cache)
        .body(Body::from(bytes.to_vec()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn index(State(state): State<Arc<AppState>>) -> Response {
    if let Some(web_dir) = state.config.resolved_web_dir() {
        match tokio::fs::read_to_string(web_dir.join("index.html")).await {
            Ok(html) => return crate::html::document(&html),
            Err(error) => tracing::warn!("failed to read web index: {error}"),
        }
    }
    crate::html::document(INDEX_HTML)
}

/// Serve the SPA shell for client-side routes so a refresh does not 404.
///
/// Wildcard asset routes (`/assets/*`, `/icons/*`, the media directories,
/// `/hls/*`) are registered before this fallback and therefore still win. API
/// paths keep the JSON error envelope so a stale endpoint never answers with
/// HTML; other paths only get the shell when the client asked for HTML.
async fn spa_fallback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if uri.path().starts_with("/api/") {
        return ApiError::not_found("no such endpoint").into_response();
    }
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"));
    if !wants_html {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    if crate::web::is_embedded() {
        embedded_index().await
    } else {
        index(State(state)).await
    }
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    /// Stable identifier, so launchers can tell LocalReel apart from anything
    /// else that happens to listen on the configured port.
    name: &'static str,
    status: &'static str,
    version: &'static str,
    mode: &'static str,
    database: bool,
    ffmpeg: bool,
    /// `full`, `probe-only` or `missing`; `ffmpeg` stays the "can transcode"
    /// boolean so existing launchers keep working.
    ffmpeg_capability: &'static str,
    media_count: i64,
    uptime_seconds: i64,
}

async fn health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    let database = state.db.health_check().is_ok();
    let media_count = state.media.media_count().unwrap_or(0);
    Json(HealthResponse {
        name: "LocalReel",
        status: if database { "ok" } else { "degraded" },
        version: localreel_kernel::VERSION,
        mode: state.config.mode.as_str(),
        database,
        ffmpeg: state.ffmpeg_capability.can_transcode(),
        ffmpeg_capability: state.ffmpeg_capability.as_str(),
        media_count,
        uptime_seconds: (now_secs() - state.started_at).max(0),
    })
}

/// Prove to the desktop shell that this Core is the child it started.
///
/// A health response on a port is not proof of ownership: an independent
/// server, an older installed process or anything else could be listening
/// there. The desktop passes a random per-launch token and an instance id in
/// the child environment, then requires this response (including the child
/// pid) before it treats the process as its own. Without the environment
/// variable the endpoint is absent, so normal/server deployments expose
/// nothing extra.
async fn desktop_identity(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let expected = match std::env::var("LOCALREEL_DESKTOP_TOKEN") {
        Ok(value) if !value.is_empty() => value,
        _ => return Err(ApiError::not_found("desktop identity")),
    };
    let provided = headers
        .get("x-localreel-desktop-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if provided != expected {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid desktop identity token",
        ));
    }
    Ok(Json(serde_json::json!({
        "name": "LocalReel",
        "product": "localreel",
        "instance_id": std::env::var("LOCALREEL_DESKTOP_INSTANCE_ID").unwrap_or_default(),
        "pid": std::process::id(),
        "storage": {
            "data": state.config.data_dir,
            "database": state.config.db_path,
            "thumbnails": state.config.media.thumbnail_dir,
            "transcodes": state.config.media.transcode_dir,
            "config": state.config.config_path,
        },
        "version": localreel_kernel::VERSION,
    })))
}

/// Ask the process to stop. Administrators only: this is the desktop escape
/// hatch on platforms without a tray icon, and it uses the same graceful path
/// as Ctrl+C, so in-flight requests still finish.
async fn shutdown_server(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> Json<serde_json::Value> {
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "server.shutdown",
        None,
        Some("from the console"),
    );
    // The server logs the shutdown itself; this only raises the signal.
    state.shutdown.notify_one();
    Json(serde_json::json!({ "status": "shutting-down" }))
}

#[derive(Debug, Deserialize)]
struct AdminAuditQuery {
    limit: Option<i64>,
}

/// The icon a plugin package declares, read out of the package it was installed
/// from. Signed-in accounts only, like the rest of the plugin surface.
async fn plugin_icon(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let package = state
        .plugins
        .package_of(&id)
        .ok_or_else(|| ApiError::not_found(format!("plugin {id} is not installed")))?;
    let Some((bytes, mime)) = localreel_plugin::package::icon(std::path::Path::new(&package))
        .map_err(|error| ApiError::not_found(error.to_string()))?
    else {
        return Err(ApiError::not_found("this plugin has no icon"));
    };
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            // An icon changes only when the package does; the ETag would be the
            // digest, which the client does not need.
            (header::CACHE_CONTROL, "private, max-age=3600"),
        ],
        bytes,
    )
        .into_response())
}

/// Recent administrator actions, newest first.
async fn admin_audit(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AdminAuditQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let entries = state.media.admin_audit(query.limit.unwrap_or(50))?;
    Ok(Json(serde_json::json!({
        "items": entries,
        "total": entries.len(),
    })))
}

/// The configuration the process is actually running with.
///
/// Read-only and never a secret: hosts, ports, directories and two feature
/// switches. Editing is a file-and-restart operation, so the console explains
/// rather than pretends.
async fn admin_config(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let config = &state.config;
    let loopback = localreel_kernel::config::is_loopback_host(&config.host);
    Json(serde_json::json!({
        "host": config.host,
        "port": config.port,
        "mode": config.mode.as_str(),
        "allow_remote": config.allow_remote,
        "allowed_origins": config.allowed_origins,
        // Both halves are needed: a LAN address only helps if the loopback
        // guard is told to accept it.
        "lan": !loopback && config.allow_remote,
        "loopback_only": loopback || !config.allow_remote,
        "dirs": {
            "data": config.data_dir.to_string_lossy(),
            "database": config.db_path.to_string_lossy(),
            "logs": config.log_dir.to_string_lossy(),
            "web": config.web_dir.as_ref().map(|dir| dir.to_string_lossy()),
            "thumbnails": config.media.thumbnail_dir.to_string_lossy(),
            "transcodes": config.media.transcode_dir.to_string_lossy(),
        },
        "scan_watch": config.scan.watch,
        "update_check": config.update.check,
        // Whether this server asks for a session, and whether that switch can be
        // turned off at all: LAN access needs it on.
        "require_sign_in": config.auth.require_sign_in,
        "require_sign_in_forced": config.allow_remote,
        // Best effort: the address another device on the same network would
        // use. None when there is no route out, which is a normal answer for a
        // machine that is offline.
        "lan_address": lan_address(config),
        "config_file": config.config_path.as_ref().map(|path| path.to_string_lossy()),
    }))
}

/// The address a phone on the same network would dial.
///
/// A wildcard listener needs a routing hint. UDP connect sends no data.
/// An explicit bind must never advertise another interface.
fn lan_address(config: &localreel_kernel::config::Config) -> Option<String> {
    use std::net::{IpAddr, SocketAddr, UdpSocket};
    if !config.allow_remote || !config.auth.require_sign_in {
        return None;
    }
    let host = config.host.trim_matches(['[', ']']);
    let mut ip = host.parse::<IpAddr>().ok()?;
    if ip.is_unspecified() {
        let (bind, route) = if ip.is_ipv4() {
            ("0.0.0.0:0", "192.168.0.1:9")
        } else {
            ("[::]:0", "[2001:db8::1]:9")
        };
        let socket = UdpSocket::bind(bind).ok()?;
        socket.connect(route).ok()?;
        ip = socket.local_addr().ok()?.ip();
    }
    if ip.to_canonical().is_loopback() || ip.to_canonical().is_unspecified() || ip.is_multicast() {
        return None;
    }
    Some(SocketAddr::new(ip, config.port).to_string())
}

#[derive(Debug, Deserialize)]
struct AdminConfigPatch {
    allow_remote: Option<bool>,
    require_sign_in: Option<bool>,
}

/// Turn remote access or the sign-in requirement on or off.
///
/// Both live in the configuration file and are read at startup, so this cannot
/// take effect now; the answer says `restart_required` and the console tells the
/// truth rather than pretending.
async fn patch_admin_config(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<AdminConfigPatch>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if body.allow_remote.is_none() && body.require_sign_in.is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "nothing to change",
        ));
    }
    // Withdrawing the session requirement while the port is open to the
    // network would make every device on it an administrator.
    if body.require_sign_in == Some(false)
        && (state.config.allow_remote || body.allow_remote == Some(true))
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "sign_in_required",
            "sign-in cannot be turned off while the server accepts LAN requests",
        ));
    }
    if body.allow_remote == Some(true) && state.accounts.setup_required()? {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "owner_required",
            "Set an owner password before enabling network access.",
        ));
    }
    let path = if let Some(path) = &state.config.config_path {
        path
    } else {
        // Only an explicit, validated admin edit may create the first file.
        // Never take over a file that appeared after startup.
        let path = state
            .config
            .initial_config_path
            .as_ref()
            .ok_or_else(|| ApiError::conflict("No configuration directory available."))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(localreel_kernel::error::KernelError::from)?;
        }
        std::fs::File::create_new(path).map_err(|_| {
            ApiError::conflict(
                "Cannot create settings. Check write access or restart to load existing settings.",
            )
        })?;
        path
    };
    // Turning LAN access on moves the listener beyond loopback and opens the
    // library to the network, so the writer moves the host and turns sign-in on
    // in the same edit: asking the operator to set that up in a second step
    // produced a card that failed to save for a reason it never showed.
    if let Some(allow_remote) = body.allow_remote {
        localreel_kernel::config::set_remote_access(path, allow_remote)?;
    }
    if let Some(require_sign_in) = body.require_sign_in {
        localreel_kernel::config::set_require_sign_in(path, require_sign_in)?;
    }
    // What the file now says, which is not always what was asked for.
    let sign_in_written = if body.allow_remote == Some(true) {
        true
    } else {
        body.require_sign_in
            .unwrap_or(state.config.auth.require_sign_in)
    };
    for (action, value) in [
        ("config.allow_remote", body.allow_remote),
        (
            "config.require_sign_in",
            body.require_sign_in.or(if body.allow_remote == Some(true) {
                Some(true)
            } else {
                None
            }),
        ),
    ] {
        if let Some(value) = value {
            let _ = state.media.record_admin(
                Some(current.user.id),
                Some(&current.user.username),
                action,
                Some(if value { "on" } else { "off" }),
                // The file path is noise in a list; the settings panel names it.
                None,
            );
        }
    }
    Ok(Json(serde_json::json!({
        "allow_remote": body.allow_remote,
        "require_sign_in": sign_in_written,
        "restart_required": true,
        "config_file": path.to_string_lossy(),
    })))
}

/// Whether LocalReel starts with the user session.
///
/// Read from the platform's own mechanism (a Run-key value on Windows, an
/// autostart entry on Linux, a LaunchAgent on macOS) rather than from a setting
/// of ours: the entry is the truth, and it can be removed by the user or by
/// another tool.
async fn autostart_status() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "enabled": localreel_kernel::autostart::is_enabled(),
        "mechanism": localreel_kernel::autostart::status(),
    }))
}

#[derive(Debug, Deserialize)]
struct AutostartPatch {
    enabled: bool,
}

/// Turn "start with the session" on or off. Takes effect immediately.
async fn patch_autostart(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<AutostartPatch>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let outcome = if body.enabled {
        localreel_kernel::autostart::enable()
    } else {
        localreel_kernel::autostart::disable()
    };
    outcome.map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "autostart",
            format!("could not change the start-at-login entry: {error}"),
        )
    })?;
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "config.autostart",
        Some(if body.enabled { "on" } else { "off" }),
        None,
    );
    Ok(Json(serde_json::json!({
        "enabled": localreel_kernel::autostart::is_enabled(),
        "mechanism": localreel_kernel::autostart::status(),
    })))
}

#[derive(Debug, Deserialize)]
struct ProxyRequest {
    url: String,
}

/// Outbound HTTP on behalf of a plugin.
///
/// The only sanctioned way for a sidecar to reach the network: it must present
/// the token the host gave it, it must have declared `network`, and every call
/// is audited. A plugin without the permission gets 403 and an audit row.
async fn plugin_proxy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<ProxyRequest>,
) -> Result<Response, ApiError> {
    let token = headers
        .get("x-localreel-plugin")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the x-localreel-plugin token header is required",
        ));
    }
    let proxied = state.plugins.proxy(token, &payload.url)?;
    let status = StatusCode::from_u16(proxied.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    if let Some(content_type) = proxied.content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    builder
        .body(Body::from(proxied.body))
        .map_err(|error| ApiError::internal(error.to_string()))
}

/// Host-mediated `net.fetch`. A plugin must present its per-run token and an
/// active `net.fetch` grant; the host checks the scope, SSRF policy and rate
/// limit, audits the outcome, and only then returns the body.
async fn plugin_broker_fetch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<BrokerRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = headers
        .get("x-localreel-plugin")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the x-localreel-plugin token header is required",
        ));
    }
    let response = state.plugins.broker_fetch(token, payload)?;
    let body = base64::engine::general_purpose::STANDARD.encode(&response.body);
    Ok(Json(serde_json::json!({
        "status": response.status,
        "content_type": response.content_type,
        "body_b64": body,
    })))
}

/// Host-mediated `fs.read`: the plugin names a file URI, the host resolves it
/// against the granted roots and returns stat/list/read data.
async fn plugin_broker_fs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<localreel_plugin::FsRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = headers
        .get("x-localreel-plugin")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the x-localreel-plugin token header is required",
        ));
    }
    Ok(Json(state.plugins.fs_read(token, payload)?))
}

#[derive(Debug, Deserialize)]
struct CatalogWritePayload {
    #[serde(default)]
    items: Vec<serde_json::Value>,
    #[serde(default)]
    collections: Vec<serde_json::Value>,
}

/// Host-mediated `catalog.write(draft)`: validate and stage, never publish.
async fn plugin_broker_catalog(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CatalogWritePayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = headers
        .get("x-localreel-plugin")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the x-localreel-plugin token header is required",
        ));
    }
    let written = state.plugins.catalog_write(token, payload.items)?;
    let collections = if payload.collections.is_empty() {
        0
    } else {
        state
            .plugins
            .collections_write(token, payload.collections)?
    };
    Ok(Json(
        serde_json::json!({ "written": written, "collections": collections }),
    ))
}

async fn list_plugin_schedules(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.plugins.schedules().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the schedule store is not available",
        )
    })?;
    let schedules = store.list(None)?;
    Ok(Json(serde_json::json!({ "schedules": schedules })))
}

async fn delete_plugin_schedule(
    State(state): State<Arc<AppState>>,
    Path((plugin, version)): Path<(String, String)>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.plugins.schedules().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the schedule store is not available",
        )
    })?;
    let deleted = store.delete(&plugin, &version)?;
    if let Some(audit) = state.plugins.audit() {
        let _ = audit.record_event(&AuditEvent {
            plugin_id: &plugin,
            capability: Some("schedule.request"),
            action: "schedule.deleted",
            result: if deleted { "revoked" } else { "not_found" },
            detail: Some(&format!("version={version}")),
            scope_digest: None,
            bytes_in: None,
            bytes_out: None,
            duration_ms: None,
            request_id: None,
            job_id: None,
            user_id: Some(current.user.id),
        });
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "plugin": plugin,
        "version": version,
        "deleted": deleted,
    })))
}

/// Category shelves proposed by plugins; only enabled rows reach the consumer.
async fn list_collections(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.plugins.catalog().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog store is not available",
        )
    })?;
    Ok(Json(
        serde_json::json!({ "collections": store.collections(true)? }),
    ))
}

async fn list_admin_collections(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if current.user.role != localreel_media::Role::Admin {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "administrators only",
        ));
    }
    let store = state.plugins.catalog().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog store is not available",
        )
    })?;
    Ok(Json(
        serde_json::json!({ "collections": store.collections(false)? }),
    ))
}

async fn delete_admin_collection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if current.user.role != localreel_media::Role::Admin {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "administrators only",
        ));
    }
    let store = state.plugins.catalog().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog store is not available",
        )
    })?;
    let removed = store.delete_collection(&id)?;
    Ok(Json(serde_json::json!({ "ok": true, "removed": removed })))
}

#[derive(Debug, Deserialize)]
struct CollectionEnabledPayload {
    enabled: bool,
}

async fn patch_admin_collection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(current): Extension<CurrentUser>,
    Json(payload): Json<CollectionEnabledPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if current.user.role != localreel_media::Role::Admin {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "administrators only",
        ));
    }
    let store = state.plugins.catalog().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog store is not available",
        )
    })?;
    let changed = store.set_collection_enabled(&id, payload.enabled)?;
    Ok(Json(serde_json::json!({ "ok": true, "changed": changed })))
}

/// Drafts staged by plugins, for the eventual CMS review screen.
async fn list_catalog_drafts(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.plugins.catalog().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog draft store is not available",
        )
    })?;
    let drafts = store.list(None, 200)?;
    let count = store.count(None)?;
    Ok(Json(serde_json::json!({
        "drafts": drafts,
        "count": count,
    })))
}

#[derive(Debug, Deserialize)]
struct ScheduleRequestPayload {
    interval_secs: u64,
    #[serde(default)]
    payload: serde_json::Value,
}

async fn plugin_broker_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<ScheduleRequestPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = headers
        .get("x-localreel-plugin")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the x-localreel-plugin token header is required",
        ));
    }
    let payload_value = if payload.payload.is_null() {
        serde_json::json!({})
    } else {
        payload.payload
    };
    let schedule = state
        .plugins
        .schedule_request(token, payload.interval_secs, payload_value)?;
    Ok(Json(serde_json::to_value(schedule).map_err(|error| {
        ApiError::internal(format!("failed to encode schedule: {error}"))
    })?))
}

async fn plugin_broker_blob_put(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = plugin_token(&headers)?;
    let meta = state.plugins.blob_write(token, &name, &body)?;
    Ok(Json(serde_json::json!({
        "name": meta.name,
        "size": meta.size,
        "digest": meta.digest,
    })))
}

async fn plugin_broker_blob_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let token = plugin_token(&headers)?;
    let bytes = state.plugins.blob_read(token, &name)?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(bytes))
        .map_err(|error| ApiError::internal(error.to_string()))
}

async fn plugin_broker_blob_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = plugin_token(&headers)?;
    let deleted = state.plugins.blob_delete(token, &name)?;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

fn plugin_token(headers: &HeaderMap) -> Result<&str, ApiError> {
    let token = headers
        .get("x-localreel-plugin")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the x-localreel-plugin token header is required",
        ));
    }
    Ok(token)
}

async fn list_plugin_blobs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.plugins.blobs().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the blob store is not available",
        )
    })?;
    let blobs = store.list(&id)?;
    let usage = store.usage(&id)?;
    Ok(Json(serde_json::json!({ "blobs": blobs, "usage": usage })))
}

/// Installed plugins with the permissions that actually apply to them.
async fn list_plugins(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "plugins": state.plugins.summaries() }))
}

async fn plugin_sandbox_status() -> Json<localreel_plugin::runtime::SandboxSupport> {
    Json(localreel_plugin::runtime::sandbox_support())
}

#[derive(Debug, Deserialize)]
struct InspectPackageRequest {
    path: String,
    publisher: Option<String>,
    signature: Option<String>,
}

/// Read a `.lrplug` without installing or extracting it. With a publisher and
/// signature, verify the digest against the active trusted key.
async fn inspect_plugin_package(
    State(state): State<Arc<AppState>>,
    Json(request): Json<InspectPackageRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let canonical = std::fs::canonicalize(&request.path).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_path",
            format!("cannot resolve {}: {error}", request.path),
        )
    })?;
    if !canonical.is_file() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_path",
            format!("{} is not a file", canonical.display()),
        ));
    }
    let manifest = localreel_plugin::package::inspect(&canonical).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package",
            error.to_string(),
        )
    })?;
    let sha256 = localreel_plugin::package::digest(&canonical).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package",
            error.to_string(),
        )
    })?;
    let signature_verified = verify_package_signature(
        &state,
        &canonical,
        request.publisher.as_deref(),
        request.signature.as_deref(),
    )?;
    Ok(Json(serde_json::json!({
        "path": canonical,
        "sha256": sha256,
        "manifest": manifest,
        "signature_verified": signature_verified,
        "publisher": request.publisher,
    })))
}

fn audit_package_event(
    state: &AppState,
    plugin_id: &str,
    action: &str,
    result: &str,
    detail: &str,
    user_id: Option<i64>,
) {
    if let Some(audit) = state.plugins.audit() {
        let _ = audit.record_event(&AuditEvent {
            plugin_id,
            capability: None,
            action,
            result,
            detail: Some(detail),
            scope_digest: None,
            bytes_in: None,
            bytes_out: None,
            duration_ms: None,
            request_id: None,
            job_id: None,
            user_id,
        });
    }
}

fn audit_package_failure(
    state: &AppState,
    plugin_id: &str,
    action: &str,
    version: &str,
    reason: &str,
    user_id: Option<i64>,
) {
    audit_package_event(
        state,
        plugin_id,
        action,
        "rejected",
        &format!("version={version} reason={reason}"),
        user_id,
    );
}

fn verify_package_signature(
    state: &AppState,
    package: &std::path::Path,
    publisher: Option<&str>,
    signature: Option<&str>,
) -> Result<bool, ApiError> {
    match (publisher, signature) {
        (None, None) => Ok(false),
        (Some(publisher), Some(signature)) => {
            let publisher = state
                .config
                .publishers
                .iter()
                .find(|entry| entry.id == publisher)
                .ok_or_else(|| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "unknown_publisher",
                        "the publisher is not configured",
                    )
                })?;
            if !publisher.is_active_at(now_secs()) {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "publisher_inactive",
                    "the publisher key is revoked or expired",
                ));
            }
            localreel_plugin::package::verify_signature(package, signature, &publisher.public_key)
                .map_err(|error| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_signature",
                        error.to_string(),
                    )
                })?;
            Ok(true)
        }
        _ => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "incomplete_signature",
            "publisher and signature must be supplied together",
        )),
    }
}

#[derive(Debug, Deserialize)]
struct StagePackageRequest {
    path: String,
    publisher: Option<String>,
    signature: Option<String>,
    sha256: Option<String>,
}

/// Verify a package and copy it into `data/plugins/packages/<id>/<version>.lrplug`.
/// This does not edit the configuration or start the plugin.
async fn stage_plugin_package(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(request): Json<StagePackageRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let canonical = std::fs::canonicalize(&request.path).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_path",
            format!("cannot resolve {}: {error}", request.path),
        )
    })?;
    if !canonical.is_file() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_path",
            format!("{} is not a file", canonical.display()),
        ));
    }
    let manifest = localreel_plugin::package::inspect(&canonical).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package",
            error.to_string(),
        )
    })?;
    let sha256 = localreel_plugin::package::digest(&canonical).map_err(|error| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package",
            error.to_string(),
        )
    })?;
    if let Some(expected) = request.sha256.as_deref() {
        if !expected.eq_ignore_ascii_case(&sha256) {
            audit_package_failure(
                &state,
                &manifest.id,
                "package.stage",
                &manifest.version,
                "digest_mismatch",
                Some(current.user.id),
            );
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "digest_mismatch",
                "the package digest does not match the expected SHA-256",
            ));
        }
    }
    let signature_verified = match verify_package_signature(
        &state,
        &canonical,
        request.publisher.as_deref(),
        request.signature.as_deref(),
    ) {
        Ok(verified) => verified,
        Err(error) => {
            audit_package_failure(
                &state,
                &manifest.id,
                "package.stage",
                &manifest.version,
                "signature",
                Some(current.user.id),
            );
            return Err(error);
        }
    };

    let directory = state
        .plugins
        .install_root()
        .join("packages")
        .join(&manifest.id);
    std::fs::create_dir_all(&directory).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stage_failed",
            format!("cannot create {}: {error}", directory.display()),
        )
    })?;
    let destination = directory.join(format!("{}.lrplug", manifest.version));
    let temporary = directory.join(format!(
        ".{}.{}.tmp",
        manifest.version,
        uuid::Uuid::new_v4()
    ));
    std::fs::copy(&canonical, &temporary).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stage_failed",
            format!("cannot copy the package: {error}"),
        )
    })?;
    if destination.exists() {
        std::fs::remove_file(&destination).map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stage_failed",
                format!("cannot replace {}: {error}", destination.display()),
            )
        })?;
    }
    std::fs::rename(&temporary, &destination).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stage_failed",
            format!("cannot finalize the package: {error}"),
        )
    })?;
    let metadata = serde_json::json!({
        "id": manifest.id,
        "version": manifest.version,
        "sha256": sha256,
        "publisher": request.publisher,
        "signature": request.signature,
        "signature_verified": signature_verified,
        "staged_at": now_secs(),
    });
    let sidecar = directory.join(format!("{}.json", manifest.version));
    std::fs::write(&sidecar, serde_json::to_vec_pretty(&metadata).unwrap()).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stage_failed",
            format!("cannot write {}: {error}", sidecar.display()),
        )
    })?;

    audit_package_event(
        &state,
        &manifest.id,
        "package.stage",
        "staged",
        &format!(
            "version={} sha256={} signature_verified={signature_verified}",
            manifest.version, sha256
        ),
        Some(current.user.id),
    );
    Ok(Json(serde_json::json!({
        "staged_path": destination,
        "metadata_path": sidecar,
        "manifest": manifest,
        "sha256": sha256,
        "signature_verified": signature_verified,
    })))
}

/// Upload a `.lrplug` body and reuse the path-based stage checks. The temporary
/// upload is always removed, including when validation fails.
async fn upload_plugin_package(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let header = |name: &str| -> Result<Option<String>, ApiError> {
        match headers.get(name).map(|value| value.to_str()) {
            Some(Ok(value)) => Ok(Some(value.to_string())),
            Some(Err(_)) => Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_header",
                format!("{name} is not valid ASCII"),
            )),
            None => Ok(None),
        }
    };
    let publisher = header("x-localreel-publisher")?;
    let signature = header("x-localreel-signature")?;
    let sha256 = header("x-localreel-sha256")?;
    if body.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "empty_package",
            "the request body is empty",
        ));
    }
    let uploads = state
        .plugins
        .install_root()
        .join("packages")
        .join(".uploads");
    std::fs::create_dir_all(&uploads).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upload_failed",
            format!("cannot create the upload directory: {error}"),
        )
    })?;
    let temporary = uploads.join(format!("{}.lrplug", uuid::Uuid::new_v4()));
    std::fs::write(&temporary, &body).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upload_failed",
            format!("cannot store the upload: {error}"),
        )
    })?;
    let result = stage_plugin_package(
        State(state),
        Extension(current),
        Json(StagePackageRequest {
            path: temporary.to_string_lossy().into_owned(),
            publisher,
            signature,
            sha256,
        }),
    )
    .await;
    let _ = std::fs::remove_file(&temporary);
    result
}

async fn list_staged_packages(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let root = state.plugins.install_root().join("packages");
    let mut entries = Vec::new();
    let Ok(ids) = std::fs::read_dir(&root) else {
        return Ok(Json(serde_json::json!({ "packages": entries })));
    };
    for id in ids.flatten() {
        let Ok(versions) = std::fs::read_dir(id.path()) else {
            continue;
        };
        for version in versions.flatten() {
            let path = version.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            let package = id.path().join(format!("{stem}.lrplug"));
            if !package.is_file() {
                continue;
            }
            let metadata: serde_json::Value = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or(serde_json::Value::Null);
            entries.push(serde_json::json!({
                "id": id.file_name().to_string_lossy(),
                "version": stem,
                "path": package.to_string_lossy(),
                "metadata": metadata,
            }));
        }
    }
    entries.sort_by(|left, right| {
        left["id"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["id"].as_str().unwrap_or_default())
            .then_with(|| {
                left["version"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(right["version"].as_str().unwrap_or_default())
            })
    });
    Ok(Json(serde_json::json!({ "packages": entries })))
}

#[derive(Debug, Deserialize)]
struct InstallPackageRequest {
    id: String,
    version: String,
    #[serde(default)]
    config: Option<serde_json::Value>,
}

/// Point the configuration at an already staged version. The new package is not
/// started by this call; the caller must restart the server. Repeating this with
/// an older staged version is the rollback path.
async fn install_staged_package(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(request): Json<InstallPackageRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !safe_package_segment(&request.id) || !safe_package_segment(&request.version) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_name",
            "the staged package name is not valid",
        ));
    }
    let directory = state
        .plugins
        .install_root()
        .join("packages")
        .join(&request.id);
    let package = directory.join(format!("{}.lrplug", request.version));
    let metadata_path = directory.join(format!("{}.json", request.version));
    if !package.is_file() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "package_not_staged",
            "that staged package does not exist",
        ));
    }
    let Some(metadata) = std::fs::read(&metadata_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        audit_package_failure(
            &state,
            &request.id,
            "package.install",
            &request.version,
            "metadata_missing",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "metadata_missing",
            "the staged package has no metadata",
        ));
    };
    if metadata["signature_verified"].as_bool() != Some(true) {
        audit_package_failure(
            &state,
            &request.id,
            "package.install",
            &request.version,
            "unsigned",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "unsigned_package",
            "only packages with a verified publisher signature can be installed",
        ));
    }
    let Some(sha256) = metadata["sha256"].as_str() else {
        audit_package_failure(
            &state,
            &request.id,
            "package.install",
            &request.version,
            "metadata_missing_sha256",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "metadata_missing",
            "the staged metadata has no sha256",
        ));
    };
    let actual = localreel_plugin::package::digest(&package).map_err(|error| {
        ApiError::new(StatusCode::CONFLICT, "invalid_package", error.to_string())
    })?;
    if !actual.eq_ignore_ascii_case(sha256) {
        audit_package_failure(
            &state,
            &request.id,
            "package.install",
            &request.version,
            "digest_mismatch",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "digest_mismatch",
            "the staged package no longer matches its metadata",
        ));
    }
    let publisher = metadata["publisher"].as_str();
    let signature = metadata["signature"].as_str();
    let Some(config_path) = state.config_source.as_ref() else {
        audit_package_failure(
            &state,
            &request.id,
            "package.install",
            &request.version,
            "config_unavailable",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "config_unavailable",
            "there is no configuration file to update",
        ));
    };
    let previous = state.plugins.package_of(&request.id);
    let package_text = package.to_string_lossy();
    let updated = match localreel_kernel::config::set_plugin_package(
        config_path,
        previous.as_deref(),
        &package_text,
        sha256,
        publisher,
        signature,
    ) {
        Ok(updated) => updated,
        Err(error) => {
            audit_package_failure(
                &state,
                &request.id,
                "package.install",
                &request.version,
                "config_write_failed",
                Some(current.user.id),
            );
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_write_failed",
                error.to_string(),
            ));
        }
    };
    if !updated {
        audit_package_failure(
            &state,
            &request.id,
            "package.install",
            &request.version,
            "plugin_not_found",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "plugin_not_found",
            "the running host has no plugin with that id",
        ));
    }
    // Persist operator configuration alongside the signed package entry. The
    // install response's runtime spec is not enough: a subsequent server start
    // reads only localreel.toml and would otherwise start with an empty config.
    if let Some(config) = request.config.as_ref() {
        if let Err(error) =
            localreel_kernel::config::set_plugin_config(config_path, package_text.as_ref(), config)
        {
            audit_package_failure(
                &state,
                &request.id,
                "package.install",
                &request.version,
                "config_write_failed",
                Some(current.user.id),
            );
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_write_failed",
                error.to_string(),
            ));
        }
    }
    let manifest = localreel_plugin::package::inspect(&package).map_err(|error| {
        ApiError::new(StatusCode::CONFLICT, "invalid_package", error.to_string())
    })?;
    let publisher_keys: Vec<String> = publisher
        .map(|publisher| {
            state
                .config
                .publishers
                .iter()
                .filter(|entry| entry.id == publisher && entry.is_active_at(now_secs()))
                .map(|entry| entry.public_key.clone())
                .collect()
        })
        .unwrap_or_default();
    let restarted = match state.plugins.spec(&request.id) {
        Some(mut spec) => {
            spec.package = package.clone();
            spec.manifest = manifest;
            spec.expected_sha256 = Some(sha256.to_string());
            spec.publisher = publisher.map(str::to_string);
            spec.expected_signature = signature.map(str::to_string);
            spec.publisher_public_keys = publisher_keys;
            spec.enabled = true;
            if let Some(config) = request.config.clone() {
                spec.config = config;
            }
            state.plugins.replace(spec).is_ok()
        }
        None => {
            let mut spec = localreel_plugin::PluginSpec::new(
                package.clone(),
                manifest,
                request.config.unwrap_or_else(|| serde_json::json!({})),
                true,
            );
            spec.expected_sha256 = Some(sha256.to_string());
            spec.publisher = publisher.map(str::to_string);
            spec.expected_signature = signature.map(str::to_string);
            spec.publisher_public_keys = publisher_keys;
            spec.app_container = state.config.plugin_runtime.app_container;
            state.plugins.replace(spec).is_ok()
        }
    };
    audit_package_event(
        &state,
        &request.id,
        "package.install",
        "installed",
        &format!(
            "version={} signature_verified=true hot_restarted={restarted}",
            request.version
        ),
        Some(current.user.id),
    );
    // The plugin audit tracks the package; the admin audit is the one list
    // somebody scrolls when they ask "what changed on this machine".
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "plugin.install",
        Some(&format!("{}@{}", request.id, request.version)),
        Some(if restarted {
            "restarted"
        } else {
            "restart required"
        }),
    );
    Ok(Json(serde_json::json!({
        "installed": true,
        "id": request.id,
        "version": request.version,
        "package": package,
        "config": config_path,
        "restarted": restarted,
        "restart_required": !restarted,
    })))
}

fn safe_package_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

async fn delete_staged_package(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path((id, version)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !safe_package_segment(&id) || !safe_package_segment(&version) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_name",
            "the staged package name is not valid",
        ));
    }
    let directory = state.plugins.install_root().join("packages").join(&id);
    let package = directory.join(format!("{version}.lrplug"));
    if !package.is_file() {
        audit_package_failure(
            &state,
            &id,
            "package.unstage",
            &version,
            "not_found",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "package_not_staged",
            "that staged package does not exist",
        ));
    }
    if state.plugins.package_in_use(&package) {
        audit_package_failure(
            &state,
            &id,
            "package.unstage",
            &version,
            "package_in_use",
            Some(current.user.id),
        );
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "package_in_use",
            "that package is used by a configured plugin",
        ));
    }
    std::fs::remove_file(&package).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unstage_failed",
            format!("cannot remove the package: {error}"),
        )
    })?;
    let _ = std::fs::remove_file(directory.join(format!("{version}.json")));
    audit_package_event(
        &state,
        &id,
        "package.unstage",
        "deleted",
        &format!("version={version}"),
        Some(current.user.id),
    );
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "plugin.uninstall",
        Some(&format!("{id}@{version}")),
        None,
    );
    Ok(Json(serde_json::json!({
        "deleted": true,
        "id": id,
        "version": version,
    })))
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    plugin: Option<String>,
    limit: Option<i64>,
}

/// Recent plugin audit entries, newest first.
async fn plugin_audit(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let entries = state
        .plugins
        .audit()
        .map(|audit| audit.recent(query.plugin.as_deref(), limit))
        .transpose()?
        .unwrap_or_default();
    Ok(Json(serde_json::json!({ "entries": entries })))
}

/// Append-only package verification records: which key verified which artifact.
async fn plugin_verifications(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let entries = state
        .plugins
        .verifications()
        .map(|store| store.recent(query.plugin.as_deref(), limit as usize))
        .transpose()?
        .unwrap_or_default();
    Ok(Json(serde_json::json!({ "entries": entries })))
}

/// Recompute the local verification hash chain.
async fn plugin_verification_chain(
    State(state): State<Arc<AppState>>,
) -> Result<Json<localreel_plugin::verification::VerificationChain>, ApiError> {
    let store = state.plugins.verifications().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the verification store is not available",
        )
    })?;
    Ok(Json(store.verify_chain()?))
}

/// Latest signed chain head, suitable for publishing to an external log.
async fn plugin_verification_anchor(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.plugins.verifications().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the verification store is not available",
        )
    })?;
    Ok(Json(
        serde_json::json!({ "anchor": store.latest_anchor()? }),
    ))
}

/// What a plugin asks for, what it was granted, and the host's own risk text.
async fn plugin_capabilities(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let report = state
        .plugins
        .capability_report(&id)
        .ok_or_else(|| ApiError::not_found(format!("plugin '{id}'")))?;
    let body = serde_json::to_value(report)
        .map_err(|error| ApiError::internal(format!("failed to encode capabilities: {error}")))?;
    Ok(Json(body))
}

fn empty_capability_scope() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

#[derive(Debug, Deserialize)]
struct GrantCapabilityRequest {
    capability: String,
    #[serde(default = "empty_capability_scope")]
    scope: serde_json::Value,
    expires_at: Option<i64>,
}

/// Grant one capability for the plugin's current version.
async fn grant_plugin_capability(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<GrantCapabilityRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let descriptor = state
        .plugins
        .descriptor(&id)
        .ok_or_else(|| ApiError::not_found(format!("plugin '{id}'")))?;
    if body.capability.trim().is_empty() {
        return Err(ApiError::bad_request("capability must not be empty"));
    }
    let requested = state
        .plugins
        .manifest(&id)
        .is_some_and(|manifest| manifest.has_declared_capability(&body.capability));
    if !requested {
        return Err(ApiError::bad_request(
            "the plugin manifest does not request this capability",
        ));
    }
    if body.expires_at.is_some_and(|expires| expires <= now_secs()) {
        return Err(ApiError::bad_request("expires_at must be in the future"));
    }
    let grants = state.plugins.grants().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "capability grants are not available",
        )
    })?;
    let grant = grants.grant(
        &id,
        &descriptor.version,
        &body.capability,
        body.scope,
        Some(current.user.id),
        body.expires_at,
    )?;
    if let Some(audit) = state.plugins.audit() {
        let _ = audit.record_event(&AuditEvent {
            plugin_id: &id,
            capability: Some(&grant.capability),
            action: "capability.grant",
            result: "granted",
            detail: Some("granted by administrator"),
            scope_digest: Some(&grant.scope_digest),
            bytes_in: None,
            bytes_out: None,
            duration_ms: None,
            request_id: None,
            job_id: None,
            user_id: Some(current.user.id),
        });
    }
    let body = serde_json::to_value(grant)
        .map_err(|error| ApiError::internal(format!("failed to encode grant: {error}")))?;
    Ok(Json(body))
}

/// Revoke one capability for the plugin's current version.
async fn revoke_plugin_capability(
    State(state): State<Arc<AppState>>,
    Path((id, capability)): Path<(String, String)>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let descriptor = state
        .plugins
        .descriptor(&id)
        .ok_or_else(|| ApiError::not_found(format!("plugin '{id}'")))?;
    let grants = state.plugins.grants().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "capability grants are not available",
        )
    })?;
    let revoked = grants.revoke(&id, &descriptor.version, &capability)?;
    if let Some(audit) = state.plugins.audit() {
        let _ = audit.record_event(&AuditEvent {
            plugin_id: &id,
            capability: Some(&capability),
            action: "capability.revoke",
            result: if revoked { "revoked" } else { "not_found" },
            detail: Some("revoked by administrator"),
            scope_digest: None,
            bytes_in: None,
            bytes_out: None,
            duration_ms: None,
            request_id: None,
            job_id: None,
            user_id: Some(current.user.id),
        });
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "plugin": id,
        "capability": capability,
        "revoked": revoked,
    })))
}

#[derive(Debug, Deserialize)]
struct SecretPayload {
    value: String,
}

/// Handles only; the value never leaves the host through this API.
async fn list_plugin_secrets(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if state.plugins.descriptor(&id).is_none() {
        return Err(ApiError::not_found(format!("plugin '{id}'")));
    }
    let secrets = state.plugins.secrets().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the secret store is not available",
        )
    })?;
    let handles = secrets.handles(&id)?;
    Ok(Json(serde_json::json!({ "handles": handles })))
}

/// Store a credential for a handle the manifest requested. There is no GET for
/// the value: the broker is the only reader.
async fn store_plugin_secret(
    State(state): State<Arc<AppState>>,
    Path((id, handle)): Path<(String, String)>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<SecretPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if state.plugins.descriptor(&id).is_none() {
        return Err(ApiError::not_found(format!("plugin '{id}'")));
    }
    let scope = declared_secret_scope(&state, &id)?;
    if !scope.handles.iter().any(|candidate| candidate == &handle) {
        return Err(ApiError::bad_request(
            "the plugin manifest does not request this secret handle",
        ));
    }
    let secrets = state.plugins.secrets().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the secret store is not available",
        )
    })?;
    let stored = secrets.put(&id, &handle, &body.value)?;
    if let Some(audit) = state.plugins.audit() {
        let _ = audit.record_event(&AuditEvent {
            plugin_id: &id,
            capability: Some("secret.use"),
            action: "secret.stored",
            result: "granted",
            detail: Some(&format!("handle={handle}")),
            scope_digest: None,
            bytes_in: None,
            bytes_out: None,
            duration_ms: None,
            request_id: None,
            job_id: None,
            user_id: Some(current.user.id),
        });
    }
    Ok(Json(serde_json::json!({
        "plugin": id,
        "handle": stored.handle,
        "updated_at": stored.updated_at,
    })))
}

async fn delete_plugin_secret(
    State(state): State<Arc<AppState>>,
    Path((id, handle)): Path<(String, String)>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if state.plugins.descriptor(&id).is_none() {
        return Err(ApiError::not_found(format!("plugin '{id}'")));
    }
    let secrets = state.plugins.secrets().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the secret store is not available",
        )
    })?;
    let removed = secrets.delete(&id, &handle)?;
    if let Some(audit) = state.plugins.audit() {
        let _ = audit.record_event(&AuditEvent {
            plugin_id: &id,
            capability: Some("secret.use"),
            action: "secret.deleted",
            result: if removed { "revoked" } else { "not_found" },
            detail: Some(&format!("handle={handle}")),
            scope_digest: None,
            bytes_in: None,
            bytes_out: None,
            duration_ms: None,
            request_id: None,
            job_id: None,
            user_id: Some(current.user.id),
        });
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "plugin": id,
        "handle": handle,
        "deleted": removed,
    })))
}

fn declared_secret_scope(state: &AppState, plugin_id: &str) -> Result<SecretUseScope, ApiError> {
    let manifest = state
        .plugins
        .manifest(plugin_id)
        .ok_or_else(|| ApiError::not_found(format!("plugin '{plugin_id}'")))?;
    let request = manifest
        .declared_capabilities()
        .iter()
        .find(|capability| capability.name == "secret.use")
        .ok_or_else(|| ApiError::bad_request("the plugin manifest does not request secret.use"))?;
    serde_json::from_value(request.scope.clone()).map_err(|error| {
        ApiError::bad_request(format!("the declared secret.use scope is invalid: {error}"))
    })
}

#[derive(Debug, Deserialize)]
struct PluginControlQuery {
    /// Also rewrite `enabled` in the configuration file. Off by default: a
    /// click in the UI must not silently edit a file the operator maintains.
    #[serde(default)]
    persist: bool,
}

#[derive(Debug, Deserialize)]
struct PluginLogsQuery {
    bytes: Option<usize>,
}

/// Restart one plugin: stop its generation, then start a fresh one.
async fn plugin_restart(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.plugins.restart(&id)?;
    Ok(Json(serde_json::json!({ "ok": true, "id": id })))
}

/// Turn a plugin on at runtime, optionally persisting the switch.
async fn plugin_enable(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<PluginControlQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let persisted = control_plugin(&state, &id, true, query.persist)?;
    wait_for_plugin_control(&state, &id, true).await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "id": id,
        "state": state.plugins.descriptor(&id).map(|d| d.state.as_str()),
        "persisted": persisted,
    })))
}

/// Turn a plugin off at runtime, optionally persisting the switch.
async fn plugin_disable(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<PluginControlQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let persisted = control_plugin(&state, &id, false, query.persist)?;
    wait_for_plugin_control(&state, &id, false).await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "id": id,
        "state": state.plugins.descriptor(&id).map(|d| d.state.as_str()),
        "persisted": persisted,
    })))
}

fn control_plugin(
    state: &AppState,
    id: &str,
    enabled: bool,
    persist: bool,
) -> Result<Option<bool>, ApiError> {
    let package = state.plugins.package_of(id);
    state.plugins.set_enabled(id, enabled)?;
    if !persist {
        return Ok(None);
    }
    let (Some(config_path), Some(package)) = (&state.config_source, package) else {
        // No configuration file to write (environment-only setup) or no
        // package to match: the runtime switch still applies.
        return Ok(Some(false));
    };
    Ok(Some(localreel_kernel::config::set_plugin_enabled(
        config_path,
        &package,
        enabled,
    )?))
}

/// The supervisor is asynchronous; wait a bounded time so enable/disable
/// responses report the state the operator actually observes, not the previous
/// generation. A failed start also settles immediately rather than waiting the
/// whole budget.
async fn wait_for_plugin_control(state: &AppState, id: &str, want_running: bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let settled = match state.plugins.descriptor(id) {
            Some(descriptor) => {
                if want_running {
                    descriptor.running || descriptor.state.as_str() == "failed"
                } else {
                    !descriptor.running && descriptor.state.as_str() != "starting"
                }
            }
            None => true,
        };
        if settled || std::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// The tail of a plugin's stderr, for the admin diagnostics view.
async fn plugin_logs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<PluginLogsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if state.plugins.descriptor(&id).is_none() {
        return Err(ApiError::not_found(format!("plugin '{id}'")));
    }
    let bytes = query.bytes.unwrap_or(8192).clamp(1, 64 * 1024);
    let log = state.plugins.logs(&id, bytes).unwrap_or_default();
    Ok(Json(serde_json::json!({ "id": id, "log": log })))
}

/// Uninstall one plugin: stop it, remove its `[[plugins]]` entry and delete the
/// package LocalReel installed for it.
///
/// The order matters. The process is stopped first, because a running sidecar
/// may still hold its package open; then the configuration entry is removed, so
/// the next start does not try to load a package that is about to disappear; the
/// files go last.
///
/// Only a package under the install root is deleted: one the operator configured
/// by hand (or from a network share) is a file this server did not create and
/// must not remove. `package_removed` in the answer says which case happened.
async fn plugin_uninstall(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !safe_package_segment(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_package_name",
            "the plugin id is not valid",
        ));
    }
    let Some(package) = state.plugins.package_of(&id) else {
        return Err(ApiError::not_found(format!("plugin '{id}'")));
    };
    let config_path = state.config_source.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "config_unavailable",
            "there is no configuration file to update",
        )
    })?;

    state.plugins.remove(&id)?;
    // Wait for the supervisor to drop the entry before touching files: deleting
    // a package the process still holds fails on Windows, and the answer should
    // describe the state the operator ends up in.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while state.plugins.descriptor(&id).is_some() {
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let removed_entry = localreel_kernel::config::remove_plugin(config_path, &package)?;

    // Delete only what this server installed: `<install root>/packages/<id>/`.
    let install_root = state.plugins.install_root();
    let plugin_dir = install_root.join("packages").join(&id);
    let configured = std::path::Path::new(&package);
    let package_removed = if configured.starts_with(&plugin_dir) && plugin_dir.exists() {
        std::fs::remove_dir_all(&plugin_dir).is_ok()
    } else {
        false
    };

    audit_package_event(
        &state,
        &id,
        "plugin.uninstall",
        "uninstalled",
        &format!("package={package} package_removed={package_removed}"),
        Some(current.user.id),
    );
    Ok(Json(serde_json::json!({
        "ok": true,
        "id": id,
        "config_removed": removed_entry,
        "package_removed": package_removed,
    })))
}

async fn admin_health(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let database = state.db.health_check().is_ok();
    // "ok" is about the whole install, not just the database: without ffprobe
    // nothing can be scanned, and the console used to call that healthy next to
    // a red "FFMPEG missing" tile. A probe-only install is a supported
    // configuration, so it stays ok and warns on its own tile.
    let ffmpeg_missing = matches!(
        state.ffmpeg_capability,
        localreel_kernel::media_ops::FfmpegCapability::Missing
    );
    let healthy = database && !ffmpeg_missing;
    let media_count = state.media.media_count().unwrap_or(0);
    let recent_jobs = state.jobs.list_recent(20)?;
    let queued_transcodes = state
        .jobs
        .count_active(localreel_media::gate::LIMITED_KINDS)
        .unwrap_or(0);
    Ok(Json(serde_json::json!({
        "name": "LocalReel",
        "status": if healthy { "ok" } else { "degraded" },
        "version": localreel_kernel::VERSION,
        "mode": state.config.mode.as_str(),
        "database": database,
        "ffmpeg": state.ffmpeg_capability.can_transcode(),
        "ffmpeg_capability": state.ffmpeg_capability.as_str(),
        "hwaccel": state.hwaccel.as_str(),
        "media_count": media_count,
        "data_dir": state.config.data_dir,
        "thumbnail_dir": state.config.media.thumbnail_dir,
        "transcode_dir": state.config.media.transcode_dir,
        "watchers": state.watchers.status(),
        "transcodes": state
            .transcodes
            .status(usize::try_from(queued_transcodes).unwrap_or(0)),
        "jobs": recent_jobs,
    })))
}

#[derive(Debug, Deserialize)]
struct UpdateQuery {
    /// Bypass the cache interval when the operator asks explicitly.
    refresh: Option<bool>,
}

/// Latest published release, for the admin "update" card.
///
/// Read-only and rate-limited by the interval in `[update]`; the download is a
/// link to the release page, never something the server runs itself.
async fn admin_update(
    State(state): State<Arc<AppState>>,
    Query(query): Query<UpdateQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let current = localreel_kernel::VERSION;
    let config = state.config.update.clone();
    if !config.check {
        return Ok(Json(update_body(
            &state,
            crate::update::Status::build(false, current, None, None).to_json(),
        )));
    }

    let interval = config.interval_hours.saturating_mul(3600) as i64;
    let now = localreel_kernel::time::now_secs();
    let cached = state
        .update_cache
        .lock()
        .map(|cache| cache.clone())
        .unwrap_or(None);
    let stale = cached
        .as_ref()
        .map(|check| now - check.checked_at >= interval)
        .unwrap_or(true);

    let mut error = None;
    if query.refresh.unwrap_or(false) || stale {
        let feed = config
            .feed
            .clone()
            .unwrap_or_else(|| crate::update::DEFAULT_FEED.to_string());
        match tokio::task::spawn_blocking(move || crate::update::fetch(&feed)).await {
            Ok(Ok(release)) => {
                if let Ok(mut cache) = state.update_cache.lock() {
                    *cache = Some(crate::update::CachedCheck {
                        checked_at: now,
                        release,
                    });
                }
            }
            Ok(Err(message)) => error = Some(message),
            Err(join) => error = Some(format!("update check task: {join}")),
        }
    }

    let cached = state
        .update_cache
        .lock()
        .map(|cache| cache.clone())
        .unwrap_or(None);
    Ok(Json(update_body(
        &state,
        crate::update::Status::build(true, current, cached.as_ref(), error).to_json(),
    )))
}

/// Add the self-update halves to the release check: what this installation is
/// and what the download worker is doing.
fn update_body(state: &AppState, mut body: serde_json::Value) -> serde_json::Value {
    body["install"] = state.update.install_json();
    body["download"] = state.update.download_json();
    body
}

/// Download and verify the installer for this platform.
///
/// Returns as soon as the worker starts; progress is read back from
/// `GET /api/v1/admin/update`.
async fn update_download(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let url = state
        .config
        .update
        .manifest
        .clone()
        .unwrap_or_else(|| crate::update_runtime::DEFAULT_MANIFEST.to_string());
    let base = state.config.update.download_base.clone();
    let data_dir = state.config.data_dir.clone();
    state
        .update
        .start(&url, &data_dir, base.as_deref())
        .map_err(|message| ApiError::new(StatusCode::CONFLICT, "update_unavailable", message))?;
    Ok(Json(state.update.download_json()))
}

/// Hand the verified installer to the setup, then stop the server.
///
/// The setup was spawned with `/wait`, so it blocks until this process is gone;
/// the shutdown is delayed just long enough for this response to be written.
async fn update_apply(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .update
        .apply()
        .map_err(|message| ApiError::new(StatusCode::CONFLICT, "update_unavailable", message))?;
    let shutdown = state.shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        shutdown.notify_one();
    });
    Ok(Json(state.update.download_json()))
}

async fn download_backup(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let backup = localreel_media::export_backup(&state.db)?;
    let body = serde_json::to_vec_pretty(&backup)
        .map_err(|error| ApiError::internal(format!("failed to encode backup: {error}")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"localreel-backup.json\"",
        )
        .body(Body::from(body))
        .map_err(|error| ApiError::internal(error.to_string()))
}

#[derive(Debug, Deserialize)]
struct BackupImportQuery {
    dry_run: Option<bool>,
}

/// While a business service plugin owns users/media_state, the host must not
/// import or restore those rows through its local compatibility services.
/// Export stays available (read-only); writes fail closed until the plugin is
/// stopped or a plugin-owned import API exists.
fn ensure_local_backup_owner() -> Result<(), ApiError> {
    if crate::capabilities::is_remote_business_owner() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "business_plugin_remote_owner",
            "backup import/restore writes business-owned tables; stop the business service plugin before importing",
        ));
    }
    Ok(())
}

async fn upload_backup(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BackupImportQuery>,
    body: Bytes,
) -> Result<Json<BackupImportReport>, ApiError> {
    ensure_local_backup_owner()?;
    let backup = localreel_media::parse_backup(&body)?;
    Ok(Json(localreel_media::import_backup(
        &state.db,
        &backup,
        query.dry_run.unwrap_or(false),
    )?))
}

async fn enqueue_restore(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    ensure_local_backup_owner()?;
    let backup = localreel_media::parse_backup(&body)?;
    let payload = serde_json::json!({ "backup": backup }).to_string();
    let job_id =
        state
            .jobs
            .enqueue("restore_backup", &payload, Some("restore_backup:manual"), 1)?;
    // A restore replaces library state wholesale; it belongs in the list.
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "backup.restore",
        Some(&job_id.to_string()),
        None,
    );
    Ok(Json(serde_json::json!({ "job_id": job_id })))
}

/// Owns exactly one uncommitted upload. Cleanup waits for Tokio's pending file
/// operation before closing the Windows handle and removing the path. Runtime
/// shutdown or a process crash can still interrupt best-effort cleanup.
struct UploadFile {
    path: std::path::PathBuf,
    file: Option<tokio::fs::File>,
    armed: bool,
}

impl UploadFile {
    async fn create(path: std::path::PathBuf) -> Result<Self, ApiError> {
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            Ok::<_, std::io::Error>(Self {
                path,
                file: Some(tokio::fs::File::from_std(file)),
                armed: true,
            })
        })
        .await
        .map_err(|_| ApiError::internal("upload creation task failed"))?
        .map_err(|_| ApiError::internal("cannot create upload"))
    }

    fn start_cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if !self.armed {
            return None;
        }
        self.armed = false;
        let path = self.path.clone();
        let file = self.file.take();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => Some(runtime.spawn(async move {
                if let Some(file) = file {
                    drop(file.into_std().await);
                }
                if let Err(error) = tokio::fs::remove_file(&path).await {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(%error, "failed to clean uncommitted backup upload");
                    }
                }
            })),
            Err(_) => {
                drop(file);
                tracing::warn!("runtime unavailable; backup upload cleanup is best effort");
                if let Err(error) = std::fs::remove_file(&path) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(%error, "failed to clean backup upload without runtime");
                    }
                }
                None
            }
        }
    }

    async fn cleanup(&mut self) {
        if let Some(task) = self.start_cleanup() {
            let _ = task.await;
        }
    }
}

impl Drop for UploadFile {
    fn drop(&mut self) {
        drop(self.start_cleanup());
    }
}

async fn upload_restore_file(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    body: Body,
) -> Result<Response, ApiError> {
    ensure_local_backup_owner()?;
    let upload_dir = state.config.data_dir.join("backup-uploads");
    tokio::fs::create_dir_all(&upload_dir)
        .await
        .map_err(|error| ApiError::internal(format!("cannot create upload dir: {error}")))?;
    let path = upload_dir.join(format!("{}.json", uuid::Uuid::new_v4()));
    let mut upload = UploadFile::create(path.clone()).await?;
    let mut stream = body.into_data_stream();
    let mut total = 0_u64;

    loop {
        let chunk = match futures_util::StreamExt::next(&mut stream).await {
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => {
                upload.cleanup().await;
                return Err(ApiError::bad_request(format!(
                    "upload read failed: {error}"
                )));
            }
            None => break,
        };
        total = total.saturating_add(chunk.len() as u64);
        if total > localreel_media::MAX_BACKUP_RESTORE_BYTES {
            upload.cleanup().await;
            return Err(ApiError::payload_too_large(format!(
                "backup upload exceeds {} bytes",
                localreel_media::MAX_BACKUP_RESTORE_BYTES
            )));
        }
        if let Err(error) = upload
            .file
            .as_mut()
            .expect("upload file is open")
            .write_all(&chunk)
            .await
        {
            upload.cleanup().await;
            return Err(ApiError::internal(format!("cannot write upload: {error}")));
        }
    }
    if let Err(error) = upload
        .file
        .as_mut()
        .expect("upload file is open")
        .flush()
        .await
    {
        upload.cleanup().await;
        return Err(ApiError::internal(format!("cannot flush upload: {error}")));
    }
    // flush completed pending writes; release the handle before a worker opens it.
    drop(upload.file.take());
    if total == 0 {
        upload.cleanup().await;
        return Err(ApiError::bad_request("empty backup upload"));
    }

    let payload = serde_json::json!({ "path": path.to_string_lossy() }).to_string();
    match state.jobs.enqueue(
        "restore_backup_file",
        &payload,
        Some("restore_backup:manual"),
        1,
    ) {
        Ok(job_id) => {
            // enqueue can return an existing job without consuming this upload.
            let owns_upload = state
                .jobs
                .get(&job_id)?
                .is_some_and(|job| job.payload == payload);
            if !owns_upload {
                upload.cleanup().await;
                return Err(ApiError::conflict(
                    "a backup restore is already queued or running",
                ));
            }
            upload.armed = false;
            let _ = state.media.record_admin(
                Some(current.user.id),
                Some(&current.user.username),
                "backup.restore",
                Some(&job_id.to_string()),
                Some("uploaded file"),
            );
            Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "job_id": job_id })),
            )
                .into_response())
        }
        Err(error) => {
            upload.cleanup().await;
            Err(error.into())
        }
    }
}

async fn cache_stats(State(state): State<Arc<AppState>>) -> Result<Json<CacheStats>, ApiError> {
    Ok(Json(state.media.cache_stats()?))
}

#[derive(Debug, Deserialize)]
struct CacheGcRequest {
    max_bytes: Option<u64>,
    max_age_secs: Option<u64>,
}

async fn run_cache_gc(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CacheGcRequest>,
) -> Result<Json<CacheGcReport>, ApiError> {
    let max_bytes = payload
        .max_bytes
        .unwrap_or(state.config.media.cache_max_bytes);
    let max_age_secs = payload
        .max_age_secs
        .unwrap_or(state.config.media.cache_max_age.as_secs());
    let max_age_secs = i64::try_from(max_age_secs).unwrap_or(i64::MAX);
    let report = state.media.gc_transcode_cache(
        &state.config.media.transcode_dir,
        max_bytes,
        max_age_secs,
        3600,
    )?;
    Ok(Json(report))
}

async fn list_scan_runs(
    State(state): State<Arc<AppState>>,
    Query(query): Query<JobListQuery>,
) -> Result<Json<Vec<ScanRun>>, ApiError> {
    Ok(Json(state.media.list_scan_runs(query.limit.unwrap_or(50))?))
}

async fn list_scan_issues(
    State(state): State<Arc<AppState>>,
    Query(query): Query<JobListQuery>,
) -> Result<Json<Vec<ScanIssue>>, ApiError> {
    Ok(Json(
        state.media.list_scan_issues(query.limit.unwrap_or(50))?,
    ))
}

async fn events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let receiver = state.events.subscribe();
    // Events are invalidation hints, never a diagnostic transport. Even admins
    // fetch diagnostics through the separately authorised detail endpoints.
    let stream = BroadcastStream::new(receiver).filter_map(|message| match message {
        Ok(mut event) => {
            match &mut event {
                localreel_kernel::events::Event::JobFailed { error, .. } => {
                    *error = "job failed".into();
                }
                localreel_kernel::events::Event::PluginStateChanged { error, .. } => {
                    *error = error.as_ref().map(|_| "plugin failed".into());
                }
                localreel_kernel::events::Event::JobProgress { message, .. } => *message = None,
                _ => {}
            }
            SseEvent::default().json_data(&event).ok().map(Ok)
        }
        Err(_) => None,
    });
    let mut draining = state.draining.subscribe();
    let stream = futures_util::StreamExt::take_until(stream, async move {
        let _ = draining.wait_for(|stopping| *stopping).await;
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[derive(Debug, Deserialize)]
struct ListSourcesQuery {
    include_archived: Option<bool>,
}

async fn list_sources(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListSourcesQuery>,
) -> Result<Json<Vec<Source>>, ApiError> {
    Ok(Json(state.media.list_sources_with_archived(
        query.include_archived.unwrap_or(false),
    )?))
}

#[derive(Debug, Deserialize)]
struct AddSourceRequest {
    uri: String,
    #[serde(default)]
    kind: Option<String>,
}

async fn add_source(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<AddSourceRequest>,
) -> Result<Response, ApiError> {
    let source = match payload.kind.as_deref() {
        Some(kind) => state.media.add_source_with_kind(&payload.uri, kind)?,
        None => state.media.add_source(&payload.uri)?,
    };
    // A new local folder starts being watched immediately; a plugin kind is
    // reported as skipped rather than retried.
    state.refresh_watchers();
    Ok((StatusCode::CREATED, Json(source)).into_response())
}

#[derive(Debug, Deserialize)]
struct PatchSourceRequest {
    enabled: Option<bool>,
    archived: Option<bool>,
}

async fn patch_source(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(payload): Json<PatchSourceRequest>,
) -> Result<Json<Source>, ApiError> {
    let source = if let Some(archived) = payload.archived {
        state.media.set_source_archived(id, archived)?
    } else if let Some(enabled) = payload.enabled {
        state.media.set_source_enabled(id, enabled)?
    } else {
        return Err(ApiError::bad_request("provide enabled or archived"));
    };
    state.refresh_watchers();
    Ok(Json(source))
}

#[derive(Debug, Deserialize)]
struct DeleteSourceQuery {
    delete_media: Option<bool>,
    dry_run: Option<bool>,
}

async fn delete_source(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(query): Query<DeleteSourceQuery>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<DeleteSourceReport>, ApiError> {
    let report = state.media.delete_source(
        id,
        query.delete_media.unwrap_or(false),
        query.dry_run.unwrap_or(false),
        &state.config.media.thumbnail_dir,
        &state.config.media.transcode_dir,
    )?;
    if !report.dry_run {
        state.refresh_watchers();
        // A source disappearing takes its media with it; that is exactly the
        // kind of action someone asks about a month later.
        let _ = state.media.record_admin(
            Some(current.user.id),
            Some(&current.user.username),
            "source.delete",
            Some(&id.to_string()),
            query
                .delete_media
                .unwrap_or(false)
                .then_some("media removed"),
        );
    }
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
struct RemapSourceRequest {
    uri: String,
    #[serde(default)]
    dry_run: bool,
}

async fn remap_source(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(payload): Json<RemapSourceRequest>,
) -> Result<Json<RemapReport>, ApiError> {
    let report = state
        .media
        .remap_source(id, &payload.uri, payload.dry_run)?;
    if !report.dry_run {
        // A remap moves the root; the watcher has to follow it.
        state.refresh_watchers();
    }
    Ok(Json(report))
}

async fn scan_source(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let source = state
        .media
        .get_source(id)?
        .ok_or_else(|| ApiError::not_found(format!("source {id} not found")))?;
    if source.archived_at.is_some() {
        return Err(ApiError::bad_request(format!("source {id} is archived")));
    }
    if !source.enabled {
        return Err(ApiError::bad_request(format!("source {id} is disabled")));
    }
    if !state.watchers.scanner_available() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "media_scanner_unavailable",
            "the media scanner component is unavailable",
        ));
    }
    let payload = serde_json::json!({ "source_id": id }).to_string();
    let job_id = state
        .jobs
        .enqueue("scan_source", &payload, Some(&format!("scan:{id}")), 1)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "job_id": job_id })),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    sort: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    source_id: Option<i64>,
    q: Option<String>,
    filter: Option<String>,
    include_archived: Option<bool>,
    /// The folder below a source root, as `/api/v1/library/folders` reports it.
    /// `?folder=` (present and empty) is the files sitting in a root, which is
    /// different from leaving the parameter out.
    folder: Option<String>,
}

/// HTTP view: storage addresses never belong in a library response.
#[derive(Debug)]
struct PublicMedia(Media);

impl Serialize for PublicMedia {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.0).map_err(serde::ser::Error::custom)?;
        if let Some(object) = value.as_object_mut() {
            object.remove("uri");
            object.remove("canonical_path");
        }
        value.serialize(serializer)
    }
}

#[derive(Debug, Serialize)]
struct MediaPage {
    items: Vec<PublicMedia>,
    total: i64,
    next_cursor: Option<i64>,
}

#[derive(Debug, Serialize)]
struct FeedPage {
    items: Vec<FeedItem>,
    total: i64,
}

/// Ranked feed for the scroll view: continue-watching first, then unwatched
/// episodes in series order, then already-watched items.
async fn feed(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<FeedPage>, ApiError> {
    let limit = query.limit.unwrap_or(100).clamp(1, 200);
    let offset = query.offset.unwrap_or(0).max(0);
    let (items, total) = match state.media.feed(current.user.id, limit, offset) {
        Ok(page) => page,
        Err(error) if error.to_string().contains("playback_strategy_unavailable") => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "playback_strategy_unavailable",
                error.to_string(),
            ));
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Json(FeedPage { items, total }))
}

async fn list_media(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<MediaPage>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let offset = query.offset.unwrap_or(0).max(0);
    let filter = MediaFilter::parse(query.filter.as_deref().unwrap_or("all"))
        .ok_or_else(|| ApiError::bad_request("filter must be all, favorites, liked or continue"))?;
    let (items, total) = state.media.list_media_page_sorted(
        localreel_media::MediaPageQuery {
            user_id: current.user.id,
            limit,
            offset,
            source_id: query.source_id,
            query: query.q.as_deref(),
            filter,
            include_archived_sources: query.include_archived.unwrap_or(false),
            folder: query.folder.as_deref(),
        },
        query.sort.as_deref(),
    )?;
    let next_cursor = if offset + (items.len() as i64) < total {
        Some(offset + items.len() as i64)
    } else {
        None
    };
    Ok(Json(MediaPage {
        items: items.into_iter().map(PublicMedia).collect(),
        total,
        next_cursor,
    }))
}

async fn search_media(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<MediaPage>, ApiError> {
    list_media(State(state), Extension(current), Query(query)).await
}

#[derive(Debug, Serialize)]
struct SeriesPage {
    items: Vec<SeriesSummary>,
    total: i64,
}

/// Shows grouped from the flat media list, newest activity first.
#[derive(Debug, Deserialize)]
struct SeriesQuery {
    collection: Option<String>,
}

async fn list_series(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Query(query): Query<SeriesQuery>,
) -> Result<Json<SeriesPage>, ApiError> {
    let mut items = state.media.list_series(current.user.id)?;
    if let Some(id) = query.collection.filter(|id| !id.trim().is_empty()) {
        let store = state.plugins.catalog().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the catalog store is not available",
            )
        })?;
        let keys = store.collection_series(&id)?;
        items.retain(|series| keys.contains(&series.key));
    }
    let total = items.len() as i64;
    Ok(Json(SeriesPage { items, total }))
}

#[derive(Debug, Serialize)]
struct SeriesDetail {
    series: SeriesSummary,
    episodes: Vec<PublicMedia>,
}

/// One show plus its episodes in episode order.
async fn series_detail(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<SeriesDetail>, ApiError> {
    let (series, episodes) = state
        .media
        .series_detail(current.user.id, &id)?
        .ok_or_else(|| ApiError::not_found(format!("series {id} not found")))?;
    Ok(Json(SeriesDetail {
        series,
        episodes: episodes.into_iter().map(PublicMedia).collect(),
    }))
}

/// One media item plus whatever external metadata matched it.
///
/// `metadata` and `poster_url` are omitted when no provider matched, so the
/// shape a client sees without metadata is exactly the old one.
#[derive(Debug, Serialize)]
struct MediaDetail {
    #[serde(flatten)]
    media: PublicMedia,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<localreel_media::MediaMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poster_url: Option<String>,
}

async fn get_media(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<MediaDetail>, ApiError> {
    let media = state
        .media
        .get_media(id)?
        .ok_or_else(|| ApiError::not_found(format!("media {id} not found")))?;
    let metadata = state.media.get_metadata(id)?;
    let poster_url = metadata
        .as_ref()
        .and_then(|metadata| metadata.poster_path.as_ref())
        .map(|path| format!("/posters/{path}"));
    Ok(Json(MediaDetail {
        media: PublicMedia(media),
        metadata,
        poster_url,
    }))
}

/// What the optional metadata provider is doing.
async fn metadata_status(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "configured": state.config.metadata.provider.as_str(),
        "provider": state.metadata_provider,
        "language": state.config.metadata.language,
    }))
}

#[derive(Debug, Deserialize)]
struct MetadataMatchRequest {
    #[serde(default)]
    source_id: Option<i64>,
}

/// Queue a metadata match for one source, or for the whole library.
///
/// Only stale items are queued, so pressing the button twice does not re-query
/// the provider for everything.
async fn match_metadata(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<MetadataMatchRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if state.metadata_provider.is_none() {
        return Err(ApiError::bad_request(
            "no metadata provider is configured (set [metadata] provider and api_key)",
        ));
    }
    let ids = state.media.media_ids(payload.source_id)?;
    let mut queued = 0usize;
    let mut skipped = 0usize;
    for id in ids {
        if !state.media.metadata_is_stale(id, SEVEN_DAYS)? {
            skipped += 1;
            continue;
        }
        let payload = serde_json::json!({ "media_id": id }).to_string();
        match state.jobs.enqueue(
            "metadata_match",
            &payload,
            Some(&format!("metadata:{id}")),
            1,
        ) {
            Ok(_) => queued += 1,
            Err(error) => tracing::warn!(media_id = id, "failed to queue metadata match: {error}"),
        }
    }
    Ok(Json(serde_json::json!({
        "queued": queued,
        "fresh": skipped,
    })))
}

/// A matched item is re-queried at most this often.
const SEVEN_DAYS: i64 = 7 * 24 * 60 * 60;

/// Tracks of one media item.
///
/// A missing media is a 404 rather than an empty list: "this file has no other
/// audio" and "this id does not exist" are different answers.
async fn list_tracks(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<localreel_media::Track>>, ApiError> {
    state
        .media
        .get_media(id)?
        .ok_or_else(|| ApiError::not_found(format!("media {id} not found")))?;
    Ok(Json(state.media.list_tracks(id)?))
}

/// The WebVTT track that turns the sprite sheet into progress-bar previews.
///
/// Generated on demand from the stored sprite and the media duration, so a
/// change in the sampling interval needs no cache invalidation.
async fn preview_vtt(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let media = state
        .media
        .get_media(id)?
        .ok_or_else(|| ApiError::not_found(format!("media {id} not found")))?;
    let missing = || ApiError::not_found(format!("media {id} has no preview"));
    let duration = media
        .duration
        .filter(|value| *value > 0.0)
        .ok_or_else(missing)?;
    let variant = state
        .media
        .find_variant(id, "sprite", "default")?
        .ok_or_else(|| {
            schedule_preview_rebuild(&state, &media, duration);
            missing()
        })?;
    if !state.config.media.preview_dir.join(&variant.path).is_file() {
        schedule_preview_rebuild(&state, &media, duration);
        return Err(missing());
    }

    let interval = localreel_kernel::media_ops::preview_interval(Some(duration));
    let tile = localreel_media::tile_size(media.width, media.height);
    let cues = localreel_media::preview_cues(duration, interval, tile);
    let body = localreel_media::preview_vtt(&format!("/previews/{}", variant.path), &cues);
    Ok((
        [
            (header::CONTENT_TYPE, "text/vtt; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response())
}

/// Lazily schedule one controlled preview rebuild after an upgrade when the
/// old sprite has no provenance for the current fingerprint. The route keeps
/// its historical 404 response; a later request serves the rebuilt sprite.
///
/// Both the probe handler's `sprite:<fingerprint>` key and this route's
/// `sprite-lazy:<fingerprint>` key are checked for queued/running work, so they
/// cannot create two concurrent jobs. Once a lazy job has finished for the
/// fingerprint it is never automatically retried: no unbounded retry and no
/// batch probe of every long video in an old library. Old 18b completed probe
/// jobs use only the legacy key, so they do not block the first lazy attempt.
/// Missing/disabled providers never enqueue.
fn schedule_preview_rebuild(state: &Arc<AppState>, media: &Media, duration: f64) {
    if !state.config.media.preview_sprites || duration < state.config.media.preview_min_secs as f64
    {
        return;
    }
    if state
        .processing
        .require(ProcessingOperation::Preview)
        .is_err()
    {
        return;
    }
    let fingerprint = format!("{}:{}:{}", media.id, media.file_size, media.modified_at);
    let probe_key = format!("sprite:{fingerprint}");
    let lazy_key = format!("sprite-lazy:{fingerprint}");
    // A probe handler may have queued the same fingerprint under the probe key.
    // Never duplicate a currently queued/running preview job.
    match state.jobs.list_recent(200) {
        Ok(jobs)
            if jobs.iter().any(|job| {
                job.kind == "preview_sprite"
                    && (job.dedupe_key.as_deref() == Some(probe_key.as_str())
                        || job.dedupe_key.as_deref() == Some(lazy_key.as_str()))
                    && (job.status == "queued" || job.status == "running")
            }) =>
        {
            return;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                media_id = media.id,
                "failed to inspect preview rebuild dedupe state: {error}"
            );
            return;
        }
    }
    // A finished lazy job for this fingerprint is not retried automatically
    // (one controlled attempt per fingerprint). Old 18b probe jobs use the
    // legacy `sprite:` key and therefore cannot block the first lazy rebuild.
    match state.jobs.latest_for_dedupe("preview_sprite", &lazy_key) {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                media_id = media.id,
                "failed to inspect lazy preview rebuild state: {error}"
            );
            return;
        }
    }
    let payload = serde_json::json!({ "media_id": media.id }).to_string();
    if let Err(error) =
        state
            .jobs
            .enqueue_with_priority("preview_sprite", &payload, Some(&lazy_key), 2, 5)
    {
        tracing::warn!(
            media_id = media.id,
            "failed to schedule a lazy preview rebuild: {error}"
        );
    }
}

async fn get_state(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> Result<Json<MediaState>, ApiError> {
    Ok(Json(state.media.get_state(current.user.id, id)?))
}

#[derive(Debug, Deserialize)]
struct StatePatch {
    liked: Option<bool>,
    favorite: Option<bool>,
    position: Option<f64>,
    duration: Option<f64>,
}

async fn put_state(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Json(patch): Json<StatePatch>,
) -> Result<Json<MediaState>, ApiError> {
    // The service merges the patch inside one write transaction: progress saves
    // and like/favorite toggles arrive concurrently from the player.
    let saved = state.media.patch_state(
        current.user.id,
        id,
        patch.liked,
        patch.favorite,
        patch.position,
        patch.duration,
    )?;
    Ok(Json(saved))
}

#[derive(Debug, Deserialize)]
struct JobListQuery {
    limit: Option<i64>,
}

async fn list_jobs(
    State(state): State<Arc<AppState>>,
    Query(query): Query<JobListQuery>,
) -> Result<Json<Vec<JobRecord>>, ApiError> {
    Ok(Json(
        state
            .jobs
            .list_recent(query.limit.unwrap_or(50).clamp(1, 200))?,
    ))
}

async fn get_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<JobRecord>, ApiError> {
    state
        .jobs
        .get(&id)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("job {id} not found")))
}

async fn cancel_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.jobs.cancel(&id)? {
        return Err(ApiError::not_found(format!(
            "job {id} not found or not cancelable"
        )));
    }
    Ok(Json(serde_json::json!({ "canceled": true })))
}

#[derive(Debug, Deserialize)]
struct PlaybackQuery {
    format: Option<String>,
    /// Requested audio track id. Choosing anything but the default track forces
    /// a remux/transcode, because a browser cannot switch embedded tracks.
    audio: Option<i64>,
    /// Try again after a failure this media already recorded.
    ///
    /// A failed encode is remembered so that polling a broken file does not
    /// queue the same work forever. The player's "try again" button is the one
    /// caller that must be able to say "I know, run it anyway": without it the
    /// only way past a transient failure (a busy GPU, a driver that came back)
    /// was to rescan the file.
    retry: Option<bool>,
}

#[derive(Debug, Serialize)]
struct PlaybackResponse {
    mode: &'static str,
    /// Machine-readable reason for `mode: "failed"`, so the console can say it
    /// in the reader's language instead of repeating this server's English.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

/// Wait a moment for the probe job a scan queued.
///
/// The scan inserts the row first and fills the codecs shortly after. A play
/// request landing in that window used to choose the "unknown codec" preset - a
/// full re-encode of a file that only needs a remux - and two requests on either
/// side of the probe picked two different cache keys, so both jobs ran. Waiting
/// a few hundred milliseconds is much cheaper than either.
async fn settled_media(state: &AppState, media: Media) -> Result<Media, ApiError> {
    // Nothing to wait for when there is no ffprobe: the fields will never fill.
    if media.duration.is_some()
        || media.video_codec.is_some()
        || state.ffmpeg_capability == localreel_kernel::media_ops::FfmpegCapability::Missing
    {
        return Ok(media);
    }
    let mut latest = media;
    for _ in 0..10 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        match state.media.get_media(latest.id)? {
            Some(next) => {
                latest = next;
                if latest.duration.is_some() || latest.video_codec.is_some() {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(latest)
}

/// Explain a previous failure instead of queueing the same work again.
///
/// A finished job releases its dedupe key, so `enqueue` would happily create a
/// fresh one on every poll; the client polls while the mode is `preparing`, so a
/// file that cannot be transcoded would spin forever. The failure is only
/// reported while it is newer than the media row, so a rescan (which bumps
/// `updated_at` after the file changed) clears it.
fn failed_attempt(
    state: &AppState,
    kind: &str,
    dedupe_key: &str,
    media: &Media,
) -> Result<Option<String>, ApiError> {
    let Some(job) = state.jobs.latest_for_dedupe(kind, dedupe_key)? else {
        return Ok(None);
    };
    if job.status != "failed" || job.finished_at.unwrap_or(0) < media.updated_at {
        return Ok(None);
    }
    // Playback is a public-to-viewers status response. Raw worker diagnostics
    // remain in the administrator-only job endpoint, never in this message.
    Ok(Some("this file could not be prepared".to_string()))
}

fn playback_job_key(kind: &str, media: &Media, variant: &str) -> String {
    format!(
        "{kind}:{}:{}:{}:{variant}",
        media.id, media.file_size, media.modified_at
    )
}

// --- T05/05a playback negotiation -----------------------------------------
//
// A non-empty JSON body opts a playback request into negotiation: T04's pure
// decision layer decides what this client can play given its declared
// capabilities and the server's confirmed processing backends (T08). A request
// with no body keeps the untouched legacy path; `PlaybackResponse` is left
// exactly as it was, so old clients receive byte-identical JSON without
// `decision`.

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybackNegotiationRequest {
    /// Protocol version. Required and must be exactly 1.
    version: Option<u32>,
    /// Required: what the client can really play (T04 serde shape).
    capabilities: Option<ClientPlaybackCapabilities>,
    /// Optional subset of T04 `PlaybackPreferences`; fields omitted here keep
    /// `PlaybackPreferences::default()` values.
    preferences: Option<NegotiationPreferences>,
    /// Optional measured network conditions.
    network: Option<NegotiationNetwork>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NegotiationPreferences {
    allow_try_original_on_unknown: Option<bool>,
    allow_direct: Option<bool>,
    allow_remux: Option<bool>,
    allow_audio_transcode: Option<bool>,
    allow_video_transcode: Option<bool>,
    allow_burn_in: Option<bool>,
    degrade_acceptance: Option<DegradeAcceptance>,
    save_data: Option<bool>,
    max_width: Option<u32>,
    max_height: Option<u32>,
    max_video_bitrate_bps: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NegotiationNetwork {
    bandwidth_bps: Option<u64>,
}

struct NegotiationRequest {
    capabilities: ClientPlaybackCapabilities,
    preferences: NegotiationPreferences,
    network: NetworkConditions,
}

/// Response for a negotiated request: the old fields plus the T04 decision.
///
/// Deliberately separate from `PlaybackResponse`: the legacy no-body path
/// serializes the untouched struct and can never accidentally grow a
/// `decision` field.
#[derive(Debug, Serialize)]
struct NegotiatedPlaybackResponse {
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    decision: PlaybackDecision,
}

impl NegotiatedPlaybackResponse {
    fn direct(url: String, decision: PlaybackDecision) -> Self {
        Self {
            mode: "direct",
            code: None,
            url: Some(url),
            job_id: None,
            message: None,
            decision,
        }
    }

    fn ready(url: String, decision: PlaybackDecision) -> Self {
        Self {
            mode: "ready",
            code: None,
            url: Some(url),
            job_id: None,
            message: None,
            decision,
        }
    }

    fn preparing(job_id: String, message: &'static str, decision: PlaybackDecision) -> Self {
        Self {
            mode: "preparing",
            code: None,
            url: None,
            job_id: Some(job_id),
            message: Some(message.to_string()),
            decision,
        }
    }

    fn failed(code: &'static str, message: impl Into<String>, decision: PlaybackDecision) -> Self {
        Self {
            mode: "failed",
            code: Some(code),
            url: None,
            job_id: None,
            message: Some(message.into()),
            decision,
        }
    }
}

/// Parse the optional negotiation body.
///
/// * no body / whitespace only / an empty JSON object `{}` → `None` (legacy
///   client, old path). The pre-T05 tests (and any old caller that sent a
///   placeholder `{}` body) relied on the old route ignoring the body, so `{}`
///   must keep taking the legacy path;
/// * malformed JSON → 400;
/// * any other object is a negotiation request: a missing/wrong `version` or
///   missing `capabilities` → 400;
/// * unknown fields in the request object, `preferences` or `network` → 400
///   (fixed contract; `capabilities` follows T04's serde, which ignores
///   unknown fields for forward compatibility).
fn parse_negotiation_body(body: &[u8]) -> Result<Option<NegotiationRequest>, ApiError> {
    if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|error| {
        ApiError::bad_request(format!("invalid playback negotiation body: {error}"))
    })?;
    // An empty object is not a negotiation request: old callers/tests used it
    // as a placeholder body and the old route ignored it. Legacy wins for `{}`.
    if value.as_object().is_some_and(|object| object.is_empty()) {
        return Ok(None);
    }
    let request: PlaybackNegotiationRequest = serde_json::from_value(value).map_err(|error| {
        ApiError::bad_request(format!("invalid playback negotiation body: {error}"))
    })?;
    if request.version != Some(1) {
        return Err(ApiError::bad_request(
            "playback negotiation version must be 1",
        ));
    }
    let capabilities = request
        .capabilities
        .ok_or_else(|| ApiError::bad_request("playback negotiation requires capabilities"))?;
    let network = request
        .network
        .map(|network| NetworkConditions {
            bandwidth_bps: network.bandwidth_bps,
        })
        .unwrap_or_default();
    Ok(Some(NegotiationRequest {
        capabilities,
        preferences: request.preferences.unwrap_or_default(),
        network,
    }))
}

/// Merge the request's preference subset over T04 defaults.
///
/// `requested_audio_track` comes from the legacy `audio` query so both paths
/// interpret track selection the same way.
fn build_negotiation_preferences(
    overrides: NegotiationPreferences,
    requested_audio_track: Option<usize>,
) -> PlaybackPreferences {
    let mut preferences = PlaybackPreferences::default();
    if let Some(value) = overrides.allow_try_original_on_unknown {
        preferences.allow_try_original_on_unknown = value;
    }
    if let Some(value) = overrides.allow_direct {
        preferences.allow_direct = value;
    }
    if let Some(value) = overrides.allow_remux {
        preferences.allow_remux = value;
    }
    if let Some(value) = overrides.allow_audio_transcode {
        preferences.allow_audio_transcode = value;
    }
    if let Some(value) = overrides.allow_video_transcode {
        preferences.allow_video_transcode = value;
    }
    if let Some(value) = overrides.allow_burn_in {
        preferences.allow_burn_in = value;
    }
    if let Some(value) = overrides.degrade_acceptance {
        preferences.degrade_acceptance = value;
    }
    if let Some(value) = overrides.save_data {
        preferences.save_data = value;
    }
    if let Some(value) = overrides.max_width {
        preferences.max_width = Some(value);
    }
    if let Some(value) = overrides.max_height {
        preferences.max_height = Some(value);
    }
    if let Some(value) = overrides.max_video_bitrate_bps {
        preferences.max_video_bitrate_bps = Some(value);
    }
    preferences.requested_audio_track = requested_audio_track;
    preferences
}

/// Container hint from the media URI (matching the legacy helper), falling
/// back to the filename when the URI carries no extension.
fn negotiation_container_hint(media: &Media) -> Option<String> {
    fn extension_of(raw: &str) -> Option<String> {
        let without_query = raw.split('?').next().unwrap_or(raw);
        let base = without_query
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(without_query);
        let (_, extension) = base.rsplit_once('.')?;
        let extension = extension.trim().to_ascii_lowercase();
        (!extension.is_empty()).then_some(extension)
    }
    extension_of(&media.uri).or_else(|| extension_of(&media.filename))
}

/// Build T04 media facts explicitly from the legacy `Media` row and its track
/// rows. Never calls `media_facts_from_media` (that helper is bypass-only).
///
/// Legacy-schema policy (T05 contract, lead ruling 2026-12-18): the `media`
/// table has no HDR or bit-depth columns, so a legacy row is described with
/// the same implicit assumptions the old path made — SDR and 8-bit — rather
/// than being fed as "unknown HDR", which T04 would conservatively tone-map or
/// send to authorization for every file. This is documented as a known
/// compatibility assumption and listed as an interface difference; real HDR
/// and bit-depth need future DB/probe fields.
fn negotiation_media_facts(state: &AppState, media: &Media) -> Result<MediaFacts, ApiError> {
    let tracks = state.media.list_tracks(media.id)?;
    let audio_tracks: Vec<AudioTrackFacts> = tracks
        .iter()
        .filter(|track| track.kind == "audio")
        .filter_map(|track| {
            let stream_index = usize::try_from(track.stream_index?).ok()?;
            Some(AudioTrackFacts {
                stream_index,
                codec: track.format.clone(),
                channels: track.channels.and_then(|value| u16::try_from(value).ok()),
                is_default: track.is_default,
                is_forced: track.is_forced,
                language: track.language.clone(),
                title: track.title.clone(),
            })
        })
        .collect();
    let subtitle_tracks: Vec<SubtitleTrackFacts> = tracks
        .iter()
        .filter(|track| track.kind == "subtitle")
        .enumerate()
        .map(|(ordinal, track)| SubtitleTrackFacts {
            stream_index: track
                .stream_index
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(ordinal),
            format: track.format.clone(),
            source: if track.source == "sidecar" {
                SubtitleSource::Sidecar
            } else {
                SubtitleSource::Embedded
            },
            is_default: track.is_default,
            is_forced: track.is_forced,
            is_required: track.is_forced,
            is_preferred: false,
            language: track.language.clone(),
        })
        .collect();
    Ok(MediaFacts {
        container: negotiation_container_hint(media),
        filename: Some(media.filename.clone()),
        is_hls: is_hls(media),
        video_codec: media.video_codec.clone(),
        audio_codec: media.audio_codec.clone(),
        width: media
            .width
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0),
        height: media
            .height
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        pixel_format: None,
        profile: None,
        video_bitrate_bps: None,
        total_bitrate_bps: media
            .bitrate
            .and_then(|value| u64::try_from(value).ok())
            .filter(|value| *value > 0),
        duration_secs: media.duration,
        file_size_bytes: u64::try_from(media.file_size).ok(),
        audio_tracks,
        subtitle_tracks,
    })
}

// --- negotiated playback --------------------------------------------------

/// Count the queued/running transcode work for one media item.
///
/// `PlaybackEnvironment.active_jobs_for_media` is informational in this
/// implementation: the legacy route has no per-media concurrency cap (the
/// process-wide budget is enforced by `TranscodeGate` at execution time), so
/// `max_concurrent_jobs` stays `None`; the count is still filled accurately
/// from the persisted queue.
fn active_jobs_for_media(state: &AppState, media_id: i64) -> Result<u32, ApiError> {
    const RECENT_JOBS: i64 = 500;
    let jobs = state.jobs.list_recent(RECENT_JOBS)?;
    let count = jobs
        .iter()
        .filter(|job| {
            matches!(job.kind.as_str(), "transcode" | "hls_package")
                && matches!(job.status.as_str(), "queued" | "running")
                && serde_json::from_str::<serde_json::Value>(&job.payload)
                    .ok()
                    .and_then(|payload| payload.get("media_id").and_then(serde_json::Value::as_i64))
                    == Some(media_id)
        })
        .count();
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

fn negotiation_direct_url(media: &Media) -> String {
    if is_hls(media) {
        media.uri.clone()
    } else {
        format!("/api/v1/media/{}/stream", media.id)
    }
}

/// Turn an executable processing decision into the blocked outcome used when
/// the plan cannot be dispatched; `requires_new_job` must be false because no
/// work is started.
fn blocked_decision(mut decision: PlaybackDecision) -> PlaybackDecision {
    decision.status = PlaybackStatus::Blocked;
    decision.requires_authorization = false;
    decision.requires_new_job = false;
    decision
}

/// Map a T08 `TargetRejection.code` onto a stable T04 reason code so a blocked
/// decision explains itself in `decision.reasons` as well as in the message.
///
/// T04 has no reason code for "the adapter cannot execute this target", so the
/// closest existing code is used; rejections that have no honest T04
/// equivalent (for example a missing tone-map filter) stay explained by the
/// response message and the warning log only.
fn target_rejection_reason(code: &str) -> Option<ReasonCode> {
    match code {
        "target-container-unsupported" => Some(ReasonCode::NoSupportedTargetContainer),
        "unsupported-video-target" | "video-encoder-missing" => {
            Some(ReasonCode::VideoEncoderMissing)
        }
        "video-encoder-unknown" => Some(ReasonCode::VideoEncoderUnknown),
        "unsupported-audio-target" | "audio-encoder-missing" => {
            Some(ReasonCode::AudioEncoderMissing)
        }
        "audio-encoder-unknown" => Some(ReasonCode::AudioEncoderUnknown),
        "backend-missing" => Some(ReasonCode::RemuxBackendMissing),
        "backend-unknown" => Some(ReasonCode::RemuxBackendUnknown),
        _ => None,
    }
}

/// Blocked outcome for a plan whose target T08 refused before queueing.
fn rejected_target_decision(decision: PlaybackDecision, rejection_code: &str) -> PlaybackDecision {
    let mut decision = blocked_decision(decision);
    if let Some(reason) = target_rejection_reason(rejection_code) {
        decision.reasons.push(reason);
        decision.reasons.sort_by_key(|reason| reason.as_str());
        decision.reasons.dedup();
    }
    decision
}

fn negotiation_failure_response(decision: PlaybackDecision) -> Response {
    match decision.status {
        PlaybackStatus::NeedsAuthorization => (
            StatusCode::OK,
            Json(NegotiatedPlaybackResponse::failed(
                "authorization_required",
                "authorization required before trying the original file",
                decision,
            )),
        )
            .into_response(),
        PlaybackStatus::NeedsProbe => (
            StatusCode::OK,
            Json(NegotiatedPlaybackResponse::failed(
                "probe_required",
                "media probe is required before this file can be prepared",
                decision,
            )),
        )
            .into_response(),
        PlaybackStatus::Blocked => (
            StatusCode::OK,
            Json(NegotiatedPlaybackResponse::failed(
                "playback_blocked",
                "no allowed playback plan is available for this client",
                decision,
            )),
        )
            .into_response(),
        PlaybackStatus::Executable => negotiation_blocked_response(
            decision,
            "the playback decision could not be dispatched".to_string(),
        ),
    }
}

fn negotiation_blocked_response(decision: PlaybackDecision, message: String) -> Response {
    (
        StatusCode::OK,
        Json(NegotiatedPlaybackResponse::failed(
            "playback_blocked",
            message,
            blocked_decision(decision),
        )),
    )
        .into_response()
}

/// Build the T05/T08 shared transcode job payload.
///
/// `preset` is included only when the decision maps onto an existing legacy
/// preset; the negotiated path is identified by `target`, and T08 ignores
/// `preset` whenever `target` is present.
fn negotiation_job_payload(
    media: &Media,
    decision: &PlaybackDecision,
    target: &PlaybackTarget,
) -> Result<String, ApiError> {
    let mut payload = serde_json::Map::new();
    payload.insert("media_id".to_string(), serde_json::json!(media.id));
    if let Some(preset) = decision.legacy_preset {
        payload.insert(
            "preset".to_string(),
            serde_json::json!(preset.as_preset_name()),
        );
    }
    payload.insert(
        "audio_stream".to_string(),
        serde_json::json!(target.audio_stream),
    );
    let target = serde_json::to_value(target).map_err(|error| {
        ApiError::internal(format!("cannot serialize playback target: {error}"))
    })?;
    payload.insert("target".to_string(), target);
    Ok(serde_json::Value::Object(payload).to_string())
}

async fn prepare_negotiated_playback(
    state: Arc<AppState>,
    media: Media,
    retry: bool,
    audio_track: Option<Track>,
    request: NegotiationRequest,
    processing_trial: bool,
) -> Result<Response, ApiError> {
    let requested_audio_track = match &audio_track {
        Some(track) => Some(
            track
                .stream_index
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| {
                    ApiError::bad_request("the selected audio track has no stream index")
                })?,
        ),
        None => None,
    };
    let mut input = PlaybackDecisionInput {
        media: negotiation_media_facts(&state, &media)?,
        client: request.capabilities,
        backends: state.processing.processing_backends(&state.media_backends),
        network: request.network,
        preferences: build_negotiation_preferences(request.preferences, requested_audio_track),
        environment: PlaybackEnvironment {
            processing_allowed: true,
            // The legacy route admits queued targets while the process-wide
            // budget is busy; `TranscodeGate` (state.transcodes) limits running
            // encodes. T04's cap is per media, so the process budget is not
            // mapped here (documented in evidence).
            max_concurrent_jobs: None,
            active_jobs_for_media: active_jobs_for_media(&state, media.id)?,
            prepared_variant: false,
            pending_job_for_target: false,
        },
    };

    // Pass 1: what would this client need? Non-executable outcomes are final;
    // Direct needs no cache or queue inspection.
    let decide = if processing_trial {
        decide_processing_trial
    } else {
        decide_playback
    };
    let first = decide(&input);
    match first.status {
        PlaybackStatus::Executable if first.action == PlaybackAction::Direct => {
            return Ok(Json(NegotiatedPlaybackResponse::direct(
                negotiation_direct_url(&media),
                first,
            ))
            .into_response());
        }
        PlaybackStatus::Executable => {}
        _ => return Ok(negotiation_failure_response(first)),
    }
    let Some(planned_target) = first.target.clone() else {
        tracing::warn!(
            media_id = media.id,
            "executable processing decision carried no target"
        );
        return Ok(negotiation_blocked_response(
            first,
            "the playback decision carried no processing target".to_string(),
        ));
    };

    // Real cache/queue facts for exactly this target. The variant key is
    // media-independent (`negotiated_variant_key`); the job dedupe key keeps
    // the media source fingerprint, like the legacy transcode path.
    let audio_stream = planned_target.audio_stream;
    let variant_key = localreel_media::negotiated_variant_key(&planned_target, audio_stream);
    let prepared = match state
        .media
        .find_variant(media.id, "transcode", &variant_key)?
    {
        Some(variant)
            if state
                .config
                .media
                .transcode_dir
                .join(&variant.path)
                .is_file() =>
        {
            Some(variant)
        }
        _ => None,
    };
    let dedupe_key = playback_job_key("transcode", &media, &variant_key);
    let pending = state
        .jobs
        .latest_for_dedupe("transcode", &dedupe_key)?
        .filter(|job| matches!(job.status.as_str(), "queued" | "running"));
    input.environment.prepared_variant = prepared.is_some();
    input.environment.pending_job_for_target = pending.is_some();

    // Pass 2: the same decision with the real environment, so
    // `requires_new_job` and the reuse reasons match what this request does.
    let decision = decide(&input);
    match decision.status {
        PlaybackStatus::Executable if decision.action == PlaybackAction::Direct => {
            return Ok(Json(NegotiatedPlaybackResponse::direct(
                negotiation_direct_url(&media),
                decision,
            ))
            .into_response());
        }
        PlaybackStatus::Executable => {}
        _ => return Ok(negotiation_failure_response(decision)),
    }
    let Some(target) = decision.target.clone() else {
        tracing::warn!(
            media_id = media.id,
            "executable processing decision carried no target"
        );
        return Ok(negotiation_blocked_response(
            decision,
            "the playback decision carried no processing target".to_string(),
        ));
    };
    debug_assert_eq!(
        target, planned_target,
        "the decision target must not depend on the environment flags"
    );
    // T08: validate the target against the confirmed backend matrix before any
    // queueing. A target the adapter cannot execute must not become a job that
    // fails later; report it as blocked instead.
    let selected_backends = state.processing.backends_view(&state.media_backends);
    if let Err(rejection) = selected_backends.check_target(&target) {
        tracing::warn!(
            media_id = media.id,
            code = rejection.code,
            "negotiated playback target rejected: {}",
            rejection.message
        );
        return Ok((
            StatusCode::OK,
            Json(NegotiatedPlaybackResponse::failed(
                "playback_blocked",
                format!(
                    "the processing backend cannot execute this plan: {}",
                    rejection.message
                ),
                rejected_target_decision(decision, rejection.code),
            )),
        )
            .into_response());
    }

    // Reuse ready work or an in-flight job without dispatching anything new.
    if !decision.requires_new_job {
        if let Some(variant) = prepared {
            if let Err(error) = state.media.touch_variant(media.id, &variant_key) {
                tracing::warn!(
                    media_id = media.id,
                    "failed to touch transcode variant: {error}"
                );
            }
            return Ok(Json(NegotiatedPlaybackResponse::ready(
                format!("/transcodes/{}", variant.path),
                decision,
            ))
            .into_response());
        }
        if let Some(job) = pending {
            state.transcodes.attach_job(media.id, "transcode", &job.id);
            return Ok(Json(NegotiatedPlaybackResponse::preparing(
                job.id,
                "transcode started",
                decision,
            ))
            .into_response());
        }
    }

    // A remembered failure is reported instead of queueing the same work on
    // every poll; `?retry=true` is the caller saying "run it anyway" (same as
    // the legacy path).
    if !retry {
        if let Some(reason) = failed_attempt(&state, "transcode", &dedupe_key, &media)? {
            return Ok(Json(NegotiatedPlaybackResponse::failed(
                "prepare_failed",
                reason,
                blocked_decision(decision),
            ))
            .into_response());
        }
    }
    // Starting an encode on a machine that is out of memory only makes it
    // slower: keep the legacy 503 busy answer.
    if localreel_media::memory_pressure() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "not enough free memory to start a transcode right now",
        ));
    }
    let payload = negotiation_job_payload(&media, &decision, &target)?;
    let job_id = state
        .jobs
        .enqueue("transcode", &payload, Some(&dedupe_key), 2)?;
    state.transcodes.attach_job(media.id, "transcode", &job_id);
    Ok((
        StatusCode::ACCEPTED,
        Json(NegotiatedPlaybackResponse::preparing(
            job_id,
            "transcode started",
            decision,
        )),
    )
        .into_response())
}

async fn prepare_playback(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(query): Query<PlaybackQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    // A negotiation request is opt-in: only a non-empty JSON body turns it on.
    // Old clients (Web/Android) send no body and stay on the legacy path.
    let negotiation = parse_negotiation_body(&body)?;
    let media = state
        .media
        .get_media(id)?
        .ok_or_else(|| ApiError::not_found(format!("media {id} not found")))?;
    // Any playback request keeps this media's session alive; the reaper cancels
    // work nobody has asked about for `idle_session_secs`.
    state.transcodes.touch(media.id);
    let media = settled_media(&state, media).await?;
    if media.missing_at.is_some() {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(PlaybackResponse {
                mode: "failed",
                code: Some("media_missing"),
                url: None,
                job_id: None,
                message: Some("media file is missing".into()),
            }),
        )
            .into_response());
    }

    if query.format.as_deref() == Some("hls") {
        return prepare_hls_playback(state, &media, query.retry == Some(true));
    }

    // Resolve the requested audio track before deciding how to play: choosing a
    // non-default track rules out direct play, because the <video> element
    // cannot switch embedded tracks.
    let audio_track = match query.audio {
        Some(track_id) => {
            let track = state.media.get_track(media.id, track_id)?.ok_or_else(|| {
                ApiError::not_found(format!("track {track_id} of media {id} not found"))
            })?;
            if track.kind != "audio" {
                return Err(ApiError::bad_request("only audio tracks can be selected"));
            }
            Some(track)
        }
        None => None,
    };
    let switching_audio = audio_track.as_ref().is_some_and(|track| !track.is_default);
    let audio_stream = audio_track
        .as_ref()
        .and_then(|track| track.stream_index)
        .and_then(|index| usize::try_from(index).ok());

    if let Some(request) = negotiation {
        return prepare_negotiated_playback(
            state,
            media,
            query.retry == Some(true),
            audio_track,
            request,
            headers
                .get("x-localreel-processing-trial")
                .is_some_and(|v| v == "1"),
        )
        .await;
    }

    if is_hls(&media) && !switching_audio {
        return Ok(Json(PlaybackResponse {
            mode: "direct",
            code: None,
            url: Some(media.uri),
            job_id: None,
            message: None,
        })
        .into_response());
    }

    if direct_play_supported(&media) && !switching_audio {
        return Ok(Json(PlaybackResponse {
            mode: "direct",
            code: None,
            url: Some(format!("/api/v1/media/{}/stream", media.id)),
            job_id: None,
            message: None,
        })
        .into_response());
    }

    let preset_name = preferred_preset(&media);
    let variant_key = localreel_media::transcode_variant_key(preset_name, audio_stream);

    if let Some(variant) = state
        .media
        .find_variant(media.id, "transcode", &variant_key)?
    {
        let path = state.config.media.transcode_dir.join(&variant.path);
        if path.is_file() {
            if let Err(error) = state.media.touch_variant(media.id, &variant_key) {
                tracing::warn!(
                    media_id = media.id,
                    "failed to touch transcode variant: {error}"
                );
            }
            return Ok(Json(PlaybackResponse {
                mode: "ready",
                code: None,
                url: Some(format!("/transcodes/{}", variant.path)),
                job_id: None,
                message: None,
            })
            .into_response());
        }
    }

    let payload = serde_json::json!({
        "media_id": media.id,
        "preset": preset_name,
        "audio_stream": audio_stream,
    })
    .to_string();
    let transcode_key = playback_job_key("transcode", &media, &variant_key);
    if query.retry != Some(true) {
        if let Some(reason) = failed_attempt(&state, "transcode", &transcode_key, &media)? {
            return Ok(Json(PlaybackResponse {
                mode: "failed",
                code: Some("prepare_failed"),
                url: None,
                job_id: None,
                message: Some(reason),
            })
            .into_response());
        }
    }
    // Starting an encode on a machine that is out of memory only makes it
    // slower: say so instead of piling another ffmpeg onto the box.
    if localreel_media::memory_pressure() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "not enough free memory to start a transcode right now",
        ));
    }
    // Legacy no-body clients do not go through negotiate/authorize. They still
    // must not dispatch a new transcode when the selected processing provider
    // cannot perform the preset: refuse with the provider's machine-readable
    // reason instead of creating a doomed job that can never become ready.
    let operation = localreel_media::playback::preset_by_name(preset_name)
        .map(
            |preset| match (preset.video_codec.as_str(), preset.audio_codec.as_str()) {
                ("copy", "copy") => ProcessingOperation::Remux,
                ("copy", _) => ProcessingOperation::AudioTranscode,
                _ => ProcessingOperation::VideoTranscode,
            },
        )
        .unwrap_or(ProcessingOperation::VideoTranscode);
    if let Err(error) = state.processing.legacy_dispatch_allowed(operation) {
        return Ok(Json(PlaybackResponse {
            mode: "failed",
            code: Some(error.code),
            url: None,
            job_id: None,
            message: Some(error.message),
        })
        .into_response());
    }
    let job_id = state
        .jobs
        .enqueue("transcode", &payload, Some(&transcode_key), 2)?;
    state.transcodes.attach_job(media.id, "transcode", &job_id);
    Ok((
        StatusCode::ACCEPTED,
        Json(PlaybackResponse {
            mode: "preparing",
            code: None,
            url: None,
            job_id: Some(job_id),
            message: Some("transcode started".into()),
        }),
    )
        .into_response())
}

fn prepare_hls_playback(
    state: Arc<AppState>,
    media: &localreel_media::Media,
    retry: bool,
) -> Result<Response, ApiError> {
    if let Some(variant) = state.media.find_variant(media.id, "hls", "default")? {
        let path = state.config.media.hls_dir.join(&variant.path);
        if path.is_file() {
            state.media.touch_hls_variant(media.id)?;
            return Ok(Json(PlaybackResponse {
                mode: "ready",
                code: None,
                url: Some(format!("/hls/{}", variant.path)),
                job_id: None,
                message: None,
            })
            .into_response());
        }
    }

    let hls_key = playback_job_key("hls", media, "default");
    if !retry {
        if let Some(reason) = failed_attempt(&state, "hls_package", &hls_key, media)? {
            return Ok(Json(PlaybackResponse {
                mode: "failed",
                code: Some("prepare_failed"),
                url: None,
                job_id: None,
                message: Some(reason),
            })
            .into_response());
        }
    }
    let payload = serde_json::json!({ "media_id": media.id }).to_string();
    if localreel_media::memory_pressure() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "not enough free memory to package this stream right now",
        ));
    }
    // `?format=hls` is the legacy path (negotiation bodies are handled after
    // this branch); do not dispatch a package job when the selected provider
    // cannot package HLS.
    if let Err(error) = state
        .processing
        .legacy_dispatch_allowed(ProcessingOperation::HlsPackage)
    {
        return Ok(Json(PlaybackResponse {
            mode: "failed",
            code: Some(error.code),
            url: None,
            job_id: None,
            message: Some(error.message),
        })
        .into_response());
    }
    let job_id = state
        .jobs
        .enqueue("hls_package", &payload, Some(&hls_key), 2)?;
    state
        .transcodes
        .attach_job(media.id, "hls_package", &job_id);
    Ok((
        StatusCode::ACCEPTED,
        Json(PlaybackResponse {
            mode: "preparing",
            code: None,
            url: None,
            job_id: Some(job_id),
            message: Some("hls packaging started".into()),
        }),
    )
        .into_response())
}

async fn serve_hls(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
) -> Result<Response, ApiError> {
    use std::path::{Component, Path as FsPath};

    // Only plain relative components; no `..`, no drive prefixes, no roots.
    let relative = FsPath::new(&path);
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ApiError::not_found("hls file not found"));
    }
    let file = state.config.media.hls_dir.join(relative);
    // Segments are served while the player plays; keep the session alive so the
    // reaper does not cancel a package someone is actively watching.
    if let Some(uid) = path.split('/').next() {
        if let Ok(Some(media)) = state.media.get_media_by_uid(uid) {
            state.transcodes.touch(media.id);
            state.media.touch_hls_variant(media.id)?;
        }
    }
    let bytes = tokio::fs::read(&file)
        .await
        .map_err(|_| ApiError::not_found("hls file not found"))?;
    let mime = match file.extension().and_then(|extension| extension.to_str()) {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some("ts") => "video/mp2t",
        _ => "application/octet-stream",
    };
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        bytes,
    )
        .into_response())
}

async fn stream_media(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    serve_media(state, id, headers, false).await
}

async fn head_media(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    serve_media(state, id, headers, true).await
}

struct ResolvedMedia {
    uri: MediaUri,
    storage: Arc<dyn Storage>,
    size: u64,
    modified: i64,
    etag: String,
    mime: String,
}

async fn resolve_media(state: &AppState, id: i64) -> Result<ResolvedMedia, ApiError> {
    let media = state
        .media
        .get_media(id)?
        .ok_or_else(|| ApiError::not_found(format!("media {id} not found")))?;
    let uri = MediaUri::parse(&media.uri)?;
    let source = state
        .media
        .get_source(media.source_id)?
        .ok_or_else(|| ApiError::not_found("media source is missing"))?;
    let storage: Arc<dyn Storage> = state.media.storage_for(&source).map_err(|error| {
        ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            format!("no storage provider for this source: {error}"),
        )
    })?;
    let stat_storage = storage.clone();
    let stat_uri = uri.clone();
    let stat = tokio::task::spawn_blocking(move || stat_storage.stat(&stat_uri))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(|error| match error {
            localreel_kernel::error::KernelError::NotFound(_) => {
                ApiError::not_found("media file is missing")
            }
            _ => ApiError::internal(format!("failed to stat media: {error}")),
        })?;
    if stat.is_dir {
        return Err(ApiError::bad_request("media path is not a file"));
    }
    let modified = stat.modified.unwrap_or(0);
    let etag = format!("W/\"{:x}-{:x}\"", stat.size, modified);
    // The stored file name works for local paths and remote URIs alike.
    let mime = mime_guess::from_path(&media.filename)
        .first_or_octet_stream()
        .to_string();
    Ok(ResolvedMedia {
        uri,
        storage,
        size: stat.size,
        modified,
        etag,
        mime,
    })
}

pub(crate) async fn serve_media(
    state: Arc<AppState>,
    id: i64,
    headers: HeaderMap,
    head_only: bool,
) -> Result<Response, ApiError> {
    let permit = state
        .stream_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "too many active media streams",
            )
        })?;
    let media = resolve_media(&state, id).await?;

    // Streaming is the strongest "still watching" signal there is.
    state.transcodes.touch(id);

    let last_modified = http_date(media.modified);
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    let if_modified_since = headers
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|value| value.to_str().ok());
    let not_modified = match (if_none_match, if_modified_since) {
        (Some(value), _) => if_none_match_matches(value, &media.etag),
        (None, Some(value)) => if_modified_since_not_modified(value, media.modified),
        (None, None) => false,
    };
    if not_modified {
        let mut builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &media.etag);
        if let Some(date) = &last_modified {
            builder = builder.header(header::LAST_MODIFIED, date);
        }
        return builder
            .body(Body::empty())
            .map_err(|error| ApiError::internal(error.to_string()));
    }

    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let if_range = headers
        .get(header::IF_RANGE)
        .and_then(|value| value.to_str().ok());
    let honor_range = range_header.is_some()
        && if_range.is_none_or(|value| if_range_matches(value, &media.etag, media.modified));
    let range = if honor_range {
        range_header.and_then(|value| parse_range(value, media.size))
    } else {
        None
    };
    if honor_range && range.is_none() {
        let mut builder = Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", media.size))
            .header(header::ETAG, &media.etag)
            .header(header::ACCEPT_RANGES, "bytes");
        if let Some(date) = &last_modified {
            builder = builder.header(header::LAST_MODIFIED, date);
        }
        return builder
            .body(Body::empty())
            .map_err(|error| ApiError::internal(error.to_string()));
    }

    if media.size == 0 {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, &media.mime)
            .header(header::CONTENT_LENGTH, "0")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &media.etag);
        if let Some(date) = &last_modified {
            builder = builder.header(header::LAST_MODIFIED, date);
        }
        return builder
            .body(Body::empty())
            .map_err(|error| ApiError::internal(error.to_string()));
    }

    let (start, end, status) = match range {
        Some((start, end)) => (start, end, StatusCode::PARTIAL_CONTENT),
        None => (0, media.size - 1, StatusCode::OK),
    };
    let length = end - start + 1;

    let body = if head_only {
        Body::empty()
    } else {
        let storage = media.storage.clone();
        let uri = media.uri.clone();
        let mut reader =
            tokio::task::spawn_blocking(move || storage.open_range(&uri, start, length))
                .await
                .map_err(|error| ApiError::internal(format!("reader task failed: {error}")))?
                .map_err(|error| match error {
                    localreel_kernel::error::KernelError::NotFound(_) => {
                        ApiError::not_found("media file is missing")
                    }
                    _ => ApiError::internal(format!("failed to open media: {error}")),
                })?;
        let (sender, receiver) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                match Read::read(&mut *reader, &mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender
                            .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..read])))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.blocking_send(Err(error));
                        break;
                    }
                }
            }
        });
        let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        });
        Body::from_stream(stream)
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, &media.mime)
        .header(header::CONTENT_LENGTH, length.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &media.etag)
        .header(header::CACHE_CONTROL, "private, max-age=3600");
    if let Some(date) = &last_modified {
        builder = builder.header(header::LAST_MODIFIED, date);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{}", media.size),
        );
    }
    builder
        .body(body)
        .map_err(|error| ApiError::internal(error.to_string()))
}

fn if_none_match_matches(value: &str, etag: &str) -> bool {
    let target = etag.trim_start_matches("W/");
    value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate.trim_start_matches("W/") == target
    })
}

fn http_date(seconds: i64) -> Option<String> {
    if seconds <= 0 {
        return None;
    }
    let time = UNIX_EPOCH + Duration::from_secs(seconds as u64);
    Some(httpdate::fmt_http_date(time))
}

fn parse_http_date_secs(value: &str) -> Option<i64> {
    httpdate::parse_http_date(value.trim())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

fn if_modified_since_not_modified(value: &str, modified: i64) -> bool {
    modified > 0 && parse_http_date_secs(value).is_some_and(|date| modified <= date)
}

/// `If-Range` accepts either an entity tag or an HTTP date. A matching weak tag
/// is treated like a matching strong tag: the host only emits weak tags, and a
/// strict reading would make resumption impossible.
fn if_range_matches(value: &str, etag: &str, modified: i64) -> bool {
    let value = value.trim();
    if value.starts_with("W/") || value.starts_with('"') {
        return value == etag;
    }
    parse_http_date_secs(value).is_some_and(|date| modified > 0 && modified <= date)
}

fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let bytes = value.strip_prefix("bytes=")?;
    if bytes.contains(',') {
        return None;
    }
    let (start, end) = bytes.split_once('-')?;
    if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let length = suffix.min(size).min(MAX_RANGE_CHUNK);
        return Some((size - length, size - 1));
    }

    let start: u64 = start.parse().ok()?;
    if start >= size {
        return None;
    }
    let requested_end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().ok()?.min(size - 1)
    };
    if start > requested_end {
        return None;
    }
    let end = requested_end.min(start.saturating_add(MAX_RANGE_CHUNK - 1));
    Some((start, end))
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>LocalReel</title>
  <style>
    :root { color-scheme: light; }
    body { margin: 0; min-height: 100vh; display: grid; place-items: center;
           background: #f3f0e8; color: #1f1d18;
           font: 16px/1.5 "Segoe UI", system-ui, sans-serif; }
    main { max-width: 34rem; padding: 2rem; }
    h1 { font-family: Georgia, "Times New Roman", serif; font-size: 2.5rem; margin: 0 0 .5rem; }
    p { color: #686159; }
    code { background: #e9e4d9; padding: .15rem .35rem; border-radius: .35rem; }
    a { color: #9d4f32; }
  </style>
</head>
<body>
  <main>
    <h1>LocalReel</h1>
    <p>Local-first media server. The API is at <code>/api/v1</code>.</p>
    <p><a href="/api/v1/health">Health</a> 路 <a href="/api/v1/sources">Sources</a> 路 <a href="/api/v1/media">Media</a></p>
    <p>The product UI is built separately in <code>localreel-web</code> and mounted here in a later phase.</p>
  </main>
</body>
</html>
"#;

/// The library by folder, with the size of each and of the whole.
///
/// `series_key` was a guess at how a library was organised, and it powered a
/// "short drama" tab that was wrong whenever the guess was. Folders are the
/// structure the person actually made, so this is the one to navigate by.
async fn library_folders(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (folders, clips, seconds) = state.media.library_folders(current.user.id)?;
    let folders: Vec<serde_json::Value> = folders
        .into_iter()
        .map(|folder| {
            serde_json::json!({
                "path": folder.path,
                "count": folder.count,
                "duration": folder.duration,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "folders": folders,
        "total": { "clips": clips, "duration": seconds },
    })))
}
#[derive(Debug, Deserialize)]
struct PairRequest {
    code: String,
    #[serde(default)]
    name: Option<String>,
}

/// Exchange a pairing code for a device token.
///
/// This is `device_login` without the password: the code proves the caller can
/// see the console, which is what the password proved, and it stops being true
/// 120 seconds later.
async fn pair_device(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<PairRequest>,
) -> Result<Json<crate::auth::DeviceLoginResponse>, ApiError> {
    state.login_limiter.check(peer.ip())?;
    let Some((user_id, _username)) = state.pairings.redeem(&body.code, now_secs()) else {
        // Guessing is a failure like any other, so it costs a login attempt.
        state.login_limiter.record_failure(peer.ip());
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "that pairing code is not valid",
        )
        .with_message_key("api.error.pairing_invalid"));
    };
    let user = state
        .accounts
        .get_user(user_id)?
        .ok_or_else(|| ApiError::not_found("account"))?;
    state.login_limiter.clear(peer.ip());
    let device = state.accounts.create_device(
        user.id,
        body.name.as_deref().unwrap_or("LocalReel app"),
        crate::auth::agent(&headers),
    )?;
    Ok(Json(crate::auth::DeviceLoginResponse {
        token: device.token,
        device_id: device.id,
        expires_at: device.expires_at,
        user,
    }))
}

#[derive(Debug, Deserialize)]
struct CreatePairingRequest {
    /// Whose device this will be. Omitted means the administrator asking.
    #[serde(default)]
    user_id: Option<i64>,
}

/// Mint a pairing code and the QR payload that carries it.
///
/// The QR names the address the server is actually reachable on, not the one in
/// the browser's address bar: a phone on the LAN cannot use `127.0.0.1`, and
/// asking a person to work that out is how this flow failed before.
async fn create_pairing(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<CreatePairingRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let target = state
        .accounts
        .get_user(body.user_id.unwrap_or(current.user.id))?
        .ok_or_else(|| ApiError::not_found("account"))?;
    let endpoint = lan_address(&state.config).ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "pairing_unavailable",
            "No LAN address is available. Check network access and restart LocalReel.",
        )
    })?;
    let address = format!("http://{endpoint}");
    let minted = state.pairings.mint(target.id, &target.username, now_secs());
    let url = format!(
        "localreel://pair?u={}&c={}",
        percent_encode(&address),
        percent_encode(&minted.code.replace('-', ""))
    );
    let qr_svg = qrcode::QrCode::new(url.as_bytes())
        .map_err(|error| ApiError::internal(format!("could not draw the pairing code: {error}")))?
        .render::<qrcode::render::svg::Color>()
        .quiet_zone(true)
        .min_dimensions(220, 220)
        .build();
    Ok(Json(serde_json::json!({
        "code": minted.code,
        "expires_at": minted.expires_at,
        "url": url,
        "address": address,
        "user": { "id": target.id, "username": target.username },
        "qr_svg": qr_svg,
    })))
}

/// Enough percent-encoding for a `localreel://` query value.
fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderValue, Request};
    use localreel_kernel::config::Config;
    use localreel_kernel::db::Database;
    use localreel_kernel::events::EventBus;
    use localreel_kernel::jobs::JobQueue;
    use localreel_kernel::migrations;
    use localreel_media::MediaService;
    use tower::ServiceExt;

    #[tokio::test]
    async fn sse_redacts_diagnostics_and_stops_on_drain() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let response = events(State(state.clone())).await.into_response();
        let mut stream = response.into_body().into_data_stream();
        state
            .events
            .publish(localreel_kernel::events::Event::JobFailed {
                job_id: "1".into(),
                kind: "probe".into(),
                error: "secret-path stderr".into(),
            });
        let chunk = futures_util::StreamExt::next(&mut stream)
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        assert!(!text.contains("secret-path"));
        assert!(text.contains("job failed"));
        state.draining.send_replace(true);
        assert!(tokio::time::timeout(
            Duration::from_secs(1),
            futures_util::StreamExt::next(&mut stream)
        )
        .await
        .unwrap()
        .is_none());
    }

    #[tokio::test]
    async fn invalid_share_ttls_are_bad_requests() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        for hours in [0, -1, 8761, i64::MAX] {
            let response = app
                .clone()
                .oneshot(request_json(
                    "POST",
                    "/api/v1/media/1/share",
                    &session,
                    &csrf,
                    serde_json::json!({"ttl_hours": hours}).to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn cancelled_restore_upload_cleans_only_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _) = signed_in(dir.path());
        let current = state.accounts.session(&session).unwrap().unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
        let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(receiver));
        let task = tokio::spawn(upload_restore_file(
            State(state.clone()),
            Extension(current),
            body,
        ));
        sender
            .send(Ok(Bytes::from(vec![b'x'; 1024 * 1024])))
            .await
            .unwrap();
        let uploads = dir.path().join("backup-uploads");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(entries) = std::fs::read_dir(&uploads) {
                    if entries
                        .filter_map(Result::ok)
                        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                        && sender.capacity() == 1
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let unrelated = uploads.join("unrelated.json");
        std::fs::write(&unrelated, b"keep").unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if std::fs::read_dir(&uploads).unwrap().count() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(unrelated).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn password_mutations_share_budget_and_keep_async_audit_scope() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let permit = state
            .auth_slots
            .clone()
            .acquire_many_owned(4)
            .await
            .unwrap();
        let response = auth::setup(
            State(state.clone()),
            HeaderMap::new(),
            Json(auth::Credentials {
                username: "owner".into(),
                password: "correct horse".into(),
            }),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(state.accounts.setup_required().unwrap());
        drop(permit);
        let (session, _) = sign_in(&state);
        let current = state.accounts.session(&session).unwrap().unwrap();
        let permit = state
            .auth_slots
            .clone()
            .acquire_many_owned(4)
            .await
            .unwrap();
        let response = auth::create_user(
            State(state.clone()),
            Extension(current.clone()),
            Json(auth::CreateUserRequest {
                username: "guest".into(),
                password: "guest password".into(),
                role: None,
            }),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let response = auth::update_user(
            State(state.clone()),
            Path(current.user.id),
            Extension(current.clone()),
            Json(auth::UpdateUserRequest {
                role: None,
                enabled: None,
                password: Some("changed password".into()),
            }),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(state.accounts.list_users().unwrap().len(), 1);
        assert!(state
            .accounts
            .authenticate("owner", "correct horse")
            .unwrap()
            .is_some());
        drop(permit);
        let (result, count) = localreel_media::audit::with_audit_scope(auth::create_user(
            State(state.clone()),
            Extension(current.clone()),
            Json(auth::CreateUserRequest {
                username: "guest".into(),
                password: "guest password".into(),
                role: None,
            }),
        ))
        .await;
        let (_, Json(guest)) = result.unwrap();
        assert_eq!(count, 1);
        let (result, count) = localreel_media::audit::with_audit_scope(auth::update_user(
            State(state.clone()),
            Path(guest.id),
            Extension(current),
            Json(auth::UpdateUserRequest {
                role: None,
                enabled: None,
                password: Some("changed password".into()),
            }),
        ))
        .await;
        let _ = result.unwrap();
        assert_eq!(count, 1);
        assert!(state
            .accounts
            .authenticate("guest", "changed password")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn duplicate_restore_upload_is_removed_and_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state.clone());
        for expected in [StatusCode::ACCEPTED, StatusCode::CONFLICT] {
            let response = app
                .clone()
                .oneshot(request_json(
                    "POST",
                    "/api/v1/backup/restore/upload",
                    &session,
                    &csrf,
                    "{}".into(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        assert_eq!(
            std::fs::read_dir(dir.path().join("backup-uploads"))
                .unwrap()
                .count(),
            1
        );
    }

    fn state(dir: &std::path::Path) -> Arc<AppState> {
        state_with_config(dir, None, Vec::new())
    }

    /// The same state with sign-in switched off, which is the shipped default.
    fn state_without_sign_in(dir: &std::path::Path) -> Arc<AppState> {
        state_with_auth(dir, None, Vec::new(), false)
    }

    fn state_with_config(
        dir: &std::path::Path,
        config_source: Option<std::path::PathBuf>,
        publishers: Vec<localreel_kernel::config::PluginPublisherConfig>,
    ) -> Arc<AppState> {
        state_with_auth(dir, config_source, publishers, true)
    }

    fn state_with_auth(
        dir: &std::path::Path,
        config_source: Option<std::path::PathBuf>,
        publishers: Vec<localreel_kernel::config::PluginPublisherConfig>,
        require_sign_in: bool,
    ) -> Arc<AppState> {
        let db = Database::open(dir.join("api.db").to_str().unwrap(), 1).unwrap();
        migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
        migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
        migrations::apply(&db, "plugin", localreel_plugin::audit::migrations()).unwrap();
        let events = EventBus::new(16);
        let jobs = JobQueue::new(db.clone(), events.clone());
        // Keep every derived directory inside the temp dir: a test must never
        // touch the operator's real cache.
        let mut config = Config::default();
        config.set_data_dir(dir.to_path_buf());
        // The default is "no sign-in", which is the right default for a library
        // on one person's machine. The request-level tests below are about the
        // session machinery, so the fixture opts in the way an operator would.
        config.auth.require_sign_in = require_sign_in;
        config.publishers = publishers;
        let media = MediaService::new(db.clone());
        let accounts = localreel_media::AccountService::new(db.clone());
        let transcodes = Arc::new(localreel_media::TranscodeGate::new(
            2,
            std::time::Duration::from_secs(900),
        ));
        let plugins = Arc::new(localreel_plugin::PluginHost::with_options(
            db.clone(),
            dir.join("plugins"),
            std::time::Duration::from_secs(5),
        ));
        AppState::new(crate::state::AppStateParts {
            config,
            db,
            events,
            jobs,
            media,
            accounts,
            transcodes,
            plugins,
            config_source,
            metadata_provider: None,
            ffmpeg_capability: localreel_kernel::media_ops::FfmpegCapability::Missing,
            hwaccel: localreel_kernel::media_ops::HwAccel::None,
            media_backends: localreel_media::backends::MediaBackends::from_ffmpeg_capability(
                localreel_kernel::media_ops::FfmpegCapability::Missing,
            ),
            processing: None,
        })
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header("host", "127.0.0.1:3001")
            .body(Body::empty())
            .unwrap()
    }

    /// A state with a configured owner and one live session.
    fn signed_in(dir: &std::path::Path) -> (Arc<AppState>, String, String) {
        let state = state(dir);
        let (session, csrf) = sign_in(&state);
        (state, session, csrf)
    }

    fn sign_in(state: &Arc<AppState>) -> (String, String) {
        let owner = state
            .accounts
            .setup_owner("owner", "correct horse")
            .unwrap();
        let session = state.accounts.create_session(owner.id).unwrap();
        (session.id, session.csrf)
    }

    fn request_as(uri: &str, session: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header("host", "127.0.0.1:3001")
            .header("cookie", format!("localreel_session={session}"))
            .body(Body::empty())
            .unwrap()
    }

    fn request_json(
        method: &str,
        uri: &str,
        session: &str,
        csrf: &str,
        body: String,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:3001")
            .header("cookie", format!("localreel_session={session}"))
            .header("x-localreel-csrf", csrf)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn security_headers_are_set() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let response = app.oneshot(request("/api/v1/health")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");
        let policy = headers
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(policy.contains("default-src 'self'"));
        // Only documents announce a nonce; a JSON response keeps the policy
        // narrow enough that no style can be created at all.
        assert!(!policy.contains("nonce-"), "{policy}");
        assert!(headers.get("permissions-policy").is_some());
    }

    /// Every document response mints its own nonce, so a nonce captured from a
    /// cached page is worthless to an injected script.
    #[tokio::test]
    async fn each_document_response_carries_a_fresh_nonce() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let first = app.clone().oneshot(request("/")).await.unwrap();
        let second = app.oneshot(request("/")).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::OK);
        for response in [&first, &second] {
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            assert!(response.headers().get("x-localreel-csp-nonce").is_none());
        }
        let first = first
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let second = second
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(first.contains("style-src 'self' 'nonce-"), "{first}");
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let response = app.oneshot(request("/api/v1/health")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("\"status\":\"ok\""));
        assert!(text.contains("\"database\":true"));
    }

    /// A direct-playable media row with a default and a second audio track.
    ///
    /// Raw SQL because the media service has no "insert media" entry point (the
    /// scanner owns that), and this test is about the HTTP contract.
    fn seed_playable(state: &AppState, dir: &std::path::Path) -> (i64, i64, i64) {
        let library = dir.join("library");
        std::fs::create_dir_all(&library).unwrap();
        let source = state.media.add_source(library.to_str().unwrap()).unwrap();
        let now = localreel_kernel::time::now_secs();
        let uri = library.join("movie.mp4").to_string_lossy().to_string();
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (uid, source_id, uri, canonical_path, filename,
                         video_codec, audio_codec, file_size, modified_at, created_at, updated_at)
                     VALUES ('playable', ?1, ?2, ?2, 'movie.mp4', 'h264', 'aac', 0, 0, ?3, ?3)",
                    (source.id, uri, now),
                )?;
                let media_id = connection.last_insert_rowid();
                let track = |index: i64, language: &str, is_default: i64| {
                    connection.execute(
                        "INSERT INTO media_tracks (media_id, kind, source, stream_index,
                             format, language, is_default, is_forced, created_at)
                         VALUES (?1, 'audio', 'embedded', ?2, 'aac', ?3, ?4, 0, ?5)",
                        (media_id, index, language, is_default, now),
                    )?;
                    Ok::<i64, localreel_kernel::error::KernelError>(connection.last_insert_rowid())
                };
                let first = track(1, "ja", 1)?;
                let second = track(2, "en", 0)?;
                Ok((media_id, first, second))
            })
            .unwrap()
    }

    /// Two episodes of one show plus a movie that must not become a show.
    fn seed_series(state: &AppState, dir: &std::path::Path) -> (i64, i64) {
        let library = dir.join("series");
        std::fs::create_dir_all(&library).unwrap();
        let source = state.media.add_source(library.to_str().unwrap()).unwrap();
        let now = localreel_kernel::time::now_secs();
        state
            .db
            .with_write(|connection| {
                let mut ids = Vec::new();
                for (uid, episode, thumbnail) in
                    [("ep1", Some(1), None), ("ep2", Some(2), Some("ep2.jpg"))]
                {
                    connection.execute(
                        "INSERT INTO media (uid, source_id, uri, canonical_path, filename,
                             duration, thumbnail_path, series_key, series_title, episode,
                             file_size, modified_at, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?3, ?4, 100.0, ?5, 'd:/library/show', 'Show', ?6,
                             0, 0, ?7, ?7)",
                        (
                            uid,
                            source.id,
                            format!("file:///{uid}.mp4"),
                            format!("{uid}.mp4"),
                            thumbnail,
                            episode,
                            now,
                        ),
                    )?;
                    ids.push(connection.last_insert_rowid());
                }
                // A movie is a row without a series_key.
                connection.execute(
                    "INSERT INTO media (uid, source_id, uri, canonical_path, filename,
                         duration, file_size, modified_at, created_at, updated_at)
                     VALUES ('movie', ?1, 'file:///movie.mp4', 'file:///movie.mp4', 'movie.mp4',
                         120.0, 0, 0, ?2, ?2)",
                    (source.id, now),
                )?;
                Ok((ids[0], ids[1]))
            })
            .unwrap()
    }

    #[tokio::test]
    async fn series_endpoints_group_the_flat_media_list() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let (first, second) = seed_series(&state, dir.path());
        // The owner watched the first episode; the second has the thumbnail.
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media_state (
                         media_id, user_id, liked, favorite, position, duration, updated_at
                     ) VALUES (?1, 1, 0, 0, 96.0, 100.0, 10)",
                    [first],
                )?;
                Ok(())
            })
            .unwrap();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/series", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(page["total"], 1, "the movie is not a show");
        let show = &page["items"][0];
        let id = localreel_media::series::series_id("d:/library/show");
        assert_eq!(show["id"], id);
        assert_eq!(show["key"], "d:/library/show");
        assert_eq!(show["title"], "Show");
        assert_eq!(show["episode_count"], 2);
        assert_eq!(show["watched_count"], 1);
        assert_eq!(show["last_media_id"], first);
        assert_eq!(show["poster_media_id"], second);
        assert_eq!(show["thumbnail_path"], "ep2.jpg");
        assert_eq!(show["last_position"], 96.0);

        let response = app
            .oneshot(request_as(&format!("/api/v1/series/{id}"), &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(detail["series"]["episode_count"], 2);
        let episodes = detail["episodes"].as_array().unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0]["episode"], 1);
        assert_eq!(episodes[0]["series_id"], id);
        assert_eq!(episodes[1]["episode"], 2);
    }

    #[tokio::test]
    async fn an_unknown_series_is_a_json_404() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(request_as("/api/v1/series/0000000000000000", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "not_found");
        assert_eq!(
            error["error"]["message"],
            "series 0000000000000000 not found"
        );
    }

    #[tokio::test]
    async fn spa_fallback_serves_html_routes_and_json_404s_for_api_paths() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));

        let mut html_request = request("/library/42");
        html_request
            .headers_mut()
            .insert(header::ACCEPT, HeaderValue::from_static("text/html"));
        let response = app.clone().oneshot(html_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let policy = response
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(policy.contains("style-src 'self' 'nonce-"), "{policy}");
        assert!(response.headers().get("x-localreel-csp-nonce").is_none());
        assert!(response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/html"));

        let response = app.clone().oneshot(request("/api/v1/nope")).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "not_found");
        assert_eq!(error["error"]["message"], "no such endpoint");

        let response = app.oneshot(request("/library/42")).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"not found");
    }

    #[tokio::test]
    async fn tracks_list_the_audio_menu() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        let app = router(state);

        let response = app
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/tracks"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let tracks: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(tracks.as_array().unwrap().len(), 2);
        assert_eq!(tracks[0]["language"], "ja");
        assert_eq!(tracks[0]["is_default"], true);
        assert_eq!(tracks[0]["kind"], "audio");
        assert_eq!(tracks[1]["stream_index"], 2);
        assert_eq!(tracks[1]["is_default"], false);
    }

    #[tokio::test]
    async fn tracks_need_a_session_and_an_existing_media() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);

        // No session: the tracker is behind the ordinary sign-in wall.
        let response = app
            .clone()
            .oneshot(request("/api/v1/media/1/tracks"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(request_as("/api/v1/media/999/tracks", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn choosing_the_default_track_keeps_direct_play() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let (media_id, default_track, _other) = seed_playable(&state, dir.path());
        let app = router(state);

        let response = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback?audio={default_track}"),
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let playback: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(playback["mode"], "direct");
    }

    #[tokio::test]
    async fn choosing_another_track_forces_a_transcode() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let (media_id, _default_track, other) = seed_playable(&state, dir.path());
        let jobs = state.jobs.clone();
        let app = router(state);

        let response = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback?audio={other}"),
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        // A browser cannot switch embedded audio tracks, so the answer is a job.
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let playback: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(playback["mode"], "preparing");

        let jobs = jobs.list_recent(10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, "transcode");
        let payload: serde_json::Value = serde_json::from_str(&jobs[0].payload).unwrap();
        assert_eq!(payload["audio_stream"], 2);
        // The audio choice is part of the cache key, so languages do not collide.
        assert!(jobs[0]
            .dedupe_key
            .as_deref()
            .is_some_and(|key| key.ends_with("_a2")));
    }

    #[tokio::test]
    async fn an_unknown_track_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        let app = router(state);

        let response = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback?audio=999"),
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn preview_vtt_describes_the_sprite_sheet() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let library = dir.path().join("library");
        std::fs::create_dir_all(&library).unwrap();
        let source = state.media.add_source(library.to_str().unwrap()).unwrap();
        let now = localreel_kernel::time::now_secs();
        let media_id = state
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (uid, source_id, uri, canonical_path, filename,
                         duration, width, height, file_size, modified_at, created_at, updated_at)
                     VALUES ('previewme', ?1, ?2, ?2, 'long.mp4', 600.0, 1920, 1080, 0, 0, ?3, ?3)",
                    (
                        source.id,
                        library.join("long.mp4").to_string_lossy().to_string(),
                        now,
                    ),
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap();

        // No sprite yet: the client must get a 404, not an empty document.
        let app = router(state.clone());
        let response = app
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/preview.vtt"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let filename = "previewme.jpg";
        std::fs::create_dir_all(&state.config.media.preview_dir).unwrap();
        std::fs::write(state.config.media.preview_dir.join(filename), b"jpeg").unwrap();
        state
            .media
            .record_variant(media_id, "sprite", "default", filename, 4)
            .unwrap();
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "UPDATE media SET thumbnail_path = 'previewme.jpg' WHERE id = ?1",
                    [media_id],
                )?;
                Ok(())
            })
            .unwrap();

        let app = router(state);
        let response = app
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/preview.vtt"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/vtt"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.starts_with("WEBVTT\n\n"));
        assert!(text.contains("/previews/previewme.jpg#xywh=0,0,160,90"));
        // Ten minutes at six seconds per tile: one hundred cues.
        assert_eq!(text.matches("-->").count(), 100);
    }

    #[derive(Debug)]
    struct PreviewOnlyProvider;

    impl localreel_media_processing::MediaProcessingProvider for PreviewOnlyProvider {
        fn provider(&self) -> &'static str {
            "media.processing.test-preview"
        }

        fn capabilities(&self) -> localreel_media_processing::ProcessingCapabilities {
            localreel_media_processing::ProcessingCapabilities {
                preview: localreel_media_processing::OperationState::Available,
                ..localreel_media_processing::ProcessingCapabilities::all_missing()
            }
        }
    }

    impl localreel_media::MediaExecutionProvider for PreviewOnlyProvider {}

    fn preview_upgrade_fixture(
        dir: &std::path::Path,
        with_provider: bool,
    ) -> (Arc<AppState>, String, i64, std::path::PathBuf) {
        let (state, session, _) = signed_in(dir);
        localreel_kernel::migrations::apply(
            &state.db,
            "media.processing",
            localreel_media_processing::migration_list(),
        )
        .unwrap();
        if with_provider {
            state
                .processing
                .replace(Some(Arc::new(PreviewOnlyProvider)));
        }
        let library = dir.join("library");
        std::fs::create_dir_all(&library).unwrap();
        let source = state.media.add_source(library.to_str().unwrap()).unwrap();
        let now = localreel_kernel::time::now_secs();
        let media_id = state
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (uid, source_id, uri, canonical_path, filename,
                         duration, width, height, file_size, modified_at, created_at, updated_at)
                     VALUES ('upgrade-preview', ?1, ?2, ?3, 'long.mp4', 600.0, 1920, 1080, 10, 20, ?4, ?4)",
                    (
                        source.id,
                        localreel_kernel::storage::MediaUri::Local(library.join("long.mp4")).to_uri(),
                        library.join("long.mp4").to_string_lossy().to_string(),
                        now,
                    ),
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap();
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
                     VALUES (?1, 'sprite', 'default', 'old.jpg', 4, 1, 1)",
                    [media_id],
                )?;
                Ok(())
            })
            .unwrap();
        std::fs::create_dir_all(&state.config.media.preview_dir).unwrap();
        std::fs::write(state.config.media.preview_dir.join("old.jpg"), b"old").unwrap();
        (state, session, media_id, library)
    }

    #[tokio::test]
    async fn upgraded_old_sprite_is_rebuilt_lazily_once_with_current_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, media_id, _library) = preview_upgrade_fixture(dir.path(), true);
        let app = router(state.clone());
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(request_as(
                    &format!("/api/v1/media/{media_id}/preview.vtt"),
                    &session,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        let jobs = state.jobs.list_recent(20).unwrap();
        let rebuilds: Vec<_> = jobs
            .iter()
            .filter(|job| job.kind == "preview_sprite")
            .collect();
        assert_eq!(rebuilds.len(), 1, "one controlled rebuild per fingerprint");
        assert_eq!(
            rebuilds[0].dedupe_key.as_deref(),
            Some("sprite-lazy:1:10:20"),
            "one lazy rebuild attempt per fingerprint"
        );
        assert_eq!(rebuilds[0].status, "queued");
        assert_eq!(
            state
                .media
                .find_variant(media_id, "sprite", "default")
                .unwrap(),
            None
        );

        // Only a fresh, fingerprinted record may make the preview readable.
        std::fs::write(state.config.media.preview_dir.join("new.jpg"), b"new").unwrap();
        state
            .media
            .record_variant(media_id, "sprite", "default", "new.jpg", 4)
            .unwrap();
        let response = app
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/preview.vtt"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8(body.to_vec())
            .unwrap()
            .contains("/previews/new.jpg"));
    }

    #[tokio::test]
    async fn preview_miss_without_provider_does_not_enqueue_and_stream_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, media_id, library) = preview_upgrade_fixture(dir.path(), false);
        let original = b"original-media-bytes";
        std::fs::write(library.join("long.mp4"), original).unwrap();
        let app = router(state.clone());
        let response = app
            .clone()
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/preview.vtt"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            state
                .jobs
                .list_recent(20)
                .unwrap()
                .iter()
                .all(|job| job.kind != "preview_sprite"),
            "a missing processing provider must not enqueue preview work"
        );
        let stream = app
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/stream"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(stream.status(), StatusCode::OK);
        let body = axum::body::to_bytes(stream.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), original);
    }

    #[tokio::test]
    async fn scan_route_reports_scanner_unavailable_without_enqueueing() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let library = dir.path().join("library");
        std::fs::create_dir_all(&library).unwrap();
        let source = state.media.add_source(library.to_str().unwrap()).unwrap();
        state.watchers.set_scanner_available(false);
        let app = router(state.clone());
        let response = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/sources/{}/scan", source.id),
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("media_scanner_unavailable"), "{text}");
        assert!(
            state
                .jobs
                .list_recent(20)
                .unwrap()
                .iter()
                .all(|job| job.kind != "scan_source"),
            "the HTTP refusal must happen before enqueue"
        );
        // Existing library reads remain available without a scanner.
        assert_eq!(state.media.list_sources().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_plugin_proxy_requires_a_plugin_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));

        // No token at all: the request never reaches the proxy.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-proxy")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":"https://example.com"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // A token no running plugin owns is a permission error, not a fetch.
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-proxy")
                    .header("host", "127.0.0.1:3001")
                    .header("x-localreel-plugin", "not-a-token")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":"https://example.com"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_broker_requires_a_plugin_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let body = r#"{"url":"https://example.com","method":"GET"}"#;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-broker/fetch")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-broker/fetch")
                    .header("host", "127.0.0.1:3001")
                    .header("x-localreel-plugin", "not-a-token")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_fs_broker_requires_a_plugin_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let body = r#"{"op":"stat","uri":"file:///tmp/a"}"#;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-broker/fs")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_schedule_broker_requires_a_plugin_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let body = r#"{"interval_secs":3600}"#;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-broker/schedule")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plugin-broker/schedule")
                    .header("host", "127.0.0.1:3001")
                    .header("x-localreel-plugin", "not-a-token")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_blob_broker_requires_a_plugin_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/plugin-broker/blob/x")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from("hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/plugin-broker/blob/x")
                    .header("host", "127.0.0.1:3001")
                    .header("x-localreel-plugin", "not-a-token")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from("hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_admin_plugin_list_is_empty_without_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);

        for (uri, key) in [
            ("/api/v1/plugins", "plugins"),
            ("/api/v1/plugins/audit", "entries"),
        ] {
            let response = app
                .clone()
                .oneshot(request_as(uri, &session))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value[key], serde_json::json!([]), "{uri}");
        }
    }

    #[tokio::test]
    async fn a_failed_plugin_is_reported_instead_of_vanishing() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        // The loader records failures instead of returning an error; the API
        // must surface them with the reason the operator needs.
        state.plugins.record_failed(
            &std::path::PathBuf::from("plugins/broken.lrplug"),
            None,
            "plugin did not print a ready line in time",
        );
        let app = router(state);

        let response = app
            .oneshot(request_as("/api/v1/plugins", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let plugin = &value["plugins"][0];
        assert_eq!(plugin["id"], "broken");
        assert_eq!(plugin["state"], "failed");
        assert_eq!(plugin["running"], false);
        assert_eq!(plugin["error"], "plugin did not print a ready line in time");
    }

    #[tokio::test]
    async fn plugin_capabilities_are_disclosed_and_grantable() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (session, csrf) = sign_in(&state);
        let manifest = localreel_plugin::Manifest::parse(
            br#"{
                "id": "probe",
                "name": "Capability probe",
                "version": "0.1.0",
                "api_version": "localreel.plugin/v1",
                "kind": "storage",
                "entry": { "program": "plugin-probe", "args": [] },
                "permissions": ["network"],
                "capabilities": [
                    { "name": "net.fetch", "scope": { "hosts": ["api.example.com"] } }
                ]
            }"#,
        )
        .unwrap();
        state.plugins.record_failed(
            &std::path::PathBuf::from("plugins/probe.lrplug"),
            Some(&manifest),
            "not started in this test",
        );
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/plugins/probe/capabilities", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["plugin_id"], "probe");
        assert!(value["requested"]
            .as_array()
            .unwrap()
            .iter()
            .any(|request| request["name"] == "net.fetch" && request["source"] == "manifest"));
        // The storage baseline still shows up as a legacy request.
        assert!(value["requested"]
            .as_array()
            .unwrap()
            .iter()
            .any(|request| request["name"] == "fs.read" && request["source"] == "legacy"));
        assert!(!value["catalog"].as_array().unwrap().is_empty());
        assert_eq!(value["requires_grant"], true);
        assert!(value["pending"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "net.fetch"));

        let grant = serde_json::json!({
            "capability": "net.fetch",
            "scope": { "hosts": ["api.example.com"] }
        });
        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/probe/capabilities",
                &session,
                &csrf,
                grant.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["capability"], "net.fetch");
        assert_eq!(value["tier"], 2);
        assert_eq!(value["scope"]["hosts"][0], "api.example.com");

        let response = app
            .clone()
            .oneshot(request_json(
                "DELETE",
                "/api/v1/plugins/probe/capabilities/net.fetch",
                &session,
                &csrf,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["revoked"], true);

        // The grant row stays as history, but it is marked revoked.
        let response = app
            .oneshot(request_as("/api/v1/plugins/probe/capabilities", &session))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(value["granted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|grant| grant["capability"] == "net.fetch" && grant["revoked_at"].is_number()));
    }

    #[tokio::test]
    async fn plugin_secrets_are_stored_without_ever_returning_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (session, csrf) = sign_in(&state);
        let manifest = localreel_plugin::Manifest::parse(
            br#"{
                "id": "collector",
                "name": "Collector",
                "version": "0.1.0",
                "api_version": "localreel.plugin/v1",
                "kind": "storage",
                "entry": { "program": "plugin-collector-demo" },
                "capabilities": [
                    {
                        "name": "secret.use",
                        "scope": {
                            "handles": ["api-key"],
                            "hosts": ["api.example.com"],
                            "inject": "header",
                            "name": "X-Api-Key",
                            "prefix": ""
                        }
                    }
                ]
            }"#,
        )
        .unwrap();
        state.plugins.record_failed(
            &std::path::PathBuf::from("plugins/collector.lrplug"),
            Some(&manifest),
            "not started in this test",
        );
        let app = router(state);

        let secret = "super-secret-value";
        let response = app
            .clone()
            .oneshot(request_json(
                "PUT",
                "/api/v1/plugins/collector/secrets/api-key",
                &session,
                &csrf,
                serde_json::json!({ "value": secret }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/plugins/collector/secrets", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("api-key"));
        assert!(
            !text.contains(secret),
            "the API must never return the value"
        );

        let response = app
            .clone()
            .oneshot(request_json(
                "PUT",
                "/api/v1/plugins/collector/secrets/not-requested",
                &session,
                &csrf,
                serde_json::json!({ "value": "x" }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = app
            .oneshot(request_json(
                "DELETE",
                "/api/v1/plugins/collector/secrets/api-key",
                &session,
                &csrf,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn catalog_drafts_are_listed_for_admins() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        state
            .plugins
            .catalog()
            .unwrap()
            .upsert(
                "collector",
                "0.1.0",
                &[serde_json::json!({
                    "remote_id": "1001",
                    "name": "示例影片",
                    "lines": [{
                        "source_tag": "量子",
                        "episodes": [{
                            "index": 1,
                            "name": "正片",
                            "play_url": "https://cdn.example/1001.m3u8"
                        }]
                    }]
                })],
            )
            .unwrap();
        let app = router(state);

        let response = app
            .oneshot(request_as("/api/v1/catalog/drafts", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["count"], 1);
        assert_eq!(value["drafts"][0]["remote_id"], "1001");
        assert_eq!(value["drafts"][0]["title"]["name"], "示例影片");
    }

    fn test_package(dir: &std::path::Path, id: &str, version: &str) -> std::path::PathBuf {
        let source = dir.join(format!("source-{id}-{version}"));
        std::fs::create_dir_all(source.join("bin")).unwrap();
        std::fs::write(
            source.join("manifest.json"),
            serde_json::json!({
                "id": id,
                "name": "Test package",
                "version": version,
                "api_version": "localreel.plugin/v1",
                "kind": "storage",
                "entry": { "program": "bin/plugin", "args": [] },
                "permissions": ["storage:read"]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(source.join("bin/plugin"), b"#!/bin/sh\n").unwrap();
        let package = dir.join(format!("{id}-{version}.lrplug"));
        localreel_plugin::package::pack(&source, &package).unwrap();
        package
    }

    #[tokio::test]
    async fn package_stage_copies_the_verified_package() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "stage-demo", "0.1.0");
        let digest = localreel_plugin::package::digest(&package).unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let install_root = state.plugins.install_root().to_path_buf();
        let app = router(state);
        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/stage",
                &session,
                &csrf,
                serde_json::json!({ "path": package, "sha256": digest }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let staged = std::path::PathBuf::from(value["staged_path"].as_str().unwrap());
        assert_eq!(staged.file_name().unwrap(), "0.1.0.lrplug");
        assert!(staged.starts_with(install_root.join("packages").join("stage-demo")));
        assert!(staged.is_file());
        assert!(staged.with_extension("json").is_file());
    }

    #[tokio::test]
    async fn staged_packages_can_be_listed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "stage-demo", "0.1.0");
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/stage",
                &session,
                &csrf,
                serde_json::json!({ "path": package }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/plugins/packages", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["packages"][0]["id"], "stage-demo");
        assert_eq!(value["packages"][0]["version"], "0.1.0");

        let response = app
            .clone()
            .oneshot(request_json(
                "DELETE",
                "/api/v1/plugins/packages/stage-demo/0.1.0",
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!dir
            .path()
            .join("plugins/packages/stage-demo/0.1.0.lrplug")
            .exists());
    }

    #[tokio::test]
    async fn install_updates_the_config_for_a_signed_staged_package() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "stage-demo", "0.1.0");
        let seed = "11".repeat(32);
        let (public_key, signature) =
            localreel_plugin::package::sign_package(&package, &seed).unwrap();
        let publisher = localreel_kernel::config::PluginPublisherConfig {
            id: "acme".into(),
            public_key,
            not_after: None,
            revoked: false,
        };
        let old_package = dir.path().join("old.lrplug");
        std::fs::copy(&package, &old_package).unwrap();
        let config_path = dir.path().join("localreel.toml");
        std::fs::write(
            &config_path,
            format!(
                "[[plugins]]\npackage = \"{}\"\nenabled = true\n",
                old_package.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let state = state_with_config(dir.path(), Some(config_path.clone()), vec![publisher]);
        state.plugins.record_disabled(&old_package);
        let (session, csrf) = sign_in(&state);
        let audit = state.clone();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/stage",
                &session,
                &csrf,
                serde_json::json!({
                    "path": package,
                    "publisher": "acme",
                    "signature": signature,
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/install",
                &session,
                &csrf,
                serde_json::json!({ "id": "stage-demo", "version": "0.1.0" }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["restart_required"], true);
        assert_eq!(value["restarted"], false);

        let text = std::fs::read_to_string(&config_path).unwrap();
        assert_eq!(text.matches("[[plugins]]").count(), 1, "{text}");
        assert!(text.contains("stage-demo"), "{text}");
        assert!(text.contains("0.1.0.lrplug"), "{text}");
        assert!(!text.contains("old.lrplug"), "{text}");
        assert!(text.contains("publisher = "), "{text}");
        assert!(text.contains("signature = "), "{text}");
        let entries = audit
            .plugins
            .audit()
            .unwrap()
            .recent(Some("stage-demo"), 10)
            .unwrap();
        assert!(
            entries.iter().any(|entry| entry.action == "package.install"
                && entry.result.as_deref() == Some("installed")
                && entry.user_id.is_some()),
            "{entries:?}"
        );
    }

    #[tokio::test]
    async fn install_rejects_an_unsigned_staged_package() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "stage-demo", "0.1.0");
        let (state, session, csrf) = signed_in(dir.path());
        let audit = state.clone();
        let app = router(state);
        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/stage",
                &session,
                &csrf,
                serde_json::json!({ "path": package }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/install",
                &session,
                &csrf,
                serde_json::json!({ "id": "stage-demo", "version": "0.1.0" }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "unsigned_package");
        let entries = audit
            .plugins
            .audit()
            .unwrap()
            .recent(Some("stage-demo"), 10)
            .unwrap();
        assert!(
            entries.iter().any(|entry| entry.action == "package.install"
                && entry.result.as_deref() == Some("rejected")
                && entry.user_id.is_some()),
            "{entries:?}"
        );
    }

    #[tokio::test]
    async fn upload_stages_the_request_body() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "upload-demo", "0.1.0");
        let bytes = std::fs::read(&package).unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/plugins/packages/upload")
            .header("host", "127.0.0.1:3001")
            .header("cookie", format!("localreel_session={session}"))
            .header("x-localreel-csrf", csrf.clone())
            .header("content-type", "application/octet-stream")
            .body(Body::from(bytes.clone()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["manifest"]["id"], "upload-demo");
        assert!(dir
            .path()
            .join("plugins/packages/upload-demo/0.1.0.lrplug")
            .is_file());
        let uploads = dir.path().join("plugins/packages/.uploads");
        assert_eq!(
            std::fs::read_dir(&uploads)
                .map(|entries| entries.count())
                .unwrap_or(0),
            0
        );

        let incomplete = Request::builder()
            .method("POST")
            .uri("/api/v1/plugins/packages/upload")
            .header("host", "127.0.0.1:3001")
            .header("cookie", format!("localreel_session={session}"))
            .header("x-localreel-csrf", csrf)
            .header("x-localreel-publisher", "acme")
            .header("content-type", "application/octet-stream")
            .body(Body::from(bytes))
            .unwrap();
        let response = app.oneshot(incomplete).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "incomplete_signature");
    }

    #[tokio::test]
    async fn upload_rejects_a_non_ascii_header() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "upload-demo", "0.1.0");
        let bytes = std::fs::read(&package).unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/plugins/packages/upload")
            .header("host", "127.0.0.1:3001")
            .header("cookie", format!("localreel_session={session}"))
            .header("x-localreel-csrf", csrf)
            .header(
                "x-localreel-publisher",
                HeaderValue::from_bytes(b"acme\x80").unwrap(),
            )
            .body(Body::from(bytes))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "invalid_header");
    }

    #[tokio::test]
    async fn upload_rejects_an_empty_body() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/plugins/packages/upload")
            .header("host", "127.0.0.1:3001")
            .header("cookie", format!("localreel_session={session}"))
            .header("x-localreel-csrf", csrf)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "empty_package");
    }

    #[tokio::test]
    async fn package_stage_rejects_a_digest_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let package = test_package(dir.path(), "stage-demo", "0.1.0");
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/stage",
                &session,
                &csrf,
                serde_json::json!({ "path": package, "sha256": "0".repeat(64) }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn package_inspect_reads_a_package_without_installing_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join("bin")).unwrap();
        std::fs::write(
            source.join("manifest.json"),
            serde_json::json!({
                "id": "inspect-demo",
                "name": "Inspect demo",
                "version": "0.1.0",
                "api_version": "localreel.plugin/v1",
                "kind": "storage",
                "entry": { "program": "bin/plugin", "args": [] },
                "permissions": ["storage:read"]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(source.join("bin/plugin"), b"#!/bin/sh\n").unwrap();
        let package = dir.path().join("inspect-demo.lrplug");
        localreel_plugin::package::pack(&source, &package).unwrap();

        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/inspect",
                &session,
                &csrf,
                serde_json::json!({ "path": package }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["manifest"]["id"], "inspect-demo");
        assert_eq!(value["signature_verified"], false);
        assert_eq!(value["sha256"].as_str().unwrap().len(), 64);
    }

    #[tokio::test]
    async fn package_inspect_rejects_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/packages/inspect",
                &session,
                &csrf,
                serde_json::json!({ "path": dir.path().join("missing.lrplug") }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn sandbox_status_reports_the_platform() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(request_as("/api/v1/plugins/sandbox-status", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(!value["platform"].as_str().unwrap_or_default().is_empty());
        assert!(value["app_container"].is_boolean());
        assert!(value["wrapper_present"].is_boolean());
        assert!(value["unshare_present"].is_boolean());
    }

    #[tokio::test]
    async fn verification_anchor_is_null_without_an_audit_key() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(request_as("/api/v1/plugins/verifications/anchor", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(value["anchor"].is_null());
    }

    #[tokio::test]
    async fn verification_chain_reports_valid_after_appends() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let store = state.plugins.verifications().unwrap();
        store
            .record(
                "collector",
                "0.1.0",
                &"a".repeat(64),
                Some("acme"),
                None,
                true,
            )
            .unwrap();
        store
            .record(
                "collector",
                "0.2.0",
                &"b".repeat(64),
                Some("acme"),
                None,
                true,
            )
            .unwrap();
        let app = router(state);

        let response = app
            .oneshot(request_as("/api/v1/plugins/verifications/verify", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["valid"], true);
        assert_eq!(value["checked"], 2);
    }

    #[tokio::test]
    async fn plugin_schedules_can_be_listed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        state
            .plugins
            .schedules()
            .unwrap()
            .request("collector", "0.1.0", 600, &serde_json::json!({"page": 1}))
            .unwrap();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/plugin-schedules", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["schedules"][0]["plugin_id"], "collector");
        assert_eq!(value["schedules"][0]["payload"], r#"{"page":1}"#);

        let response = app
            .oneshot(request_json(
                "DELETE",
                "/api/v1/plugin-schedules/collector/0.1.0",
                &session,
                &csrf,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["deleted"], true);
    }

    #[tokio::test]
    async fn package_verifications_are_listed_for_admins() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        state
            .plugins
            .verifications()
            .unwrap()
            .record(
                "collector",
                "0.1.0",
                &"a".repeat(64),
                Some("acme"),
                Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                true,
            )
            .unwrap();
        let app = router(state);

        let response = app
            .oneshot(request_as("/api/v1/plugins/verifications", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["entries"][0]["plugin_id"], "collector");
        assert_eq!(value["entries"][0]["publisher"], "acme");
        assert_eq!(value["entries"][0]["signature_verified"], true);
    }

    #[tokio::test]
    async fn controlling_an_unknown_plugin_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/plugins/nope/restart",
                &session,
                &csrf,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = app
            .oneshot(request_as("/api/v1/plugins/nope/logs", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn uninstalling_an_unknown_plugin_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .oneshot(request_json(
                "DELETE",
                "/api/v1/plugins/nope",
                &session,
                &csrf,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn media_detail_carries_its_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        let candidate = localreel_media::MetadataCandidate {
            provider_id: "603".into(),
            title: "The Matrix".into(),
            overview: Some("A hacker learns the truth.".into()),
            release_date: Some("1999-03-31".into()),
            vote_average: Some(8.2),
            poster_url: None,
            backdrop_url: None,
            confidence: 1.0,
        };
        state
            .media
            .upsert_metadata(media_id, "tmdb", &candidate, Some("603.jpg"))
            .unwrap();
        let app = router(state);

        let response = app
            .oneshot(request_as(&format!("/api/v1/media/{media_id}"), &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // Flattened: public media fields stay at the top level.
        assert!(detail.get("uri").is_none());
        assert!(detail.get("canonical_path").is_none());
        assert_eq!(detail["id"], media_id);
        assert_eq!(detail["metadata"]["title"], "The Matrix");
        assert_eq!(detail["metadata"]["provider"], "tmdb");
        assert_eq!(detail["poster_url"], "/posters/603.jpg");
    }

    #[tokio::test]
    async fn metadata_status_reports_that_nothing_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .oneshot(request_as("/api/v1/metadata", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["configured"], "none");
        assert!(status["provider"].is_null(), "no provider was built");
    }

    #[tokio::test]
    async fn matching_without_a_provider_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/metadata/match",
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        // A button that cannot do anything should say why, not queue nothing.
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn status_hands_the_csrf_token_back_to_a_reloaded_page() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/auth/status", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["authenticated"], true);
        assert_eq!(
            status["csrf"].as_str(),
            Some(csrf.as_str()),
            "a reload keeps the cookie but needs the token back"
        );

        // Without a session there is no token to hand out.
        let anonymous = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/status")
                    .header("host", "127.0.0.1:3001")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(anonymous.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["authenticated"], false);
        assert!(status.get("csrf").is_none(), "no session, no token");
    }

    #[tokio::test]
    async fn a_write_without_the_csrf_header_is_still_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);

        // The session cookie alone must not authorize a write: that is the
        // whole point of the token.
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sources")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .header("cookie", format!("localreel_session={session}"))
                    .body(Body::from(
                        serde_json::json!({ "uri": dir.path().to_string_lossy() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn playback_jobs_are_isolated_by_source_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        let original = state.media.get_media(media_id).unwrap().unwrap();
        for (kind, prefix) in [("transcode", "transcode"), ("hls_package", "hls")] {
            let key = playback_job_key(prefix, &original, "default");
            let first = state.jobs.enqueue(kind, "{}", Some(&key), 1).unwrap();
            state.jobs.claim("worker", 60).unwrap().unwrap();
            let mut changed = original.clone();
            changed.file_size += 1;
            let new_key = playback_job_key(prefix, &changed, "default");
            assert_ne!(key, new_key);
            let second = state.jobs.enqueue(kind, "{}", Some(&new_key), 1).unwrap();
            assert_ne!(
                first, second,
                "changed input must not join an old running job"
            );
            state.jobs.fail(&first, "private diagnostic").unwrap();
            assert_eq!(
                failed_attempt(&state, kind, &key, &original)
                    .unwrap()
                    .as_deref(),
                Some("this file could not be prepared")
            );
            assert!(failed_attempt(&state, kind, &new_key, &changed)
                .unwrap()
                .is_none());
            changed = original.clone();
            changed.modified_at += 1;
            assert_ne!(key, playback_job_key(prefix, &changed, "default"));
            // Clear the second queued job before exercising the other kind.
            let claimed = state.jobs.claim("worker", 60).unwrap().unwrap();
            assert_eq!(claimed.id, second);
            state.jobs.fail(&second, "private diagnostic").unwrap();
        }
    }

    /// The player's "try again" has to be able to say "I know it failed, run it
    /// anyway": a busy GPU or a driver that came back should not need a rescan.
    #[tokio::test]
    async fn an_explicit_retry_starts_a_new_transcode_after_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _session, _csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "UPDATE media SET video_codec = 'hevc' WHERE id = ?1",
                    [media_id],
                )?;
                Ok(())
            })
            .unwrap();

        let media = state.media.get_media(media_id).unwrap().unwrap();
        let preset = preferred_preset(&media);
        let variant = localreel_media::transcode_variant_key(preset, None);
        let dedupe = playback_job_key("transcode", &media, &variant);
        let payload = serde_json::json!({
            "media_id": media_id,
            "preset": preset,
            "audio_stream": null,
        })
        .to_string();
        let job_id = state
            .jobs
            .enqueue("transcode", &payload, Some(&dedupe), 1)
            .unwrap();
        let claimed = state.jobs.claim("worker", 60).unwrap().unwrap();
        assert_eq!(claimed.id, job_id);
        state.jobs.fail(&job_id, "ffmpeg exploded").unwrap();

        let app = router(state);
        let polled = app
            .clone()
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback"),
                &_session,
                &_csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(polled.status(), StatusCode::OK);
        let body = axum::body::to_bytes(polled.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["mode"], "failed", "a plain poll reports the failure");

        let retried = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback?retry=true"),
                &_session,
                &_csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(
            retried.status(),
            StatusCode::ACCEPTED,
            "an explicit retry queues the work again"
        );
    }

    #[tokio::test]
    async fn a_failed_transcode_is_reported_instead_of_requeued() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _session, _csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        // A file the browser cannot play directly, so the request reaches the
        // transcode path instead of answering "direct".
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "UPDATE media SET video_codec = 'hevc' WHERE id = ?1",
                    [media_id],
                )?;
                Ok(())
            })
            .unwrap();

        // Leave behind the row a worker would: one failed attempt for this variant.
        let media = state.media.get_media(media_id).unwrap().unwrap();
        let preset = preferred_preset(&media);
        let variant = localreel_media::transcode_variant_key(preset, None);
        let dedupe = playback_job_key("transcode", &media, &variant);
        let payload = serde_json::json!({
            "media_id": media_id,
            "preset": preset,
            "audio_stream": null,
        })
        .to_string();
        let job_id = state
            .jobs
            .enqueue("transcode", &payload, Some(&dedupe), 1)
            .unwrap();
        let claimed = state.jobs.claim("worker", 60).unwrap().unwrap();
        assert_eq!(claimed.id, job_id);
        state.jobs.fail(&job_id, "ffmpeg exploded").unwrap();
        // A viewer, not an admin, polls playback failures.
        let guest = state
            .accounts
            .create_user("viewer", "viewer password", localreel_media::Role::User)
            .unwrap();
        let viewer_session = state.accounts.create_session(guest.id).unwrap();
        let session = viewer_session.id;
        let csrf = viewer_session.csrf;

        let app = router(state);
        let response = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback"),
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        // The player polls while "preparing"; without this it would spin forever
        // and queue a fresh job on every poll.
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let playback: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(playback["mode"], "failed");
        assert_eq!(playback["message"], "this file could not be prepared");
        assert!(!playback.to_string().contains("ffmpeg exploded"));
    }

    /// The admin health endpoint drives the "watching / not watching" badge.
    #[tokio::test]
    async fn admin_health_reports_the_watchers() {
        let dir = tempfile::tempdir().unwrap();
        let library = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/admin/health", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(health["watchers"]["enabled"], true);
        assert_eq!(health["watchers"]["active"], 0);
        assert_eq!(health["watchers"]["skipped"], serde_json::json!([]));
        // The transcode budget is reported even when nothing is running.
        assert_eq!(health["transcodes"]["limit"], 2);
        assert_eq!(health["transcodes"]["running"], 0);
        assert_eq!(health["transcodes"]["queued"], 0);
        assert_eq!(health["transcodes"]["sessions"], 0);

        // Adding a local source subscribes to it immediately.
        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/sources",
                &session,
                &csrf,
                serde_json::json!({ "uri": library.path() }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = app
            .oneshot(request_as("/api/v1/admin/health", &session))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(health["watchers"]["active"], 1);
    }

    #[tokio::test]
    async fn backup_download_and_upload_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/backup", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .is_some());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let backup: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(backup["version"], localreel_media::BACKUP_VERSION);

        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/backup",
                &session,
                &csrf,
                String::from_utf8(body.to_vec()).unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(report["states"], 0);
    }

    #[tokio::test]
    async fn unauthenticated_api_requests_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        for uri in [
            "/api/v1/media",
            "/api/v1/feed",
            "/api/v1/sources",
            "/api/v1/users",
            "/api/v1/jobs",
        ] {
            let response = app.clone().oneshot(request(uri)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{uri} must require a session"
            );
        }
        // The launcher probe and the sign-in endpoints stay public.
        let response = app
            .clone()
            .oneshot(request("/api/v1/health"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app.oneshot(request("/api/v1/auth/status")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_device_token_authenticates_without_a_cookie_or_csrf() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _session, _csrf) = signed_in(dir.path());
        let device = state
            .accounts
            .create_device(1, "Pixel", Some("LocalReel Android test"))
            .unwrap();
        let token = device.token.clone();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header("host", "127.0.0.1:3001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // A mutation is allowed without the CSRF header: a bearer token is not
        // a cookie and no browser attaches it automatically.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/device/revoke")
                    .header("host", "127.0.0.1:3001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header("host", "127.0.0.1:3001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn device_sign_in_returns_a_working_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _session, _csrf) = signed_in(dir.path());
        let app = router(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/device")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        40000,
                    ))))
                    .body(Body::from(
                        r#"{"username":"owner","password":"correct horse","name":"Pixel"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let token = value["token"].as_str().expect("a token").to_string();
        assert_eq!(value["user"]["username"], "owner");

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header("host", "127.0.0.1:3001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn without_sign_in_the_library_is_open_and_the_owner_is_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_without_sign_in(dir.path()));

        for uri in [
            "/api/v1/media",
            "/api/v1/feed",
            "/api/v1/sources",
            "/api/v1/jobs",
        ] {
            let response = app.clone().oneshot(request(uri)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{uri} must be readable without a session while sign-in is off"
            );
        }

        let response = app
            .clone()
            .oneshot(request("/api/v1/auth/status"))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["require_sign_in"], false);
        assert_eq!(status["setup_required"], false);
        assert_eq!(status["authenticated"], true);
        assert_eq!(status["user"]["role"], "admin");
    }

    /// The folder filter has to survive the HTTP boundary, including the empty
    /// value that means "the files sitting directly in a source root" — a
    /// different question from leaving the parameter out.
    #[tokio::test]
    async fn the_media_list_can_be_narrowed_to_one_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("media");
        for relative in ["top.mp4", "Show/ep1.mp4", "Season 1/Show/ep1.mp4"] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let state = state_without_sign_in(dir.path());
        let source = state.media.add_source(root.to_str().unwrap()).unwrap();
        localreel_media::scan::discover_source(&state.db, &source).unwrap();
        let app = router(state);

        let page = |uri: String| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request(&uri)).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };

        let show = page("/api/v1/media?folder=Show".to_string()).await;
        assert_eq!(show["total"], 1, "{show}");
        assert_eq!(show["items"][0]["filename"], "ep1.mp4");

        // The same leaf name one level deeper is a different folder.
        let nested = page("/api/v1/media?folder=Season%201%2FShow".to_string()).await;
        assert_eq!(nested["total"], 1, "{nested}");
        assert_eq!(nested["items"][0]["filename"], "ep1.mp4");
        assert_ne!(nested["items"][0]["id"], show["items"][0]["id"]);

        // `?folder=` is the root folder, not "no folder".
        let at_root = page("/api/v1/media?folder=".to_string()).await;
        assert_eq!(at_root["total"], 1, "{at_root}");
        assert_eq!(at_root["items"][0]["filename"], "top.mp4");

        let whole = page("/api/v1/media".to_string()).await;
        assert_eq!(whole["total"], 3, "{whole}");
    }

    #[tokio::test]
    async fn the_first_run_setup_page_waits_for_sign_in_to_be_enabled() {
        let dir = tempfile::tempdir().unwrap();
        // Owner still has no password (setup never ran), but sign-in is off.
        let app = router(state_without_sign_in(dir.path()));
        let response = app.oneshot(request("/api/v1/auth/status")).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // Nothing to set up until somebody asks for accounts: the app opens.
        assert_eq!(status["setup_required"], false);
        assert_eq!(status["needs_owner"], true);
    }

    #[tokio::test]
    async fn loopback_pairing_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state_without_sign_in(dir.path()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/pairing")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn pairing_address_respects_the_bound_interface() {
        let mut config = Config {
            host: "192.0.2.7".into(),
            ..Config::default()
        };
        assert_eq!(super::lan_address(&config), None);
        config.allow_remote = true;
        config.auth.require_sign_in = true;
        config.port = 3210;
        assert_eq!(
            super::lan_address(&config).as_deref(),
            Some("192.0.2.7:3210")
        );
        config.host = "[2001:db8::7]".into();
        assert_eq!(
            super::lan_address(&config).as_deref(),
            Some("[2001:db8::7]:3210")
        );
        config.host = "127.0.0.2".into();
        assert_eq!(super::lan_address(&config), None);
    }

    #[tokio::test]
    async fn first_network_edit_requires_owner_and_never_overwrites_an_unloaded_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile/localreel.toml");
        let mut state = state_without_sign_in(dir.path());
        Arc::get_mut(&mut state).unwrap().config.initial_config_path = Some(path.clone());
        let app = router(state.clone());
        let edit = |body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/admin/config")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let enable = r#"{"allow_remote":true}"#;
        assert_eq!(edit(enable).await.unwrap().status(), StatusCode::CONFLICT);
        state
            .accounts
            .setup_owner("owner", "correct horse")
            .unwrap();
        assert_eq!(
            edit(r#"{"allow_remote":true,"require_sign_in":false}"#)
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert!(!path.exists());
        assert_eq!(edit(enable).await.unwrap().status(), StatusCode::OK);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("allow_remote = true") && text.contains("require_sign_in = true"));
        assert_eq!(
            edit(r#"{"allow_remote":false}"#).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(super::lan_address(&state.config), None);
    }

    /// The two switches are not independent: LAN access without a session would
    /// hand the library and the console to anyone on the network, so one
    /// request has to do all three things: move the listener, open the guard and
    /// require a session. Asking for the third separately produced a card that
    /// failed to save and never said why.
    #[tokio::test]
    async fn allowing_other_devices_moves_the_listener_and_turns_on_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("localreel.toml");
        std::fs::write(&config_file, "[server]\nport = 3001\n").unwrap();
        let mut state = state_without_sign_in(dir.path());
        Arc::get_mut(&mut state)
            .expect("a fresh state has no other owners")
            .config
            .config_path = Some(config_file.clone());
        state
            .accounts
            .setup_owner("owner", "correct horse")
            .unwrap();
        let app = router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/admin/config")
                    .header("host", "127.0.0.1:3001")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"allow_remote":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["require_sign_in"], true, "the answer must say so");
        assert_eq!(json["restart_required"], true);

        let text = std::fs::read_to_string(&config_file).unwrap();
        assert!(text.contains("allow_remote = true"), "{text}");
        assert!(
            text.contains("host = \"0.0.0.0\""),
            "the listener must move: {text}"
        );
        assert!(text.contains("require_sign_in = true"), "{text}");
        // Everything else in the file survives.
        assert!(text.contains("port = 3001"), "{text}");
    }

    /// The opposite direction stays refused: with the port open, dropping the
    /// session requirement would make every device an administrator.
    #[tokio::test]
    async fn sign_in_cannot_be_dropped_while_the_lan_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("localreel.toml");
        std::fs::write(&config_file, "[server]\nport = 3001\nallow_remote = true\n").unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let mut state = state;
        {
            let mutated = Arc::get_mut(&mut state).expect("a fresh state has no other owners");
            mutated.config.config_path = Some(config_file.clone());
            mutated.config.allow_remote = true;
        }
        let app = router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/admin/config")
                    .header("host", "127.0.0.1:3001")
                    .header("cookie", format!("localreel_session={session}"))
                    .header(crate::auth::CSRF_HEADER, &csrf)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"require_sign_in":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn state_changing_requests_need_the_csrf_header() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        let app = router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/sources/1")
                    .header("host", "127.0.0.1:3001")
                    .header("cookie", format!("localreel_session={session}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"archived":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn regular_accounts_cannot_reach_admin_routes() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _session, _csrf) = signed_in(dir.path());
        let guest = state
            .accounts
            .create_user("guest", "guest password", localreel_media::Role::User)
            .unwrap();
        let guest_session = state.accounts.create_session(guest.id).unwrap();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/sources", &guest_session.id))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = app
            .oneshot(request_as("/api/v1/media", &guest_session.id))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn only_an_administrator_can_stop_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let (state, owner_session, owner_csrf) = signed_in(dir.path());
        let notify = state.shutdown.clone();
        let app = router(state.clone());

        let guest = state
            .accounts
            .create_user("guest", "guest password", localreel_media::Role::User)
            .unwrap();
        let guest_session = state.accounts.create_session(guest.id).unwrap();
        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                "/api/v1/admin/shutdown",
                &guest_session.id,
                &guest_session.csrf,
                "{}".into(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let signalled = notify.notified();
        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/admin/shutdown",
                &owner_session,
                &owner_csrf,
                "{}".into(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::timeout(std::time::Duration::from_millis(500), signalled)
            .await
            .expect("the shutdown signal was not raised");
    }

    #[tokio::test]
    async fn per_user_state_is_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let (state, owner_session, owner_csrf) = signed_in(dir.path());
        let guest = state
            .accounts
            .create_user("guest", "guest password", localreel_media::Role::User)
            .unwrap();
        let guest_session = state.accounts.create_session(guest.id).unwrap();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        state
            .media
            .add_source(source_dir.to_str().unwrap())
            .unwrap();
        let media_id = state
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (uid, source_id, uri, canonical_path, filename, created_at, updated_at)
                     VALUES ('uid-1', 1, 'file:///videos/a.mp4', 'videos/a.mp4', 'a.mp4', 0, 0)",
                    [],
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(request_json(
                "PUT",
                &format!("/api/v1/media/{media_id}/state"),
                &owner_session,
                &owner_csrf,
                r#"{"favorite":true,"position":42.0,"duration":100.0}"#.into(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // The guest sees their own (empty) state, not the owner's.
        let response = app
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/state"),
                &guest_session.id,
            ))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let state_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(state_json["favorite"], false);
        assert_eq!(state_json["position"], 0.0);
    }

    #[tokio::test]
    async fn admin_deep_link_serves_the_web_shell() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let response = app.oneshot(request("/admin")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("LocalReel"));
    }

    #[tokio::test]
    async fn watch_deep_link_serves_the_web_shell() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let response = app.oneshot(request("/watch")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("LocalReel"));
    }

    #[tokio::test]
    async fn packaged_build_serves_the_pwa_assets() {
        if !crate::web::is_embedded() {
            // CI builds the core without a web checkout, so there is nothing to
            // serve; the composition check happens in the product repository.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let manifest = app
            .clone()
            .oneshot(request("/manifest.webmanifest"))
            .await
            .unwrap();
        assert_eq!(manifest.status(), StatusCode::OK);
        let body = axum::body::to_bytes(manifest.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("LocalReel"));

        let icon = app.oneshot(request("/icons/icon-192.png")).await.unwrap();
        assert_eq!(icon.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn archive_source_hides_it_and_blocks_scans() {
        let dir = tempfile::tempdir().unwrap();
        let (app_state, session, csrf) = signed_in(dir.path());
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = app_state
            .media
            .add_source(source_dir.to_str().unwrap())
            .unwrap();
        let app = router(app_state);

        let patch = |body: &str| {
            request_json(
                "PATCH",
                &format!("/api/v1/sources/{}", source.id),
                &session,
                &csrf,
                body.to_string(),
            )
        };

        let response = app
            .clone()
            .oneshot(patch(r#"{"archived":true}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let source_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(source_json["archived_at"].is_number());

        let response = app
            .clone()
            .oneshot(request_as("/api/v1/sources", &session))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let active: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(active.as_array().unwrap().len(), 0);

        let response = app
            .clone()
            .oneshot(request_as(
                "/api/v1/sources?include_archived=true",
                &session,
            ))
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let all: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(all.as_array().unwrap().len(), 1);

        let response = app
            .clone()
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/sources/{}/scan", source.id),
                &session,
                &csrf,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = app.oneshot(patch(r#"{"archived":false}"#)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rejects_non_loopback_host() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path()));
        let request = Request::builder()
            .uri("/api/v1/health")
            .header("host", "evil.example")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn range_parser_caps_chunks_and_rejects_invalid() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=990-", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=-10", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=0-99999999", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 1000), None);
        assert_eq!(parse_range("bytes=0-0", 0), None);
    }

    #[test]
    fn weak_etag_comparison_supports_lists_and_wildcard() {
        let etag = r#"W/"10-20""#;
        assert!(if_none_match_matches(etag, etag));
        assert!(if_none_match_matches(r#""x", W/"10-20""#, etag));
        assert!(if_none_match_matches("*", etag));
        assert!(!if_none_match_matches(r#""other""#, etag));
    }

    #[test]
    fn if_range_matches_etags_and_dates() {
        let etag = r#"W/"10-20""#;
        assert!(if_range_matches(etag, etag, 1_700_000_000));
        assert!(!if_range_matches(r#"W/"10-21""#, etag, 1_700_000_000));

        let date = http_date(1_700_000_000).unwrap();
        assert!(if_range_matches(&date, etag, 1_699_999_999));
        assert!(if_range_matches(&date, etag, 1_700_000_000));
        assert!(!if_range_matches(&date, etag, 1_700_000_001));
        assert!(!if_range_matches("not a date", etag, 1_700_000_000));
    }

    #[test]
    fn if_modified_since_compares_whole_seconds() {
        let date = http_date(1_700_000_000).unwrap();
        assert!(if_modified_since_not_modified(&date, 1_700_000_000));
        assert!(if_modified_since_not_modified(&date, 1_699_999_999));
        assert!(!if_modified_since_not_modified(&date, 1_700_000_001));
        assert!(!if_modified_since_not_modified(&date, 0));
    }

    /// The distribution boundary the Android app depends on: an ordinary
    /// account reads the published catalog, and cannot publish to it.
    ///
    /// This is the session and authorization half of the S0 check. The package
    /// itself is built here rather than uploaded through the console so the test
    /// exercises the store and the router's role gate without a browser.
    #[tokio::test]
    async fn a_viewer_reads_the_extension_catalog_but_cannot_publish() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _admin_session, _admin_csrf) = signed_in(dir.path());

        let package_dir = tempfile::tempdir().unwrap();
        let package = package_dir.path().join("one.lrexp");
        write_experience_package(&package, "lr.test.one", "1.0.0");
        state
            .extensions
            .publish(&std::fs::read(&package).unwrap(), "owner", false)
            .unwrap();

        let viewer = state
            .accounts
            .create_user("viewer-a", "viewer password", localreel_media::Role::User)
            .unwrap();
        let session = state.accounts.create_session(viewer.id).unwrap();
        let app = router(state);

        // Reading is allowed, and the catalog must not leak the document body or
        // any server path.
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/extensions/catalog", &session.id))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let catalog: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(catalog["entries"].as_array().unwrap().len(), 1);
        assert_eq!(catalog["entries"][0]["id"], "lr.test.one");
        assert!(catalog["entries"][0].get("document").is_none());
        assert!(!catalog.to_string().contains("data_dir"));

        // The document is readable too, and is the declarative tree.
        let response = app
            .clone()
            .oneshot(request_as(
                "/api/v1/extensions/lr.test.one/1.0.0/document",
                &session.id,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Publishing is an administrator action.
        let response = app
            .oneshot(request_json(
                "POST",
                "/api/v1/admin/extensions/publish",
                &session.id,
                &session.csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    fn write_experience_package(path: &std::path::Path, id: &str, version: &str) {
        use std::io::Write as _;
        let manifest = serde_json::json!({
            "schema": "localreel.experience/v1",
            "id": id,
            "version": version,
            "kind": "experience",
            "platforms": ["android"],
            "host": { "min": "1.0.0", "max": "2.0.0" },
            "name": { "en": "Test package", "zh": "测试包" },
            "entry": "experience.json",
            "capabilities": ["media.read"],
            "permissions": []
        });
        let document = serde_json::json!({
            "schema": "localreel.experience/v1",
            "id": id,
            "api": 1,
            "pages": {
                "home": { "node": { "type": "stack", "children": [
                    { "type": "text", "text": { "en": "Hi" } }
                ] } }
            },
            "tabs": [{ "key": "home", "label": { "en": "Home" }, "icon": "clapperboard", "page": "home" }]
        });
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("manifest.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        writer
            .start_file("experience.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(&serde_json::to_vec(&document).unwrap())
            .unwrap();
        writer.finish().unwrap();
    }

    #[tokio::test]
    async fn legacy_playback_refuses_when_processing_provider_cannot_run_it() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        state
            .db
            .with_write(|connection| {
                connection.execute(
                    "UPDATE media SET video_codec = 'hevc' WHERE id = ?1",
                    [media_id],
                )?;
                Ok(())
            })
            .unwrap();
        state.processing.disable();
        let app = router(state.clone());
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(request_json(
                    "POST",
                    &format!("/api/v1/media/{media_id}/playback"),
                    &session,
                    &csrf,
                    "{}".to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["mode"], "failed");
            assert_eq!(json["code"], "media_processing_unavailable");
        }
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(request_json(
                    "POST",
                    &format!("/api/v1/media/{media_id}/playback?format=hls"),
                    &session,
                    &csrf,
                    "{}".to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["mode"], "failed");
            assert_eq!(json["code"], "media_processing_unavailable");
        }
        let jobs = state.jobs.list_recent(20).unwrap();
        assert!(
            jobs.iter()
                .all(|job| job.kind != "transcode" && job.kind != "hls_package"),
            "legacy playback must not dispatch processing work when the provider cannot run it: {jobs:?}"
        );
    }

    #[tokio::test]
    async fn account_removal_fails_closed_but_host_management_remains() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, _csrf) = signed_in(dir.path());
        state.capabilities.write().unwrap().account = false;
        let app = router(state.clone());
        for uri in ["/api/v1/media", "/api/v1/feed", "/api/v1/auth/status"] {
            let response = app
                .clone()
                .oneshot(request_as(uri, &session))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&body).contains("account_unavailable"),
                "{uri}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let response = app
            .clone()
            .oneshot(request("/api/v1/health"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(request_as("/api/v1/plugins", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn optional_business_history_share_and_user_state_can_be_removed_independently() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session, csrf) = signed_in(dir.path());
        let (media_id, _, _) = seed_playable(&state, dir.path());
        state.capabilities.write().unwrap().business = false;
        let app = router(state.clone());
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/media", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/plugins", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        state.capabilities.write().unwrap().business = true;
        state.capabilities.write().unwrap().share = false;
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/share/not-a-token", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/media", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        state.capabilities.write().unwrap().share = true;
        state.capabilities.write().unwrap().history = false;
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/history", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        state.capabilities.write().unwrap().history = true;
        state.capabilities.write().unwrap().user_state = false;
        let response = app
            .clone()
            .oneshot(request_as(
                &format!("/api/v1/media/{media_id}/state"),
                &session,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        // Browsing and direct local playback do not depend on the favorite /
        // progress implementation.
        let response = app
            .clone()
            .oneshot(request_as("/api/v1/media", &session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(request_json(
                "POST",
                &format!("/api/v1/media/{media_id}/playback"),
                &session,
                &csrf,
                "{}".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
