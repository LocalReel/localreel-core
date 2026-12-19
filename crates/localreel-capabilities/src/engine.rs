//! Pure evaluation engine: dependency resolution, cycle detection, selection
//! and call preparation/invocation.
//!
//! Everything in this module is pure with respect to the catalog state: it
//! works on an immutable [`Snapshot`] and never holds a catalog lock or calls
//! a provider binding while a lock is held. Authorization calls go to the
//! injected [`Authorizer`] and panics from it are caught and converted; the
//! provider binding is only invoked by [`invoke`], after all checks passed,
//! inside `catch_unwind`.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use localreel_experience::semver::{Range, Version};

use crate::auth::{AuthorizationDecision, AuthorizationRequest, Authorizer};
use crate::binding::{panic_message, ProviderBinding, ProviderRequest};
use crate::declaration::{
    ExternalCapability, ProviderDeclaration, ProviderHandle, Requirement, Selection,
};
use crate::error::{CatalogError, CycleStep};
use crate::view::{
    Availability, CallOutcome, CandidateDiagnostic, CandidateFailure, DependencyIssue,
    DependencyProblem, OfferedVersion, ProviderLifecycle, RejectedCandidate, RejectionReason,
    ResolvedProvider,
};

/// A removed provider kept as a tombstone for diagnostics.
#[derive(Clone)]
pub(crate) struct RemovedProvider {
    pub(crate) generation: u64,
    pub(crate) declaration: Arc<ProviderDeclaration>,
}

/// Immutable view of one registered provider at snapshot time.
#[derive(Clone)]
pub(crate) struct ProviderSnapshot {
    pub(crate) declaration: Arc<ProviderDeclaration>,
    pub(crate) generation: u64,
    pub(crate) lifecycle: ProviderLifecycle,
    pub(crate) binding: Option<Arc<dyn ProviderBinding>>,
}

/// Consistent, immutable copy of the catalog state used for one operation.
///
/// Taking a snapshot under a short read lock and evaluating outside the lock
/// means a slow, failing or panicking authorizer/binding can never block
/// registration changes or other calls, and no lock is held while foreign
/// code runs.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) providers: BTreeMap<String, ProviderSnapshot>,
    pub(crate) removed: BTreeMap<String, RemovedProvider>,
    pub(crate) externals: BTreeMap<String, BTreeMap<String, ExternalCapability>>,
    pub(crate) authorizer: Arc<dyn Authorizer>,
}

impl Snapshot {
    /// Error for a provider id that is not currently registered: distinguishes
    /// a removed provider from one that was never registered.
    pub(crate) fn missing_error(&self, provider_id: &str) -> CatalogError {
        if self.removed.contains_key(provider_id) {
            CatalogError::ProviderRemoved {
                provider_id: provider_id.to_string(),
            }
        } else {
            CatalogError::ProviderNotRegistered {
                provider_id: provider_id.to_string(),
            }
        }
    }

    /// Ask the authorizer, catching panics and mapping them to
    /// [`CatalogError::AuthorizerPanicked`].
    ///
    /// With `caller: None` (structural view) no authorization is evaluated and
    /// `None` is returned.
    pub(crate) fn authorize(
        &self,
        caller: Option<&str>,
        capability: &str,
        provider_id: Option<&str>,
        now_unix_ms: Option<u64>,
    ) -> Result<Option<AuthorizationDecision>, CatalogError> {
        let Some(caller) = caller else {
            return Ok(None);
        };
        let request = AuthorizationRequest {
            caller,
            capability,
            provider_id,
            now_unix_ms,
        };
        match catch_unwind(AssertUnwindSafe(|| self.authorizer.decide(&request))) {
            Ok(decision) => Ok(Some(decision)),
            Err(payload) => Err(CatalogError::AuthorizerPanicked {
                message: panic_message(payload.as_ref()),
            }),
        }
    }

