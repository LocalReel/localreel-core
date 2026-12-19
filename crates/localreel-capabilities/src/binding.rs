//! The callable seam a provider instance binds to.
//!
//! The catalog never interprets a payload or owns a provider's process; it
//! only hands a [`ProviderRequest`] to the bound [`ProviderBinding`] after
//! resolution, authorization, generation and dependency checks have passed,
//! and maps the result back. A binding is immutable for the lifetime of one
//! generation (`Arc<dyn ProviderBinding>`); replacing or disabling a provider
//! only changes catalog routing.

use serde::{Deserialize, Serialize};

use crate::error::ProviderError;

/// A generic host-mediated call delivered to a provider binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequest {
    /// Capability being invoked (already validated and resolved).
    pub capability: String,
    /// Provider-defined operation/action name.
    pub operation: String,
    /// Opaque JSON payload (may be `serde_json::Value::Null`).
    #[serde(default)]
    pub payload: serde_json::Value,
}

impl ProviderRequest {
    /// Build a provider request.
    pub fn new(
        capability: impl Into<String>,
        operation: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            capability: capability.into(),
            operation: operation.into(),
            payload,
        }
    }
}

/// The callable half of a provider registration.
///
/// Implementations must be `Send + Sync`; the catalog calls them without
/// holding any lock and wraps the call in `catch_unwind`, so a panicking
/// binding is converted to [`crate::CatalogError::ProviderPanicked`] and does
/// not poison catalog state or block other providers.
///
/// A blanket implementation covers closures of the shape
/// `Fn(&ProviderRequest) -> Result<serde_json::Value, ProviderError> + Send + Sync`.
pub trait ProviderBinding: Send + Sync {
    /// Invoke the provider. `Err` is reported as
    /// [`crate::CatalogError::ProviderError`]; `Ok` is returned in
    /// [`crate::CallOutcome::value`].
    fn invoke(&self, request: &ProviderRequest) -> Result<serde_json::Value, ProviderError>;
}

impl<F> ProviderBinding for F
where
    F: Fn(&ProviderRequest) -> Result<serde_json::Value, ProviderError> + Send + Sync,
{
    fn invoke(&self, request: &ProviderRequest) -> Result<serde_json::Value, ProviderError> {
        self(request)
    }
}

/// Extract a bounded, deterministic message from a caught panic payload.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let raw = if let Some(text) = payload.downcast_ref::<&'static str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_string()
    };
    raw.chars().take(512).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closures_implement_the_binding_trait() {
        let binding =
            |request: &ProviderRequest| Ok(serde_json::json!({"echo": request.operation}));
        let request = ProviderRequest::new("media.play", "probe", serde_json::json!({"id": 7}));
        let value = binding.invoke(&request).unwrap();
        assert_eq!(value["echo"], "probe");
    }

    #[test]
    fn panic_messages_are_bounded_strings() {
        let long = "x".repeat(600);
        let payload: Box<dyn std::any::Any + Send> = Box::new(long);
        assert_eq!(panic_message(payload.as_ref()).chars().count(), 512);

        let payload: Box<dyn std::any::Any + Send> = Box::new(7_u32);
        assert_eq!(panic_message(payload.as_ref()), "non-string panic payload");
    }
}
