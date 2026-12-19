//! Host-environment inputs, trust inputs and the side-effect-free preview.
//!
//! [`preview`] / [`preview_with_trust`] only read the already-parsed package
//! and the supplied environment (and optional trust material). They never
//! extract files, run programs, open sockets, write configuration or touch a
//! database, and they never grant a permission: the report lists what would be
//! added/existing/removed and whether confirmation is required.
//!
//! The report shape, field order and reason codes are part of the preview contract.
//! Every vector is sorted on a stable key, so the same package bytes,
//! environment snapshot and trust input serialize to byte-identical JSON.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize};

use localreel_experience::semver::{Range, Version};

use crate::error::{PackageError, Result};
use crate::model::{Component, Permission, Requirement, Role, RuntimeKind};
use crate::{LegacyInfo, PackageFormat, ParsedPackage};

/// Default `subject`, `source` and `device` when the snapshot omits them.
const DEFAULT_IDENTITY: &str = "local";

/// Default reason priority when one component has several problems.
///
/// `rejected[].reason` and `skipped[].reason` hold one stable primary reason;
/// `blocked_reasons` and `dependencies` still list every diagnostic.
const FAILURE_PRIORITY: &[&str] = &[
    "permission_denied",
    "conflict",
    "dependency_cycle",
    "provider_choice_required",
    "missing_required_capability",
];

fn default_local() -> String {
    DEFAULT_IDENTITY.to_string()
}

fn default_true() -> bool {
    true
}

fn effective_identity(value: &str) -> &str {
    if value.is_empty() {
        DEFAULT_IDENTITY
    } else {
        value
    }
}

// ------------------------------------------------------------ input model --

/// A capability already present in the environment (host or paired service) or
/// provided by an installed component.
///
/// The candidate snapshot writes `host_capabilities` entries as
/// `{ "name": ..., "version": ... }` while `provides` uses `capability`; both
/// spellings are accepted and `capability` is the canonical field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityProvider {
    /// Capability name.
    #[serde(alias = "name")]
    pub capability: String,
    /// Provided version.
    pub version: String,
    /// Optional provider identity (for example `remote.pc` for a paired
    /// service). Used as the provider label in dependency reports and provider
    /// preferences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// One component of an installed package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledComponent {
    /// Component id inside the installed package.
    pub id: String,
    /// Whether this component is currently active.
    #[serde(default = "default_true")]
    pub active: bool,
    /// Capabilities this installed component provides.
    #[serde(default)]
    pub provides: Vec<CapabilityProvider>,
}

/// An installed package, as read by preview.
///
/// The candidate form is
/// `{ "package": "strm", "version": "0.1.0", "publisher": null, "legacy":
/// "plugin/v1", "components": [ ... ] }`; the older flat form
/// `{ "id": "strm", "version": "0.1.0", "provides": [ ... ] }` is still
/// accepted. `package` and `id` are aliases. When `components` is non-empty
/// only its active components count as providers; an entry without components
/// is treated as one active package-level provider list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledPackage {
    /// Installed package id (`package` is accepted as an alias).
    #[serde(alias = "package")]
    pub id: String,
    /// Installed version.
    #[serde(default)]
    pub version: String,
    /// Publisher recorded when the package was installed, when known.
    #[serde(default)]
    pub publisher: Option<String>,
    /// Legacy family marker (for example `plugin/v1`), informational.
    #[serde(default)]
    pub legacy: Option<String>,
    /// Whole-package SHA-256 recorded when the package was installed, when
    /// known. Used to detect `digest_changed` for the same version.
    #[serde(default)]
    pub digest: Option<String>,
    /// Installed components (candidate form).
    #[serde(default)]
    pub components: Vec<InstalledComponent>,
    /// Flat provider list (older shorthand form).
    #[serde(default)]
    pub provides: Vec<CapabilityProvider>,
}

/// A permission grant recorded in the environment.
///
/// The candidate structured form is
/// `{ "subject": "alice", "source": "local", "device": "device-1",
/// "component": "pkg/component", "permission": "storage:read",
/// "scope_digest": "" }`. The old shorthand `"history.record"` is still
/// accepted and matches by permission name for any component/scope (it was
/// recorded before component identities existed). A structured grant with an
/// empty `component` behaves like the shorthand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    /// Subject the grant was issued to (defaults to `local`).
    pub subject: String,
    /// Source the grant was issued for (defaults to `local`).
    pub source: String,
    /// Device the grant was issued on (defaults to `local`).
    pub device: String,
    /// Full component identity `<package>/<component>`; `None` matches any
    /// component by permission name (old shorthand compatibility).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Permission name.
    pub permission: String,
    /// Canonical scope digest for the permission identity, or empty when the
    /// permission has no scope. Controlled tool capabilities use the
    /// materialized old-ledger digest (defaults applied), matching grants
    /// persisted by the old `GrantStore`.
    #[serde(default)]
    pub scope_digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantObject {
    #[serde(default = "default_local")]
    subject: String,
    #[serde(default = "default_local")]
    source: String,
    #[serde(default = "default_local")]
    device: String,
    #[serde(default)]
    component: Option<String>,
    permission: String,
    #[serde(default)]
    scope_digest: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GrantRepr {
    Shorthand(String),
    Full(GrantObject),
}

impl<'de> Deserialize<'de> for Grant {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match GrantRepr::deserialize(deserializer)? {
            GrantRepr::Shorthand(permission) => Ok(Grant {
                subject: default_local(),
                source: default_local(),
                device: default_local(),
                component: None,
                permission,
                scope_digest: String::new(),
            }),
            GrantRepr::Full(grant) => Ok(Grant {
                subject: grant.subject,
                source: grant.source,
                device: grant.device,
                component: grant.component.filter(|component| !component.is_empty()),
                permission: grant.permission,
                scope_digest: grant.scope_digest,
            }),
        }
    }
}

/// Provider preferences, keyed by capability.
///
/// The candidate form is `{ "providers": { "cap": ["pkg/component", ...] } }`;
/// the flat shorthand `{ "cap": "pkg/component" }` (or an array) is accepted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Preferences {
    /// Preferred provider labels for a capability, in no particular order.
    pub providers: BTreeMap<String, Vec<String>>,
}

fn preference_list(value: &serde_json::Value) -> std::result::Result<Vec<String>, String> {
    match value {
        serde_json::Value::String(single) => Ok(vec![single.clone()]),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "provider preference entries must be strings".to_string())
            })
            .collect(),
        _ => Err("provider preferences must be a string or an array of strings".to_string()),
    }
}

impl<'de> Deserialize<'de> for Preferences {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;
        let value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| D::Error::custom("preferences must be an object"))?;
        let mut providers = BTreeMap::new();
        if let Some(nested) = object.get("providers") {
            if object.len() != 1 {
                return Err(D::Error::custom(
                    "preferences using `providers` must not declare other keys",
                ));
            }
            let map = nested
                .as_object()
                .ok_or_else(|| D::Error::custom("preferences.providers must be an object"))?;
            for (capability, raw) in map {
                providers.insert(
                    capability.clone(),
                    preference_list(raw).map_err(D::Error::custom)?,
                );
            }
        } else {
            for (capability, raw) in object {
                providers.insert(
                    capability.clone(),
                    preference_list(raw).map_err(D::Error::custom)?,
                );
            }
        }
        Ok(Preferences { providers })
    }
}

/// Explicit permission denials recorded by the user for this device/subject.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionDecisions {
    /// Permission names the user refused.
    #[serde(default)]
    pub denied: Vec<String>,
}

/// Snapshot of the host environment used to evaluate a package.
///
/// This is a pure input: nothing here is persisted or mutated by preview.
/// Field defaults follow the candidate (§4.1): `subject`, `source` and `device`
/// default to `local`, and an empty `supported_runtimes` uses the role matrix
/// (`server=[process]`, `desktop=[process,web]`, `web=[web]`,
/// `android=[declarative]`, `ios=[declarative]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    /// Host role.
    pub role: Role,
    /// Host platform: `windows`, `linux`, `macos`, `android` or `ios`.
    pub platform: String,
    /// Host architecture: `x64`, `arm64` or `x86`.
    pub arch: String,
    /// Host interface version (for example `1.0.0`).
    pub host_api: String,
    /// Subject on whose behalf permissions are evaluated (default `local`).
    #[serde(default = "default_local")]
    pub subject: String,
    /// Package source identity (default `local`).
    #[serde(default = "default_local")]
    pub source: String,
    /// Device identity (default `local`).
    #[serde(default = "default_local")]
    pub device: String,
    /// Runtimes this host can load; empty means the role default matrix.
    #[serde(default)]
    pub supported_runtimes: Vec<RuntimeKind>,
    /// Capabilities the host itself provides locally.
    #[serde(default)]
    pub host_capabilities: Vec<CapabilityProvider>,
    /// Capabilities provided by already-paired remote services.
    #[serde(default)]
    pub paired_services: Vec<CapabilityProvider>,
    /// Locally installed packages and their capabilities/identity.
    #[serde(default)]
    pub installed: Vec<InstalledPackage>,
    /// Permission grants recorded for this subject/source/device.
    #[serde(default)]
    pub grants: Vec<Grant>,
    /// Preferred provider choices per capability.
    #[serde(default)]
    pub preferences: Preferences,
    /// Explicit permission denials.
    #[serde(default)]
    pub permission_decisions: PermissionDecisions,
}