    /// Structural availability of one provider plus degraded optional
    /// diagnostics. Returns [`CatalogError::ProviderNotRegistered`] or
    /// [`CatalogError::ProviderRemoved`] when the id is absent.
    pub(crate) fn evaluate_provider(
        &self,
        provider_id: &str,
        caller: Option<&str>,
        now_unix_ms: Option<u64>,
        include_optional: bool,
    ) -> Result<ProviderEvaluation, CatalogError> {
        let Some(provider) = self.providers.get(provider_id) else {
            return Err(self.missing_error(provider_id));
        };
        let availability = match &provider.lifecycle {
            ProviderLifecycle::Disabled => Availability::Disabled,
            ProviderLifecycle::Failed { reason } => Availability::Failed {
                reason: reason.clone(),
            },
            ProviderLifecycle::Active => {
                if provider.binding.is_none() {
                    Availability::NotBound
                } else {
                    let ctx = EvalCtx {
                        snapshot: self,
                        caller,
                        now_unix_ms,
                    };
                    let mut stack = vec![StackFrame {
                        provider_id: provider_id.to_string(),
                        via_capability: None,
                    }];
                    let mut memo = BTreeMap::new();
                    let issues =
                        provider_required_issues(&ctx, provider_id, &mut stack, &mut memo)?;
                    stack.pop();
                    if issues.is_empty() {
                        Availability::Available
                    } else {
                        Availability::DependencyUnsatisfied { issues }
                    }
                }
            }
        };
        let mut degraded = Vec::new();
        if include_optional && matches!(availability, Availability::Available) {
            let ctx = EvalCtx {
                snapshot: self,
                caller,
                now_unix_ms,
            };
            for requirement in provider.declaration.requires.iter().filter(|r| r.optional) {
                // Optional requirements are not part of the required graph:
                // evaluate each with an empty stack so a consumer's optional
                // edge never participates in cycle detection.
                let mut stack = Vec::new();
                let mut memo = BTreeMap::new();
                if let RequirementOutcome::Unsatisfied(problem) =
                    evaluate_requirement(&ctx, requirement, &mut stack, &mut memo)?
                {
                    degraded.push(DependencyIssue {
                        capability: requirement.capability.clone(),
                        range: requirement.range.clone(),
                        optional: true,
                        problem,
                    });
                }
            }
        }
        Ok(ProviderEvaluation {
            availability,
            degraded,
        })
    }
}

/// Result of evaluating one provider's structural availability.
pub(crate) struct ProviderEvaluation {
    pub(crate) availability: Availability,
    pub(crate) degraded: Vec<DependencyIssue>,
}

struct EvalCtx<'a> {
    snapshot: &'a Snapshot,
    caller: Option<&'a str>,
    now_unix_ms: Option<u64>,
}

#[derive(Clone)]
struct StackFrame {
    provider_id: String,
    /// Capability through which this provider was entered from the previous
    /// frame (`None` for the root).
    via_capability: Option<String>,
}

enum RequirementOutcome {
    Satisfied,
    Unsatisfied(DependencyProblem),
}

/// Which part of a requirement's evaluation failed, if any.
fn unsatisfied(problem: DependencyProblem) -> RequirementOutcome {
    RequirementOutcome::Unsatisfied(problem)
}

/// Compute the required-dependency issues for one provider.
///
/// `provider_id` must already be on `stack`; `stack` holds the current
/// required-dependency path for cycle detection and `memo` caches required
/// issues per provider for this top-level evaluation.
fn provider_required_issues(
    ctx: &EvalCtx<'_>,
    provider_id: &str,
    stack: &mut Vec<StackFrame>,
    memo: &mut BTreeMap<String, Vec<DependencyIssue>>,
) -> Result<Vec<DependencyIssue>, CatalogError> {
    if let Some(cached) = memo.get(provider_id) {
        return Ok(cached.clone());
    }
    let Some(provider) = ctx.snapshot.providers.get(provider_id) else {
        return Ok(Vec::new());
    };
    let mut issues = Vec::new();
    for requirement in provider.declaration.requires.iter().filter(|r| !r.optional) {
        match evaluate_requirement(ctx, requirement, stack, memo)? {
            RequirementOutcome::Satisfied => {}
            RequirementOutcome::Unsatisfied(problem) => issues.push(DependencyIssue {
                capability: requirement.capability.clone(),
                range: requirement.range.clone(),
                optional: false,
                problem,
            }),
        }
    }
    memo.insert(provider_id.to_string(), issues.clone());
    Ok(issues)
}

