//! Per-call authorization: the injectable [`Authorizer`] seam and the
//! built-in in-memory [`GrantTable`].
//!
//! The catalog asks the authorizer on **every** call (and for every
//! dependency candidate it evaluates); authorization decisions are never
//! cached across calls. Revoking a grant therefore takes effect on the next
//! request that has not yet passed its authorization check; calls already
//! in flight are allowed to complete.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::error::CatalogError;
use crate::validate::{check_caller, check_capability_name, check_provider_id};

/// The answer to "may `caller` invoke `capability` (on `provider_id`)?"
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationDecision {
    /// Explicitly allowed.
    Granted,
    /// Explicitly denied by the authorizer.
    Denied,
    /// No grant exists for this caller/capability (or provider scope).
    Unknown,
    /// A grant exists but is expired at the host-supplied time (or the grant
    /// has an expiry and the host supplied no time, which fails closed).
    Expired,
}

impl AuthorizationDecision {
    /// Whether this decision permits an invocation.
    pub fn is_granted(self) -> bool {
        matches!(self, Self::Granted)
    }
}

impl fmt::Display for AuthorizationDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Unknown => "unknown",
            Self::Expired => "expired",
        })
    }
}

/// One authorization question.
///
/// `provider_id` is `Some` whenever the catalog has resolved a concrete
/// provider (all calls and dependency checks); `None` is only used for a
/// capability-wide authorization query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorizationRequest<'a> {
    /// Caller identity the host is acting for.
    pub caller: &'a str,
    /// Capability being invoked.
    pub capability: &'a str,
    /// Concrete provider instance, when known.
    pub provider_id: Option<&'a str>,
    /// Host-supplied time in Unix milliseconds, used for grant expiry.
    pub now_unix_ms: Option<u64>,
}

/// Pluggable authorization seam.
///
/// A host can inject its own implementation with
/// [`CapabilityCatalog::with_authorizer`](crate::CapabilityCatalog::with_authorizer).
/// Implementing only [`Authorizer::decide`] is enough for an external policy
/// engine; the default `grant`/`revoke` implementations report
/// [`CatalogError::AuthorizationUnsupported`], so catalog-side grant/revoke
/// calls only work for authorizers that support them (the built-in
/// [`GrantTable`] does).
///
/// `decide` must be a pure function of the request and the authorizer's own
/// state; the catalog calls it outside any catalog lock and catches panics
/// (mapping them to [`CatalogError::AuthorizerPanicked`]).
pub trait Authorizer: Send + Sync {
    /// Decide one authorization question.
    fn decide(&self, request: &AuthorizationRequest<'_>) -> AuthorizationDecision;

    /// Record a grant. The default implementation rejects the operation with
    /// [`CatalogError::AuthorizationUnsupported`].
    fn grant(&self, grant: Grant) -> Result<(), CatalogError> {
        let _ = grant;
        Err(CatalogError::AuthorizationUnsupported)
    }

    /// Revoke every grant for `caller` + `capability` (all provider scopes).
    /// Returns whether anything was revoked.
    fn revoke(&self, caller: &str, capability: &str) -> Result<bool, CatalogError> {
        let _ = (caller, capability);
        Err(CatalogError::AuthorizationUnsupported)
    }

    /// Revoke the provider-scoped grant for `caller` + `capability` +
    /// `provider_id`. Returns whether anything was revoked.
    fn revoke_provider(
        &self,
        caller: &str,
        capability: &str,
        provider_id: &str,
    ) -> Result<bool, CatalogError> {
        let _ = (caller, capability, provider_id);
        Err(CatalogError::AuthorizationUnsupported)
    }
}

/// A grant entry: caller + capability (+ optional provider scope) with an
/// optional expiry.
///
/// A grant with `provider_id: None` applies to every provider of the
/// capability; a provider-scoped grant is more specific and takes precedence
/// over the capability-wide grant for that provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// Caller identity the grant is for.
    pub caller: String,
    /// Capability that is granted.
    pub capability: String,
    /// Optional provider scope; `None` grants the capability on every
    /// provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Optional expiry in Unix milliseconds. When set, the host must supply
    /// `now_unix_ms` at call time; at `now >= expires_at_unix_ms` (or with no
    /// time supplied) the grant is reported as
    /// [`AuthorizationDecision::Expired`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
}