/// One trusted publisher key, following the legacy `[[publishers]]` shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedPublisherKey {
    /// Publisher identity this key belongs to.
    pub publisher: String,
    /// Ed25519 public key, 32 bytes as 64 hex characters.
    pub public_key: String,
    /// Explicit revocation; the key stays for history but is not active.
    #[serde(default)]
    pub revoked: bool,
    /// Unix timestamp after which the key is no longer trusted.
    #[serde(default)]
    pub not_after: Option<i64>,
}

/// Optional trust information for a preview: digest pin, detached signature,
/// expected publisher and the trusted publisher key table.
///
/// The evaluation time for `not_after` is supplied as `now` (Unix seconds) so
/// the preview stays deterministic; when `now` is absent, expiry is not
/// evaluated (keys are treated as active) and callers that need expiry
/// enforcement must pass the current time. No private key is ever accepted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    /// Expected whole-package SHA-256 (the pin). A mismatch rejects the preview
    /// with `digest_mismatch`.
    #[serde(default, alias = "pin")]
    pub expected_digest: Option<String>,
    /// Detached Ed25519 signature over the 32-byte package SHA-256, hex.
    #[serde(default)]
    pub signature: Option<String>,
    /// Expected signing publisher; defaults to the manifest publisher.
    #[serde(default)]
    pub publisher: Option<String>,
    /// Trusted publisher keys (`publishers` is accepted as an alias).
    #[serde(default, alias = "publishers")]
    pub keys: Vec<TrustedPublisherKey>,
    /// Evaluation time in Unix seconds for `not_after`.
    #[serde(default)]
    pub now: Option<i64>,
}

// ----------------------------------------------------------- report model --

/// Overall outcome of a preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewStatus {
    /// All required groups are satisfied and nothing blocks activation.
    Applicable,
    /// No component applies to this host role, or no optional component is
    /// available and nothing is required.
    NotApplicable,
    /// A required group, dependency, conflict, permission, publisher, digest or
    /// trust check failed; nothing would be activated.
    Blocked,
}

/// Report-level signature state (§4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureStatus {
    /// A trusted active key verified the detached signature.
    Verified,
    /// No signature was supplied or no trust information was given; reported
    /// only, never blocking in preview.
    Unverified,
    /// The signature is malformed or does not verify with a valid key.
    Invalid,
    /// No trusted key is configured for the expected publisher.
    KeyUnknown,
    /// The only matching key(s) are revoked.
    KeyRevoked,
    /// The only matching key(s) are expired at the supplied evaluation time.
    KeyExpired,
    /// Legacy packages carry no verifiable signature scheme.
    NotApplicableLegacy,
}

/// Package identity block of the report (§4.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageReport {
    /// Package format family: `localreel.package`, `localreel.plugin` or
    /// `localreel.experience`.
    pub format: String,
    /// Format version (1 for all three families in v1).
    pub format_version: u32,
    /// Classification marker: `localreel.package/v1`, `legacy.plugin/v1`,
    /// `legacy.experience/v1` or `legacy.experience/v1#bundle`.
    pub origin: String,
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Publisher, when declared (legacy plugin manifests do not declare one).
    pub publisher: Option<String>,
    /// Whole-package SHA-256, lowercase hex (empty for manifest-only parses).
    pub digest: String,
    /// Signature status.
    pub signature: SignatureStatus,
    /// Legacy adaptation facts, `null` for unified packages.
    pub legacy: Option<LegacyReport>,
}

/// One raw legacy capability request, kept with its scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyCapabilityReport {
    /// Old capability name.
    pub name: String,
    /// Old raw scope object, when present.
    pub scope: Option<serde_json::Value>,
}

/// One old experience package-level dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyDependencyReport {
    /// Target package id.
    pub id: String,
    /// Declared range (kept as written).
    pub range: String,
}

/// One old experience conflict (package id, mapped to range `*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyConflictReport {
    /// Target package id.
    pub id: String,
    /// Mapped range (`*`).
    pub range: String,
}

/// One member of an old experience bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyBundleMemberReport {
    /// Member package id.
    pub id: String,
    /// Member version.
    pub version: String,
}

/// Old bundle members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyBundleReport {
    /// Locked members.
    pub members: Vec<LegacyBundleMemberReport>,
}

/// Read-only legacy facts retained in the report (§3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyReport {
    /// Same classification marker as `package.origin`.
    pub origin: String,
    /// Old `kind` value (`storage`, `experience` or `bundle`).
    pub kind: String,
    /// Legacy routing marker, for example `experience-manager` for bundles.
    pub route: Option<String>,
    /// Old effective permissions exposed for display/consent.
    pub effective_permissions: Vec<String>,
    /// Old raw capability requests with scopes (legacy plugin).
    pub capabilities: Vec<LegacyCapabilityReport>,
    /// Old package-level dependencies (legacy experience).
    pub requires: Vec<LegacyDependencyReport>,
    /// Old package-level conflicts (legacy experience).
    pub conflicts: Vec<LegacyConflictReport>,
    /// Old bundle members (legacy bundle only).
    pub bundle: Option<LegacyBundleReport>,
}

/// Environment echo in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentReport {
    /// Host role.
    pub role: Role,
    /// Host platform.
    pub platform: String,
    /// Host architecture.
    pub arch: String,
    /// Host interface version.
    pub host_api: String,
}

/// A component that would be activated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedComponent {
    /// Component id.
    pub component: String,
    /// Mutually exclusive group id.
    pub group: String,
    /// Runtime kind (`process`, `declarative` or `web`).
    pub runtime: RuntimeKind,
    /// `exact` when the variant matched on its own declared constraints (or is
    /// the only variant), `fallback` when a generic variant (no `platforms`/
    /// `arch`) was chosen because more specific variants in the same group were
    /// not eligible.
    #[serde(rename = "match")]
    pub match_kind: String,
    /// Whether the group is required on this role.
    pub required: bool,
}

/// A component that was not selected, with a stable reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkippedComponent {
    /// Component id.
    pub component: String,
    /// Stable reason code: `role_not_applicable`, `optional_group_unavailable`
    /// or `blocked` (viable but the package is blocked elsewhere).
    pub reason: String,
}

/// A role-applicable component rejected by a concrete check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RejectedComponent {
    /// Component id.
    pub component: String,
    /// Group id.
    pub group: String,
    /// Stable reason code.
    pub reason: String,
}

/// Final outcome of one `(role, group)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupOutcome {
    /// A variant is activated and appears in `selected`.
    Selected,
    /// Required group without an activated variant (no eligible variant, or
    /// the chosen variant failed a dependency, conflict or permission check).
    NoMatchingVariant,
    /// Required group whose top-specificity variants are tied.
    AmbiguousCandidates,
    /// Optional group that does not yield an activated variant.
    OptionalGroupUnavailable,
}

/// One `(role, group)` resolution record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupReport {
    /// Role evaluated.
    pub role: Role,
    /// Group id.
    pub group: String,
    /// Whether the group is required on this role.
    pub required: bool,
    /// Final resolution outcome.
    pub outcome: GroupOutcome,
    /// Activated variant id, only when `outcome == selected`.
    pub component: Option<String>,
}

/// State of one capability requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyState {
    /// A provider was chosen.
    Satisfied,
    /// No provider exists for a required requirement.
    Missing,
    /// No provider exists for an optional requirement (degrade, no block).
    OptionalDependencyMissing,
    /// Several providers remain and no priority/preference resolved them.
    ProviderChoiceRequired,
    /// The requirement is part of a required dependency cycle.
    DependencyCycle,
}

