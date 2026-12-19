//! Business capability switches for the HTTP adapter (T19).
//!
//! The host still owns the listener and the minimal management endpoints; the
//! account, user-state, history, share and broader business route groups are
//! optional capabilities. A disabled group is refused before authentication or
//! handler policy, so removing an implementation never opens a protected route
//! by falling through to a different identity mode. The legacy JSON shape is
//! preserved: a refusal is the normal `ApiError` envelope with a stable code.

use std::sync::RwLock;

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use localreel_kernel::error::KernelError;
use serde::Serialize;

use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ApiCapabilities {
    pub account: bool,
    pub user_state: bool,
    pub history: bool,
    pub share: bool,
    pub business: bool,
}

impl Default for ApiCapabilities {
    fn default() -> Self {
        Self {
            account: true,
            user_state: true,
            history: true,
            share: true,
            business: true,
        }
    }
}

fn disabled(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "missing" | "none" | "disabled" | "off" | "0" | "false"
            )
        })
        .unwrap_or(false)
}

impl ApiCapabilities {
    /// Explicit server assembly switches; every capability is present by
    /// default so existing deployments/tests keep the old routes.
    pub fn from_env() -> Self {
        Self {
            account: !disabled("LOCALREEL_ACCOUNT_PLUGIN"),
            user_state: !disabled("LOCALREEL_USER_STATE_PLUGIN"),
            history: !disabled("LOCALREEL_HISTORY_PLUGIN"),
            share: !disabled("LOCALREEL_SHARE_PLUGIN"),
            business: !disabled("LOCALREEL_BUSINESS_PLUGIN"),
        }
    }
}

pub type CapabilitySlot = std::sync::Arc<RwLock<ApiCapabilities>>;

/// True when the server was assembled with an external business service owner.
/// Business-table mutations then belong to that plugin; host-side backup
/// import/restore must not open a second writer behind it.
pub fn is_remote_business_owner() -> bool {
    std::env::var("LOCALREEL_BUSINESS_PLUGIN")
        .map(|value| value.trim_start().starts_with("plugin:"))
        .unwrap_or(false)
}

pub fn is_host_management_path(path: &str) -> bool {
    path == "/api/v1/health"
        || path == "/api/v1/desktop/identity"
        || path == "/api/v1/admin/health"
        || path.starts_with("/api/v1/plugins")
        || path.starts_with("/api/v1/plugin-proxy")
        || path.starts_with("/api/v1/plugin-broker/")
}

fn is_share_path(path: &str) -> bool {
    path.starts_with("/api/v1/share/")
        || path.starts_with("/api/v1/shares")
        || (path.starts_with("/api/v1/media/")
            && (path.ends_with("/share") || path.contains("/share/")))
}

fn is_history_path(path: &str) -> bool {
    path.starts_with("/api/v1/history")
}

fn is_user_state_path(path: &str) -> bool {
    path.starts_with("/api/v1/media/") && (path.ends_with("/state") || path.contains("/state/"))
}

fn is_business_path(path: &str) -> bool {
    if path.starts_with("/hls/")
        || path.starts_with("/transcodes/")
        || path.starts_with("/previews/")
        || path.starts_with("/posters/")
        || path.starts_with("/thumbnails/")
    {
        return true;
    }
    if !path.starts_with("/api/v1/") || is_host_management_path(path) {
        return false;
    }
    // Account management and sign-in remain available when only the broader
    // media/business API capability is removed.
    !(path.starts_with("/api/v1/auth/")
        || path.starts_with("/api/v1/users")
        || path == "/api/v1/pairing"
        || path.starts_with("/api/v1/admin/sessions")
        || path.starts_with("/api/v1/admin/devices")
        || path.starts_with("/api/v1/admin/audit")
        || path.starts_with("/api/v1/admin/update")
        || path == "/api/v1/admin/shutdown")
}

/// Return the stable refusal for a removed capability, or `None` when this
/// request may continue. Host management and health are never gated by the
/// optional business/account implementations.
pub fn refusal(capabilities: &ApiCapabilities, path: &str) -> Option<KernelError> {
    if is_host_management_path(path) {
        return None;
    }
    if !capabilities.account {
        return Some(KernelError::Media(format!(
            "account plugin is unavailable (account_unavailable): {path}"
        )));
    }
    if !capabilities.business && is_business_path(path) {
        return Some(KernelError::Media(format!(
            "business capability is unavailable (business_capability_unavailable): {path}"
        )));
    }
    if !capabilities.share && is_share_path(path) {
        return Some(KernelError::Media(format!(
            "share plugin is unavailable (share_capability_unavailable): {path}"
        )));
    }
    if !capabilities.history && is_history_path(path) {
        return Some(KernelError::Media(format!(
            "history plugin is unavailable (history_capability_unavailable): {path}"
        )));
    }
    if !capabilities.user_state && is_user_state_path(path) {
        return Some(KernelError::Media(format!(
            "user-state plugin is unavailable (user_state_capability_unavailable): {path}"
        )));
    }
    None
}

pub fn refusal_code(path: &str, capabilities: &ApiCapabilities) -> Option<&'static str> {
    if !capabilities.account && !is_host_management_path(path) {
        Some("account_unavailable")
    } else if !capabilities.business && is_business_path(path) {
        Some("business_capability_unavailable")
    } else if !capabilities.share && is_share_path(path) {
        Some("share_capability_unavailable")
    } else if !capabilities.history && is_history_path(path) {
        Some("history_capability_unavailable")
    } else if !capabilities.user_state && is_user_state_path(path) {
        Some("user_state_capability_unavailable")
    } else {
        None
    }
}

/// Outermost business capability gate. It runs before `auth::authenticate`, so
/// a removed implementation cannot fall through to the "sign-in off means
/// owner" path and expose a protected resource.
pub async fn gate(
    State(state): State<std::sync::Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let capabilities = *state
        .capabilities
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(code) = refusal_code(&path, &capabilities) {
        return crate::error::ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            code,
            format!("the capability required for {path} is unavailable"),
        )
        .into_response();
    }
    next.run(request).await
}