/// Evaluate one requirement (required or optional) against the snapshot.
///
/// Resolution order: external sources first (in source-label order), then
/// registered providers in ascending provider id, then removed providers
/// (tombstones) for diagnostics. The first usable candidate satisfies the
/// requirement; otherwise the outcome explains every candidate.
fn evaluate_requirement(
    ctx: &EvalCtx<'_>,
    requirement: &Requirement,
    stack: &mut Vec<StackFrame>,
    memo: &mut BTreeMap<String, Vec<DependencyIssue>>,
) -> Result<RequirementOutcome, CatalogError> {
    let capability = requirement.capability.as_str();
    let Some(range) = Range::parse(&requirement.range) else {
        // Declarations are validated before registration; keep a deterministic
        // outcome if a malformed range ever reaches here.
        return Ok(unsatisfied(DependencyProblem::VersionMismatch {
            offered: Vec::new(),
        }));
    };

    let mut offered: Vec<OfferedVersion> = Vec::new();

    // 1. External/host sources satisfy requirements and are checked first.
    if let Some(sources) = ctx.snapshot.externals.get(capability) {
        for (source, external) in sources {
            offered.push(OfferedVersion {
                provider_id: source.clone(),
                version: external.version.clone(),
                external: true,
            });
            if let Some(version) = Version::parse(&external.version) {
                if range.matches(&version) {
                    return Ok(RequirementOutcome::Satisfied);
                }
            }
        }
    }

    // 2. Registered providers (sorted by provider id via the BTreeMap).
    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    for (provider_id, provider) in &ctx.snapshot.providers {
        let Some(offer) = provider.declaration.offered_version(capability) else {
            continue;
        };
        offered.push(OfferedVersion {
            provider_id: provider_id.clone(),
            version: offer.to_string(),
            external: false,
        });
        if let Some(version) = Version::parse(offer) {
            if range.matches(&version) {
                candidates.push(Candidate {
                    provider_id,
                    provider,
                });
            }
        }
    }
    offered.sort();

    // Removed providers whose declaration would have matched the range are
    // kept as diagnostics so consumers learn that a provider was removed.
    let mut removed_candidates: Vec<(&str, &RemovedProvider)> = Vec::new();
    for (provider_id, removed) in &ctx.snapshot.removed {
        if let Some(offer) = removed.declaration.offered_version(capability) {
            if let Some(version) = Version::parse(offer) {
                if range.matches(&version) {
                    removed_candidates.push((provider_id.as_str(), removed));
                }
            }
        }
    }

    if candidates.is_empty() && removed_candidates.is_empty() {
        if offered.is_empty() {
            return Ok(unsatisfied(DependencyProblem::NoProvider));
        }
        return Ok(unsatisfied(DependencyProblem::VersionMismatch { offered }));
    }

    let mut rejections: Vec<RejectedCandidate> = Vec::new();
    for candidate in &candidates {
        let provider_id = candidate.provider_id;
        let generation = candidate.provider.generation;

        // A candidate already on the required-dependency stack closes a cycle.
        if let Some(index) = stack
            .iter()
            .position(|frame| frame.provider_id == provider_id)
        {
            let path = cycle_steps(stack, capability, index);
            rejections.push(RejectedCandidate {
                provider_id: provider_id.to_string(),
                generation,
                reason: RejectionReason::Cycle { path },
            });
            continue;
        }

        match &candidate.provider.lifecycle {
            ProviderLifecycle::Disabled => {
                rejections.push(RejectedCandidate {
                    provider_id: provider_id.to_string(),
                    generation,
                    reason: RejectionReason::Disabled,
                });
                continue;
            }
            ProviderLifecycle::Failed { reason } => {
                rejections.push(RejectedCandidate {
                    provider_id: provider_id.to_string(),
                    generation,
                    reason: RejectionReason::Failed {
                        reason: reason.clone(),
                    },
                });
                continue;
            }
            ProviderLifecycle::Active => {}
        }
        if candidate.provider.binding.is_none() {
            rejections.push(RejectedCandidate {
                provider_id: provider_id.to_string(),
                generation,
                reason: RejectionReason::NotBound,
            });
            continue;
        }

        // The originating caller must be authorized for the dependency
        // capability on the candidate provider.
        if let Some(caller) = ctx.caller {
            let decision = ctx
                .snapshot
                .authorize(Some(caller), capability, Some(provider_id), ctx.now_unix_ms)?
                .unwrap_or(AuthorizationDecision::Unknown);
            if !decision.is_granted() {
                rejections.push(RejectedCandidate {
                    provider_id: provider_id.to_string(),
                    generation,
                    reason: RejectionReason::Unauthorized { status: decision },
                });
                continue;
            }
        }

        // Recursively evaluate the candidate's own required dependencies.
        let issues = if let Some(cached) = memo.get(provider_id) {
            cached.clone()
        } else {
            stack.push(StackFrame {
                provider_id: provider_id.to_string(),
                via_capability: Some(capability.to_string()),
            });
            let result = provider_required_issues(ctx, provider_id, stack, memo);
            stack.pop();
            result?
        };
        if issues.is_empty() {
            return Ok(RequirementOutcome::Satisfied);
        }
        let reason = match find_first_cycle(&issues) {
            Some(path) => RejectionReason::Cycle { path },
            None => RejectionReason::DependencyUnsatisfied { issues },
        };
        rejections.push(RejectedCandidate {
            provider_id: provider_id.to_string(),
            generation,
            reason,
        });
    }

    for (provider_id, removed) in &removed_candidates {
        rejections.push(RejectedCandidate {
            provider_id: (*provider_id).to_string(),
            generation: removed.generation,
            reason: RejectionReason::Removed,
        });
    }

    if rejections.is_empty() {
        return Ok(unsatisfied(DependencyProblem::NoProvider));
    }
    Ok(unsatisfied(DependencyProblem::Unavailable {
        candidates: rejections,
    }))
}