/// Resolution of one capability requirement of a chosen component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencyReport {
    /// Capability name.
    pub capability: String,
    /// Version range.
    pub range: String,
    /// Requiring component id.
    pub required_by: String,
    /// Whether the requirement is non-optional.
    pub required: bool,
    /// Declared source filter (`any`, `local` or `paired`).
    pub source: String,
    /// Resolution state.
    pub status: DependencyState,
    /// Chosen provider label, when satisfied.
    pub provider: Option<String>,
    /// Chosen provider origin: `host`, `local/component`, `local/installed` or
    /// `paired` (the candidate's `local` source category is refined so the
    /// "selected/installed first" priority is visible).
    pub provider_source: Option<String>,
    /// Remaining ambiguous providers for `provider_choice_required`, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    /// Cross-role hint when a provider exists in the package but targets
    /// another role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Canonical cycle path (`a --cap--> b --cap--> a`) for
    /// `dependency_cycle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<String>,
}

/// One conflict hit against an installed active package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictReport {
    /// Conflicting package id.
    pub id: String,
    /// Declared range.
    pub range: String,
    /// Component id for a component-level conflict, or the package id for a
    /// package-level conflict.
    pub declared_by: String,
    /// Installed package id that matched.
    pub target: String,
    /// Installed version that matched.
    pub target_version: String,
}

/// Permission delta against the recorded grants.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsReport {
    /// Permission names that would need a new confirmation, ascending.
    pub added: Vec<String>,
    /// Permission names already granted for this subject/source/device,
    /// ascending.
    pub existing: Vec<String>,
    /// Recorded grants no longer declared by the package (reported only, never
    /// revoked here), ascending.
    pub removed: Vec<String>,
    /// Whether activation requires an explicit new permission confirmation.
    pub requires_confirmation: bool,
}

/// Canonical, deterministic preview report (also the CLI `--json` output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    /// Overall outcome.
    pub status: PreviewStatus,
    /// Stable blocking reason codes, ascending and unique.
    pub blocked_reasons: Vec<String>,
    /// Package identity.
    pub package: PackageReport,
    /// Environment echo.
    pub environment: EnvironmentReport,
    /// Components that would be activated, ascending by component id.
    pub selected: Vec<SelectedComponent>,
    /// Components not selected for role/optional/blocked reasons, ascending.
    pub skipped: Vec<SkippedComponent>,
    /// Role-applicable components rejected by a concrete check, ascending.
    pub rejected: Vec<RejectedComponent>,
    /// Group resolution outcomes, ascending by group id.
    pub groups: Vec<GroupReport>,
    /// Requirement resolutions, ascending by `(required_by, capability)`.
    pub dependencies: Vec<DependencyReport>,
    /// Conflict hits against installed packages, sorted.
    pub conflicts: Vec<ConflictReport>,
    /// Permission delta.
    pub permissions: PermissionsReport,
    /// Component ids that would be activated, ascending (equals `selected` ids).
    pub would_activate: Vec<String>,
}

// -------------------------------------------------------------- internals --

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    Runtime,
    Platform,
    Arch,
    HostApi,
}

fn filter_reason(filter: Filter) -> &'static str {
    match filter {
        Filter::Runtime => "runtime_unsupported",
        Filter::Platform => "platform_unsupported",
        Filter::Arch => "arch_unsupported",
        Filter::HostApi => "host_api_unsatisfied",
    }
}

fn default_runtimes(role: Role) -> &'static [RuntimeKind] {
    match role {
        Role::Server => &[RuntimeKind::Process],
        Role::Desktop => &[RuntimeKind::Process, RuntimeKind::Web],
        Role::Web => &[RuntimeKind::Web],
        Role::Android => &[RuntimeKind::Declarative],
        Role::Ios => &[RuntimeKind::Declarative],
    }
}

fn supported_runtimes(env: &Environment) -> Vec<RuntimeKind> {
    if env.supported_runtimes.is_empty() {
        default_runtimes(env.role).to_vec()
    } else {
        env.supported_runtimes.clone()
    }
}

fn eligibility(
    component: &Component,
    env: &Environment,
    runtimes: &[RuntimeKind],
) -> Option<Filter> {
    if !runtimes.contains(&component.runtime) {
        return Some(Filter::Runtime);
    }
    if let Some(platforms) = &component.platforms {
        if !platforms.iter().any(|platform| platform == &env.platform) {
            return Some(Filter::Platform);
        }
    }
    if let Some(arch) = &component.arch {
        if !arch.iter().any(|candidate| candidate == &env.arch) {
            return Some(Filter::Arch);
        }
    }
    if let Some(host_api) = Version::parse(&env.host_api) {
        let min = Version::parse(&component.host_api.min);
        let max = Version::parse(&component.host_api.max);
        match (min, max) {
            (Some(min), Some(max)) if min <= host_api && host_api <= max => {}
            _ => return Some(Filter::HostApi),
        }
    } else {
        return Some(Filter::HostApi);
    }
    None
}

fn specificity(component: &Component) -> u8 {
    let platform = component
        .platforms
        .as_ref()
        .is_some_and(|list| !list.is_empty());
    let arch = component.arch.as_ref().is_some_and(|list| !list.is_empty());
    u8::from(platform) + u8::from(arch)
}

fn version_matches(range: &str, version: &str) -> bool {
    match (Range::parse(range), Version::parse(version)) {
        (Some(range), Some(version)) => range.matches(&version),
        _ => false,
    }
}

fn installed_active(installed: &InstalledPackage) -> bool {
    installed.components.is_empty()
        || installed
            .components
            .iter()
            .any(|component| component.active)
}

fn full_identity(package_id: &str, component_id: &str) -> String {
    format!("{package_id}/{component_id}")
}

/// Permission identity digest (see [`crate::scope::permission_scope_digest`]).
///
/// Controlled tool capabilities are validated and materialized with their old
/// defaults before SHA-256 so a new unified package, an adapted old `.lrplug`
/// capability and an old ledger grant for the same scope share one identity.
/// Scope-less baseline/consent permissions keep the empty digest.
fn permission_scope_digest(permission: &Permission) -> Result<String> {
    crate::scope::permission_scope_digest_in(
        permission,
        &format!("permission {:?}", permission.name),
    )
}

fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.trim();
    let raw = text.as_bytes();
    if raw.len() != N * 2 {
        return None;
    }
    let mut output = [0u8; N];
    for (index, slot) in output.iter_mut().enumerate() {
        let pair = std::str::from_utf8(&raw[index * 2..index * 2 + 2]).ok()?;
        *slot = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(output)
}

fn verify_digest_signature(digest: &[u8; 32], signature: &[u8; 64], public_key: &[u8; 32]) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let signature = Signature::from_bytes(signature);
    key.verify(digest, &signature).is_ok()
}

/// Evaluate optional trust material against a unified package.
///
/// Returns the signature status, blocking reasons and whether the package's
/// grants must not be inherited (publisher mismatch). Legacy packages report
/// `not_applicable_legacy` and are never blocked by trust material (their old
/// loaders keep their own policy).
fn evaluate_trust(
    package: &ParsedPackage,
    trust: Option<&Trust>,
) -> (SignatureStatus, BTreeSet<String>, bool) {
    let mut blocked = BTreeSet::new();
    if package.format != PackageFormat::Unified {
        return (SignatureStatus::NotApplicableLegacy, blocked, false);
    }
    let Some(trust) = trust else {
        return (SignatureStatus::Unverified, blocked, false);
    };
    let mut publisher_mismatch = false;
    if let (Some(expected), Some(actual)) =
        (trust.publisher.as_deref(), package.publisher.as_deref())
    {
        if expected != actual {
            publisher_mismatch = true;
            blocked.insert("publisher_mismatch".to_string());
        }
    }
    let Some(signature_hex) = trust.signature.as_deref() else {
        return (SignatureStatus::Unverified, blocked, publisher_mismatch);
    };
    let status = verify_trust_signature(package, trust, signature_hex);
    match status {
        SignatureStatus::Invalid => {
            blocked.insert("signature_invalid".to_string());
        }
        SignatureStatus::KeyUnknown => {
            blocked.insert("signature_key_unknown".to_string());
        }
        SignatureStatus::KeyRevoked => {
            blocked.insert("signature_key_revoked".to_string());
        }
        SignatureStatus::KeyExpired => {
            blocked.insert("signature_key_expired".to_string());
        }
        SignatureStatus::Verified
        | SignatureStatus::Unverified
        | SignatureStatus::NotApplicableLegacy => {}
    }
    (status, blocked, publisher_mismatch)
}