impl Grant {
    /// Build a capability-wide grant without expiry.
    pub fn new(caller: impl Into<String>, capability: impl Into<String>) -> Self {
        Self {
            caller: caller.into(),
            capability: capability.into(),
            provider_id: None,
            expires_at_unix_ms: None,
        }
    }

    /// Scope this grant to one provider id.
    pub fn for_provider(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    /// Give this grant an expiry in Unix milliseconds.
    pub fn expires_at(mut self, unix_ms: u64) -> Self {
        self.expires_at_unix_ms = Some(unix_ms);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GrantKey {
    caller: String,
    capability: String,
    provider_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct GrantEntry {
    expires_at_unix_ms: Option<u64>,
}

impl GrantEntry {
    fn evaluate(self, now_unix_ms: Option<u64>) -> AuthorizationDecision {
        match self.expires_at_unix_ms {
            None => AuthorizationDecision::Granted,
            Some(expires) => match now_unix_ms {
                Some(now) if now < expires => AuthorizationDecision::Granted,
                // At or after the expiry, and when the host supplies no time
                // (fail closed), the grant is expired.
                _ => AuthorizationDecision::Expired,
            },
        }
    }
}

/// Built-in in-memory grant table.
///
/// Tracks explicit grants keyed by `(caller, capability, optional provider)`.
/// It is `Send + Sync`, uses only an internal `RwLock`, and performs no I/O,
/// clock reads or randomness: expiry is evaluated against the host-supplied
/// `now_unix_ms`.
#[derive(Debug, Default)]
pub struct GrantTable {
    grants: RwLock<BTreeMap<GrantKey, GrantEntry>>,
}

impl GrantTable {
    /// Create an empty grant table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a grant (replacing any existing grant for the same key).
    pub fn grant(&self, grant: Grant) -> Result<(), CatalogError> {
        check_caller(&grant.caller)?;
        check_capability_name(&grant.capability)?;
        if let Some(provider_id) = &grant.provider_id {
            check_provider_id(provider_id)?;
        }
        let key = GrantKey {
            caller: grant.caller,
            capability: grant.capability,
            provider_id: grant.provider_id,
        };
        let entry = GrantEntry {
            expires_at_unix_ms: grant.expires_at_unix_ms,
        };
        self.grants
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, entry);
        Ok(())
    }

    /// Revoke every grant for `caller` + `capability`, across provider scopes.
    /// Returns whether at least one grant was removed.
    pub fn revoke(&self, caller: &str, capability: &str) -> Result<bool, CatalogError> {
        check_caller(caller)?;
        check_capability_name(capability)?;
        let mut grants = self
            .grants
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = grants.len();
        grants.retain(|key, _| !(key.caller == caller && key.capability == capability));
        Ok(grants.len() != before)
    }

    /// Revoke the provider-scoped grant for `caller` + `capability` +
    /// `provider_id`. A capability-wide grant is left untouched, so if one is
    /// in effect it applies again for that provider afterwards; to deny one
    /// provider under a capability-wide grant, revoke the wide grant and
    /// re-grant the providers that remain allowed. Returns whether a
    /// provider-scoped grant was removed.
    pub fn revoke_provider(
        &self,
        caller: &str,
        capability: &str,
        provider_id: &str,
    ) -> Result<bool, CatalogError> {
        check_caller(caller)?;
        check_capability_name(capability)?;
        check_provider_id(provider_id)?;
        let key = GrantKey {
            caller: caller.to_string(),
            capability: capability.to_string(),
            provider_id: Some(provider_id.to_string()),
        };
        Ok(self
            .grants
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key)
            .is_some())
    }

    /// Decide one authorization question against the grant table.
    ///
    /// A provider-scoped grant (when `request.provider_id` is `Some`) takes
    /// precedence over a capability-wide grant for that provider. A
    /// capability-wide query (`provider_id: None`) only consults the
    /// capability-wide grant.
    pub fn decide(&self, request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        let grants = self
            .grants
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(provider_id) = request.provider_id {
            let scoped = GrantKey {
                caller: request.caller.to_string(),
                capability: request.capability.to_string(),
                provider_id: Some(provider_id.to_string()),
            };
            if let Some(entry) = grants.get(&scoped) {
                return entry.evaluate(request.now_unix_ms);
            }
        }
        let wide = GrantKey {
            caller: request.caller.to_string(),
            capability: request.capability.to_string(),
            provider_id: None,
        };
        match grants.get(&wide) {
            Some(entry) => entry.evaluate(request.now_unix_ms),
            None => AuthorizationDecision::Unknown,
        }
    }

    /// Number of stored grants.
    pub fn len(&self) -> usize {
        self.grants
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether the table holds no grants.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Authorizer for GrantTable {
    fn decide(&self, request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        GrantTable::decide(self, request)
    }

    fn grant(&self, grant: Grant) -> Result<(), CatalogError> {
        GrantTable::grant(self, grant)
    }

    fn revoke(&self, caller: &str, capability: &str) -> Result<bool, CatalogError> {
        GrantTable::revoke(self, caller, capability)
    }

    fn revoke_provider(
        &self,
        caller: &str,
        capability: &str,
        provider_id: &str,
    ) -> Result<bool, CatalogError> {
        GrantTable::revoke_provider(self, caller, capability, provider_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request<'a>(
        caller: &'a str,
        capability: &'a str,
        provider_id: Option<&'a str>,
        now: Option<u64>,
    ) -> AuthorizationRequest<'a> {
        AuthorizationRequest {
            caller,
            capability,
            provider_id,
            now_unix_ms: now,
        }
    }

    #[test]
    fn grants_and_revocations_are_scoped_by_caller_and_provider() {
        let table = GrantTable::new();
        assert!(table.is_empty());

        table.grant(Grant::new("alice", "media.play")).unwrap();
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p1"), None)),
            AuthorizationDecision::Granted
        );
        assert_eq!(
            table.decide(&request("bob", "media.play", Some("p1"), None)),
            AuthorizationDecision::Unknown
        );
        assert_eq!(
            table.decide(&request("alice", "media.play", None, None)),
            AuthorizationDecision::Granted
        );

        // A provider-scoped grant takes precedence over the wide grant.
        table
            .grant(Grant::new("alice", "media.play").for_provider("p1"))
            .unwrap();
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p1"), None)),
            AuthorizationDecision::Granted
        );
        assert!(table.revoke_provider("alice", "media.play", "p1").unwrap());
        assert!(!table.revoke_provider("alice", "media.play", "p1").unwrap());
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p1"), None)),
            AuthorizationDecision::Granted
        );

        // Revoking the capability removes every provider scope.
        assert!(table.revoke("alice", "media.play").unwrap());
        assert!(!table.revoke("alice", "media.play").unwrap());
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p1"), None)),
            AuthorizationDecision::Unknown
        );
        assert!(table.is_empty());
    }

