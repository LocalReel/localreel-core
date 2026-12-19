//! Authentication: session cookies, CSRF enforcement and account management.
//!
//! Every `/api/v1` route except health and the auth endpoints itself requires a
//! session. The [`authenticate`] middleware resolves the session cookie, stores
//! the [`CurrentUser`] in the request extensions and rejects state-changing
//! requests that do not echo the CSRF token.

use std::net::IpAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::{Deserialize, Serialize};

use localreel_kernel::error::KernelError;
use localreel_media::{CurrentUser, Role, User, UserPatch};

use crate::error::ApiError;
use crate::state::AppState;

pub const SESSION_COOKIE: &str = "localreel_session";
pub const CSRF_COOKIE: &str = "localreel_csrf";
pub const CSRF_HEADER: &str = "x-localreel-csrf";

/// The browser that started a session, so the console can tell one apart from
/// another. It is informational only; nothing authorises on it.
pub(crate) fn agent(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
}

/// Every signed-in browser. Administrators only.
pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sessions = state.accounts.list_sessions()?;
    Ok(Json(serde_json::json!({
        "items": sessions,
        "total": sessions.len(),
    })))
}

/// End someone else's session (or your own, from another browser).
pub async fn revoke_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.accounts.revoke_session(&id)? {
        return Err(ApiError::not_found("session"));
    }
    Ok(Json(serde_json::json!({ "revoked": true })))
}

/// Paths that work without a session: the health probe (launchers use it) and
/// the auth endpoints themselves (the login page needs them).
/// Paths reachable without a session.
///
/// The plugin proxy authenticates with the plugin's own token header instead:
/// a sidecar has no browser session and never should have one.
///
/// These are matched **exactly**, not by prefix. `/api/v1/auth/` as a prefix
/// would also cover `/auth/me` and `/auth/logout`, which meant the former
/// answered 500 (no session in the extensions) and the latter skipped the CSRF
/// check. The device-revoke endpoint deliberately sits under `/auth/device/`,
/// which must stay authenticated.
const PUBLIC_PATHS: &[&str] = &[
    "/api/v1/health",
    // The desktop shell proves ownership of the child Core with its
    // per-launch token on this endpoint; without the token environment it
    // answers 404 like any absent route, and sign-in mode does not apply.
    "/api/v1/desktop/identity",
    // The sign-in endpoints, named one by one.
    "/api/v1/auth/status",
    "/api/v1/auth/login",
    "/api/v1/auth/setup",
    "/api/v1/auth/device",
    // A pairing code is a credential in its own right; it carries no session.
    "/api/v1/auth/pair",
];

/// Prefixes that carry their own credential or use a separate token check.
const PUBLIC_PREFIXES: &[&str] = &[
    // A share link is a credential of its own: the token in the path is what
    // authorises the request, and it reaches exactly one item.
    "/api/v1/share/",
    "/api/v1/plugin-proxy",
    "/api/v1/plugin-broker/fetch",
    "/api/v1/plugin-broker/fs",
    "/api/v1/plugin-broker/catalog",
    "/api/v1/plugin-broker/schedule",
    "/api/v1/plugin-broker/blob",
];

fn is_public_path(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
        || PUBLIC_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

/// The bearer token a native client presents, if any.
///
/// Browsers never send this automatically, so it is not paired with CSRF.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The page's bootstrap answer: who is signed in, and whether first-run setup
/// is still needed.
///
/// `csrf` is the token for the session the request already carries. A browser
/// that reloads keeps its cookie but loses the token it held in memory, and
/// without this it could no longer add a source until it logged in again. The
/// token is not a secret from the page: it only proves the request came from
/// this origin, which is exactly what a cross-origin caller cannot do.
#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub setup_required: bool,
    pub authenticated: bool,
    pub user: Option<User>,
    pub mode: &'static str,
    /// Whether this server asks for a session. False means the page opens
    /// straight into the library and must not show a sign-in screen.
    pub require_sign_in: bool,
    /// Whether the owner account still has no password. Only meaningful when
    /// sign-in is on: that is the first-run state the UI has to resolve.
    pub needs_owner: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csrf: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct SessionResponse {
    pub user: User,
    pub csrf: String,
}

/// Login and first-run setup.
pub async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let needs_owner = state.accounts.setup_required().unwrap_or(false);
    let require_sign_in = state.config.auth.require_sign_in;
    let current = current_user(&state, &headers);
    let csrf = current.as_ref().map(|session| session.csrf.clone());
    let user = current.map(|session| session.user);
    Json(StatusResponse {
        // First-run setup only exists where there is a sign-in to set up.
        setup_required: require_sign_in && needs_owner,
        authenticated: user.is_some(),
        user,
        mode: state.config.mode.as_str(),
        require_sign_in,
        needs_owner,
        csrf,
    })
    .into_response()
}