fn verify_trust_signature(
    package: &ParsedPackage,
    trust: &Trust,
    signature_hex: &str,
) -> SignatureStatus {
    let Some(digest) = decode_hex::<32>(&package.digest) else {
        return SignatureStatus::Invalid;
    };
    let Some(signature) = decode_hex::<64>(signature_hex) else {
        return SignatureStatus::Invalid;
    };
    let expected_publisher = trust.publisher.as_deref().or(package.publisher.as_deref());
    let Some(expected_publisher) = expected_publisher else {
        return SignatureStatus::KeyUnknown;
    };
    let matching: Vec<&TrustedPublisherKey> = trust
        .keys
        .iter()
        .filter(|key| key.publisher == expected_publisher)
        .collect();
    if matching.is_empty() {
        return SignatureStatus::KeyUnknown;
    }
    let mut any_active = false;
    let mut any_revoked = false;
    let mut any_expired = false;
    let mut valid_active = false;
    let mut valid_revoked = false;
    let mut valid_expired = false;
    for key in matching {
        let Some(public_key) = decode_hex::<32>(&key.public_key) else {
            continue;
        };
        let expired = match (trust.now, key.not_after) {
            (Some(now), Some(not_after)) => not_after <= now,
            _ => false,
        };
        let active = !key.revoked && !expired;
        let valid = verify_digest_signature(&digest, &signature, &public_key);
        if key.revoked {
            any_revoked = true;
            valid_revoked |= valid;
        }
        if expired {
            any_expired = true;
            valid_expired |= valid;
        }
        if active {
            any_active = true;
            valid_active |= valid;
        }
    }
    if valid_active {
        SignatureStatus::Verified
    } else if valid_revoked {
        SignatureStatus::KeyRevoked
    } else if valid_expired {
        SignatureStatus::KeyExpired
    } else if any_active {
        SignatureStatus::Invalid
    } else if any_revoked {
        SignatureStatus::KeyRevoked
    } else if any_expired {
        SignatureStatus::KeyExpired
    } else {
        SignatureStatus::KeyUnknown
    }
}

fn package_report(package: &ParsedPackage, signature: SignatureStatus) -> PackageReport {
    PackageReport {
        format: package.format_name().to_string(),
        format_version: package.format_version(),
        origin: package.origin().to_string(),
        id: package.id.clone(),
        version: package.version.clone(),
        publisher: package.publisher.clone(),
        digest: package.digest.clone(),
        signature,
        legacy: legacy_report(package),
    }
}

fn legacy_report(package: &ParsedPackage) -> Option<LegacyReport> {
    let origin = package.origin().to_string();
    match &package.legacy {
        None => None,
        Some(LegacyInfo::Plugin {
            kind, capabilities, ..
        }) => {
            let effective_permissions = effective_permission_names(package);
            Some(LegacyReport {
                origin,
                kind: kind.clone(),
                route: None,
                effective_permissions,
                capabilities: capabilities
                    .iter()
                    .map(|capability| LegacyCapabilityReport {
                        name: capability.name.clone(),
                        scope: capability.scope.clone(),
                    })
                    .collect(),
                requires: Vec::new(),
                conflicts: Vec::new(),
                bundle: None,
            })
        }
        Some(LegacyInfo::Experience {
            kind,
            requires,
            conflicts,
            bundle,
        }) => {
            let is_bundle = kind == "bundle";
            Some(LegacyReport {
                origin,
                kind: kind.clone(),
                route: if is_bundle {
                    Some("experience-manager".to_string())
                } else {
                    None
                },
                effective_permissions: if is_bundle {
                    Vec::new()
                } else {
                    effective_permission_names(package)
                },
                capabilities: Vec::new(),
                requires: requires
                    .iter()
                    .map(|dependency| LegacyDependencyReport {
                        id: dependency.id.clone(),
                        range: dependency.range.clone(),
                    })
                    .collect(),
                conflicts: conflicts
                    .iter()
                    .map(|id| LegacyConflictReport {
                        id: id.clone(),
                        range: "*".to_string(),
                    })
                    .collect(),
                bundle: bundle.as_ref().map(|members| LegacyBundleReport {
                    members: members
                        .iter()
                        .map(|member| LegacyBundleMemberReport {
                            id: member.id.clone(),
                            version: member.version.clone(),
                        })
                        .collect(),
                }),
            })
        }
    }
}

fn effective_permission_names(package: &ParsedPackage) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for component in &package.components {
        for permission in &component.permissions {
            names.insert(permission.name.clone());
        }
    }
    names.into_iter().collect()
}

// ------------------------------------------------------- dependency solver --

#[derive(Debug, Clone)]
struct ProviderCandidate {
    label: String,
    source: &'static str,
    /// Selected or installed providers win over host/paired ones (§4.2 5.①).
    priority: bool,
    version: String,
    /// Component id for a selected/installed component provider.
    component_id: Option<String>,
}

enum ProviderChoice {
    Selected(ProviderCandidate),
    ChoiceRequired(Vec<ProviderCandidate>),
    Missing,
}

fn provider_candidates(
    package_id: &str,
    selected: &[&Component],
    env: &Environment,
    requirement: &Requirement,
    exclude_component: Option<&str>,
) -> Vec<ProviderCandidate> {
    let source = requirement.source.as_deref().unwrap_or("any");
    let local = source != "paired";
    let allow_paired = source != "local";
    let mut candidates: Vec<ProviderCandidate> = Vec::new();
    if local {
        for host in &env.host_capabilities {
            if host.capability == requirement.capability
                && version_matches(&requirement.range, &host.version)
            {
                let label = host
                    .provider
                    .clone()
                    .unwrap_or_else(|| format!("host:{}@{}", host.capability, host.version));
                candidates.push(ProviderCandidate {
                    label,
                    source: "host",
                    priority: false,
                    version: host.version.clone(),
                    component_id: None,
                });
            }
        }
        for installed in &env.installed {
            if !installed_active(installed) {
                continue;
            }
            if installed.components.is_empty() {
                for provided in &installed.provides {
                    if provided.capability == requirement.capability
                        && version_matches(&requirement.range, &provided.version)
                    {
                        candidates.push(ProviderCandidate {
                            label: installed.id.clone(),
                            source: "local/installed",
                            priority: true,
                            version: provided.version.clone(),
                            component_id: None,
                        });
                    }
                }
            } else {
                for component in installed
                    .components
                    .iter()
                    .filter(|component| component.active)
                {
                    for provided in &component.provides {
                        if provided.capability == requirement.capability
                            && version_matches(&requirement.range, &provided.version)
                        {
                            candidates.push(ProviderCandidate {
                                label: full_identity(&installed.id, &component.id),
                                source: "local/installed",
                                priority: true,
                                version: provided.version.clone(),
                                component_id: Some(component.id.clone()),
                            });
                        }
                    }
                }
            }
        }
        for component in selected {
            if exclude_component == Some(component.id.as_str()) {
                continue;
            }
            for provided in &component.provides {
                if provided.capability == requirement.capability
                    && version_matches(&requirement.range, &provided.version)
                {
                    candidates.push(ProviderCandidate {
                        label: full_identity(package_id, &component.id),
                        source: "local/component",
                        priority: true,
                        version: provided.version.clone(),
                        component_id: Some(component.id.clone()),
                    });
                }
            }
        }
    }
    if allow_paired {
        for paired in &env.paired_services {
            if paired.capability == requirement.capability
                && version_matches(&requirement.range, &paired.version)
            {
                let label = paired
                    .provider
                    .clone()
                    .unwrap_or_else(|| format!("paired:{}@{}", paired.capability, paired.version));
                candidates.push(ProviderCandidate {
                    label,
                    source: "paired",
                    priority: false,
                    version: paired.version.clone(),
                    component_id: None,
                });
            }
        }
    }
    candidates.sort_by(|left, right| {
        left.label
            .cmp(&right.label)
            .then_with(|| left.source.cmp(right.source))
            .then_with(|| left.version.cmp(&right.version))
    });
    candidates.dedup_by(|left, right| {
        left.label == right.label && left.source == right.source && left.version == right.version
    });
    candidates
}

/// Apply the candidate provider rules: ① selected/installed first, ② explicit
/// preference, ③ otherwise require the user to choose.
fn choose_provider(
    mut candidates: Vec<ProviderCandidate>,
    capability: &str,
    env: &Environment,
) -> ProviderChoice {
    if candidates.is_empty() {
        return ProviderChoice::Missing;
    }
    if candidates.len() == 1 {
        return ProviderChoice::Selected(candidates.remove(0));
    }
    let priority: Vec<ProviderCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.priority)
        .cloned()
        .collect();
    let pool = if priority.is_empty() {
        candidates
    } else {
        priority
    };
    if pool.len() == 1 {
        return ProviderChoice::Selected(pool.into_iter().next().expect("length checked"));
    }
    if let Some(preferred) = env.preferences.providers.get(capability) {
        if !preferred.is_empty() {
            let matched: Vec<ProviderCandidate> = pool
                .iter()
                .filter(|candidate| preferred.iter().any(|label| label == &candidate.label))
                .cloned()
                .collect();
            if matched.len() == 1 {
                return ProviderChoice::Selected(
                    matched.into_iter().next().expect("length checked"),
                );
            }
            if matched.len() > 1 {
                let mut matched = matched;
                matched.sort_by(|left, right| left.label.cmp(&right.label));
                return ProviderChoice::ChoiceRequired(matched);
            }
        }
    }
    let mut pool = pool;
    pool.sort_by(|left, right| left.label.cmp(&right.label));
    ProviderChoice::ChoiceRequired(pool)
}

