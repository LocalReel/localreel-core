//! The catalog handle: registration/lifecycle operations, queries,
//! authorization and calls.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::auth::{AuthorizationDecision, AuthorizationRequest, Authorizer, Grant, GrantTable};
use crate::binding::{panic_message, ProviderBinding};
use crate::declaration::{
    validate_declaration, validate_external, validate_selection, validate_viewer_caller,
    ExternalCapability, ProviderDeclaration, ProviderHandle,
};
use crate::engine::{self, ProviderSnapshot, RemovedProvider, Snapshot};
use crate::error::CatalogError;
use crate::validate::{
    check_caller, check_capability_name, check_operation, check_provider_id, valid_failure_reason,
};
use crate::view::{
    CallOutcome, CallRequest, CapabilityDescription, CapabilityStatus, CapabilitySummary,
    ProviderCandidate, ProviderLifecycle, ProviderStatus, ResolveRequest, ResolvedProvider, Viewer,
};

struct ProviderEntry {
    declaration: Arc<ProviderDeclaration>,
    generation: u64,
    lifecycle: ProviderLifecycle,
    binding: Option<Arc<dyn ProviderBinding>>,
}

struct ProviderTable {
    providers: BTreeMap<String, ProviderEntry>,
    removed: BTreeMap<String, RemovedProvider>,
    externals: BTreeMap<String, BTreeMap<String, ExternalCapability>>,
    next_generation: u64,
}

impl ProviderTable {
    fn new() -> Self {
        Self {
            providers: BTreeMap::new(),
            removed: BTreeMap::new(),
            externals: BTreeMap::new(),
            next_generation: 1,
        }
    }

    fn missing_error(&self, provider_id: &str) -> CatalogError {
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

    fn next_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = generation.saturating_add(1);
        generation
    }

    /// Borrow the provider an operation's handle refers to, enforcing
    /// existence and current generation (removed / never registered / stale).
    fn current_mut(&mut self, handle: &ProviderHandle) -> Result<&mut ProviderEntry, CatalogError> {
        check_provider_id(&handle.provider_id)?;
        let removed = self.removed.contains_key(&handle.provider_id);
        let Some(entry) = self.providers.get_mut(&handle.provider_id) else {
            return Err(if removed {
                CatalogError::ProviderRemoved {
                    provider_id: handle.provider_id.clone(),
                }
            } else {
                CatalogError::ProviderNotRegistered {
                    provider_id: handle.provider_id.clone(),
                }
            });
        };
        if entry.generation != handle.generation {
            return Err(CatalogError::StaleHandle {
                provider_id: handle.provider_id.clone(),
                expected_generation: entry.generation,
                actual_generation: handle.generation,
            });
        }
        Ok(entry)
    }
}

struct Inner {
    table: RwLock<ProviderTable>,
    authorizer: Arc<dyn Authorizer>,
}

