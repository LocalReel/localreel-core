//! Read-side views, diagnostics, requests and replies.
//!
//! These types keep the four catalog states separate:
//!
//! * **declaration** — [`ProviderDeclaration`] (`provides`/`requires`);
//! * **availability** — [`Availability`] plus [`ProviderLifecycle`] and
//!   `has_binding`;
//! * **authorization** — per-caller [`AuthorizationDecision`] on each
//!   capability;
//! * **running instance** — provider id + generation carried by
//!   [`ProviderHandle`].

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::auth::AuthorizationDecision;
use crate::declaration::{ExternalCapability, ProviderDeclaration, ProviderHandle, Selection};
use crate::error::{format_cycle_path, format_offered, CycleStep};

/// Host-driven lifecycle state of a registered provider.
///
/// The catalog does not run a state machine of its own: the host reports
/// `disable`/`enable`/`report_failure` as real events happen, and `remove` or
/// `replace` ends a generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderLifecycle {
    /// Enabled (the provider may still be declaration-only when it has no
    /// binding; see `has_binding` on the status views).
    Active,
    /// Explicitly disabled by the host; calls fail with
    /// [`crate::CatalogError::ProviderDisabled`].
    Disabled,
    /// The host reported a failure; calls fail with
    /// [`crate::CatalogError::ProviderFailed`].
    Failed {
        /// Host-reported failure reason.
        reason: String,
    },
}

/// Whether a provider's declaration can currently serve calls.
///
/// Computed dynamically from the current catalog state (and, for a caller
/// view, from per-caller dependency authorization). `Available` means the
/// provider is enabled, bound and every required dependency is satisfied;
/// callers must *also* be authorized for the specific capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Availability {
    /// Enabled, bound, and all required dependencies satisfied.
    Available,
    /// Enabled declaration without a callable binding.
    NotBound,
    /// Disabled by the host.
    Disabled,
    /// Host reported the provider as failed.
    Failed {
        /// Host-reported failure reason.
        reason: String,
    },
    /// At least one required dependency is unsatisfied.
    DependencyUnsatisfied {
        /// Unsatisfied required requirements, in declaration order.
        issues: Vec<DependencyIssue>,
    },
}

impl fmt::Display for Availability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Available => formatter.write_str("available"),
            Self::NotBound => formatter.write_str("declared but not bound"),
            Self::Disabled => formatter.write_str("disabled"),
            Self::Failed { reason } => write!(formatter, "failed: {reason}"),
            Self::DependencyUnsatisfied { issues } => {
                write!(formatter, "dependency unsatisfied:")?;
                for (index, issue) in issues.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ";")?;
                    }
                    write!(formatter, " {issue}")?;
                }
                Ok(())
            }
        }
    }
}

/// One version of a capability that was offered (by a registered provider or
/// by an external source) during dependency matching.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OfferedVersion {
    /// Registered provider id, or the external source label when `external` is
    /// `true`.
    pub provider_id: String,
    /// Version that was offered.
    pub version: String,
    /// Whether the offer came from an external/host source.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
}

/// A required or optional dependency that is not satisfied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyIssue {
    /// Required capability.
    pub capability: String,
    /// Required range.
    pub range: String,
    /// Whether the requirement was declared optional. Optional issues appear
    /// only in degraded diagnostics (status queries); required issues block
    /// availability and calls.
    pub optional: bool,
    /// Why it is unsatisfied, with candidate-level detail.
    pub problem: DependencyProblem,
}

impl fmt::Display for DependencyIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.optional {
            write!(formatter, "optional ")?;
        }
        write!(
            formatter,
            "{} (range {}): {}",
            self.capability, self.range, self.problem
        )
    }
}

/// Classification of an unsatisfied dependency requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DependencyProblem {
    /// Neither a registered provider nor an external source offers the
    /// capability at all (and no removed provider offered a matching version).
    NoProvider,
    /// Providers or external sources offer the capability, but none within the
    /// requested range.
    VersionMismatch {
        /// Every offer of the capability that was seen, sorted by
        /// `(provider_id, version, external)`.
        offered: Vec<OfferedVersion>,
    },
    /// Version-matching candidates exist, but none can serve the caller.
    Unavailable {
        /// One entry per rejected candidate, sorted by provider id.
        candidates: Vec<RejectedCandidate>,
    },
}

impl fmt::Display for DependencyProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProvider => formatter.write_str("no provider or external source offers it"),
            Self::VersionMismatch { offered } => write!(
                formatter,
                "no offered version satisfies the range (offered: {})",
                format_offered(offered)
            ),
            Self::Unavailable { candidates } => {
                formatter.write_str("candidates rejected: ")?;
                for (index, candidate) in candidates.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, "; ")?;
                    }
                    write!(
                        formatter,
                        "{}@{}: {}",
                        candidate.provider_id, candidate.generation, candidate.reason
                    )?;
                }
                Ok(())
            }
        }
    }
}