fn cross_role_hint(
    package: &ParsedPackage,
    env: &Environment,
    requirement: &Requirement,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in &package.components {
        if component.roles.contains(&env.role) {
            continue;
        }
        if component.provides.iter().any(|provided| {
            provided.capability == requirement.capability
                && version_matches(&requirement.range, &provided.version)
        }) {
            let roles = component
                .roles
                .iter()
                .map(|role| format!("`{}`", role.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "provider component `{}` targets role {}; install it or pair a remote service",
                component.id, roles
            ));
        }
    }
    parts.sort();
    parts.dedup();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

// --------------------------------------------------------- cycle detection --

type Adjacency = BTreeMap<String, Vec<(String, String)>>;

/// `(declared_by, id, range, target, target_version)` conflict key.
type ConflictKey = (String, String, String, String, String);

/// Conflict report plus whether it was declared at package level.
type ConflictHit = (ConflictReport, bool);

/// Strongly connected components that contain a cycle, sorted by member ids.
fn cyclic_components(nodes: &[String], adjacency: &Adjacency) -> Vec<Vec<String>> {
    let node_set: BTreeSet<&str> = nodes.iter().map(String::as_str).collect();
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut order: Vec<&str> = Vec::new();
    for start in nodes {
        if visited.contains(start.as_str()) {
            continue;
        }
        visited.insert(start.as_str());
        let mut stack: Vec<(&str, usize)> = vec![(start.as_str(), 0)];
        while let Some((node, index)) = stack.last_mut() {
            let edges = adjacency.get(*node).map(Vec::as_slice).unwrap_or(&[]);
            if *index < edges.len() {
                let target = edges[*index].1.as_str();
                *index += 1;
                if node_set.contains(target) && !visited.contains(target) {
                    visited.insert(target);
                    stack.push((target, 0));
                }
            } else {
                order.push(*node);
                stack.pop();
            }
        }
    }
    let mut reverse: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (from, edges) in adjacency {
        for (_, to) in edges {
            if node_set.contains(to.as_str()) {
                reverse.entry(to.as_str()).or_default().push(from.as_str());
            }
        }
    }
    let mut assigned: BTreeSet<&str> = BTreeSet::new();
    let mut components: Vec<Vec<String>> = Vec::new();
    for start in order.into_iter().rev() {
        if assigned.contains(start) {
            continue;
        }
        assigned.insert(start);
        let mut component: Vec<String> = Vec::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            component.push(node.to_string());
            if let Some(neighbors) = reverse.get(node) {
                for &neighbor in neighbors {
                    if !assigned.contains(neighbor) {
                        assigned.insert(neighbor);
                        stack.push(neighbor);
                    }
                }
            }
        }
        component.sort();
        component.dedup();
        let self_loop = adjacency
            .get(&component[0])
            .is_some_and(|edges| edges.iter().any(|(_, target)| target == &component[0]));
        if component.len() > 1 || self_loop {
            components.push(component);
        }
    }
    components.sort();
    components
}

/// Shortest cycle through `start` inside an SCC, formatted as
/// `a --capability--> b --capability--> a`.
fn cycle_path(start: &str, members: &BTreeSet<String>, adjacency: &Adjacency) -> Option<String> {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut parent: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    visited.insert(start.to_string());
    queue.push_back(start.to_string());
    while let Some(node) = queue.pop_front() {
        if let Some(edges) = adjacency.get(&node) {
            for (capability, target) in edges {
                if target == start {
                    let mut segments: Vec<(String, String)> =
                        vec![(capability.clone(), start.to_string())];
                    let mut current = node.clone();
                    while current != start {
                        let (previous, previous_capability) = parent.get(&current)?.clone();
                        segments.push((previous_capability, current.clone()));
                        current = previous;
                    }
                    segments.reverse();
                    let mut text = start.to_string();
                    for (capability, target) in segments {
                        text.push_str(&format!(" --{capability}--> {target}"));
                    }
                    return Some(text);
                }
                if members.contains(target) && !visited.contains(target) {
                    visited.insert(target.clone());
                    parent.insert(target.clone(), (node.clone(), capability.clone()));
                    queue.push_back(target.clone());
                }
            }
        }
    }
    None
}

// ----------------------------------------------------------- permissions ---

/// Compute the permission delta for the components that would activate.
///
/// Identities are `(full component identity, name, scope_digest)`. Added and
/// existing list permission names (deduplicated and sorted) as §4.4 shows;
/// `removed` lists recorded grants for this package/identity that the package
/// no longer declares. Removed grants are reported only and never revoked.
fn resolve_permissions(
    package: &ParsedPackage,
    selected: &[&Component],
    env: &Environment,
    grants_blocked: bool,
) -> Result<PermissionsReport> {
    let subject = effective_identity(&env.subject);
    let source = effective_identity(&env.source);
    let device = effective_identity(&env.device);

    let mut declared: BTreeMap<(String, String, String), String> = BTreeMap::new();
    for component in selected {
        let identity = full_identity(&package.id, &component.id);
        for permission in &component.permissions {
            declared.insert(
                (
                    identity.clone(),
                    permission.name.clone(),
                    permission_scope_digest(permission)?,
                ),
                permission.name.clone(),
            );
        }
    }
    // "Removed" compares against everything the package still declares, even
    // components that do not target this role: a skipped component's grant was
    // not removed from the package.
    let mut all_declared: BTreeMap<(String, String, String), ()> = BTreeMap::new();
    let mut all_declared_names: BTreeSet<String> = BTreeSet::new();
    for component in &package.components {
        let identity = full_identity(&package.id, &component.id);
        for permission in &component.permissions {
            all_declared.insert(
                (
                    identity.clone(),
                    permission.name.clone(),
                    permission_scope_digest(permission)?,
                ),
                (),
            );
            all_declared_names.insert(permission.name.clone());
        }
    }

    let mut added: BTreeSet<String> = BTreeSet::new();
    let mut existing: BTreeSet<String> = BTreeSet::new();
    for (identity, name, scope_digest) in declared.keys() {
        let mut granted = false;
        if !grants_blocked {
            for grant in &env.grants {
                let matches = match &grant.component {
                    None => grant.permission == *name,
                    Some(component) => {
                        grant.permission == *name
                            && component == identity
                            && grant.scope_digest == *scope_digest
                            && effective_identity(&grant.subject) == subject
                            && effective_identity(&grant.source) == source
                            && effective_identity(&grant.device) == device
                    }
                };
                if matches {
                    granted = true;
                    break;
                }
            }
        }
        if granted {
            existing.insert(name.clone());
        } else {
            added.insert(name.clone());
        }
    }

    let mut removed: BTreeSet<String> = BTreeSet::new();
    if !grants_blocked {
        let prefix = format!("{}/", package.id);
        for grant in &env.grants {
            let relevant = match &grant.component {
                None => true,
                Some(component) => {
                    component.starts_with(&prefix)
                        && effective_identity(&grant.subject) == subject
                        && effective_identity(&grant.source) == source
                        && effective_identity(&grant.device) == device
                }
            };
            if !relevant {
                continue;
            }
            let still_declared = match &grant.component {
                None => all_declared_names.contains(&grant.permission),
                Some(component) => all_declared.contains_key(&(
                    component.clone(),
                    grant.permission.clone(),
                    grant.scope_digest.clone(),
                )),
            };
            if !still_declared {
                removed.insert(grant.permission.clone());
            }
        }
    }

    let requires_confirmation = !added.is_empty();
    Ok(PermissionsReport {
        added: added.into_iter().collect(),
        existing: existing.into_iter().collect(),
        removed: removed.into_iter().collect(),
        requires_confirmation,
    })
}

// --------------------------------------------------------------- algorithm --

#[derive(Clone, Copy)]
struct ChosenGroup<'a> {
    component: &'a Component,
    match_kind: &'static str,
}

#[derive(Clone, Debug, Default)]
struct ComponentFailure {
    reasons: BTreeSet<&'static str>,
}

impl ComponentFailure {
    fn primary(&self) -> Option<&'static str> {
        for reason in FAILURE_PRIORITY {
            if self.reasons.contains(reason) {
                return Some(reason);
            }
        }
        self.reasons.iter().next().copied()
    }
}

