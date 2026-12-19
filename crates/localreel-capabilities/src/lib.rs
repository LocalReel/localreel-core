//! LocalReel **service capability catalog** (T07).
//!
//! This crate is the registry and routing layer for LocalReel *service*
//! capabilities — names such as `storage.provider`, `media.decode.h264`,
//! `library.browse` or `ui.theme.pack` (T15 grammar
//! `[a-z][a-z0-9-]*(\.[a-z0-9-]+)+`, at most 128 characters). It is **not**
//! the tool-capability / permission vocabulary of
//! `localreel-plugin::capability` (`fs.read`, `net.fetch`, ...); those are
//! package permissions, while these are services a provider instance offers
//! and a host-mediated caller invokes.
//!
//! # What this crate is, and is not
//!
//! The catalog registers **existing or declared provider instances** and
//! routes host-mediated calls to them. It does **not**
//!
//! * start, stop, restart, retry or supervise processes or threads;
//! * create threads, timers or channels;
//! * read files, the network, a database, the clock or randomness;
//! * own a lifecycle state machine — Kernway / the T14 `CoreHost` (in-process
//!   providers) and the legacy `PluginHost` (sidecar providers) remain the
//!   lifecycle owners and call [`CapabilityCatalog`]'s host-driven
//!   `register` / `bind` / `disable` / `enable` / `report_failure` /
//!   `replace` / `remove` when real events happen;
//! * reimplement a generic plugin runtime.
//!
//! Everything is pure in-memory state (`Send + Sync`, no I/O, no clock, no
//! randomness). Given the same state and inputs, every query, resolution and
//! error is deterministic; all lists are ordered by id.
//!
//! # Four separate states
//!
//! The catalog keeps declaration, availability, authorization and the running
//! instance distinct:
//!
//! | State | Where it is visible |
//! |---|---|
//! | **Declaration** | [`ProviderDeclaration`] (`provides`, `requires`, identity, roles/platform/arch, source) |
//! | **Availability** | [`Availability`] (`Available`, `NotBound`, `Disabled`, `Failed`, `DependencyUnsatisfied`) plus [`ProviderLifecycle`] and `has_binding` |
//! | **Authorization** | per-caller [`AuthorizationDecision`] on each capability (`ProviderStatus::capabilities`, `describe_capability`) |
//! | **Running instance** | provider id + generation in [`ProviderHandle`] (`register`/`replace` return it; calls report it) |
//!
//! A provider is callable only when it is `Available` (enabled, bound and all
//! required dependencies satisfied) **and** the caller is authorized for that
//! capability. Declared-but-unbound, disabled, failed, dependency-blocked,
//! unauthorized, removed and never-registered providers all produce
//! distinguishable errors — none is disguised as "not found".
//!
//! # Selection, ambiguity and no silent fallback
//!
//! [`Selection`] carries `provider_id` (pin one provider), `preferred` (a
//! strict priority list), `version_range`, `roles`, `platform` and `arch`.
//!
//! * `provider_id`: only that provider is considered; it never falls back to
//!   another provider. Failures are reported directly (`ProviderNotRegistered`,
//!   `CapabilityNotOffered`, `VersionMismatch`, `SelectionRejected`,
//!   `ProviderDisabled`, `ProviderFailed`, `ProviderNotBound`,
//!   `Unauthorized`, `DependencyUnsatisfied`).
//! * `preferred`: only the listed providers are considered, in order; the
//!   first eligible one wins. If none is eligible the call fails with
//!   `NoCallableProvider` and per-candidate diagnostics — nothing outside the
//!   list is silently used.
//! * neither: every registered provider that offers the capability and passes
//!   the static filters is a candidate. Exactly one **eligible** (available
//!   and authorized) candidate is selected; two or more eligible candidates
//!   are reported as [`CatalogError::AmbiguousSelection`] (they share the
//!   same priority); zero eligible candidates yield
//!   [`CatalogError::NoCallableProvider`] with diagnostics that distinguish
//!   version mismatch, disabled, failed, not bound, unauthorized, dependency
//!   problems and removal.
//!
//! Filters are always applied: `version_range` against the offered capability
//! version; `roles` requires the provider to support every listed role;
//! `platform`/`arch` are checked only when the provider declares a non-empty
//! list (empty means "any"). There is no implicit "pick the highest version"
//! or "pick the first registered" behaviour: unpinned multi-provider
//! capabilities are ambiguous until the host supplies a preference or pin.
//!
//! Because re-resolution is dynamic, an unpinned call may be ambiguous while
//! two providers are eligible and resolve to one once the other is disabled,
//! removed or no longer authorized; the selected provider is always in the
//! *current* eligible set. A pinned provider (`provider_id` or handle) never
//! moves to another provider.
//!
//! # Authorization and revocation
//!
//! Authorization is checked **per call** (and for every dependency candidate
//! evaluated during that call); decisions are never cached across calls.
//! The default catalog owns a built-in [`GrantTable`] (`grant`, `revoke`,
//! `revoke_provider`, optional expiry evaluated against the host-supplied
//! `now_unix_ms`, never a clock). A host can inject its own [`Authorizer`]
//! with [`CapabilityCatalog::with_authorizer`].
//!
//! Grants are keyed by `caller + capability` and optionally scoped to one
//! provider; a provider-scoped grant takes precedence over a capability-wide
//! grant. A revocation takes effect on the next call that has not yet passed
//! its authorization check; a call already in flight is allowed to complete.
//! Consumers of a revoked dependency capability see
//! `DependencyUnsatisfied` with `RejectionReason::Unauthorized` (no silent
//! switch to another provider).
//!
//! `revoke_provider` removes a provider-scoped grant; it does not punch a hole
//! in a capability-wide grant (a revoked provider-scoped grant simply exposes
//! the wide grant again). To revoke access to one provider while others stay
//! allowed, either grant provider-scoped grants from the start, or revoke the
//! capability-wide grant and re-grant the providers that remain allowed. Only
//! explicit allows are modelled by the built-in table; a custom authorizer may
//! also return `Denied`.
//!
//! # Required and optional dependencies; cycles; external sources
//!
//! Each [`Requirement`] names a capability and a `localreel_experience::semver`
//! range. Required requirements (`optional: false`) form the required
//! dependency graph; optional ones only produce degraded diagnostics.
//!
//! * A required requirement is satisfied by an external/host-provided
//!   capability (see below), or by the first **usable** registered provider
//!   offering the capability within the range, in ascending provider id.
//!   Usable means: enabled, bound, the originating caller is authorized for
//!   that capability on that provider, and the candidate's own required
//!   dependencies are satisfied without a cycle.
//! * External/host capabilities ([`ExternalCapability`], registered with
//!   `register_external`) are checked before registered providers and satisfy
//!   requirements without an authorization check (the host already owns
//!   them). They are not callable through the catalog: a direct call to an
//!   external-only capability yields
//!   [`CatalogError::ExternalCapabilityNotCallable`].
//! * If no candidate is usable the issue is classified as:
//!   `NoProvider` (nothing declares the capability), `VersionMismatch`
//!   (something declares it, nothing in range; lists every offered version
//!   including external ones), or `Unavailable { candidates }` where each
//!   candidate carries `Removed` / `Disabled` / `Failed` / `NotBound` /
//!   `Unauthorized` / `DependencyUnsatisfied` / `Cycle { path }`.
//! * A candidate already on the current required-dependency path closes a
//!   cycle. Cycles are detected on the required edges only; each cycle is
//!   reported as a readable path of [`CycleStep`]s (provider + capability
//!   edges, rendered as `p --a--> q --b--> p` by [`format_cycle_path`]) and
//!   treated as unsatisfied. Optional edges are excluded from the required
//!   graph: an optional-only cycle is not an error, and an optional dependency
//!   is evaluated with an empty stack so a consumer's optional edge never
//!   forms a cycle.
//! * A requirement may have several candidates; a cycle through one candidate
//!   blocks only that candidate, and another usable candidate still satisfies
//!   the requirement. Dependency candidate choice is deterministic (external
//!   sources first, then ascending provider id); it is not caller-facing
//!   selection and never raises ambiguity errors.
//! * Removed providers are kept as tombstones so dependency issues can report
//!   `RejectionReason::Removed` (with the provider id and last generation)
//!   when the removed declaration would have matched the range. Discovery
//!   lists only currently registered declarations and external sources.
//!
//! A provider's `requires` apply to all capabilities it offers.
//!
//! Optional degraded diagnostics are evaluated for enabled, bound providers
//! whose required dependencies are satisfied; a disabled, failed or unbound
//! provider reports its lifecycle state as availability and an empty
//! `degraded` list.
//!
//! # Generations, replacement and fault isolation
//!
//! Each successful `register`/`replace` assigns the next catalog generation
//! (a monotonic counter starting at 1). `replace` creates a new generation and
//! makes the old handle stale; `disable`/`enable`/`report_failure` do not
//! change the generation; `remove` erases the live entry (leaving a tombstone).
//! Handle-based host operations and handle-pinned calls fail with
//! `StaleHandle` when the handle is not current, `ProviderRemoved` after
//! removal and `ProviderNotRegistered` when the id was never registered.
//! Re-registering a removed id assigns a new generation, so the old handle is
//! then stale.
//!
//! The binding is immutable for a generation (`Arc<dyn ProviderBinding>`).
//! Calls are evaluated on an immutable snapshot taken under a short read
//! lock, then the lock is released; the binding is invoked with no lock held
//! and inside `catch_unwind`. Therefore:
//!
//! * a slow or blocking provider does not block registration changes or other
//!   calls;
//! * a provider error maps to [`CatalogError::ProviderError`] and a panic to
//!   [`CatalogError::ProviderPanicked`]; neither poisons catalog state, and
//!   other providers keep working;
//! * a call that already started may complete after a concurrent `replace`,
//!   `disable`, `remove` or revocation; every later call re-resolves and
//!   cannot use the old generation (a stale handle fails; an unpinned call
//!   selects from the new state);
//! * locks are poison-safe (`into_inner` on a poisoned lock) and no catalog
//!   code panics while holding a lock.
//!
//! A panicking authorizer is likewise caught and reported as
//! [`CatalogError::AuthorizerPanicked`].
//!
//! # Version and name validation
//!
//! Capability names follow the T15 rule (mirrored from
//! `localreel_package::model::valid_capability_name`, pinned by unit tests).
//! Role/platform/architecture values use the T15 vocabulary (`server`,
//! `desktop`, `web`, `android`, `ios`; `windows`, `linux`, `macos`, `android`,
//! `ios`; `x64`, `arm64`, `x86`). Versions and ranges are parsed with
//! `localreel_experience::semver::{Version, Range}` (range syntax identical
//! to T15, `*` allowed); malformed input yields structured errors.
//!
//! # Kernway / CoreHost / PluginHost reuse and recorded gaps
//!
//! This crate is a LocalReel-layer complement to Kernway, not a replacement.
//! It builds on the same concepts the T14 host already exposes, and reuses
//! them by convention and construction (Kernway itself is not modified):
//!
//! * **Instance id + generation + handle**: matches `localreel_runtime`'s
//!   `InstanceHandle { id, generation }` and its `StaleHandle` /
//!   `UnknownInstance` guard; this catalog's `ProviderHandle` is the
//!   capability-side equivalent and extends it with `ProviderRemoved` (tombstone)
//!   and disabled/failed/not-bound distinctions.
//! * **Per-call policy seam**: mirrors `localreel_runtime::AuthorizationPolicy`'s
//!   `(caller, capability)` check and grant/revoke model; the catalog adds
//!   provider-scoped grants, an optional expiry evaluated from host-supplied
//!   time, and dependency-aware checks for the originating caller.
//! * **Host-driven lifecycle**: `register`/`replace`/`disable`/`enable`/`remove`
//!   are called by the host when Kernway/CoreHost or the legacy `PluginHost`
//!   actually starts, stops, replaces, disables or fails an instance. The
//!   legacy `PluginHost` already has generation-numbered plugin instances;
//!   its adapter (T07/07b) maps those generations onto `replace`/`remove`
//!   here.
//! * **T15 packages**: declarations align with T15's `ProvidedCapability`,
//!   `Requirement { capability, range, optional }`, roles/platforms/arch and
//!   component identity, so the T07/07b adapter maps unified-package
//!   components onto providers.
//!
//! Current limitations of the embedded Kernway runtime
//!
//! * **K-01** — Kernway has no host-level per-call authorization hook:
//!   plugin-internal `ctx.service::<T>()` bypasses `AuthorizationPolicy`.
//!   This catalog enforces authorization on catalog-mediated calls only; it
//!   cannot intercept direct service resolution inside a plugin, so "all
//!   cross-plugin access is authorized" is not claimed.
//! * **K-02** — Kernway has one provider per Rust type and a single global
//!   namespace; this catalog supplies string capabilities, version ranges,
//!   multiple providers per capability, roles/platform/arch filtering,
//!   deterministic selection/ambiguity, and dependency resolution. Kernway's
//!   global service table still cannot express or enforce provider-to-instance
//!   ownership.
//! * **K-03** — Kernway instances carry no generation and `service()` returns
//!   a bare `&T`; atomic replacement and stale-handle detection are host-layer
//!   responsibilities. This catalog provides generations/handles for
//!   capability routing and allows in-flight calls to complete; it does not
//!   provide draining/atomic handover of an underlying process, which stays
//!   with the lifecycle owner.
//! * **K-08** — Kernway `requires::<T>()` is all hard, has no versions/ranges,
//!   no optional degradation, no cycle/missing diagnostics. This catalog
//!   provides required/optional requirements, version ranges, external
//!   capability sources, cycle paths and per-candidate diagnostics; it does
//!   not feed those back into Kernway's own activation ordering.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod auth;
pub mod binding;
pub mod catalog;
pub mod declaration;
mod engine;
pub mod error;
mod validate;
pub mod view;

pub use auth::{AuthorizationDecision, AuthorizationRequest, Authorizer, Grant, GrantTable};
pub use binding::{ProviderBinding, ProviderRequest};
pub use catalog::CapabilityCatalog;
pub use declaration::{
    ExternalCapability, PackageIdentity, ProvidedCapability, ProviderDeclaration, ProviderHandle,
    ProviderSource, Requirement, Selection,
};
pub use error::{format_cycle_path, CatalogError, CycleStep, ProviderError};
pub use view::{
    Availability, CallOutcome, CallRequest, CandidateDiagnostic, CandidateFailure,
    CapabilityDescription, CapabilityStatus, CapabilitySummary, DependencyIssue, DependencyProblem,
    OfferedVersion, ProviderCandidate, ProviderLifecycle, ProviderStatus, RejectedCandidate,
    RejectionReason, ResolveRequest, ResolvedProvider, Viewer,
};
