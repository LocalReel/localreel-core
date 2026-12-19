//! Errors and diagnostics produced by the capability catalog.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::auth::AuthorizationDecision;
use crate::view::{CandidateDiagnostic, CandidateFailure, DependencyIssue, OfferedVersion};

/// An error returned by a provider binding.
///
/// The catalog wraps this in [`CatalogError::ProviderError`] and leaves the
/// provider's own classification untouched so the host can map it (for
/// example onto a sidecar protocol error or an HTTP status).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    /// Stable provider-defined error code (for example `not_found`).
    pub code: String,
    /// Human-readable detail.
    pub message: String,
}

impl ProviderError {
    /// Create a provider error.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProviderError {}

/// One edge of a required-dependency cycle.
///
/// A step says "provider `provider_id` requires capability `capability`,
/// which leads to the next provider in the path". The last step's capability
/// leads back to the first step's provider, so a self-dependency is a single
/// step `{ p, a }` (`p --a--> p`) and a two-provider cycle is
/// `[{ p, a }, { q, b }]` (`p --a--> q --b--> p`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CycleStep {
    /// Provider that declares the requirement.
    pub provider_id: String,
    /// Capability required by [`CycleStep::provider_id`] from the next provider.
    pub capability: String,
}

/// Render a cycle path as `p --a--> q --b--> p`.
///
/// An empty path renders as the empty string.
pub fn format_cycle_path(path: &[CycleStep]) -> String {
    let Some(first) = path.first() else {
        return String::new();
    };
    let mut out = String::new();
    for step in path {
        out.push_str(&step.provider_id);
        out.push_str(" --");
        out.push_str(&step.capability);
        out.push_str("--> ");
    }
    out.push_str(&first.provider_id);
    out
}