/// Hold the shared CPU budget inside the blocking task, even if its request
/// is cancelled. Audit writes deliberately remain in the calling async task.
async fn account_work<T, F>(state: &AppState, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(localreel_media::AccountService) -> localreel_kernel::error::Result<T>
        + Send
        + 'static,
{
    let permit = state.auth_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "too many account operations in progress",
        )
        .with_message_key("api.error.busy")
    })?;
    let accounts = state.accounts.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work(accounts)
    })
    .await
    .map_err(|_| ApiError::internal("account task failed"))?
    .map_err(ApiError::from)
}

pub async fn setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Credentials>,
) -> Result<Response, ApiError> {
    if !state.accounts.setup_required()? {
        return Err(
            ApiError::conflict("the owner account is already configured")
                .with_message_key("api.error.setup_done"),
        );
    }
    let user = account_work(&state, move |accounts| {
        accounts.setup_owner(&body.username, &body.password)
    })
    .await?;
    let session = state
        .accounts
        .create_session_with_agent(user.id, agent(&headers))?;
    Ok(login_response(
        user,
        session.csrf,
        session.id,
        is_secure(&headers),
    ))
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Credentials>,
) -> Result<Response, ApiError> {
    state.login_limiter.check(peer.ip())?;
    if body.username.len() > 256 || body.password.len() > 4096 {
        return Err(ApiError::bad_request("credentials are too long")
            .with_message_key("api.error.credentials_long"));
    }
    let authenticated = account_work(&state, move |accounts| {
        accounts.authenticate(&body.username, &body.password)
    })
    .await?;
    match authenticated {
        Some(user) => {
            state.login_limiter.clear(peer.ip());
            let session = state
                .accounts
                .create_session_with_agent(user.id, agent(&headers))?;
            Ok(login_response(
                user,
                session.csrf,
                session.id,
                is_secure(&headers),
            ))
        }
        None => {
            state.login_limiter.record_failure(peer.ip());
            Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "invalid username or password",
            )
            .with_message_key("api.error.bad_credentials"))
        }
    }
}

pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie(&headers, SESSION_COOKIE) {
        let _ = state.accounts.end_session(&token);
    }
    clear_session_response()
}

#[derive(Debug, Deserialize)]
pub struct DeviceCredentials {
    pub username: String,
    pub password: String,
    /// A human label for the console, e.g. "Pixel 9 · LocalReel Android".
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeviceLoginResponse {
    pub token: String,
    pub device_id: String,
    pub expires_at: i64,
    pub user: User,
}

/// Sign in a native client and hand it a bearer token.
///
/// This is the device counterpart of [`login`]. It deliberately sets no cookie:
/// the app stores the token in the platform keystore and sends it in the
/// `Authorization` header, which also lets its media player authenticate Range
/// requests without sharing a browser cookie jar.
pub async fn device_login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<DeviceCredentials>,
) -> Result<Json<DeviceLoginResponse>, ApiError> {
    state.login_limiter.check(peer.ip())?;
    if body.username.len() > 256 || body.password.len() > 4096 {
        return Err(ApiError::bad_request("credentials are too long")
            .with_message_key("api.error.credentials_long"));
    }
    let authenticated = account_work(&state, move |accounts| {
        accounts.authenticate(&body.username, &body.password)
    })
    .await?;
    let Some(user) = authenticated else {
        state.login_limiter.record_failure(peer.ip());
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid username or password",
        )
        .with_message_key("api.error.bad_credentials"));
    };
    state.login_limiter.clear(peer.ip());
    let device = state.accounts.create_device(
        user.id,
        body.name.as_deref().unwrap_or("LocalReel app"),
        agent(&headers),
    )?;
    Ok(Json(DeviceLoginResponse {
        token: device.token,
        device_id: device.id,
        expires_at: device.expires_at,
        user,
    }))
}

/// Forget the device that presented this token.
pub async fn revoke_current_device(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let Some(token) = bearer_token(&headers) else {
        return Err(ApiError::bad_request("a device token is required")
            .with_message_key("api.error.device_token"));
    };
    state.accounts.revoke_device_by_token(token)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Every paired device. Administrators only.
pub async fn list_devices(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let devices = state.accounts.list_devices()?;
    Ok(Json(serde_json::json!({
        "items": devices,
        "total": devices.len(),
    })))
}

/// Revoke one paired device by its public id. Administrators only.
pub async fn revoke_device(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.accounts.revoke_device(&id)? {
        return Err(ApiError::not_found("device"));
    }
    Ok(Json(serde_json::json!({ "revoked": true })))
}

pub async fn me(Extension(current): Extension<CurrentUser>) -> Json<User> {
    Json(current.user)
}

#[derive(Debug, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateUserRequest {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub password: Option<String>,
}