/// A version-matching candidate that was rejected while satisfying a
/// dependency requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedCandidate {
    /// Candidate provider id.
    pub provider_id: String,
    /// Generation of the candidate at evaluation time (last generation for a
    /// removed provider).
    pub generation: u64,
    /// Why the candidate cannot satisfy the requirement.
    pub reason: RejectionReason,
}

/// Why a dependency candidate was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RejectionReason {
    /// The provider was removed; only its tombstone declaration remains for
    /// diagnostics.
    Removed,
    /// The provider is disabled.
    Disabled,
    /// The host reported the provider as failed.
    Failed {
        /// Host-reported failure reason.
        reason: String,
    },
    /// The provider has no binding.
    NotBound,
    /// The originating caller is not authorized for this candidate provider.
    Unauthorized {
        /// The authorization decision that was not `granted`.
        status: AuthorizationDecision,
    },
    /// The candidate's own required dependencies are unsatisfied.
    DependencyUnsatisfied {
        /// The candidate's required issues, in declaration order.
        issues: Vec<DependencyIssue>,
    },
    /// Walking the candidate's required dependencies ran into a required
    /// dependency cycle.
    Cycle {
        /// Readable cycle path; see [`CycleStep`].
        path: Vec<CycleStep>,
    },
}

impl fmt::Display for RejectionReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Removed => formatter.write_str("provider was removed"),
            Self::Disabled => formatter.write_str("provider is disabled"),
            Self::Failed { reason } => write!(formatter, "provider failed: {reason}"),
            Self::NotBound => formatter.write_str("provider is not bound"),
            Self::Unauthorized { status } => {
                write!(formatter, "caller is not authorized ({status})")
            }
            Self::DependencyUnsatisfied { issues } => {
                write!(formatter, "required dependencies are unsatisfied:")?;
                for (index, issue) in issues.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ";")?;
                    }
                    write!(formatter, " {issue}")?;
                }
                Ok(())
            }
            Self::Cycle { path } => {
                write!(
                    formatter,
                    "required dependency cycle: {}",
                    format_cycle_path(path)
                )
            }
        }
    }
}

/// Why a provider was not selected for a capability (selection-level
/// diagnostics, also used by [`crate::CatalogError::SelectionRejected`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateFailure {
    /// The provider id has never been registered in this catalog.
    NotRegistered,
    /// The provider was registered and later removed.
    Removed,
    /// The provider does not offer the requested capability.
    CapabilityNotOffered,
    /// The provider offers the capability at a version outside the requested
    /// range.
    VersionMismatch {
        /// The requested range.
        range: String,
        /// The version the provider offers for this capability.
        offered: String,
    },
    /// The provider does not support a requested role.
    RoleNotSupported {
        /// The requested role.
        required: String,
        /// Roles the provider supports.
        supported: Vec<String>,
    },
    /// The provider does not support the requested platform.
    PlatformNotSupported {
        /// The requested platform.
        required: String,
        /// Platforms the provider supports (empty means any).
        supported: Vec<String>,
    },
    /// The provider does not support the requested architecture.
    ArchNotSupported {
        /// The requested architecture.
        required: String,
        /// Architectures the provider supports (empty means any).
        supported: Vec<String>,
    },
    /// The provider is disabled.
    Disabled,
    /// The host reported the provider as failed.
    Failed {
        /// Host-reported failure reason.
        reason: String,
    },
    /// The provider has no binding.
    NotBound,
    /// The caller is not authorized for this capability on this provider.
    Unauthorized {
        /// The authorization decision that was not `granted`.
        status: AuthorizationDecision,
    },
    /// The provider's required dependencies are unsatisfied.
    DependencyUnsatisfied {
        /// Unsatisfied required issues, in declaration order.
        issues: Vec<DependencyIssue>,
    },
}