/// Has the installed same-id publisher mismatch, so grants recorded for the old
/// publisher must not be inherited.
fn installed_grants_blocked(package: &ParsedPackage, env: &Environment) -> bool {
    let Some(package_publisher) = package.publisher.as_deref() else {
        return false;
    };
    env.installed.iter().any(|installed| {
        installed.id == package.id
            && installed
                .publisher
                .as_deref()
                .is_some_and(|publisher| !publisher.is_empty() && publisher != package_publisher)
    })
}

/// Evaluate a parsed package against an environment, without side effects.
///
/// Equivalent to [`preview_with_trust`] with no trust information: new
/// packages report `signature = unverified` (reported only, never blocking).
pub fn preview(package: &ParsedPackage, env: &Environment) -> Result<Preview> {
    preview_with_trust(package, env, None)
}

/// Evaluate a parsed package against an environment and optional trust
/// material, without side effects.
///
/// Trust handling:
/// - an expected whole-package SHA-256 that does not match is a hard validation
///   failure (`Err` with `digest_mismatch`);
/// - a detached signature is verified with the trusted publisher keys and
///   reported as `verified`/`invalid`/`key_unknown`/`key_revoked`/`key_expired`
///   (failures block the report); a missing signature or missing trust reports
///   `unverified` without blocking;
/// - legacy packages report `not_applicable_legacy` and are not verified.
///
/// The report is deterministic: every vector is sorted and contains no
/// duplicate entries, so the same package, environment and trust input
/// serialize to the same JSON on every host.
pub fn preview_with_trust(
    package: &ParsedPackage,
    env: &Environment,
    trust: Option<&Trust>,
) -> Result<Preview> {
    if Version::parse(&env.host_api).is_none() {
        return Err(PackageError::new(
            "version_invalid",
            format!(
                "environment host_api {:?} is not a valid version",
                env.host_api
            ),
        ));
    }
    if let Some(expected) = trust.and_then(|trust| trust.expected_digest.as_deref()) {
        let expected = expected.trim();
        if package.digest.is_empty() || !package.digest.eq_ignore_ascii_case(expected) {
            return Err(PackageError::new(
                "digest_mismatch",
                format!(
                    "package digest {} does not match the expected pin {expected}",
                    if package.digest.is_empty() {
                        "<unknown>".to_string()
                    } else {
                        package.digest.clone()
                    }
                ),
            ));
        }
    }

    let environment = EnvironmentReport {
        role: env.role,
        platform: env.platform.clone(),
        arch: env.arch.clone(),
        host_api: env.host_api.clone(),
    };

    // Trust plus installed same-id publisher/digest checks (package-level).
    let (signature, mut blocked, trust_publisher_mismatch) = evaluate_trust(package, trust);
    let mut publisher_mismatch = trust_publisher_mismatch;
    let mut installed_digest_changed = false;
    if !package.components.is_empty() {
        for installed in &env.installed {
            if installed.id != package.id {
                continue;
            }
            if let (Some(installed_publisher), Some(package_publisher)) =
                (installed.publisher.as_deref(), package.publisher.as_deref())
            {
                if !installed_publisher.is_empty() && installed_publisher != package_publisher {
                    publisher_mismatch = true;
                }
            }
            if !installed.version.is_empty()
                && installed.version == package.version
                && !package.digest.is_empty()
            {
                if let Some(installed_digest) = installed.digest.as_deref() {
                    if !installed_digest.is_empty()
                        && !installed_digest.eq_ignore_ascii_case(&package.digest)
                    {
                        installed_digest_changed = true;
                    }
                }
            }
        }
    }
    if publisher_mismatch {
        blocked.insert("publisher_mismatch".to_string());
    }
    if installed_digest_changed {
        blocked.insert("digest_changed".to_string());
    }
    let grants_blocked = publisher_mismatch || installed_grants_blocked(package, env);

    // A unified component may not provide a capability the host already
    // provides; legacy packages keep their old rules.
    if package.format == PackageFormat::Unified {
        let host_names: BTreeSet<&str> = env
            .host_capabilities
            .iter()
            .map(|host| host.capability.as_str())
            .collect();
        for component in &package.components {
            for provided in &component.provides {
                if host_names.contains(provided.capability.as_str()) {
                    return Err(PackageError::new(
                        "capability_reserved",
                        format!(
                            "component {:?} provides host capability {:?}",
                            component.id, provided.capability
                        ),
                    ));
                }
            }
        }
    }

    // A legacy experience bundle has no unified components; the old experience
    // manager routes and installs its members (`legacy.route`).
    if package.components.is_empty() {
        return Ok(Preview {
            status: PreviewStatus::NotApplicable,
            blocked_reasons: Vec::new(),
            package: package_report(package, signature),
            environment,
            selected: Vec::new(),
            skipped: Vec::new(),
            rejected: Vec::new(),
            groups: Vec::new(),
            dependencies: Vec::new(),
            conflicts: Vec::new(),
            permissions: PermissionsReport::default(),
            would_activate: Vec::new(),
        });
    }

    let runtimes = supported_runtimes(env);
    let role_applicable: Vec<&Component> = package
        .components
        .iter()
        .filter(|component| component.roles.contains(&env.role))
        .collect();
    let role_skipped: Vec<SkippedComponent> = package
        .components
        .iter()
        .filter(|component| !component.roles.contains(&env.role))
        .map(|component| SkippedComponent {
            component: component.id.clone(),
            reason: "role_not_applicable".to_string(),
        })
        .collect();

    if role_applicable.is_empty() {
        let status = if blocked.is_empty() {
            PreviewStatus::NotApplicable
        } else {
            PreviewStatus::Blocked
        };
        let mut skipped = role_skipped;
        skipped.sort_by(|left, right| left.component.cmp(&right.component));
        return Ok(Preview {
            status,
            blocked_reasons: blocked.into_iter().collect(),
            package: package_report(package, signature),
            environment,
            selected: Vec::new(),
            skipped,
            rejected: Vec::new(),
            groups: Vec::new(),
            dependencies: Vec::new(),
            conflicts: Vec::new(),
            permissions: PermissionsReport::default(),
            would_activate: Vec::new(),
        });
    }

    // ---- step 2/3/4: group role-applicable components and pick variants ----
    let mut group_members: BTreeMap<String, Vec<&Component>> = BTreeMap::new();
    for component in &role_applicable {
        group_members
            .entry(component.group.clone())
            .or_default()
            .push(*component);
    }
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let mut chosen_groups: BTreeMap<String, ChosenGroup> = BTreeMap::new();
    let mut group_required: BTreeMap<String, bool> = BTreeMap::new();
    let mut group_selection_failed: BTreeMap<String, GroupOutcome> = BTreeMap::new();

    for (group, members) in &group_members {
        let required = members.first().is_some_and(|component| component.required);
        group_required.insert(group.clone(), required);
        let mut eligible: Vec<&Component> = Vec::new();
        for component in members {
            match eligibility(component, env, &runtimes) {
                Some(filter) => {
                    reasons.insert(component.id.clone(), filter_reason(filter).to_string());
                }
                None => eligible.push(component),
            }
        }
        if eligible.is_empty() {
            if required {
                blocked.insert("no_matching_variant".to_string());
                group_selection_failed.insert(group.clone(), GroupOutcome::NoMatchingVariant);
            } else {
                group_selection_failed
                    .insert(group.clone(), GroupOutcome::OptionalGroupUnavailable);
            }
            continue;
        }
        let best = eligible
            .iter()
            .map(|component| specificity(component))
            .max()
            .unwrap_or(0);
        let top: Vec<&Component> = eligible
            .iter()
            .copied()
            .filter(|component| specificity(component) == best)
            .collect();
        if top.len() > 1 {
            if required {
                blocked.insert("ambiguous_candidates".to_string());
                group_selection_failed.insert(group.clone(), GroupOutcome::AmbiguousCandidates);
            } else {
                group_selection_failed
                    .insert(group.clone(), GroupOutcome::OptionalGroupUnavailable);
            }
            for component in &top {
                reasons.insert(component.id.clone(), "ambiguous_candidates".to_string());
            }
            for component in &eligible {
                if !top.iter().any(|candidate| candidate.id == component.id) {
                    reasons.insert(component.id.clone(), "lower_specificity".to_string());
                }
            }
            continue;
        }
        let component = top[0];
        for candidate in &eligible {
            if candidate.id != component.id {
                reasons.insert(candidate.id.clone(), "lower_specificity".to_string());
            }
        }
        let has_specific = members.iter().any(|member| specificity(member) > 0);
        let match_kind = if specificity(component) == 0 && has_specific {
            "fallback"
        } else {
            "exact"
        };
        chosen_groups.insert(
            component.group.clone(),
            ChosenGroup {
                component,
                match_kind,
            },
        );
    }

    // ---- step 5/6/7: dependencies, cycles, conflicts, permissions ---------
    let mut degraded_groups: BTreeMap<String, String> = BTreeMap::new();
    let mut accumulated_deps: BTreeMap<(String, String), DependencyReport> = BTreeMap::new();
    let mut accumulated_conflicts: BTreeMap<ConflictKey, ConflictHit> = BTreeMap::new();
    let mut component_failure: BTreeMap<String, ComponentFailure> = BTreeMap::new();
    let final_active: Vec<&Component> = loop {
        let mut active: Vec<&Component> = chosen_groups
            .iter()
            .filter(|(group, _)| !degraded_groups.contains_key(*group))
            .map(|(_, chosen)| chosen.component)
            .collect();
        active.sort_by(|left, right| left.id.cmp(&right.id));

        let mut failures_this: BTreeMap<String, ComponentFailure> = BTreeMap::new();
        let mut deps_this: BTreeMap<(String, String), DependencyReport> = BTreeMap::new();
        let mut provider_target: BTreeMap<(String, String), String> = BTreeMap::new();

        for component in &active {
            let mut failure = ComponentFailure::default();
            let mut requirements: Vec<&Requirement> = component.requires.iter().collect();
            requirements.sort_by(|left, right| left.capability.cmp(&right.capability));
            for requirement in requirements {
                let full = full_identity(&package.id, &component.id);
                let self_provided = component.provides.iter().any(|provided| {
                    provided.capability == requirement.capability
                        && version_matches(&requirement.range, &provided.version)
                });
                let (status, provider, provider_source, candidates, hint, cycle) = if self_provided
                {
                    // A component requiring a capability it provides itself is a
                    // self-dependency cycle (never a way to satisfy itself).
                    if !requirement.optional {
                        failure.reasons.insert("dependency_cycle");
                    }
                    provider_target.insert(
                        (component.id.clone(), requirement.capability.clone()),
                        component.id.clone(),
                    );
                    let path = format!(
                        "{} --{}--> {}",
                        component.id, requirement.capability, component.id
                    );
                    (
                        DependencyState::DependencyCycle,
                        Some(full),
                        Some("local/component".to_string()),
                        Vec::new(),
                        None,
                        Some(path),
                    )
                } else {
                    let candidates = provider_candidates(
                        &package.id,
                        &active,
                        env,
                        requirement,
                        Some(&component.id),
                    );
                    match choose_provider(candidates, &requirement.capability, env) {
                        ProviderChoice::Selected(provider) => {
                            if provider.source == "local/component" {
                                if let Some(provider_component) = &provider.component_id {
                                    provider_target.insert(
                                        (component.id.clone(), requirement.capability.clone()),
                                        provider_component.clone(),
                                    );
                                }
                            }
                            (
                                DependencyState::Satisfied,
                                Some(provider.label),
                                Some(provider.source.to_string()),
                                Vec::new(),
                                None,
                                None,
                            )
                        }
                        ProviderChoice::ChoiceRequired(pool) => {
                            if !requirement.optional {
                                failure.reasons.insert("provider_choice_required");
                            }
                            let labels: Vec<String> = pool
                                .iter()
                                .map(|candidate| candidate.label.clone())
                                .collect();
                            let hint = cross_role_hint(package, env, requirement);
                            (
                                DependencyState::ProviderChoiceRequired,
                                None,
                                None,
                                labels,
                                hint,
                                None,
                            )
                        }
                        ProviderChoice::Missing => {
                            if !requirement.optional {
                                failure.reasons.insert("missing_required_capability");
                            }
                            let status = if requirement.optional {
                                DependencyState::OptionalDependencyMissing
                            } else {
                                DependencyState::Missing
                            };
                            let hint = cross_role_hint(package, env, requirement);
                            (status, None, None, Vec::new(), hint, None)
                        }
                    }
                };
                deps_this.insert(
                    (component.id.clone(), requirement.capability.clone()),
                    DependencyReport {
                        capability: requirement.capability.clone(),
                        range: requirement.range.clone(),
                        required_by: component.id.clone(),
                        required: !requirement.optional,
                        source: requirement
                            .source
                            .clone()
                            .unwrap_or_else(|| "any".to_string()),
                        status,
                        provider,
                        provider_source,
                        candidates,
                        hint,
                        cycle,
                    },
                );
            }
            failures_this.insert(component.id.clone(), failure);
        }

        // Dependency cycles over required local-component edges (including
        // self-dependency edges). Installed/paired/host providers are not graph
        // nodes.
        let nodes: Vec<String> = active
            .iter()
            .map(|component| component.id.clone())
            .collect();
        let mut adjacency: Adjacency = BTreeMap::new();
        for ((required_by, capability), target) in &provider_target {
            let entry = adjacency.entry(required_by.clone()).or_default();
            if !entry.iter().any(|(_, existing)| existing == target) {
                entry.push((capability.clone(), target.clone()));
            }
        }
        for edges in adjacency.values_mut() {
            edges.sort();
        }
        let mut cycle_paths: BTreeMap<String, String> = BTreeMap::new();
        let mut cycle_nodes: BTreeSet<String> = BTreeSet::new();
        // A cycle that contains at least one required-group component is a
        // required cycle: it blocks. An optional group in such a cycle is not
        // degraded away (that would hide the required cycle); a cycle made only
        // of optional components degrades those groups.
        let component_required: BTreeMap<&str, bool> = chosen_groups
            .iter()
            .map(|(group, chosen)| {
                (
                    chosen.component.id.as_str(),
                    group_required.get(group).copied().unwrap_or(true),
                )
            })
            .collect();
        let mut required_cycle_nodes: BTreeSet<String> = BTreeSet::new();
        for component in cyclic_components(&nodes, &adjacency) {
            let members: BTreeSet<String> = component.iter().cloned().collect();
            let path = cycle_path(&component[0], &members, &adjacency);
            let has_required = component.iter().any(|member| {
                component_required
                    .get(member.as_str())
                    .copied()
                    .unwrap_or(true)
            });
            for member in &component {
                cycle_nodes.insert(member.clone());
                if has_required {
                    required_cycle_nodes.insert(member.clone());
                }
                if let Some(path) = &path {
                    cycle_paths.insert(member.clone(), path.clone());
                }
            }
        }
        for component in &active {
            if cycle_nodes.contains(&component.id) {
                failures_this
                    .entry(component.id.clone())
                    .or_default()
                    .reasons
                    .insert("dependency_cycle");
            }
        }
        for ((required_by, capability), report) in deps_this.iter_mut() {
            let target = provider_target.get(&(required_by.clone(), capability.clone()));
            if report.required
                && report.provider_source.as_deref() == Some("local/component")
                && target.is_some_and(|target| {
                    cycle_nodes.contains(target.as_str())
                        && cycle_paths.contains_key(required_by.as_str())
                })
            {
                report.status = DependencyState::DependencyCycle;
                report.cycle = cycle_paths.get(required_by).cloned();
            }
        }

        // Conflicts against installed active packages.
        let active_installed: Vec<&InstalledPackage> = env
            .installed
            .iter()
            .filter(|installed| installed_active(installed))
            .collect();
        let mut conflicts_this: BTreeMap<ConflictKey, ConflictHit> = BTreeMap::new();
        for conflict in &package.conflicts {
            for installed in &active_installed {
                if installed.id == conflict.id
                    && version_matches(&conflict.range, &installed.version)
                {
                    let report = ConflictReport {
                        id: conflict.id.clone(),
                        range: conflict.range.clone(),
                        declared_by: package.id.clone(),
                        target: installed.id.clone(),
                        target_version: installed.version.clone(),
                    };
                    conflicts_this.insert(
                        (
                            report.declared_by.clone(),
                            report.id.clone(),
                            report.range.clone(),
                            report.target.clone(),
                            report.target_version.clone(),
                        ),
                        (report, true),
                    );
                }
            }
        }
        for component in &active {
            for conflict in &component.conflicts {
                for installed in &active_installed {
                    if installed.id == conflict.id
                        && version_matches(&conflict.range, &installed.version)
                    {
                        let report = ConflictReport {
                            id: conflict.id.clone(),
                            range: conflict.range.clone(),
                            declared_by: component.id.clone(),
                            target: installed.id.clone(),
                            target_version: installed.version.clone(),
                        };
                        conflicts_this.insert(
                            (
                                report.declared_by.clone(),
                                report.id.clone(),
                                report.range.clone(),
                                report.target.clone(),
                                report.target_version.clone(),
                            ),
                            (report, false),
                        );
                        failures_this
                            .entry(component.id.clone())
                            .or_default()
                            .reasons
                            .insert("conflict");
                    }
                }
            }
        }

        // Explicit permission denials.
        let denied: BTreeSet<&str> = env
            .permission_decisions
            .denied
            .iter()
            .map(String::as_str)
            .collect();
        for component in &active {
            if component
                .permissions
                .iter()
                .any(|permission| denied.contains(permission.name.as_str()))
            {
                failures_this
                    .entry(component.id.clone())
                    .or_default()
                    .reasons
                    .insert("permission_denied");
            }
        }

        // Accumulate diagnostics and degrade failing optional groups.
        let mut degraded_now = false;
        for (group, chosen) in &chosen_groups {
            if degraded_groups.contains_key(group) {
                continue;
            }
            let required = group_required.get(group).copied().unwrap_or(true);
            if required {
                continue;
            }
            if required_cycle_nodes.contains(&chosen.component.id) {
                // Part of a cycle that also contains a required component: keep
                // it so the required cycle is reported and blocks.
                continue;
            }
            if let Some(primary) = failures_this
                .get(&chosen.component.id)
                .and_then(ComponentFailure::primary)
            {
                degraded_groups.insert(group.clone(), primary.to_string());
                reasons.insert(chosen.component.id.clone(), primary.to_string());
                degraded_now = true;
            }
        }
        for (key, report) in deps_this {
            accumulated_deps.insert(key, report);
        }
        for (key, hit) in conflicts_this {
            accumulated_conflicts.insert(key, hit);
        }
        for (component, failure) in &failures_this {
            component_failure.insert(component.clone(), failure.clone());
        }
        if !degraded_now {
            break active;
        }
    };

    // Viable components have no remaining failure and would activate when the
    // package is not blocked elsewhere.
    let viable: Vec<&Component> = final_active
        .iter()
        .copied()
        .filter(|component| {
            component_failure
                .get(&component.id)
                .is_none_or(|failure| failure.reasons.is_empty())
        })
        .collect();
    let viable_ids: BTreeSet<&str> = viable
        .iter()
        .map(|component| component.id.as_str())
        .collect();

    // Primary rejection reason for every chosen component that will not
    // activate (failed required group, degraded optional group, or an optional
    // component caught in a required cycle).
    for chosen in chosen_groups.values() {
        if viable_ids.contains(chosen.component.id.as_str()) {
            continue;
        }
        if let Some(primary) = component_failure
            .get(&chosen.component.id)
            .and_then(ComponentFailure::primary)
        {
            reasons.insert(chosen.component.id.clone(), primary.to_string());
        }
    }

    // Required failures block; package-level conflicts block.
    for (group, chosen) in &chosen_groups {
        if degraded_groups.contains_key(group) {
            continue;
        }
        let required = group_required.get(group).copied().unwrap_or(true);
        if !required {
            continue;
        }
        if let Some(failure) = component_failure.get(&chosen.component.id) {
            for reason in &failure.reasons {
                blocked.insert((*reason).to_string());
            }
        }
    }
    if accumulated_conflicts
        .values()
        .any(|(_, package_level)| *package_level)
    {
        blocked.insert("conflict".to_string());
    }

    let status = if !blocked.is_empty() {
        PreviewStatus::Blocked
    } else if viable.is_empty() {
        PreviewStatus::NotApplicable
    } else {
        PreviewStatus::Applicable
    };
    let selected_components: Vec<&Component> = if status == PreviewStatus::Applicable {
        viable
    } else {
        Vec::new()
    };
    let selected_ids: BTreeSet<&str> = selected_components
        .iter()
        .map(|component| component.id.as_str())
        .collect();

    // ---- build report lists -------------------------------------------------
    let mut selected: Vec<SelectedComponent> = selected_components
        .iter()
        .map(|component| {
            let match_kind = chosen_groups
                .get(&component.group)
                .map(|chosen| chosen.match_kind)
                .unwrap_or("exact");
            SelectedComponent {
                component: component.id.clone(),
                group: component.group.clone(),
                runtime: component.runtime,
                match_kind: match_kind.to_string(),
                required: component.required,
            }
        })
        .collect();
    selected.sort_by(|left, right| left.component.cmp(&right.component));

    let mut skipped: Vec<SkippedComponent> = role_skipped;
    for component in &role_applicable {
        if selected_ids.contains(component.id.as_str()) {
            continue;
        }
        let required = group_required
            .get(&component.group)
            .copied()
            .unwrap_or(true);
        if viable_ids.contains(component.id.as_str()) {
            // Viable component that would activate if the package were not
            // blocked elsewhere.
            skipped.push(SkippedComponent {
                component: component.id.clone(),
                reason: "blocked".to_string(),
            });
        } else if !required {
            skipped.push(SkippedComponent {
                component: component.id.clone(),
                reason: "optional_group_unavailable".to_string(),
            });
        }
    }
    skipped.sort_by(|left, right| {
        left.component
            .cmp(&right.component)
            .then_with(|| left.reason.cmp(&right.reason))
    });
    skipped.dedup();

    let mut rejected: Vec<RejectedComponent> = role_applicable
        .iter()
        .filter(|component| !selected_ids.contains(component.id.as_str()))
        .filter_map(|component| {
            reasons.get(&component.id).map(|reason| RejectedComponent {
                component: component.id.clone(),
                group: component.group.clone(),
                reason: reason.clone(),
            })
        })
        .collect();
    rejected.sort_by(|left, right| {
        left.component
            .cmp(&right.component)
            .then_with(|| left.reason.cmp(&right.reason))
    });
    rejected.dedup();

    let mut groups: Vec<GroupReport> = Vec::new();
    for (group, members) in &group_members {
        let required = group_required.get(group).copied().unwrap_or(true);
        let _ = members;
        let (outcome, component) = match chosen_groups.get(group) {
            Some(chosen)
                if status == PreviewStatus::Applicable
                    && selected_ids.contains(chosen.component.id.as_str()) =>
            {
                (GroupOutcome::Selected, Some(chosen.component.id.clone()))
            }
            Some(_) => {
                if required {
                    (GroupOutcome::NoMatchingVariant, None)
                } else {
                    (GroupOutcome::OptionalGroupUnavailable, None)
                }
            }
            None => {
                let outcome = group_selection_failed
                    .get(group)
                    .copied()
                    .unwrap_or(if required {
                        GroupOutcome::NoMatchingVariant
                    } else {
                        GroupOutcome::OptionalGroupUnavailable
                    });
                (outcome, None)
            }
        };
        groups.push(GroupReport {
            role: env.role,
            group: group.clone(),
            required,
            outcome,
            component,
        });
    }
    groups.sort_by(|left, right| left.group.cmp(&right.group));
    groups.dedup();

    let dependencies: Vec<DependencyReport> = accumulated_deps.into_values().collect();
    let mut conflicts: Vec<ConflictReport> = accumulated_conflicts
        .into_values()
        .map(|(report, _)| report)
        .collect();
    conflicts.sort_by(|left, right| {
        left.declared_by
            .cmp(&right.declared_by)
            .then_with(|| left.id.cmp(&right.id))
            .then_with(|| left.range.cmp(&right.range))
            .then_with(|| left.target.cmp(&right.target))
            .then_with(|| left.target_version.cmp(&right.target_version))
    });
    conflicts.dedup();

    let permissions = if status == PreviewStatus::Applicable {
        resolve_permissions(package, &selected_components, env, grants_blocked)?
    } else {
        PermissionsReport::default()
    };

    let would_activate: Vec<String> = selected
        .iter()
        .map(|component| component.component.clone())
        .collect();

    Ok(Preview {
        status,
        blocked_reasons: blocked.into_iter().collect(),
        package: package_report(package, signature),
        environment,
        selected,
        skipped,
        rejected,
        groups,
        dependencies,
        conflicts,
        permissions,
        would_activate,
    })
}

/// Origin/format helpers used by the report and by tooling.
impl ParsedPackage {
    /// Classification marker (`origin` in the preview report).
    pub fn origin(&self) -> &'static str {
        match self.format {
            PackageFormat::Unified => "localreel.package/v1",
            PackageFormat::LegacyPlugin => "legacy.plugin/v1",
            PackageFormat::LegacyExperience => match &self.legacy {
                Some(LegacyInfo::Experience { kind, .. }) if kind == "bundle" => {
                    "legacy.experience/v1#bundle"
                }
                _ => "legacy.experience/v1",
            },
        }
    }

    /// Format family name (`format` in the preview report).
    pub fn format_name(&self) -> &'static str {
        match self.format {
            PackageFormat::Unified => "localreel.package",
            PackageFormat::LegacyPlugin => "localreel.plugin",
            PackageFormat::LegacyExperience => "localreel.experience",
        }
    }

    /// Format version (`format_version` in the preview report).
    pub fn format_version(&self) -> u32 {
        1
    }
}