pub async fn list_users(State(state): State<Arc<AppState>>) -> Result<Json<Vec<User>>, ApiError> {
    Ok(Json(state.accounts.list_users()?))
}

pub async fn create_user(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<CreateUserRequest>,
) -> Result<(StatusCode, Json<User>), ApiError> {
    let role = match body.role.as_deref() {
        None => Role::User,
        Some("admin") => Role::Admin,
        Some("user") => Role::User,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown role '{other}': expected 'admin' or 'user'"
            )))
        }
    };
    let user = account_work(&state, move |accounts| {
        accounts.create_user(&body.username, &body.password, role)
    })
    .await?;
    // Who exists in a household is exactly what people forget later.
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "user.create",
        Some(&user.username),
        Some(user.role.as_str()),
    );
    Ok((StatusCode::CREATED, Json(user)))
}

pub async fn update_user(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Extension(current): Extension<CurrentUser>,
    Json(body): Json<UpdateUserRequest>,
) -> Result<Json<User>, ApiError> {
    if id == current.user.id && body.enabled == Some(false) {
        return Err(ApiError::bad_request("you cannot disable your own account"));
    }
    let role = body.role.as_deref().map(Role::parse).transpose()?;
    // The password itself is never recorded; that it was replaced is.
    let changed = [
        body.role.as_deref().map(|_| "role"),
        body.enabled.map(|_| "enabled"),
        body.password.as_ref().map(|_| "password"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(",");
    let patch = UserPatch {
        role,
        enabled: body.enabled,
        password: body.password,
    };
    let user = account_work(&state, move |accounts| accounts.update_user(id, patch)).await?;
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "user.update",
        Some(&user.username),
        Some(&changed),
    );
    Ok(Json(user))
}

pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Extension(current): Extension<CurrentUser>,
) -> Result<StatusCode, ApiError> {
    if id == current.user.id {
        return Err(ApiError::bad_request("you cannot delete your own account"));
    }
    state.accounts.delete_user(id)?;
    let _ = state.media.record_admin(
        Some(current.user.id),
        Some(&current.user.username),
        "user.delete",
        Some(&id.to_string()),
        None,
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Resolve the session cookie and enforce CSRF for state-changing requests.
///
/// When the console has sign-in switched off, every request is treated as the
/// owner: LocalReel is then a library on one person's machine, and asking them
/// to sign in to their own files is friction rather than protection. The
/// loopback guard still runs in front of this, and turning LAN access on forces
/// sign-in back on (see `config::Config`), so this is not an open door.
pub async fn authenticate(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if is_public_path(&path) {
        return next.run(request).await;
    }
    // Host management is deliberately independent of the optional account
    // implementation: with the account capability removed, a loopback caller
    // (the outer loopback_guard already rejected remote callers) can still
    // install/enable/disable plugins. The synthetic identity has no session and
    // is never attached to business routes, which the capability gate refuses.
    let account_available = state
        .capabilities
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .account;
    let management_channel = crate::capabilities::is_host_management_path(&path)
        && local_management_channel(&state, &request);
    if !account_available && crate::capabilities::is_host_management_path(&path) {
        if !management_channel {
            return ApiError::new(
                StatusCode::FORBIDDEN,
                "host_management_local_only",
                "host management without the account capability requires a loopback peer and loopback Host",
            )
            .into_response();
        }
        request.extensions_mut().insert(synthetic_host_admin());
        return next.run(request).await;
    }

    if !state.config.auth.require_sign_in {
        match owner_identity(&state) {
            Ok(current) => {
                request.extensions_mut().insert(current);
                return next.run(request).await;
            }
            Err(error) => {
                if management_channel && account_runtime_unavailable(&error) {
                    request.extensions_mut().insert(synthetic_host_admin());
                    return next.run(request).await;
                }
                return ApiError::from(error).into_response();
            }
        }
    }

    if let Some(token) = bearer_token(request.headers()) {
        match state.accounts.device(token) {
            Ok(Some(current)) => {
                request.extensions_mut().insert(current);
                return next.run(request).await;
            }
            Ok(None) => return unauthorized("this device token is invalid or expired"),
            Err(error) => {
                if management_channel && account_runtime_unavailable(&error) {
                    request.extensions_mut().insert(synthetic_host_admin());
                    return next.run(request).await;
                }
                return ApiError::from(error).into_response();
            }
        }
    }

    let Some(token) = cookie(request.headers(), SESSION_COOKIE) else {
        if management_channel {
            // A stopped remote account owner cannot verify a session; expose
            // only the local management channel so the operator can re-enable
            // the service through the same HTTP surface.
            if let Err(error) = state.accounts.setup_required() {
                if account_runtime_unavailable(&error) {
                    request.extensions_mut().insert(synthetic_host_admin());
                    return next.run(request).await;
                }
            }
        }
        return unauthorized("sign in to continue");
    };
    let current = match state.accounts.session(&token) {
        Ok(Some(current)) => current,
        Ok(None) => return unauthorized("your session has expired; sign in again"),
        Err(error) => {
            if management_channel && account_runtime_unavailable(&error) {
                request.extensions_mut().insert(synthetic_host_admin());
                return next.run(request).await;
            }
            return ApiError::from(error).into_response();
        }
    };

    let method = request.method().clone();
    if requires_csrf(&method) {
        let presented = request
            .headers()
            .get(CSRF_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if presented.is_empty() || presented != current.csrf {
            return ApiError::new(
                StatusCode::FORBIDDEN,
                "csrf",
                "missing or invalid CSRF token",
            )
            .into_response();
        }
    }

    request.extensions_mut().insert(current);
    next.run(request).await
}

fn local_management_channel(state: &AppState, request: &Request) -> bool {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let peer = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|connect| connect.0.ip());
    local_host_management_allowed(state.config.allow_remote, host, peer)
}

fn account_runtime_unavailable(error: &KernelError) -> bool {
    matches!(error, KernelError::StorageUnavailable(_))
}

fn synthetic_host_admin() -> CurrentUser {
    CurrentUser {
        user: User {
            id: 0,
            username: "local-host".to_string(),
            role: Role::Admin,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            last_login_at: None,
        },
        csrf: String::new(),
    }
}

/// The synthetic host administrator is a strictly local maintenance channel.
/// A loopback `Host` alone is forgeable once LAN access is allowed, so the
/// actual peer address must also be loopback whenever connect info is present.
/// In-process/test services have no peer address; they may use the channel only
/// while remote access is disabled, never as an `allow_remote` fallback.
pub(crate) fn local_host_management_allowed(
    allow_remote: bool,
    host: Option<&str>,
    peer: Option<IpAddr>,
) -> bool {
    let host_loopback = host.is_some_and(crate::guard::is_loopback_authority);
    if !host_loopback {
        return false;
    }
    match peer {
        Some(address) => address.is_loopback(),
        None => !allow_remote,
    }
}

/// Reject non-administrators from the admin route group.
pub async fn require_admin(request: Request, next: Next) -> Response {
    let is_admin = request
        .extensions()
        .get::<CurrentUser>()
        .is_some_and(|current| current.user.is_admin());
    if !is_admin {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "administrator role required",
        )
        .into_response();
    }
    next.run(request).await
}

fn current_user(state: &AppState, headers: &HeaderMap) -> Option<CurrentUser> {
    if !state.config.auth.require_sign_in {
        return owner_identity(state).ok();
    }
    if let Some(token) = bearer_token(headers) {
        return state.accounts.device(token).ok().flatten();
    }
    let token = cookie(headers, SESSION_COOKIE)?;
    state.accounts.session(&token).ok().flatten()
}

/// The owner account, used as the identity while sign-in is off.
///
/// The migration always creates it, so a missing row means the database was
/// tampered with; that is reported rather than silently serving as `admin`.
fn owner_identity(state: &AppState) -> Result<CurrentUser, localreel_kernel::error::KernelError> {
    let user = state
        .accounts
        .get_user(localreel_media::account::OWNER_ID)?
        .ok_or_else(|| {
            localreel_kernel::error::KernelError::NotFound("the owner account".to_string())
        })?;
    Ok(CurrentUser {
        user,
        // No session exists, so there is no CSRF token to echo. The loopback
        // guard already refuses cross-origin callers, which is the protection
        // the token adds once a cookie is involved.
        csrf: String::new(),
    })
}

fn requires_csrf(method: &Method) -> bool {
    !matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    )
}