impl fmt::Display for CandidateFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegistered => formatter.write_str("provider is not registered"),
            Self::Removed => formatter.write_str("provider was removed"),
            Self::CapabilityNotOffered => {
                formatter.write_str("provider does not offer the capability")
            }
            Self::VersionMismatch { range, offered } => write!(
                formatter,
                "offered version {offered} does not satisfy range {range}"
            ),
            Self::RoleNotSupported {
                required,
                supported,
            } => {
                write!(
                    formatter,
                    "role {required:?} is not supported (supported: {supported:?})"
                )
            }
            Self::PlatformNotSupported {
                required,
                supported,
            } => {
                write!(
                    formatter,
                    "platform {required:?} is not supported (supported: {supported:?})"
                )
            }
            Self::ArchNotSupported {
                required,
                supported,
            } => {
                write!(
                    formatter,
                    "arch {required:?} is not supported (supported: {supported:?})"
                )
            }
            Self::Disabled => formatter.write_str("provider is disabled"),
            Self::Failed { reason } => write!(formatter, "provider failed: {reason}"),
            Self::NotBound => formatter.write_str("provider is not bound"),
            Self::Unauthorized { status } => {
                write!(formatter, "caller is not authorized ({status})")
            }
            Self::DependencyUnsatisfied { issues } => {
                write!(formatter, "required dependencies are unsatisfied:")?;
                for (index, issue) in issues.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ";")?;
                    }
                    write!(formatter, " {issue}")?;
                }
                Ok(())
            }
        }
    }
}

/// One rejected candidate in a selection-level diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateDiagnostic {
    /// Provider id considered.
    pub provider_id: String,
    /// Current generation (last generation for a removed provider; `None` when
    /// the id was never registered).
    pub generation: Option<u64>,
    /// Offered version of the requested capability, when the provider
    /// declares it.
    pub offered_version: Option<String>,
    /// Why the provider is not callable.
    pub failure: CandidateFailure,
}

/// A caller view used by the query methods: caller identity plus optional
/// host-supplied time for grant expiry.
///
/// With `viewer: None`, queries return a structural view (availability ignores
/// authorization, `authorization` is `None`, `callable` is `false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewer<'a> {
    /// Caller whose authorization is evaluated.
    pub caller: &'a str,
    /// Host-supplied time in Unix milliseconds for evaluating grant expiry.
    pub now_unix_ms: Option<u64>,
}

impl<'a> Viewer<'a> {
    /// Structural-aware viewer for `caller` with no host time.
    pub fn new(caller: &'a str) -> Self {
        Self {
            caller,
            now_unix_ms: None,
        }
    }

    /// Add the host-supplied time used for expiry checks.
    pub fn with_now(mut self, unix_ms: u64) -> Self {
        self.now_unix_ms = Some(unix_ms);
        self
    }
}

/// Authorization state of one capability offered by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityStatus {
    /// Capability name.
    pub capability: String,
    /// Version offered by the provider.
    pub version: String,
    /// Authorization decision for the viewer's caller (`None` in the
    /// structural view).
    pub authorization: Option<AuthorizationDecision>,
    /// Whether the provider is available *and* the viewer's caller is
    /// authorized for this capability. Always `false` in the structural view.
    pub callable: bool,
}

/// Full status of one registered provider: declaration, availability,
/// authorization and instance generation side by side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    /// Instance handle (provider id + current generation).
    pub handle: ProviderHandle,
    /// Provider id (same as `handle.provider_id`; convenience duplicate).
    pub provider_id: String,
    /// The registered declaration.
    pub declaration: ProviderDeclaration,
    /// Host-driven lifecycle state.
    pub lifecycle: ProviderLifecycle,
    /// Whether a callable binding is attached.
    pub has_binding: bool,
    /// Availability computed for the viewer (caller-aware dependency
    /// authorization when a viewer was supplied; structural otherwise).
    pub availability: Availability,
    /// Unsatisfied *optional* dependencies, in declaration order. Optional
    /// degradations never affect `availability` or calls. Empty for a
    /// disabled, failed or unbound provider (lifecycle short-circuits
    /// dependency evaluation).
    pub degraded: Vec<DependencyIssue>,
    /// Per-capability authorization/callability, sorted by capability name.
    pub capabilities: Vec<CapabilityStatus>,
}

/// A provider that offers one capability, as seen by
/// [`CapabilityCatalog::describe_capability`](crate::CapabilityCatalog::describe_capability).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCandidate {
    /// Instance handle (provider id + current generation).
    pub handle: ProviderHandle,
    /// Provider id (convenience duplicate of `handle.provider_id`).
    pub provider_id: String,
    /// Version this provider offers for the described capability.
    pub offered_version: String,
    /// The registered declaration.
    pub declaration: ProviderDeclaration,
    /// Host-driven lifecycle state.
    pub lifecycle: ProviderLifecycle,
    /// Whether a callable binding is attached.
    pub has_binding: bool,
    /// Availability computed for the viewer.
    pub availability: Availability,
    /// Authorization decision for the viewer's caller (`None` in the
    /// structural view).
    pub authorization: Option<AuthorizationDecision>,
    /// Whether the provider is available *and* authorized for the viewer
    /// (`false` in the structural view).
    pub callable: bool,
}

