//! Pure install/activation trust gate and grant-time permission scope
//! revalidation (T15/15e, T17 prerequisite).
//!
//! This module adds the policy layer a host calls **before** installing or
//! activating a package, and **before** writing a permission grant. It performs
//! no I/O, opens no database, uses no network and reads no clock: the caller
//! supplies the parsed package, the environment snapshot and optional
//! [`Trust`] material (including `now`), so the same inputs always give the
//! same decision.
//!
//! The gate builds on [`preview_with_trust`] without changing it:
//!
//! - the preview status must be `applicable`; blocked and not-applicable
//!   previews are rejected with the preview's own stable reason codes;
//! - unified packages require a `verified` signature by default and reject
//!   `unverified`/`invalid`/`key_unknown`/`key_revoked`/`key_expired` and
//!   publisher mismatches;
//! - a trusted key for the expected publisher that carries `not_after`
//!   requires `Trust.now` by default (preview itself still treats a missing
//!   `now` as "expiry not evaluated" so its existing deterministic behavior is
//!   untouched); `not_after <= now` is expired and `now = not_after - 1` is
//!   active, matching the old `is_active_at`; revoked keys never verify;
//! - added permissions require `confirmed = true`;
//! - legacy packages (`not_applicable_legacy`) follow the old policy when
//!   `allow_legacy` is true and are rejected when it is false; their own old
//!   signer/loader policy is not replaced here.
//!
//! This is a library policy only: it never grants, revokes, installs or
//! records anything. The host remains responsible for the ledger write, and
//! must use [`revalidate_grant_scope`] (or
//! [`declared_permission_matches`]) before writing a grant so the recorded
//! scope is materialized and matches the declared permission identity.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PackageError, Result};
use crate::preview::{
    preview_with_trust, Environment, Preview, PreviewStatus, SignatureStatus, Trust,
};
use crate::scope::{
    canonical_scope_digest, is_scoped_capability, materialize_capability_scope_in,
    permission_scope_digest_in,
};
use crate::{PackageFormat, ParsedPackage};

/// Policy switches for the install/activation trust gate.
///
/// `Default` is the secure default used by hosts that do not opt out:
/// verified signatures required, legacy packages allowed, and `Trust.now`
/// required whenever an expected publisher key carries `not_after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustGatePolicy {
    /// Unified packages must carry a signature verified by a trusted active key
    /// (default `true`).
    ///
    /// When set to `false`, a unified package that previews as `unverified`
    /// (no trust material or no detached signature) is allowed. Negative
    /// verification results still reject: `invalid`, `key_unknown`,
    /// `key_revoked`, `key_expired` and `publisher_mismatch` block the preview
    /// and are always reported as gate reasons.
    pub require_verified_signature: bool,
    /// Allow legacy `.lrplug`/`.lrexp` packages (`not_applicable_legacy`) to
    /// pass the gate without a new-format signature (default `true`).
    ///
    /// Legacy packages keep their old loader policy; this library only refuses
    /// them when this switch is `false`. Preview status and permission
    /// confirmation still apply.
    pub allow_legacy: bool,
    /// Reject a unified package when a trusted key for the expected publisher
    /// carries `not_after` and `Trust.now` is missing (default `true`).
    ///
    /// With `false`, the gate inherits preview's behavior: a missing `now`
    /// means expiry is not evaluated. Revoked keys never pass in either mode.
    pub require_trust_now_for_expiry: bool,
}

impl Default for TrustGatePolicy {
    fn default() -> Self {
        Self {
            require_verified_signature: true,
            allow_legacy: true,
            require_trust_now_for_expiry: true,
        }
    }
}

/// Outcome of the pure trust gate.
///
/// `allowed` is true exactly when `reasons` is empty. `reasons` is sorted,
/// unique and uses stable codes:
///
/// - `digest_mismatch`: whole-package pin does not match (no preview exists);
/// - preview reason codes (`permission_denied`, `conflict`,
///   `dependency_cycle`, `provider_choice_required`,
///   `missing_required_capability`, `no_matching_variant`,
///   `ambiguous_candidates`, `publisher_mismatch`, `digest_changed`,
///   `signature_invalid`, `signature_key_unknown`, `signature_key_revoked`,
///   `signature_key_expired`);
/// - `not_applicable`: preview status is `not_applicable`;
/// - `permissions_unconfirmed`: the package adds permissions and
///   `confirmed = false`;
/// - `signature_unverified`: unified package without a verified signature
///   (when `require_verified_signature` is true);
/// - `trust_now_missing`: an expected publisher key carries `not_after` and
///   `Trust.now` is missing (when `require_trust_now_for_expiry` is true);
/// - `legacy_not_allowed`: legacy package and `allow_legacy = false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustGateDecision {
    /// Whether the host may proceed with install/activation.
    pub allowed: bool,
    /// Stable sorted rejection reason codes; empty when allowed.
    pub reasons: Vec<String>,
    /// Preview report used for the decision.
    ///
    /// `None` only for a whole-package pin mismatch (`digest_mismatch`), where
    /// [`preview_with_trust`] returns `Err` before building a report.
    pub preview: Option<Preview>,
}