/// The LocalReel service-capability catalog.
///
/// A pure in-memory registry and router. It records provider declarations,
/// availability, authorization and instance generations, and routes
/// host-mediated calls. It never spawns, stops, retries or supervises
/// anything, never reads files, the network, a database, the clock or
/// randomness, and holds no lock while calling a provider binding or the
/// injected authorizer.
///
/// `CapabilityCatalog` is cheap to clone (an `Arc` around shared state) and
/// `Send + Sync`; clones share the same catalog. Every method takes `&self`
/// except construction.
///
/// # Lifecycle ownership
///
/// Kernway / the T14 `CoreHost` (in-process providers) and the legacy
/// `PluginHost` (sidecar providers) remain the lifecycle owners. The host
/// calls `register` when an instance becomes available, `bind` when a
/// declaration-only provider gets its callable binding, `disable`/`enable`/
/// `report_failure` on real host events, `replace` for a new generation, and
/// `remove` when the instance is gone. The catalog only stops routing.
///
/// # Generations and handles
///
/// Every successful `register`/`replace` assigns the next catalog generation
/// (a monotonic counter starting at 1). `register` on an existing id fails
/// with [`CatalogError::ProviderExists`]; replacement is an explicit
/// [`CapabilityCatalog::replace`] that returns a new handle. A handle from an
/// older generation fails host operations with [`CatalogError::StaleHandle`]
/// and calls with [`CatalogError::StaleHandle`]; callers that pin a handle
/// never fall back to another provider.
///
/// # Call pipeline
///
/// [`CapabilityCatalog::call`] validates the request, snapshots catalog state
/// under a short read lock, evaluates selection / lifecycle / binding /
/// authorization / required dependencies outside the lock, captures the
/// binding `Arc`, drops the snapshot and invokes the binding inside
/// `catch_unwind`. In-flight calls may complete after a concurrent
/// `replace`/`disable`/`remove` or a revocation; the next call re-resolves
/// and sees the new state. Provider errors and panics are isolated to that
/// call; catalog state is untouched and other providers keep working.
///
/// # Example
///
/// ```
/// use std::sync::Arc;
/// use localreel_capabilities::{
///     CapabilityCatalog, Grant, ProviderBinding, ProviderDeclaration, ProviderError,
///     ProviderRequest, CallRequest, Selection,
/// };
///
/// let catalog = CapabilityCatalog::new();
/// let declaration = ProviderDeclaration::new("media.local", "1.0.0")
///     .with_roles(["server", "desktop"])
///     .provide("media.play", "1.0.0");
/// let binding: Arc<dyn ProviderBinding> =
///     Arc::new(|request: &ProviderRequest| -> Result<serde_json::Value, ProviderError> {
///         Ok(serde_json::json!({"operation": request.operation}))
///     });
/// let handle = catalog.register(declaration, Some(binding)).unwrap();
/// catalog.grant(Grant::new("user:alice", "media.play")).unwrap();
///
/// let outcome = catalog
///     .call(CallRequest::new("user:alice", "media.play", "probe").with_selection(Selection::default()))
///     .unwrap();
/// assert_eq!(outcome.provider_id, "media.local");
/// assert_eq!(outcome.generation, handle.generation);
/// assert_eq!(outcome.value["operation"], "probe");
/// ```
#[derive(Clone)]
pub struct CapabilityCatalog {
    inner: Arc<Inner>,
}

impl Default for CapabilityCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityCatalog {
    /// Create an empty catalog using the built-in [`GrantTable`] authorizer.
    pub fn new() -> Self {
        Self::with_authorizer(Arc::new(GrantTable::new()))
    }