/// Result of describing one capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDescription {
    /// Capability name.
    pub capability: String,
    /// Registered providers that declare the capability, sorted by provider
    /// id.
    pub providers: Vec<ProviderCandidate>,
    /// External/host sources that provide the capability, sorted by source.
    pub external: Vec<ExternalCapability>,
}

/// One row of [`CapabilityCatalog::list_capabilities`](crate::CapabilityCatalog::list_capabilities).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySummary {
    /// Capability name.
    pub capability: String,
    /// Registered provider ids that offer it, sorted.
    pub providers: Vec<String>,
    /// External source labels that provide it, sorted.
    pub external: Vec<String>,
}

/// Result of resolving a capability to a provider without invoking it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedProvider {
    /// Handle of the provider generation that was selected.
    pub handle: ProviderHandle,
    /// Capability that was resolved.
    pub capability: String,
    /// Version the selected provider offers for the capability.
    pub offered_version: String,
}

/// Successful invocation of a provider binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallOutcome {
    /// Provider that served the call.
    pub provider_id: String,
    /// Generation that served the call (for audit).
    pub generation: u64,
    /// Capability that was invoked.
    pub capability: String,
    /// Version the provider offers for the capability.
    pub offered_version: String,
    /// Provider reply payload.
    pub value: serde_json::Value,
}

/// A host-mediated capability call.
///
/// Either supply `handle` to pin one provider generation (in which case
/// `selection` must be empty), or leave `handle: None` and let the selection
/// resolve a provider for `capability`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRequest {
    /// Caller identity authorization is checked for.
    pub caller: String,
    /// Capability to invoke.
    pub capability: String,
    /// Provider-defined operation/action name.
    pub operation: String,
    /// Opaque JSON payload.
    #[serde(default)]
    pub payload: serde_json::Value,
    /// Selection used when `handle` is `None`.
    #[serde(default)]
    pub selection: Selection,
    /// Optional pinned provider generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<ProviderHandle>,
    /// Host-supplied time in Unix milliseconds for grant expiry checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_unix_ms: Option<u64>,
}

impl CallRequest {
    /// Build a call with an empty payload, empty selection, no handle and no
    /// host time.
    pub fn new(
        caller: impl Into<String>,
        capability: impl Into<String>,
        operation: impl Into<String>,
    ) -> Self {
        Self {
            caller: caller.into(),
            capability: capability.into(),
            operation: operation.into(),
            payload: serde_json::Value::Null,
            selection: Selection::default(),
            handle: None,
            now_unix_ms: None,
        }
    }

    /// Set the payload.
    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = payload;
        self
    }

    /// Set the selection.
    pub fn with_selection(mut self, selection: Selection) -> Self {
        self.selection = selection;
        self
    }

    /// Pin a provider id (sets `selection.provider_id`).
    pub fn with_provider(mut self, provider_id: impl Into<String>) -> Self {
        self.selection = Selection::for_provider(provider_id);
        self
    }

    /// Pin a provider handle (clears the selection).
    pub fn with_handle(mut self, handle: ProviderHandle) -> Self {
        self.handle = Some(handle);
        self.selection = Selection::default();
        self
    }

    /// Supply the host time used for grant expiry checks.
    pub fn with_now(mut self, unix_ms: u64) -> Self {
        self.now_unix_ms = Some(unix_ms);
        self
    }
}

/// A resolve request: the call-selection inputs without an operation/payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveRequest {
    /// Caller identity authorization is checked for.
    pub caller: String,
    /// Capability to resolve.
    pub capability: String,
    /// Selection constraints (empty = unpinned, no preference).
    #[serde(default)]
    pub selection: Selection,
    /// Host-supplied time in Unix milliseconds for grant expiry checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_unix_ms: Option<u64>,
}

impl ResolveRequest {
    /// Build a resolve request with an empty selection and no host time.
    pub fn new(caller: impl Into<String>, capability: impl Into<String>) -> Self {
        Self {
            caller: caller.into(),
            capability: capability.into(),
            selection: Selection::default(),
            now_unix_ms: None,
        }
    }

    /// Set the selection.
    pub fn with_selection(mut self, selection: Selection) -> Self {
        self.selection = selection;
        self
    }

    /// Pin a provider id (sets `selection.provider_id`).
    pub fn with_provider(mut self, provider_id: impl Into<String>) -> Self {
        self.selection = Selection::for_provider(provider_id);
        self
    }

    /// Supply the host time used for grant expiry checks.
    pub fn with_now(mut self, unix_ms: u64) -> Self {
        self.now_unix_ms = Some(unix_ms);
        self
    }
}