/// Evaluate the pure install/activation trust gate.
///
/// The host calls this before installing or activating `package` (same inputs
/// for both steps) and only proceeds when [`TrustGateDecision::allowed`] is
/// true. `confirmed` records whether the user already confirmed the added
/// permissions shown by the preview; when `false`, any entry in
/// `preview.permissions.added` rejects the package with
/// `permissions_unconfirmed`.
///
/// The function makes no I/O, DB, network or clock calls. Validation failures
/// from the preview other than the whole-package pin mismatch (`digest_mismatch`
/// becomes a rejection reason) are returned as `Err`.
pub fn evaluate_trust_gate(
    package: &ParsedPackage,
    environment: &Environment,
    trust: Option<&Trust>,
    confirmed: bool,
    policy: &TrustGatePolicy,
) -> Result<TrustGateDecision> {
    let preview = match preview_with_trust(package, environment, trust) {
        Ok(preview) => preview,
        Err(error) if error.code == "digest_mismatch" => {
            return Ok(TrustGateDecision {
                allowed: false,
                reasons: vec!["digest_mismatch".to_string()],
                preview: None,
            });
        }
        Err(error) => return Err(error),
    };

    let mut reasons: BTreeSet<String> = BTreeSet::new();

    // 1. Only an `applicable` preview may activate; reuse the preview's stable
    //    blocked reason codes.
    match preview.status {
        PreviewStatus::Applicable => {}
        PreviewStatus::Blocked => {
            if preview.blocked_reasons.is_empty() {
                reasons.insert("blocked".to_string());
            } else {
                reasons.extend(preview.blocked_reasons.iter().cloned());
            }
        }
        PreviewStatus::NotApplicable => {
            reasons.insert("not_applicable".to_string());
            reasons.extend(preview.blocked_reasons.iter().cloned());
        }
    }

    // 2. New permissions must be confirmed by the user; the gate never grants.
    if !confirmed && !preview.permissions.added.is_empty() {
        reasons.insert("permissions_unconfirmed".to_string());
    }

    // 3. Package-family trust policy.
    match package.format {
        PackageFormat::Unified => {
            if policy.require_trust_now_for_expiry {
                if let Some(trust) = trust {
                    if trust.now.is_none() {
                        let expected_publisher =
                            trust.publisher.as_deref().or(package.publisher.as_deref());
                        let needs_now = expected_publisher.is_some_and(|publisher| {
                            trust
                                .keys
                                .iter()
                                .any(|key| key.not_after.is_some() && key.publisher == publisher)
                        });
                        if needs_now {
                            reasons.insert("trust_now_missing".to_string());
                        }
                    }
                }
            }
            match preview.package.signature {
                SignatureStatus::Verified => {}
                SignatureStatus::Unverified => {
                    if policy.require_verified_signature {
                        reasons.insert("signature_unverified".to_string());
                    }
                }
                SignatureStatus::Invalid => {
                    reasons.insert("signature_invalid".to_string());
                }
                SignatureStatus::KeyUnknown => {
                    reasons.insert("signature_key_unknown".to_string());
                }
                SignatureStatus::KeyRevoked => {
                    reasons.insert("signature_key_revoked".to_string());
                }
                SignatureStatus::KeyExpired => {
                    reasons.insert("signature_key_expired".to_string());
                }
                SignatureStatus::NotApplicableLegacy => {
                    if !policy.allow_legacy {
                        reasons.insert("legacy_not_allowed".to_string());
                    }
                }
            }
        }
        PackageFormat::LegacyPlugin | PackageFormat::LegacyExperience => {
            if !policy.allow_legacy {
                reasons.insert("legacy_not_allowed".to_string());
            }
        }
    }

    let reasons: Vec<String> = reasons.into_iter().collect();
    let allowed = reasons.is_empty();
    Ok(TrustGateDecision {
        allowed,
        reasons,
        preview: Some(preview),
    })
}

/// Full identity of one declared permission, as used by preview and grants.
///
/// `component` is the full component identity `<package>/<component>`; `name`
/// is the permission name; `scope_digest` is the materialized old-ledger scope
/// digest (empty for scope-less baseline/consent permissions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionIdentity {
    /// Full component identity `<package>/<component>`.
    pub component: String,
    /// Permission name.
    pub name: String,
    /// Materialized scope digest, or empty when the permission has no scope.
    pub scope_digest: String,
}