struct Candidate<'a> {
    provider_id: &'a str,
    provider: &'a ProviderSnapshot,
}

/// Build the readable cycle path from a stack containing `target_index` up to
/// the current provider (the last frame), closing with `current_capability`.
fn cycle_steps(
    stack: &[StackFrame],
    current_capability: &str,
    target_index: usize,
) -> Vec<CycleStep> {
    let last = stack.len().saturating_sub(1);
    let mut steps = Vec::new();
    for index in target_index..=last {
        let capability = if index == last {
            current_capability.to_string()
        } else {
            stack[index + 1].via_capability.clone().unwrap_or_default()
        };
        steps.push(CycleStep {
            provider_id: stack[index].provider_id.clone(),
            capability,
        });
    }
    steps
}

/// Find a cycle path hidden anywhere in a candidate's required issues.
fn find_first_cycle(issues: &[DependencyIssue]) -> Option<Vec<CycleStep>> {
    for issue in issues {
        if let DependencyProblem::Unavailable { candidates } = &issue.problem {
            for candidate in candidates {
                match &candidate.reason {
                    RejectionReason::Cycle { path } => return Some(path.clone()),
                    RejectionReason::DependencyUnsatisfied { issues } => {
                        if let Some(path) = find_first_cycle(issues) {
                            return Some(path);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

#[derive(Clone)]
struct CandidateEvaluation {
    provider_id: String,
    generation: Option<u64>,
    offered_version: Option<String>,
    failure: Option<CandidateFailure>,
    binding: Option<Arc<dyn ProviderBinding>>,
}

impl CandidateEvaluation {
    fn is_eligible(&self) -> bool {
        self.failure.is_none()
    }

    fn into_diagnostic(self) -> CandidateDiagnostic {
        CandidateDiagnostic {
            provider_id: self.provider_id,
            generation: self.generation,
            offered_version: self.offered_version,
            failure: self.failure.unwrap_or(CandidateFailure::NotRegistered),
        }
    }
}

fn rejected(
    provider_id: &str,
    generation: u64,
    offered_version: &str,
    failure: CandidateFailure,
) -> CandidateEvaluation {
    CandidateEvaluation {
        provider_id: provider_id.to_string(),
        generation: Some(generation),
        offered_version: Some(offered_version.to_string()),
        failure: Some(failure),
        binding: None,
    }
}

/// Evaluate one provider against a capability + selection for one caller.
///
/// Check order (documented, deterministic): registration → capability offered
/// → version range → roles → platform → arch → lifecycle (disabled/failed) →
/// binding → authorization → required dependencies.
fn evaluate_candidate(
    snapshot: &Snapshot,
    provider_id: &str,
    capability: &str,
    selection: &Selection,
    caller: &str,
    now_unix_ms: Option<u64>,
) -> Result<CandidateEvaluation, CatalogError> {
    let Some(provider) = snapshot.providers.get(provider_id) else {
        let (generation, offered_version, failure) = match snapshot.removed.get(provider_id) {
            Some(removed) => (
                Some(removed.generation),
                removed
                    .declaration
                    .offered_version(capability)
                    .map(str::to_string),
                CandidateFailure::Removed,
            ),
            None => (None, None, CandidateFailure::NotRegistered),
        };
        return Ok(CandidateEvaluation {
            provider_id: provider_id.to_string(),
            generation,
            offered_version,
            failure: Some(failure),
            binding: None,
        });
    };
    let generation = provider.generation;
    let Some(version) = provider
        .declaration
        .offered_version(capability)
        .map(str::to_string)
    else {
        return Ok(CandidateEvaluation {
            provider_id: provider_id.to_string(),
            generation: Some(generation),
            offered_version: None,
            failure: Some(CandidateFailure::CapabilityNotOffered),
            binding: None,
        });
    };

    if let Some(range_raw) = &selection.version_range {
        let Some(range) = Range::parse(range_raw) else {
            return Err(CatalogError::InvalidRange {
                field: "selection.version_range".to_string(),
                value: range_raw.clone(),
            });
        };
        let matches = Version::parse(&version)
            .map(|parsed| range.matches(&parsed))
            .unwrap_or(false);
        if !matches {
            return Ok(rejected(
                provider_id,
                generation,
                &version,
                CandidateFailure::VersionMismatch {
                    range: range_raw.clone(),
                    offered: version.clone(),
                },
            ));
        }
    }
    for required in &selection.roles {
        if !provider
            .declaration
            .roles
            .iter()
            .any(|role| role == required)
        {
            return Ok(rejected(
                provider_id,
                generation,
                &version,
                CandidateFailure::RoleNotSupported {
                    required: required.clone(),
                    supported: provider.declaration.roles.clone(),
                },
            ));
        }
    }
    if let Some(platform) = &selection.platform {
        if !provider.declaration.platforms.is_empty()
            && !provider
                .declaration
                .platforms
                .iter()
                .any(|item| item == platform)
        {
            return Ok(rejected(
                provider_id,
                generation,
                &version,
                CandidateFailure::PlatformNotSupported {
                    required: platform.clone(),
                    supported: provider.declaration.platforms.clone(),
                },
            ));
        }
    }
    if let Some(arch) = &selection.arch {
        if !provider.declaration.arch.is_empty()
            && !provider.declaration.arch.iter().any(|item| item == arch)
        {
            return Ok(rejected(
                provider_id,
                generation,
                &version,
                CandidateFailure::ArchNotSupported {
                    required: arch.clone(),
                    supported: provider.declaration.arch.clone(),
                },
            ));
        }
    }

    match &provider.lifecycle {
        ProviderLifecycle::Disabled => {
            return Ok(rejected(
                provider_id,
                generation,
                &version,
                CandidateFailure::Disabled,
            ));
        }
        ProviderLifecycle::Failed { reason } => {
            return Ok(rejected(
                provider_id,
                generation,
                &version,
                CandidateFailure::Failed {
                    reason: reason.clone(),
                },
            ));
        }
        ProviderLifecycle::Active => {}
    }
    let Some(binding) = provider.binding.clone() else {
        return Ok(rejected(
            provider_id,
            generation,
            &version,
            CandidateFailure::NotBound,
        ));
    };

    let decision = snapshot
        .authorize(Some(caller), capability, Some(provider_id), now_unix_ms)?
        .unwrap_or(AuthorizationDecision::Unknown);
    if !decision.is_granted() {
        return Ok(rejected(
            provider_id,
            generation,
            &version,
            CandidateFailure::Unauthorized { status: decision },
        ));
    }

    let ctx = EvalCtx {
        snapshot,
        caller: Some(caller),
        now_unix_ms,
    };
    let mut stack = vec![StackFrame {
        provider_id: provider_id.to_string(),
        via_capability: None,
    }];
    let mut memo = BTreeMap::new();
    let issues = provider_required_issues(&ctx, provider_id, &mut stack, &mut memo)?;
    if !issues.is_empty() {
        return Ok(rejected(
            provider_id,
            generation,
            &version,
            CandidateFailure::DependencyUnsatisfied { issues },
        ));
    }

    Ok(CandidateEvaluation {
        provider_id: provider_id.to_string(),
        generation: Some(generation),
        offered_version: Some(version),
        failure: None,
        binding: Some(binding),
    })
}

/// A fully validated invocation target. The binding is captured before the
/// lock is dropped, so an in-flight call may complete even if the provider is
/// replaced, disabled or removed meanwhile; later calls re-resolve.
pub(crate) struct PreparedCall {
    pub(crate) provider_id: String,
    pub(crate) generation: u64,
    pub(crate) offered_version: String,
    pub(crate) capability: String,
    pub(crate) binding: Arc<dyn ProviderBinding>,
}

fn failure_error(
    snapshot: &Snapshot,
    capability: &str,
    caller: &str,
    provider_id: &str,
    failure: CandidateFailure,
) -> CatalogError {
    match failure {
        CandidateFailure::NotRegistered => snapshot.missing_error(provider_id),
        CandidateFailure::Removed => CatalogError::ProviderRemoved {
            provider_id: provider_id.to_string(),
        },
        CandidateFailure::CapabilityNotOffered => CatalogError::CapabilityNotOffered {
            provider_id: provider_id.to_string(),
            capability: capability.to_string(),
        },
        CandidateFailure::VersionMismatch { range, offered } => CatalogError::VersionMismatch {
            capability: capability.to_string(),
            range,
            offered: vec![OfferedVersion {
                provider_id: provider_id.to_string(),
                version: offered,
                external: false,
            }],
        },
        failure @ (CandidateFailure::RoleNotSupported { .. }
        | CandidateFailure::PlatformNotSupported { .. }
        | CandidateFailure::ArchNotSupported { .. }) => CatalogError::SelectionRejected {
            provider_id: provider_id.to_string(),
            capability: capability.to_string(),
            failure,
        },
        CandidateFailure::Disabled => CatalogError::ProviderDisabled {
            provider_id: provider_id.to_string(),
        },
        CandidateFailure::Failed { reason } => CatalogError::ProviderFailed {
            provider_id: provider_id.to_string(),
            reason,
        },
        CandidateFailure::NotBound => CatalogError::ProviderNotBound {
            provider_id: provider_id.to_string(),
        },
        CandidateFailure::Unauthorized { status } => CatalogError::Unauthorized {
            caller: caller.to_string(),
            capability: capability.to_string(),
            provider_id: provider_id.to_string(),
            status,
        },
        CandidateFailure::DependencyUnsatisfied { issues } => CatalogError::DependencyUnsatisfied {
            provider_id: provider_id.to_string(),
            issues,
        },
    }
}

fn finish_single(
    snapshot: &Snapshot,
    capability: &str,
    caller: &str,
    evaluation: CandidateEvaluation,
) -> Result<PreparedCall, CatalogError> {
    if let Some(failure) = evaluation.failure {
        return Err(failure_error(
            snapshot,
            capability,
            caller,
            &evaluation.provider_id,
            failure,
        ));
    }
    match (evaluation.generation, evaluation.binding) {
        (Some(generation), Some(binding)) => Ok(PreparedCall {
            provider_id: evaluation.provider_id,
            generation,
            offered_version: evaluation.offered_version.unwrap_or_default(),
            capability: capability.to_string(),
            binding,
        }),
        _ => Err(snapshot.missing_error(&evaluation.provider_id)),
    }
}

/// Resolve a capability + selection to a validated invocation target for
/// `caller`. No provider binding is invoked.
pub(crate) fn prepare_by_selection(
    snapshot: &Snapshot,
    caller: &str,
    capability: &str,
    selection: &Selection,
    now_unix_ms: Option<u64>,
) -> Result<PreparedCall, CatalogError> {
    // Explicit provider: never falls back.
    if let Some(provider_id) = &selection.provider_id {
        let evaluated = evaluate_candidate(
            snapshot,
            provider_id,
            capability,
            selection,
            caller,
            now_unix_ms,
        )?;
        return finish_single(snapshot, capability, caller, evaluated);
    }

    // Strict preference order: only listed providers are considered; the first
    // eligible one wins.
    if !selection.preferred.is_empty() {
        let mut evaluations = Vec::with_capacity(selection.preferred.len());
        for provider_id in &selection.preferred {
            evaluations.push(evaluate_candidate(
                snapshot,
                provider_id,
                capability,
                selection,
                caller,
                now_unix_ms,
            )?);
        }
        for evaluation in evaluations.iter() {
            if evaluation.is_eligible() {
                return finish_single(snapshot, capability, caller, evaluation.clone());
            }
        }
        if evaluations.len() == 1 {
            // A single preferred candidate: report its concrete failure
            // directly (ProviderDisabled, Unauthorized, VersionMismatch, ...).
            return finish_single(snapshot, capability, caller, evaluations.remove(0));
        }
        let mut diagnostics: Vec<CandidateDiagnostic> = evaluations
            .into_iter()
            .map(|e| e.into_diagnostic())
            .collect();
        diagnostics.sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
        return Err(CatalogError::NoCallableProvider {
            capability: capability.to_string(),
            diagnostics,
        });
    }

    // Unpinned: every registered provider offering the capability is a
    // candidate; eligible candidates must be unique.
    let offering: Vec<String> = snapshot
        .providers
        .iter()
        .filter(|(_, provider)| provider.declaration.offered_version(capability).is_some())
        .map(|(provider_id, _)| provider_id.clone())
        .collect();
    if offering.is_empty() {
        // Removed providers are reported when they used to offer the
        // capability; external-only capabilities explain they are not callable
        // through the catalog.
        let removed_offering: Vec<CandidateDiagnostic> = snapshot
            .removed
            .iter()
            .filter_map(|(provider_id, removed)| {
                let offered = removed.declaration.offered_version(capability)?;
                Some(CandidateDiagnostic {
                    provider_id: provider_id.clone(),
                    generation: Some(removed.generation),
                    offered_version: Some(offered.to_string()),
                    failure: CandidateFailure::Removed,
                })
            })
            .collect();
        if !removed_offering.is_empty() {
            if removed_offering.len() == 1 {
                return Err(CatalogError::ProviderRemoved {
                    provider_id: removed_offering[0].provider_id.clone(),
                });
            }
            return Err(CatalogError::NoCallableProvider {
                capability: capability.to_string(),
                diagnostics: removed_offering,
            });
        }
        if snapshot.externals.contains_key(capability) {
            return Err(CatalogError::ExternalCapabilityNotCallable {
                capability: capability.to_string(),
            });
        }
        return Err(CatalogError::NoProvider {
            capability: capability.to_string(),
        });
    }

    let mut evaluations = Vec::with_capacity(offering.len());
    for provider_id in &offering {
        evaluations.push(evaluate_candidate(
            snapshot,
            provider_id,
            capability,
            selection,
            caller,
            now_unix_ms,
        )?);
    }
    let eligible_count = evaluations.iter().filter(|e| e.is_eligible()).count();
    match eligible_count {
        0 if evaluations.len() == 1 => {
            finish_single(snapshot, capability, caller, evaluations.remove(0))
        }
        0 => {
            let mut diagnostics: Vec<CandidateDiagnostic> = evaluations
                .into_iter()
                .map(|e| e.into_diagnostic())
                .collect();
            diagnostics.sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
            Err(CatalogError::NoCallableProvider {
                capability: capability.to_string(),
                diagnostics,
            })
        }
        1 => {
            let index = evaluations
                .iter()
                .position(|evaluation| evaluation.is_eligible())
                .unwrap_or(0);
            finish_single(snapshot, capability, caller, evaluations.remove(index))
        }
        _ => Err(CatalogError::AmbiguousSelection {
            capability: capability.to_string(),
            candidates: evaluations
                .iter()
                .filter(|evaluation| evaluation.is_eligible())
                .map(|evaluation| evaluation.provider_id.clone())
                .collect(),
        }),
    }
}

/// Prepare a call pinned to one provider generation.
///
/// Order: provider exists → generation matches → capability offered →
/// lifecycle → binding → authorization → required dependencies.
pub(crate) fn prepare_by_handle(
    snapshot: &Snapshot,
    handle: &ProviderHandle,
    capability: &str,
    caller: &str,
    now_unix_ms: Option<u64>,
) -> Result<PreparedCall, CatalogError> {
    let provider_id = handle.provider_id.as_str();
    let Some(provider) = snapshot.providers.get(provider_id) else {
        return Err(snapshot.missing_error(provider_id));
    };
    if provider.generation != handle.generation {
        return Err(CatalogError::StaleHandle {
            provider_id: provider_id.to_string(),
            expected_generation: provider.generation,
            actual_generation: handle.generation,
        });
    }
    let Some(offered_version) = provider.declaration.offered_version(capability) else {
        return Err(CatalogError::CapabilityNotOffered {
            provider_id: provider_id.to_string(),
            capability: capability.to_string(),
        });
    };
    match &provider.lifecycle {
        ProviderLifecycle::Disabled => {
            return Err(CatalogError::ProviderDisabled {
                provider_id: provider_id.to_string(),
            });
        }
        ProviderLifecycle::Failed { reason } => {
            return Err(CatalogError::ProviderFailed {
                provider_id: provider_id.to_string(),
                reason: reason.clone(),
            });
        }
        ProviderLifecycle::Active => {}
    }
    let Some(binding) = provider.binding.clone() else {
        return Err(CatalogError::ProviderNotBound {
            provider_id: provider_id.to_string(),
        });
    };
    let decision = snapshot
        .authorize(Some(caller), capability, Some(provider_id), now_unix_ms)?
        .unwrap_or(AuthorizationDecision::Unknown);
    if !decision.is_granted() {
        return Err(CatalogError::Unauthorized {
            caller: caller.to_string(),
            capability: capability.to_string(),
            provider_id: provider_id.to_string(),
            status: decision,
        });
    }
    let ctx = EvalCtx {
        snapshot,
        caller: Some(caller),
        now_unix_ms,
    };
    let mut stack = vec![StackFrame {
        provider_id: provider_id.to_string(),
        via_capability: None,
    }];
    let mut memo = BTreeMap::new();
    let issues = provider_required_issues(&ctx, provider_id, &mut stack, &mut memo)?;
    if !issues.is_empty() {
        return Err(CatalogError::DependencyUnsatisfied {
            provider_id: provider_id.to_string(),
            issues,
        });
    }
    Ok(PreparedCall {
        provider_id: provider_id.to_string(),
        generation: provider.generation,
        offered_version: offered_version.to_string(),
        capability: capability.to_string(),
        binding,
    })
}

/// Convert a prepared call into the public resolved-provider view.
pub(crate) fn resolved_from_prepared(prepared: &PreparedCall) -> ResolvedProvider {
    ResolvedProvider {
        handle: ProviderHandle::new(prepared.provider_id.clone(), prepared.generation),
        capability: prepared.capability.clone(),
        offered_version: prepared.offered_version.clone(),
    }
}

/// Invoke a prepared provider binding outside every catalog lock, converting
/// provider errors and caught panics into distinct catalog errors.
pub(crate) fn invoke(
    prepared: PreparedCall,
    operation: &str,
    payload: &serde_json::Value,
) -> Result<CallOutcome, CatalogError> {
    let PreparedCall {
        provider_id,
        generation,
        offered_version,
        capability,
        binding,
    } = prepared;
    let request = ProviderRequest {
        capability: capability.clone(),
        operation: operation.to_string(),
        payload: payload.clone(),
    };
    let result = catch_unwind(AssertUnwindSafe(|| binding.invoke(&request)));
    match result {
        Ok(Ok(value)) => Ok(CallOutcome {
            provider_id,
            generation,
            capability,
            offered_version,
            value,
        }),
        Ok(Err(error)) => Err(CatalogError::ProviderError {
            provider_id,
            generation,
            error,
        }),
        Err(payload) => Err(CatalogError::ProviderPanicked {
            provider_id,
            generation,
            message: panic_message(payload.as_ref()),
        }),
    }
}

/// Helper used by `ProviderStatus`/`ProviderCandidate` callability checks.
pub(crate) fn is_callable(
    availability: &Availability,
    authorization: Option<AuthorizationDecision>,
) -> bool {
    matches!(availability, Availability::Available)
        && authorization == Some(AuthorizationDecision::Granted)
}