    /// Create an empty catalog with an injected [`Authorizer`].
    ///
    /// Catalog-side `grant`/`revoke`/`revoke_provider` delegate to the
    /// authorizer's trait methods; an authorizer that only implements
    /// `decide` makes those return [`CatalogError::AuthorizationUnsupported`].
    pub fn with_authorizer(authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            inner: Arc::new(Inner {
                table: RwLock::new(ProviderTable::new()),
                authorizer,
            }),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, ProviderTable> {
        self.inner
            .table
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, ProviderTable> {
        self.inner
            .table
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn snapshot(&self) -> Snapshot {
        let table = self.read();
        Snapshot {
            providers: table
                .providers
                .iter()
                .map(|(provider_id, entry)| {
                    (
                        provider_id.clone(),
                        ProviderSnapshot {
                            declaration: entry.declaration.clone(),
                            generation: entry.generation,
                            lifecycle: entry.lifecycle.clone(),
                            binding: entry.binding.clone(),
                        },
                    )
                })
                .collect(),
            removed: table.removed.clone(),
            externals: table.externals.clone(),
            authorizer: Arc::clone(&self.inner.authorizer),
        }
    }

    // ---------------------------------------------------------------------
    // Host-driven registration and lifecycle
    // ---------------------------------------------------------------------

    /// Register a new provider, bound or declaration-only.
    ///
    /// `binding: None` registers a declaration-only provider (availability
    /// [`crate::Availability::NotBound`] until [`CapabilityCatalog::bind`]).
    /// Returns a handle carrying the provider id and the newly assigned
    /// generation. Fails with [`CatalogError::ProviderExists`] if the id is
    /// already registered; use [`CapabilityCatalog::replace`] for a new
    /// generation.
    pub fn register(
        &self,
        declaration: ProviderDeclaration,
        binding: Option<Arc<dyn ProviderBinding>>,
    ) -> Result<ProviderHandle, CatalogError> {
        validate_declaration(&declaration)?;
        let mut table = self.write();
        if table.providers.contains_key(&declaration.provider_id) {
            return Err(CatalogError::ProviderExists {
                provider_id: declaration.provider_id.clone(),
            });
        }
        let generation = table.next_generation();
        let provider_id = declaration.provider_id.clone();
        table.removed.remove(&provider_id);
        table.providers.insert(
            provider_id.clone(),
            ProviderEntry {
                declaration: Arc::new(declaration),
                generation,
                lifecycle: ProviderLifecycle::Active,
                binding,
            },
        );
        Ok(ProviderHandle::new(provider_id, generation))
    }

    /// Convenience wrapper around [`CapabilityCatalog::register`] for a
    /// provider that is bound immediately.
    pub fn register_bound(
        &self,
        declaration: ProviderDeclaration,
        binding: Arc<dyn ProviderBinding>,
    ) -> Result<ProviderHandle, CatalogError> {
        self.register(declaration, Some(binding))
    }

    /// Convenience wrapper around [`CapabilityCatalog::register`] for a
    /// declaration-only provider (`binding: None`).
    pub fn declare(
        &self,
        declaration: ProviderDeclaration,
    ) -> Result<ProviderHandle, CatalogError> {
        self.register(declaration, None)
    }

    /// Replace a provider with a new generation (new declaration and optional
    /// binding). The old handle becomes stale immediately; an in-flight call
    /// using the old binding may still complete.
    ///
    /// The handle must be current: a stale handle fails with
    /// [`CatalogError::StaleHandle`]. A removed or unknown provider fails with
    /// [`CatalogError::ProviderRemoved`] / [`CatalogError::ProviderNotRegistered`].
    /// The declaration's `provider_id` must match the handle.
    pub fn replace(
        &self,
        handle: &ProviderHandle,
        declaration: ProviderDeclaration,
        binding: Option<Arc<dyn ProviderBinding>>,
    ) -> Result<ProviderHandle, CatalogError> {
        check_provider_id(&handle.provider_id)?;
        validate_declaration(&declaration)?;
        if handle.provider_id != declaration.provider_id {
            return Err(CatalogError::ProviderIdMismatch {
                handle_provider_id: handle.provider_id.clone(),
                declaration_provider_id: declaration.provider_id.clone(),
            });
        }
        let mut table = self.write();
        table.current_mut(handle)?;
        let generation = table.next_generation();
        let provider_id = declaration.provider_id.clone();
        table.providers.insert(
            provider_id.clone(),
            ProviderEntry {
                declaration: Arc::new(declaration),
                generation,
                lifecycle: ProviderLifecycle::Active,
                binding,
            },
        );
        Ok(ProviderHandle::new(provider_id, generation))
    }

    /// Convenience wrapper around [`CapabilityCatalog::replace`] for a
    /// replacement that is bound immediately.
    pub fn replace_bound(
        &self,
        handle: &ProviderHandle,
        declaration: ProviderDeclaration,
        binding: Arc<dyn ProviderBinding>,
    ) -> Result<ProviderHandle, CatalogError> {
        self.replace(handle, declaration, Some(binding))
    }

    /// Attach a callable binding to a provider that has none.
    ///
    /// This is how a declaration-only provider becomes active without a new
    /// generation. State is left as-is (a disabled provider stays disabled);
    /// a provider that already has a binding fails with
    /// [`CatalogError::ProviderAlreadyBound`]. The handle must be current.
    pub fn bind(
        &self,
        handle: &ProviderHandle,
        binding: Arc<dyn ProviderBinding>,
    ) -> Result<(), CatalogError> {
        let mut table = self.write();
        let entry = table.current_mut(handle)?;
        if entry.binding.is_some() {
            return Err(CatalogError::ProviderAlreadyBound {
                provider_id: handle.provider_id.clone(),
                generation: entry.generation,
            });
        }
        entry.binding = Some(binding);
        Ok(())
    }

    /// Disable a provider (host intent: off). Idempotent. Calls fail with
    /// [`CatalogError::ProviderDisabled`]; the generation does not change.
    pub fn disable(&self, handle: &ProviderHandle) -> Result<(), CatalogError> {
        let mut table = self.write();
        table.current_mut(handle)?.lifecycle = ProviderLifecycle::Disabled;
        Ok(())
    }

    /// Enable a provider again. Clears both `disabled` and a host-reported
    /// `failed` state without changing the generation. Idempotent on an
    /// already-active provider. The handle must be current.
    pub fn enable(&self, handle: &ProviderHandle) -> Result<(), CatalogError> {
        let mut table = self.write();
        table.current_mut(handle)?.lifecycle = ProviderLifecycle::Active;
        Ok(())
    }

    /// Record a host-reported provider failure. Calls and dependent consumers
    /// see [`CatalogError::ProviderFailed`] / `RejectionReason::Failed` until
    /// the host calls [`CapabilityCatalog::enable`] or replaces the provider.
    /// The reason must be non-empty, at most 512 bytes and free of control
    /// characters.
    pub fn report_failure(
        &self,
        handle: &ProviderHandle,
        reason: impl Into<String>,
    ) -> Result<(), CatalogError> {
        let reason = reason.into();
        if !valid_failure_reason(&reason) {
            return Err(CatalogError::InvalidFailureReason {
                reason: "failure reason must be 1..=512 printable characters".to_string(),
            });
        }
        let mut table = self.write();
        table.current_mut(handle)?.lifecycle = ProviderLifecycle::Failed { reason };
        Ok(())
    }

    /// Remove a provider. The handle must be current; the generation's
    /// declaration is kept as a tombstone so consumer diagnostics can report
    /// which provider was removed, while discovery no longer lists it.
    ///
    /// Removing does not destroy the underlying process/component; the host
    /// remains responsible for cleanup. Calls already in flight may complete;
    /// every later call fails with [`CatalogError::ProviderRemoved`] (for
    /// handle-pinned calls) or reports the removal through dependency/selection
    /// diagnostics.
    pub fn remove(&self, handle: &ProviderHandle) -> Result<(), CatalogError> {
        let mut table = self.write();
        let provider_id = handle.provider_id.clone();
        table.current_mut(handle)?;
        let Some(entry) = table.providers.remove(&provider_id) else {
            return Err(table.missing_error(&provider_id));
        };
        table.removed.insert(
            provider_id,
            RemovedProvider {
                generation: entry.generation,
                declaration: entry.declaration,
            },
        );
        Ok(())
    }

    // ---------------------------------------------------------------------
    // External / host-provided capabilities
    // ---------------------------------------------------------------------

    /// Register an external/host-provided capability (or paired capability)
    /// as a dependency satisfaction source. External sources are not callable
    /// through the catalog. Duplicate `(capability, source)` pairs fail with
    /// [`CatalogError::ExternalAlreadyRegistered`].
    pub fn register_external(&self, external: ExternalCapability) -> Result<(), CatalogError> {
        validate_external(&external)?;
        let mut table = self.write();
        let sources = table
            .externals
            .entry(external.capability.clone())
            .or_default();
        if sources.contains_key(&external.source) {
            return Err(CatalogError::ExternalAlreadyRegistered {
                capability: external.capability.clone(),
                source: external.source.clone(),
            });
        }
        sources.insert(external.source.clone(), external);
        Ok(())
    }

    /// Remove an external capability registration. Returns whether one was
    /// removed.
    pub fn remove_external(&self, capability: &str, source: &str) -> Result<bool, CatalogError> {
        check_capability_name(capability)?;
        if !crate::validate::valid_source_label(source) {
            return Err(CatalogError::InvalidExternal {
                reason: format!(
                    "source label {source:?} must match [a-z0-9][a-z0-9._-]* (<=64 chars)"
                ),
            });
        }
        let mut table = self.write();
        let mut removed = false;
        let mut empty = false;
        if let Some(sources) = table.externals.get_mut(capability) {
            removed = sources.remove(source).is_some();
            empty = sources.is_empty();
        }
        if empty {
            table.externals.remove(capability);
        }
        Ok(removed)
    }

    /// List external capability registrations, sorted by capability then
    /// source.
    pub fn external_capabilities(&self) -> Vec<ExternalCapability> {
        let snapshot = self.snapshot();
        let mut out = Vec::new();
        for sources in snapshot.externals.values() {
            out.extend(sources.values().cloned());
        }
        out
    }

    // ---------------------------------------------------------------------
    // Authorization
    // ---------------------------------------------------------------------

    /// Grant a caller a capability (optionally provider-scoped, optionally
    /// expiring). Delegates to the configured authorizer; the built-in
    /// [`GrantTable`] supports it. A panicking authorizer is caught and
    /// reported as [`CatalogError::AuthorizerPanicked`].
    pub fn grant(&self, grant: Grant) -> Result<(), CatalogError> {
        check_caller(&grant.caller)?;
        check_capability_name(&grant.capability)?;
        if let Some(provider_id) = &grant.provider_id {
            check_provider_id(provider_id)?;
        }
        let authorizer = Arc::clone(&self.inner.authorizer);
        match catch_unwind(AssertUnwindSafe(|| authorizer.grant(grant))) {
            Ok(result) => result,
            Err(payload) => Err(CatalogError::AuthorizerPanicked {
                message: panic_message(payload.as_ref()),
            }),
        }
    }

    /// Revoke every grant for `caller` + `capability` (all provider scopes).
    /// Takes effect on the next call that has not yet passed its authorization
    /// check; in-flight calls may complete. Returns whether a grant was removed.
    pub fn revoke(&self, caller: &str, capability: &str) -> Result<bool, CatalogError> {
        check_caller(caller)?;
        check_capability_name(capability)?;
        let authorizer = Arc::clone(&self.inner.authorizer);
        match catch_unwind(AssertUnwindSafe(|| authorizer.revoke(caller, capability))) {
            Ok(result) => result,
            Err(payload) => Err(CatalogError::AuthorizerPanicked {
                message: panic_message(payload.as_ref()),
            }),
        }
    }

    /// Revoke the provider-scoped grant for `caller` + `capability` +
    /// `provider_id`, leaving a capability-wide grant untouched (if a wide
    /// grant is still in effect it applies again after the scoped grant is
    /// removed). Returns whether a grant was removed, so `false` means there
    /// was no provider-scoped grant to remove — use
    /// [`CapabilityCatalog::revoke`] and re-grant remaining providers to
    /// remove one provider from a capability-wide grant.
    pub fn revoke_provider(
        &self,
        caller: &str,
        capability: &str,
        provider_id: &str,
    ) -> Result<bool, CatalogError> {
        check_caller(caller)?;
        check_capability_name(capability)?;
        check_provider_id(provider_id)?;
        let authorizer = Arc::clone(&self.inner.authorizer);
        match catch_unwind(AssertUnwindSafe(|| {
            authorizer.revoke_provider(caller, capability, provider_id)
        })) {
            Ok(result) => result,
            Err(payload) => Err(CatalogError::AuthorizerPanicked {
                message: panic_message(payload.as_ref()),
            }),
        }
    }

    /// Query the explicit authorization state for `caller` + `capability`
    /// (optionally scoped to a provider). Does not require the provider or
    /// capability to be registered: grants can precede registration.
    pub fn authorization_status(
        &self,
        caller: &str,
        capability: &str,
        provider_id: Option<&str>,
        now_unix_ms: Option<u64>,
    ) -> Result<AuthorizationDecision, CatalogError> {
        check_caller(caller)?;
        check_capability_name(capability)?;
        if let Some(provider_id) = provider_id {
            check_provider_id(provider_id)?;
        }
        let request = AuthorizationRequest {
            caller,
            capability,
            provider_id,
            now_unix_ms,
        };
        let authorizer = &self.inner.authorizer;
        match catch_unwind(AssertUnwindSafe(|| authorizer.decide(&request))) {
            Ok(decision) => Ok(decision),
            Err(payload) => Err(CatalogError::AuthorizerPanicked {
                message: panic_message(payload.as_ref()),
            }),
        }
    }

    // ---------------------------------------------------------------------
    // Resolution and calls
    // ---------------------------------------------------------------------

    /// Validate that a capability + selection resolves for `caller` and
    /// return the selected provider handle and offered version, without
    /// invoking the binding. The same checks as [`CapabilityCatalog::call`]
    /// apply (selection, lifecycle, binding, authorization, required
    /// dependencies).
    ///
    /// Resolution is a snapshot: a subsequent `call` re-validates against the
    /// then-current state. Prefer `call` unless only the target is needed.
    pub fn resolve(&self, request: ResolveRequest) -> Result<ResolvedProvider, CatalogError> {
        check_caller(&request.caller)?;
        check_capability_name(&request.capability)?;
        validate_selection(&request.selection)?;
        let snapshot = self.snapshot();
        let prepared = engine::prepare_by_selection(
            &snapshot,
            &request.caller,
            &request.capability,
            &request.selection,
            request.now_unix_ms,
        )?;
        Ok(engine::resolved_from_prepared(&prepared))
    }

    /// Host-mediated capability call.
    ///
    /// See the type-level documentation for the pipeline and isolation
    /// guarantees. In short: validate → snapshot → resolve (selection or
    /// pinned handle) → per-call authorization → required-dependency check →
    /// invoke outside every lock inside `catch_unwind`.
    ///
    /// # Errors
    ///
    /// Every failure mode has its own [`CatalogError`] variant: validation,
    /// no provider, version mismatch, selection ambiguity, disabled, failed,
    /// not bound, unauthorized, dependency unsatisfied (with cycle paths),
    /// stale handle, removed provider, provider error and provider panic.
    pub fn call(&self, request: CallRequest) -> Result<CallOutcome, CatalogError> {
        check_caller(&request.caller)?;
        check_capability_name(&request.capability)?;
        check_operation(&request.operation)?;
        if let Some(handle) = &request.handle {
            if !request.selection.is_empty() {
                return Err(CatalogError::InvalidSelection {
                    reason: "a handle-pinned call must not carry selection constraints".to_string(),
                });
            }
            check_provider_id(&handle.provider_id)?;
        } else {
            validate_selection(&request.selection)?;
        }
        let snapshot = self.snapshot();
        let prepared = match &request.handle {
            Some(handle) => engine::prepare_by_handle(
                &snapshot,
                handle,
                &request.capability,
                &request.caller,
                request.now_unix_ms,
            )?,
            None => engine::prepare_by_selection(
                &snapshot,
                &request.caller,
                &request.capability,
                &request.selection,
                request.now_unix_ms,
            )?,
        };
        drop(snapshot);
        engine::invoke(prepared, &request.operation, &request.payload)
    }

    // ---------------------------------------------------------------------
    // Queries
    // ---------------------------------------------------------------------

    /// All registered providers as status views, sorted by provider id.
    ///
    /// This is the structural view (`caller: None`): `availability` ignores
    /// authorization, `authorization` is `None` and `callable` is `false`. Use
    /// [`CapabilityCatalog::provider_status`] with a [`Viewer`] for a
    /// caller-specific view.
    pub fn list_providers(&self) -> Vec<ProviderStatus> {
        let snapshot = self.snapshot();
        snapshot
            .providers
            .keys()
            .map(|provider_id| {
                build_status(&snapshot, provider_id, None, None)
                    .expect("structural provider status cannot fail")
            })
            .collect()
    }

    /// Full status of one provider for an optional viewer, including
    /// declaration, lifecycle, availability, degraded optional dependencies
    /// and per-capability authorization. Missing ids fail with
    /// [`CatalogError::ProviderNotRegistered`] (or `ProviderRemoved`).
    pub fn provider_status(
        &self,
        provider_id: &str,
        viewer: Option<&Viewer<'_>>,
    ) -> Result<ProviderStatus, CatalogError> {
        check_provider_id(provider_id)?;
        if let Some(viewer) = viewer {
            validate_viewer_caller(viewer.caller)?;
        }
        let snapshot = self.snapshot();
        build_status(
            &snapshot,
            provider_id,
            viewer.map(|viewer| viewer.caller),
            viewer.and_then(|viewer| viewer.now_unix_ms),
        )
    }

    /// All known capabilities with the provider ids that offer them and the
    /// external source labels that provide them, sorted by capability and then
    /// id/source. Includes capabilities that are only external.
    pub fn list_capabilities(&self) -> Vec<CapabilitySummary> {
        let snapshot = self.snapshot();
        let mut map: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for (provider_id, entry) in &snapshot.providers {
            for offer in &entry.declaration.provides {
                map.entry(offer.capability.clone())
                    .or_default()
                    .0
                    .push(provider_id.clone());
            }
        }
        for (capability, sources) in &snapshot.externals {
            map.entry(capability.clone())
                .or_default()
                .1
                .extend(sources.keys().cloned());
        }
        map.into_iter()
            .map(|(capability, (providers, external))| CapabilitySummary {
                capability,
                providers,
                external,
            })
            .collect()
    }

    /// Describe one capability: every registered provider that offers it
    /// (sorted by provider id) and every external source, with availability
    /// and per-caller authorization. Unknown capability names fail with
    /// [`CatalogError::CapabilityNotFound`].
    pub fn describe_capability(
        &self,
        capability: &str,
        viewer: Option<&Viewer<'_>>,
    ) -> Result<CapabilityDescription, CatalogError> {
        check_capability_name(capability)?;
        if let Some(viewer) = viewer {
            validate_viewer_caller(viewer.caller)?;
        }
        let caller = viewer.map(|viewer| viewer.caller);
        let now = viewer.and_then(|viewer| viewer.now_unix_ms);
        let snapshot = self.snapshot();
        let mut providers = Vec::new();
        for (provider_id, entry) in &snapshot.providers {
            let Some(offered_version) = entry.declaration.offered_version(capability) else {
                continue;
            };
            let evaluation = snapshot.evaluate_provider(provider_id, caller, now, false)?;
            let authorization = snapshot.authorize(caller, capability, Some(provider_id), now)?;
            let callable = engine::is_callable(&evaluation.availability, authorization);
            providers.push(ProviderCandidate {
                handle: ProviderHandle::new(provider_id, entry.generation),
                provider_id: provider_id.clone(),
                offered_version: offered_version.to_string(),
                declaration: (*entry.declaration).clone(),
                lifecycle: entry.lifecycle.clone(),
                has_binding: entry.binding.is_some(),
                availability: evaluation.availability,
                authorization,
                callable,
            });
        }
        let external: Vec<ExternalCapability> = snapshot
            .externals
            .get(capability)
            .map(|sources| sources.values().cloned().collect())
            .unwrap_or_default();
        if providers.is_empty() && external.is_empty() {
            return Err(CatalogError::CapabilityNotFound {
                capability: capability.to_string(),
            });
        }
        Ok(CapabilityDescription {
            capability: capability.to_string(),
            providers,
            external,
        })
    }
}

fn build_status(
    snapshot: &Snapshot,
    provider_id: &str,
    caller: Option<&str>,
    now_unix_ms: Option<u64>,
) -> Result<ProviderStatus, CatalogError> {
    let Some(entry) = snapshot.providers.get(provider_id) else {
        return Err(snapshot.missing_error(provider_id));
    };
    let evaluation = snapshot.evaluate_provider(provider_id, caller, now_unix_ms, true)?;
    let mut offers = entry.declaration.provides.clone();
    offers.sort_by(|left, right| left.capability.cmp(&right.capability));
    let mut capabilities = Vec::with_capacity(offers.len());
    for offer in offers {
        let authorization =
            snapshot.authorize(caller, &offer.capability, Some(provider_id), now_unix_ms)?;
        let callable = engine::is_callable(&evaluation.availability, authorization);
        capabilities.push(CapabilityStatus {
            capability: offer.capability,
            version: offer.version,
            authorization,
            callable,
        });
    }
    Ok(ProviderStatus {
        handle: ProviderHandle::new(provider_id, entry.generation),
        provider_id: provider_id.to_string(),
        declaration: (*entry.declaration).clone(),
        lifecycle: entry.lifecycle.clone(),
        has_binding: entry.binding.is_some(),
        availability: evaluation.availability,
        degraded: evaluation.degraded,
        capabilities,
    })
}