/// Result of revalidating a grant request against the declared permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevalidatedGrant {
    /// Declared identity the request matched (full component identity, name and
    /// materialized scope digest).
    pub identity: PermissionIdentity,
    /// Materialized scope with defaults applied; `None` for scope-less
    /// permissions.
    pub scope: Option<Value>,
}

impl RevalidatedGrant {
    /// Materialized scope digest; equals `identity.scope_digest`.
    pub fn scope_digest(&self) -> &str {
        &self.identity.scope_digest
    }
}

/// Compute the declared identity of one permission on a package component.
///
/// Error codes: `component_not_found` when the package has no such component,
/// `permission_not_declared` when the component does not declare the
/// permission, and the scope validation codes (`invalid_scope`,
/// `unknown_field`) if a hand-built package carries an invalid declared scope.
pub fn declared_permission_identity(
    package: &ParsedPackage,
    component_id: &str,
    permission_name: &str,
) -> Result<PermissionIdentity> {
    let component = package
        .components
        .iter()
        .find(|component| component.id == component_id)
        .ok_or_else(|| {
            PackageError::new(
                "component_not_found",
                format!("package {:?} has no component {component_id:?}", package.id),
            )
        })?;
    let declared = component
        .permissions
        .iter()
        .find(|permission| permission.name == permission_name)
        .ok_or_else(|| {
            PackageError::new(
                "permission_not_declared",
                format!(
                    "component {component_id:?} of package {:?} does not declare permission {permission_name:?}",
                    package.id
                ),
            )
        })?;
    let scope_digest = permission_scope_digest_in(
        declared,
        &format!("component {component_id:?} permission {permission_name:?}"),
    )?;
    Ok(PermissionIdentity {
        component: format!("{}/{component_id}", package.id),
        name: permission_name.to_string(),
        scope_digest,
    })
}

/// Revalidate and materialize a grant's scope, and require it to match the
/// permission identity declared by the package.
///
/// Hosts call this before writing a grant or starting brokered execution:
///
/// - `scope` is validated with the same schemas, defaults, limits and digest as
///   preview and the old `localreel-plugin` ledger;
/// - controlled tool capabilities require a present, valid scope (a missing or
///   `null` scope is rejected with `invalid_scope`; unknown fields with
///   `unknown_field`) and return the materialized scope plus its digest;
/// - scope-less baseline/consent permissions accept an absent/`null` scope
///   (digest `""`) and reject a scope object with `invalid_scope`;
/// - a scope whose materialized digest differs from the declared permission
///   identity is rejected with `scope_mismatch`; an undeclared permission or
///   component is rejected with `permission_not_declared`/`component_not_found`.
///
/// The caller must use only the returned materialized scope / digest for the
/// ledger write so defaults are never recorded unmaterialized.
pub fn revalidate_grant_scope(
    package: &ParsedPackage,
    component_id: &str,
    permission_name: &str,
    scope: Option<&Value>,
) -> Result<RevalidatedGrant> {
    let identity = declared_permission_identity(package, component_id, permission_name)?;
    let context = format!(
        "grant scope for {} permission {permission_name:?}",
        identity.component
    );
    let (materialized, digest) = materialize_grant_scope(permission_name, scope, &context)?;
    if digest != identity.scope_digest {
        return Err(PackageError::new(
            "scope_mismatch",
            format!(
                "{context} does not match the declared permission identity: declared digest {}, requested digest {digest}",
                identity.scope_digest
            ),
        ));
    }
    Ok(RevalidatedGrant {
        identity,
        scope: materialized,
    })
}

/// Whether a well-formed grant request matches the declared permission
/// identity.
///
/// Returns `Ok(true)` when the materialized scope digest equals the declared
/// digest, `Ok(false)` when the scope is well-formed but differs
/// (`scope_mismatch`), and `Err` when the component/permission is undeclared
/// or the scope itself is malformed (`invalid_scope`/`unknown_field`).
pub fn declared_permission_matches(
    package: &ParsedPackage,
    component_id: &str,
    permission_name: &str,
    scope: Option<&Value>,
) -> Result<bool> {
    match revalidate_grant_scope(package, component_id, permission_name, scope) {
        Ok(_) => Ok(true),
        Err(error) if error.code == "scope_mismatch" => Ok(false),
        Err(error) => Err(error),
    }
}

fn materialize_grant_scope(
    permission_name: &str,
    scope: Option<&Value>,
    context: &str,
) -> Result<(Option<Value>, String)> {
    if is_scoped_capability(permission_name) {
        let materialized = materialize_capability_scope_in(permission_name, scope, context)?;
        let digest = canonical_scope_digest(&materialized);
        Ok((Some(materialized), digest))
    } else if scope.is_none_or(Value::is_null) {
        Ok((None, String::new()))
    } else {
        Err(PackageError::new(
            "invalid_scope",
            format!("{context}: permission {permission_name:?} does not accept a scope"),
        ))
    }
}