/// Read one cookie value from the request headers.
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for pair in raw.split(';') {
            let pair = pair.trim();
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key.trim() == name {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

fn login_response(user: User, csrf: String, session: String, secure: bool) -> Response {
    let mut response = Json(SessionResponse {
        user,
        csrf: csrf.clone(),
    })
    .into_response();
    let ttl = localreel_media::account::SESSION_TTL_SECS;
    let mut cookies = Vec::new();
    cookies.push(format!(
        "{SESSION_COOKIE}={session}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}{}",
        if secure { "; Secure" } else { "" }
    ));
    cookies.push(format!(
        "{CSRF_COOKIE}={csrf}; Path=/; SameSite=Lax; Max-Age={ttl}{}",
        if secure { "; Secure" } else { "" }
    ));
    for value in cookies {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

fn clear_session_response() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    for name in [SESSION_COOKIE, CSRF_COOKIE] {
        let value = format!("{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

fn unauthorized(message: &str) -> Response {
    ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", message).into_response()
}

/// Keeps brute-force attempts against a LAN-visible server bounded.
#[derive(Debug, Default)]
pub struct LoginLimiter {
    entries: std::sync::Mutex<std::collections::HashMap<IpAddr, Attempt>>,
}

#[derive(Debug, Clone, Copy)]
struct Attempt {
    failures: u32,
    blocked_until: i64,
    window_start: i64,
}

/// Failures inside this window count towards a block.
const WINDOW_SECS: i64 = 15 * 60;
/// Consecutive failures that trigger a block.
const MAX_FAILURES: u32 = 10;
/// How long a blocked address must wait.
const BLOCK_SECS: i64 = 60;

impl LoginLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&self, ip: IpAddr) -> Result<(), ApiError> {
        let now = localreel_kernel::time::now_secs();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(attempt) = entries.get_mut(&ip) {
            if attempt.blocked_until > now {
                let wait = attempt.blocked_until - now;
                return Err(ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    format!("too many failed sign-ins; try again in {wait}s"),
                ));
            }
            if attempt.blocked_until != 0 && attempt.blocked_until <= now {
                attempt.failures = 0;
                attempt.blocked_until = 0;
                attempt.window_start = now;
            }
            if now - attempt.window_start > WINDOW_SECS {
                attempt.failures = 0;
                attempt.window_start = now;
            }
        }
        Ok(())
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let now = localreel_kernel::time::now_secs();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let attempt = entries.entry(ip).or_insert(Attempt {
            failures: 0,
            blocked_until: 0,
            window_start: now,
        });
        attempt.failures += 1;
        if attempt.failures >= MAX_FAILURES {
            attempt.blocked_until = now + BLOCK_SECS;
        }
    }

    pub fn clear(&self, ip: IpAddr) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.remove(&ip);
    }
}

fn is_secure(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn the_desktop_identity_probe_is_public_but_not_a_library_route() {
        assert!(is_public_path("/api/v1/desktop/identity"));
        assert!(!is_public_path("/api/v1/desktop/anything-else"));
    }

    #[test]
    fn reads_a_cookie_from_a_combined_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; localreel_session=abc123; b=2"),
        );
        assert_eq!(
            cookie(&headers, "localreel_session").as_deref(),
            Some("abc123")
        );
        assert_eq!(cookie(&headers, "missing"), None);
    }

    #[test]
    fn only_mutating_methods_need_a_csrf_token() {
        assert!(!requires_csrf(&Method::GET));
        assert!(!requires_csrf(&Method::HEAD));
        assert!(requires_csrf(&Method::POST));
        assert!(requires_csrf(&Method::PUT));
        assert!(requires_csrf(&Method::PATCH));
        assert!(requires_csrf(&Method::DELETE));
    }

    #[test]
    fn repeated_failures_block_an_address() {
        let limiter = LoginLimiter::new();
        let ip = "192.168.1.20".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            assert!(limiter.check(ip).is_ok());
            limiter.record_failure(ip);
        }
        assert!(limiter.check(ip).is_err());
        limiter.clear(ip);
        assert!(limiter.check(ip).is_ok());
    }

    #[test]
    fn synthetic_host_management_requires_loopback_peer_and_host() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let lan: IpAddr = "192.168.1.20".parse().unwrap();
        assert!(local_host_management_allowed(
            true,
            Some("127.0.0.1:3101"),
            Some(loopback)
        ));
        assert!(!local_host_management_allowed(
            true,
            Some("127.0.0.1:3101"),
            Some(lan)
        ));
        assert!(!local_host_management_allowed(
            true,
            Some("nas.local:3101"),
            Some(loopback)
        ));
        assert!(!local_host_management_allowed(
            true,
            Some("127.0.0.1:3101"),
            None
        ));
        assert!(local_host_management_allowed(
            false,
            Some("127.0.0.1:3101"),
            None
        ));
    }
}