pub(crate) fn format_offered(offered: &[OfferedVersion]) -> String {
    if offered.is_empty() {
        return "none".to_string();
    }
    offered
        .iter()
        .map(|offer| {
            if offer.external {
                format!("{}@{} (external)", offer.provider_id, offer.version)
            } else {
                format!("{}@{}", offer.provider_id, offer.version)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Everything that can go wrong in a catalog operation.
///
/// Variants are intentionally fine-grained so a host can distinguish "no
/// provider", "version mismatch", "disabled", "failed", "not bound",
/// "unauthorized", "dependency missing / cycle", "stale generation",
/// "provider error" and "provider panic" without parsing strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogError {
    /// A capability name violates the T15 grammar.
    InvalidCapabilityName {
        /// The rejected name.
        capability: String,
    },
    /// A provider id violates `[a-z0-9][a-z0-9._-]*` (<=128 chars).
    InvalidProviderId {
        /// The rejected id.
        provider_id: String,
    },
    /// A version string failed `localreel_experience::semver::Version::parse`.
    InvalidVersion {
        /// Which input carried the version (for example `provider.version`).
        field: String,
        /// The rejected value.
        value: String,
    },
    /// A range string failed `localreel_experience::semver::Range::parse`.
    InvalidRange {
        /// Which input carried the range.
        field: String,
        /// The rejected value.
        value: String,
    },
    /// A caller identity is empty, too long, padded or contains control chars.
    InvalidCaller {
        /// The rejected caller.
        caller: String,
    },
    /// An operation name violates the operation grammar.
    InvalidOperation {
        /// The rejected operation.
        operation: String,
    },
    /// A provider declaration failed validation (see the message for the field).
    InvalidDeclaration {
        /// What is wrong with the declaration.
        reason: String,
    },
    /// A selection is malformed (for example `provider_id` and `preferred`
    /// both set, duplicate preferences, unknown role/platform/arch).
    InvalidSelection {
        /// What is wrong with the selection.
        reason: String,
    },
    /// An external capability registration is malformed.
    InvalidExternal {
        /// What is wrong with the registration.
        reason: String,
    },
    /// A host-reported failure reason is empty, too long or has control chars.
    InvalidFailureReason {
        /// What is wrong with the reason.
        reason: String,
    },
    /// `replace` was handed a declaration for a different provider id.
    ProviderIdMismatch {
        /// Provider id carried by the handle.
        handle_provider_id: String,
        /// Provider id carried by the declaration.
        declaration_provider_id: String,
    },
    /// A provider with this id is already registered. Replacement must be an
    /// explicit [`crate::CapabilityCatalog::replace`] (new generation).
    ProviderExists {
        /// The already-registered provider id.
        provider_id: String,
    },
    /// No provider with this id has ever been registered in this catalog.
    ProviderNotRegistered {
        /// The unknown provider id.
        provider_id: String,
    },
    /// The provider was registered earlier but has been removed.
    ProviderRemoved {
        /// The removed provider id.
        provider_id: String,
    },
    /// A handle refers to an older generation of a currently registered
    /// provider (after `replace`).
    StaleHandle {
        /// Provider id carried by the handle.
        provider_id: String,
        /// Current generation of the provider.
        expected_generation: u64,
        /// Generation carried by the stale handle.
        actual_generation: u64,
    },
    /// `bind` was called on a provider that already has a binding.
    ProviderAlreadyBound {
        /// Provider id.
        provider_id: String,
        /// Generation of the bound provider.
        generation: u64,
    },
    /// `describe_capability` was asked for a capability no provider declares
    /// and no external source provides.
    CapabilityNotFound {
        /// The unknown capability.
        capability: String,
    },
    /// No registered provider offers the capability at all (and no external
    /// source provides it).
    NoProvider {
        /// The capability that cannot be resolved.
        capability: String,
    },
    /// The explicitly selected provider does not offer the capability.
    CapabilityNotOffered {
        /// The selected provider.
        provider_id: String,
        /// The capability it does not offer.
        capability: String,
    },
    /// The capability is only provided by an external/host source and cannot
    /// be invoked through the catalog (external sources satisfy dependencies
    /// only; the host already owns the call path to them).
    ExternalCapabilityNotCallable {
        /// The external-only capability.
        capability: String,
    },
    /// No offered version of the capability satisfies the requested range.
    VersionMismatch {
        /// The capability.
        capability: String,
        /// The rejected range.
        range: String,
        /// Versions that were offered and did not match.
        offered: Vec<OfferedVersion>,
    },
    /// The explicitly selected provider failed a role/platform/arch filter.
    SelectionRejected {
        /// The selected provider.
        provider_id: String,
        /// The capability being resolved.
        capability: String,
        /// Why the provider was rejected.
        failure: CandidateFailure,
    },
    /// Candidates exist, but none is callable for this caller; `diagnostics`
    /// explains every rejected candidate (sorted by provider id).
    NoCallableProvider {
        /// The capability being resolved.
        capability: String,
        /// One entry per candidate that was considered, sorted by id.
        diagnostics: Vec<CandidateDiagnostic>,
    },
    /// Several providers are equally eligible and neither `provider_id` nor
    /// `preferred` disambiguates them.
    AmbiguousSelection {
        /// The capability being resolved.
        capability: String,
        /// Sorted ids of the eligible candidates.
        candidates: Vec<String>,
    },
    /// The selected provider is disabled by the host.
    ProviderDisabled {
        /// The disabled provider.
        provider_id: String,
    },
    /// The host reported the provider as failed.
    ProviderFailed {
        /// The failed provider.
        provider_id: String,
        /// Host-reported failure reason.
        reason: String,
    },
    /// The provider is declared (or disabled) but has no callable binding.
    ProviderNotBound {
        /// The unbound provider.
        provider_id: String,
    },
    /// The caller is not authorized for the capability (on the provider).
    Unauthorized {
        /// The caller that was checked.
        caller: String,
        /// The capability.
        capability: String,
        /// The provider the caller wanted to invoke.
        provider_id: String,
        /// Authorization decision that was not `granted`.
        status: AuthorizationDecision,
    },
    /// One or more required dependencies of the provider are unsatisfied.
    /// Each issue distinguishes no provider, version mismatch, rejected
    /// candidates (disabled/failed/not bound/unauthorized/removed/nested
    /// dependency/cycle) and carries a readable cycle path.
    DependencyUnsatisfied {
        /// The provider that cannot be used.
        provider_id: String,
        /// Unsatisfied required requirements, in declaration order.
        issues: Vec<DependencyIssue>,
    },
    /// The provider binding returned an error.
    ProviderError {
        /// The provider.
        provider_id: String,
        /// Generation that was invoked.
        generation: u64,
        /// The provider's own error.
        error: ProviderError,
    },
    /// The provider binding panicked; the panic was caught and converted.
    ProviderPanicked {
        /// The provider.
        provider_id: String,
        /// Generation that was invoked.
        generation: u64,
        /// Panic message (or `non-string panic payload`), bounded to 512 bytes.
        message: String,
    },
    /// The injected authorizer panicked; the panic was caught and converted.
    AuthorizerPanicked {
        /// Panic message (or `non-string panic payload`), bounded to 512 bytes.
        message: String,
    },
    /// The injected authorizer does not implement grant/revoke.
    AuthorizationUnsupported,
    /// The same external `(capability, source)` pair is already registered.
    ExternalAlreadyRegistered {
        /// The capability.
        capability: String,
        /// The external source label.
        source: String,
    },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCapabilityName { capability } => write!(
                formatter,
                "invalid capability name {capability:?}: expected [a-z][a-z0-9-]*(\\.[a-z0-9-]+)+ (<=128 chars)"
            ),
            Self::InvalidProviderId { provider_id } => write!(
                formatter,
                "invalid provider id {provider_id:?}: expected [a-z0-9][a-z0-9._-]* (<=128 chars)"
            ),
            Self::InvalidVersion { field, value } => {
                write!(formatter, "invalid version for {field}: {value:?}")
            }
            Self::InvalidRange { field, value } => {
                write!(formatter, "invalid version range for {field}: {value:?}")
            }
            Self::InvalidCaller { caller } => write!(formatter, "invalid caller {caller:?}"),
            Self::InvalidOperation { operation } => write!(
                formatter,
                "invalid operation {operation:?}: expected [A-Za-z0-9][A-Za-z0-9._:-]* (<=128 chars)"
            ),
            Self::InvalidDeclaration { reason } => {
                write!(formatter, "invalid provider declaration: {reason}")
            }
            Self::InvalidSelection { reason } => write!(formatter, "invalid selection: {reason}"),
            Self::InvalidExternal { reason } => {
                write!(formatter, "invalid external capability: {reason}")
            }
            Self::InvalidFailureReason { reason } => {
                write!(formatter, "invalid failure reason: {reason}")
            }
            Self::ProviderIdMismatch {
                handle_provider_id,
                declaration_provider_id,
            } => write!(
                formatter,
                "handle belongs to provider {handle_provider_id:?} but declaration is for {declaration_provider_id:?}"
            ),
            Self::ProviderExists { provider_id } => write!(
                formatter,
                "provider {provider_id:?} is already registered; replace it to create a new generation"
            ),
            Self::ProviderNotRegistered { provider_id } => {
                write!(formatter, "provider {provider_id:?} is not registered")
            }
            Self::ProviderRemoved { provider_id } => {
                write!(formatter, "provider {provider_id:?} has been removed")
            }
            Self::StaleHandle {
                provider_id,
                expected_generation,
                actual_generation,
            } => write!(
                formatter,
                "stale handle for provider {provider_id:?}: current generation is {expected_generation}, handle generation is {actual_generation}"
            ),
            Self::ProviderAlreadyBound {
                provider_id,
                generation,
            } => write!(
                formatter,
                "provider {provider_id:?} (generation {generation}) already has a binding"
            ),
            Self::CapabilityNotFound { capability } => write!(
                formatter,
                "capability {capability:?} is not declared by any provider or external source"
            ),
            Self::NoProvider { capability } => {
                write!(formatter, "no provider offers capability {capability:?}")
            }
            Self::CapabilityNotOffered {
                provider_id,
                capability,
            } => write!(
                formatter,
                "provider {provider_id:?} does not offer capability {capability:?}"
            ),
            Self::ExternalCapabilityNotCallable { capability } => write!(
                formatter,
                "capability {capability:?} is only provided externally and cannot be invoked through the catalog"
            ),
            Self::VersionMismatch {
                capability,
                range,
                offered,
            } => write!(
                formatter,
                "no offered version of capability {capability:?} satisfies range {range:?} (offered: {})",
                format_offered(offered)
            ),
            Self::SelectionRejected {
                provider_id,
                capability,
                failure,
            } => write!(
                formatter,
                "provider {provider_id:?} cannot serve capability {capability:?}: {failure}"
            ),
            Self::NoCallableProvider {
                capability,
                diagnostics,
            } => {
                write!(
                    formatter,
                    "no callable provider for capability {capability:?}"
                )?;
                if diagnostics.is_empty() {
                    return Ok(());
                }
                write!(formatter, " (")?;
                for (index, diagnostic) in diagnostics.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, "; ")?;
                    }
                    write!(formatter, "{}: {}", diagnostic.provider_id, diagnostic.failure)?;
                }
                write!(formatter, ")")
            }
            Self::AmbiguousSelection {
                capability,
                candidates,
            } => write!(
                formatter,
                "capability {capability:?} has {} equally eligible providers ({}); specify provider_id or a preferred order",
                candidates.len(),
                candidates.join(", ")
            ),
            Self::ProviderDisabled { provider_id } => {
                write!(formatter, "provider {provider_id:?} is disabled")
            }
            Self::ProviderFailed {
                provider_id,
                reason,
            } => write!(formatter, "provider {provider_id:?} has failed: {reason}"),
            Self::ProviderNotBound { provider_id } => write!(
                formatter,
                "provider {provider_id:?} is declared but has no callable binding"
            ),
            Self::Unauthorized {
                caller,
                capability,
                provider_id,
                status,
            } => write!(
                formatter,
                "caller {caller:?} is not authorized for capability {capability:?} on provider {provider_id:?} ({status})"
            ),
            Self::DependencyUnsatisfied {
                provider_id,
                issues,
            } => {
                write!(
                    formatter,
                    "provider {provider_id:?} has unsatisfied required dependencies:"
                )?;
                for (index, issue) in issues.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ";")?;
                    }
                    write!(formatter, " {issue}")?;
                }
                Ok(())
            }
            Self::ProviderError {
                provider_id,
                generation,
                error,
            } => write!(
                formatter,
                "provider {provider_id:?} (generation {generation}) returned error {error}"
            ),
            Self::ProviderPanicked {
                provider_id,
                generation,
                message,
            } => write!(
                formatter,
                "provider {provider_id:?} (generation {generation}) panicked: {message}"
            ),
            Self::AuthorizerPanicked { message } => {
                write!(formatter, "authorizer panicked: {message}")
            }
            Self::AuthorizationUnsupported => {
                write!(
                    formatter,
                    "the configured authorizer does not support grant or revoke"
                )
            }
            Self::ExternalAlreadyRegistered { capability, source } => write!(
                formatter,
                "external capability {capability:?} from source {source:?} is already registered"
            ),
        }
    }
}

impl std::error::Error for CatalogError {}