    #[test]
    fn a_scoped_grant_overrides_the_wide_grant_even_when_expired() {
        let table = GrantTable::new();
        table.grant(Grant::new("alice", "media.play")).unwrap();
        table
            .grant(
                Grant::new("alice", "media.play")
                    .for_provider("p1")
                    .expires_at(1_000),
            )
            .unwrap();
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p1"), Some(999))),
            AuthorizationDecision::Granted
        );
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p1"), Some(1_000))),
            AuthorizationDecision::Expired
        );
        // p2 still uses the wide grant.
        assert_eq!(
            table.decide(&request("alice", "media.play", Some("p2"), Some(1_000))),
            AuthorizationDecision::Granted
        );
    }

    #[test]
    fn expiring_grants_need_host_time_and_fail_closed_without_it() {
        let table = GrantTable::new();
        table
            .grant(Grant::new("alice", "media.play").expires_at(500))
            .unwrap();
        assert_eq!(
            table.decide(&request("alice", "media.play", None, Some(499))),
            AuthorizationDecision::Granted
        );
        assert_eq!(
            table.decide(&request("alice", "media.play", None, Some(500))),
            AuthorizationDecision::Expired
        );
        assert_eq!(
            table.decide(&request("alice", "media.play", None, None)),
            AuthorizationDecision::Expired
        );
    }

    #[test]
    fn invalid_grant_inputs_are_rejected_structurally() {
        let table = GrantTable::new();
        assert!(matches!(
            table.grant(Grant::new("", "media.play")),
            Err(CatalogError::InvalidCaller { .. })
        ));
        assert!(matches!(
            table.grant(Grant::new("alice", "media")),
            Err(CatalogError::InvalidCapabilityName { .. })
        ));
        assert!(matches!(
            table.grant(Grant::new("alice", "media.play").for_provider("Bad")),
            Err(CatalogError::InvalidProviderId { .. })
        ));
        assert!(matches!(
            table.revoke("alice", "not a capability"),
            Err(CatalogError::InvalidCapabilityName { .. })
        ));
        assert!(table.is_empty());
    }
}
