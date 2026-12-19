//! Public business-service contract for T19.
//!
//! A `service` sidecar declares one endpoint and serves `POST /v1/business/call`
//! with a JSON `{method, params}` request. The host and plugin share only this
//! versioned envelope plus the domain DTOs they already serialize; no SQLite
//! handle or private table is shared over the boundary. The token is the
//! per-launch host token passed by the plugin runtime and must be echoed in
//! `X-LocalReel-Token`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use localreel_kernel::error::{KernelError, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const BUSINESS_CAPABILITY_VERSION: &str = "1.0.0";
pub const BUSINESS_RPC_PATH: &str = "/v1/business/call";
pub const BUSINESS_HEALTH_PATH: &str = "/v1/health";

#[derive(Clone)]
pub struct BusinessEndpoint {
    /// Resolved on every call: the plugin runtime assigns a fresh port and
    /// launch token on each generation/restart. A startup snapshot would go
    /// stale after a live `restart`/replacement even though the plugin is
    /// healthy again.
    resolver: Arc<dyn Fn() -> Option<(SocketAddr, String)> + Send + Sync>,
}

impl std::fmt::Debug for BusinessEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BusinessEndpoint(dynamic)")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub version: String,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub ok: bool,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_kind: Option<String>,
}

impl BusinessEndpoint {
    pub fn from_parts(address: SocketAddr, token: String) -> Self {
        Self {
            resolver: Arc::new(move || Some((address, token.clone()))),
        }
    }

    pub fn from_resolver<F>(resolver: F) -> Self
    where
        F: Fn() -> Option<(SocketAddr, String)> + Send + Sync + 'static,
    {
        Self {
            resolver: Arc::new(resolver),
        }
    }

    fn resolve(&self) -> Result<(SocketAddr, String)> {
        (self.resolver)().ok_or_else(|| {
            KernelError::StorageUnavailable("business plugin is not running".to_string())
        })
    }

    pub fn call_typed<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
    ) -> Result<R> {
        let value = self.call_value(method, params)?;
        serde_json::from_value(value).map_err(|error| {
            KernelError::Config(format!(
                "business plugin returned an invalid {method} result: {error}"
            ))
        })
    }

    pub fn call_value<P: Serialize>(&self, method: &str, params: P) -> Result<Value> {
        let (address, token) = self.resolve()?;
        let base_url = format!("http://{address}");
        let request = RpcRequest {
            version: BUSINESS_CAPABILITY_VERSION.to_string(),
            method: method.to_string(),
            params: serde_json::to_value(params)
                .map_err(|error| KernelError::Config(error.to_string()))?,
        };
        let response = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(3))
            .timeout_read(Duration::from_secs(15))
            .timeout_write(Duration::from_secs(5))
            .build()
            .post(&format!("{base_url}{BUSINESS_RPC_PATH}"))
            .set("X-LocalReel-Token", &token)
            .set("Content-Type", "application/json")
            .send_string(&serde_json::to_string(&request).map_err(|error| {
                KernelError::Config(format!("cannot encode business request: {error}"))
            })?);
        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::Status(code, _)) => {
                return Err(KernelError::StorageUnavailable(format!(
                    "business plugin answered HTTP {code}"
                )))
            }
            Err(error) => {
                return Err(KernelError::StorageUnavailable(format!(
                    "business plugin is unavailable: {error}"
                )))
            }
        };
        let text = response
            .into_string()
            .map_err(|error| KernelError::Config(format!("cannot read business reply: {error}")))?;
        let envelope: RpcResponse = serde_json::from_str(&text).map_err(|error| {
            KernelError::Config(format!("business plugin returned invalid JSON: {error}"))
        })?;
        if envelope.ok {
            return Ok(envelope.result.unwrap_or(Value::Null));
        }
        let message = envelope
            .error
            .unwrap_or_else(|| "business plugin call failed".to_string());
        Err(match envelope.error_kind.as_deref() {
            Some("invalid_input") => KernelError::InvalidInput(message),
            Some("permission_denied") => KernelError::PermissionDenied(message),
            Some("not_found") => KernelError::NotFound(message),
            Some("conflict") => KernelError::Conflict(message),
            Some("storage_unavailable") => KernelError::StorageUnavailable(message),
            Some("storage") => KernelError::Storage(message),
            _ => KernelError::Media(message),
        })
    }

    pub fn empty_params() -> Value {
        json!([])
    }
}

pub fn error_kind(error: &KernelError) -> &'static str {
    match error {
        KernelError::InvalidInput(_) => "invalid_input",
        KernelError::PermissionDenied(_) => "permission_denied",
        KernelError::NotFound(_) => "not_found",
        KernelError::Conflict(_) => "conflict",
        KernelError::StorageUnavailable(_) => "storage_unavailable",
        KernelError::Storage(_) => "storage",
        _ => "internal",
    }
}

pub fn ok_response<T: Serialize>(result: T) -> RpcResponse {
    match serde_json::to_value(result) {
        Ok(value) => RpcResponse {
            ok: true,
            result: Some(value),
            error: None,
            error_kind: None,
        },
        Err(error) => RpcResponse {
            ok: false,
            result: None,
            error: Some(error.to_string()),
            error_kind: Some("internal".to_string()),
        },
    }
}

pub fn error_response(error: &KernelError) -> RpcResponse {
    RpcResponse {
        ok: false,
        result: None,
        error: Some(error.to_string()),
        error_kind: Some(error_kind(error).to_string()),
    }
}
