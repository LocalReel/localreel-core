//! Host-injected authorization policy.

use crate::host::HostError;

/// Host-owned authorization policy for capabilities.
///
/// The runtime provides no permissive default: every host-mediated call and
/// resource operation invokes [`AuthorizationPolicy::check`], and explicit
/// [`AuthorizationPolicy::grant`] / [`AuthorizationPolicy::revoke`] operations
/// are delegated to this policy. Callers implement default-deny and any
/// persistence; errors returned by the policy are passed through unchanged.
///
/// Note that Kernway currently has no per-call authorization hook for calls
/// made directly between plugins via `ctx.service::<T>()`; this policy governs
/// calls that go through [`crate::CoreHost::call`] and the resource methods.
pub trait AuthorizationPolicy: Send + Sync {
    /// Return `Ok(())` when `caller` may use `capability`, otherwise an error.
    fn check(&self, caller: &str, capability: &str) -> Result<(), HostError>;

    /// Grant `capability` to `caller`.
    fn grant(&self, caller: &str, capability: &str) -> Result<(), HostError>;

    /// Revoke `capability` from `caller`.
    fn revoke(&self, caller: &str, capability: &str) -> Result<(), HostError>;
}
