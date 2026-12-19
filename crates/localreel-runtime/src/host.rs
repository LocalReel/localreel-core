//! Minimal host wrapper over [`kernway::Runtime`].
//!
//! [`CoreHost`] delegates dependency resolution, activation, rollback, cascade
//! stop and cleanup ordering to Kernway. It adds only what Kernway does not
//! expose: injected environment (clock, authorization, events, resources),
//! instance generations, state/event mirroring, deterministic shutdown and a
//! small snapshot/restore interface.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use kernway::{Plugin, Runtime, State};

use crate::clock::Clock;
use crate::events::{EventSink, HostEvent, InstanceState};
use crate::policy::AuthorizationPolicy;
use crate::resources::{
    CancelToken, OpenedResource, ReadChunk, ResourceAccess, ResourceHandle, ResourceInfo,
    ResourceProvider, ResourceSize,
};

/// Errors produced by the host and its injected collaborators.
///
/// Policy and resource-provider errors are passed through unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// The host has been shut down; the operation is not allowed.
    Closed,

    /// An instance with this identifier is already installed in the host.
    DuplicateInstance(String),

    /// No installed instance has this identifier.
    UnknownInstance(String),

    /// The handle belongs to an older generation of the instance.
    ///
    /// `expected` is the current generation; `actual` is the handle's
    /// (stale) generation.
    StaleHandle {
        /// Instance identifier.
        id: String,
        /// Current generation of the installed instance.
        expected: u64,
        /// Generation carried by the caller's handle.
        actual: u64,
    },

    /// The requested instance or service is not currently available.
    ///
    /// - Non-active instance during [`CoreHost::call`]: holds the instance id.
    /// - Active instance with no matching service: holds the capability name.
    Unavailable(String),

    /// The injected policy denied the caller/capability pair.
    PermissionDenied {
        /// Caller that was denied.
        caller: String,
        /// Capability that was denied.
        capability: String,
    },

    /// The injected resource provider does not know the named resource.
    UnknownResource(String),

    /// The resource handle is unknown or belongs to an older provider
    /// generation.
    StaleResourceHandle,

    /// The requested byte range exceeds the resource size.
    RangeOutOfBounds {
        /// Requested byte offset.
        offset: u64,
        /// Requested byte length.
        len: u64,
        /// Size of the resource in bytes.
        size: u64,
    },

    /// `offset + len` overflowed `u64`; rejected before calling the provider.
    RangeOverflow {
        /// Requested byte offset.
        offset: u64,
        /// Requested byte length.
        len: u64,
    },

    /// The operation is not supported for this resource (for example a
    /// non-zero length read at a non-cursor offset on a sequential stream).
    Unsupported(String),

    /// Cooperative cancellation was observed; affected handles are released.
    Cancelled,

    /// Kernway rejected the operation (for example an empty instance id).
    Kernway(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(formatter, "host is closed"),
            Self::DuplicateInstance(id) => write!(formatter, "instance already installed: {id}"),
            Self::UnknownInstance(id) => write!(formatter, "unknown instance: {id}"),
            Self::StaleHandle {
                id,
                expected,
                actual,
            } => write!(
                formatter,
                "stale handle for instance {id}: current generation is {expected}, handle generation is {actual}"
            ),
            Self::Unavailable(detail) => write!(formatter, "unavailable: {detail}"),
            Self::PermissionDenied { caller, capability } => {
                write!(formatter, "permission denied: {caller} may not use {capability}")
            }
            Self::UnknownResource(name) => write!(formatter, "unknown resource: {name}"),
            Self::StaleResourceHandle => write!(formatter, "stale resource handle"),
            Self::RangeOutOfBounds { offset, len, size } => write!(
                formatter,
                "range offset={offset} len={len} exceeds resource size {size}"
            ),
            Self::RangeOverflow { offset, len } => {
                write!(formatter, "range offset={offset} len={len} overflows u64")
            }
            Self::Unsupported(detail) => write!(formatter, "unsupported: {detail}"),
            Self::Cancelled => write!(formatter, "operation cancelled"),
            Self::Kernway(message) => write!(formatter, "kernway: {message}"),
        }
    }
}

impl std::error::Error for HostError {}

/// Injected host environment.
///
/// Construct with [`HostEnvironment::new`] or literal fields. The host never
/// creates a clock, policy, event sink or resource provider on its own.
#[derive(Clone)]
pub struct HostEnvironment {
    /// Wall-clock time source used for event timestamps.
    pub clock: Arc<dyn Clock>,
    /// Authorization policy checked by host-mediated calls and resources.
    pub policy: Arc<dyn AuthorizationPolicy>,
    /// Sink receiving host events.
    pub events: Arc<dyn EventSink>,
    /// Resource provider used by the resource methods.
    pub resources: Arc<dyn ResourceProvider>,
}

impl HostEnvironment {
    /// Create an environment from its four injected collaborators.
    pub fn new(
        clock: Arc<dyn Clock>,
        policy: Arc<dyn AuthorizationPolicy>,
        events: Arc<dyn EventSink>,
        resources: Arc<dyn ResourceProvider>,
    ) -> Self {
        Self {
            clock,
            policy,
            events,
            resources,
        }
    }
}

/// Identifies one installed instance generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceHandle {
    /// Instance identifier.
    pub id: String,
    /// Generation assigned when the instance was installed.
    pub generation: u64,
}

/// Current host-side view of one instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceInfo {
    /// Instance identifier.
    pub id: String,
    /// Generation assigned when the instance was installed.
    pub generation: u64,
    /// Latest observed lifecycle state.
    pub state: InstanceState,
}

/// Serializable-in-memory description of the host's installed instances.
///
/// A snapshot contains only instance identifiers (ascending). The host does not
/// persist it and does not include configuration, paths or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostSnapshot {
    /// Installed instance ids in ascending order.
    pub instances: Vec<SnapshotInstance>,
}

/// One instance entry in a [`HostSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapshotInstance {
    /// Instance identifier.
    pub id: String,
}

/// Outcome of [`CoreHost::restore`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreReport {
    /// Ids whose recipe returned a plugin and whose install succeeded.
    ///
    /// `install` returning `Ok` counts as restored even when the resulting
    /// state is `Pending` or `Failed`; that state remains visible through
    /// [`CoreHost::instance`].
    pub restored: Vec<String>,
    /// Ids for which the recipe returned `None`.
    pub missing: Vec<String>,
    /// Ids whose install failed, with the error rendered as a string.
    pub failed: Vec<(String, String)>,
}

#[derive(Clone)]
struct Entry {
    generation: u64,
    state: InstanceState,
}

/// Minimal LocalReel host built on Kernway.
///
/// `CoreHost` owns no database, files, sockets, threads or tool processes. All
/// dependencies on the outside world are injected through [`HostEnvironment`].
///
/// # Call mediation and limits
///
/// [`CoreHost::call`] checks that the host is open, that the handle's instance
/// exists with the current generation, that the instance is active, and that
/// the injected policy allows the caller/capability pair before resolving the
/// service from Kernway. Capability enforcement does **not** cover direct
/// plugin-to-plugin calls via `ctx.service::<T>()`, which Kernway does not
/// intercept (K-01/K-04). Kernway also exposes services globally per runtime,
/// so `call` cannot verify that `T` was provided by the handle's instance
/// (K-02); a stale or wrong-instance handle is rejected by generation checks,
/// but provider ownership is not exposed by the current Kernway API.
pub struct CoreHost {
    runtime: Runtime,
    entries: BTreeMap<String, Entry>,
    next_generation: u64,
    env: HostEnvironment,
    /// Open v2 resource sessions keyed by provider handle.
    leases: Mutex<BTreeMap<ResourceHandle, ResourceLease>>,
    closed: bool,
}

/// One open v2 resource session: who opened it, under which capability, and
/// the current cursor. The handle itself is only valid inside this session;
/// every access re-checks the injected policy and the lease.
struct ResourceLease {
    caller: String,
    capability: String,
    info: ResourceInfo,
    next_offset: u64,
}

impl CoreHost {
    /// Create an empty host with no instances and no external side effects.
    ///
    /// Construction does not read the environment, configuration, files or the
    /// network and does not spawn threads or processes.
    pub fn new(environment: HostEnvironment) -> Self {
        Self {
            runtime: Runtime::new(),
            entries: BTreeMap::new(),
            next_generation: 1,
            env: environment,
            leases: Mutex::new(BTreeMap::new()),
            closed: false,
        }
    }

    /// Whether [`CoreHost::shutdown`] has been called.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether no instances are currently installed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the current information for one instance, if installed.
    pub fn instance(&self, id: &str) -> Option<InstanceInfo> {
        self.entries.get(id).map(|entry| InstanceInfo {
            id: id.to_string(),
            generation: entry.generation,
            state: entry.state.clone(),
        })
    }

    /// Return all installed instances in ascending id order.
    pub fn instances(&self) -> Vec<InstanceInfo> {
        self.entries
            .iter()
            .map(|(id, entry)| InstanceInfo {
                id: id.clone(),
                generation: entry.generation,
                state: entry.state.clone(),
            })
            .collect()
    }

    /// Install an instance and let Kernway activate it and any newly satisfied
    /// dependents.
    ///
    /// Each successful install assigns the next generation (starting at 1) and
    /// emits [`HostEvent::Installed`] followed by a [`HostEvent::StateChanged`]
    /// for the new instance; state changes of other instances caused by
    /// dependency activation are emitted afterwards in ascending id order.
    ///
    /// # Errors
    ///
    /// - [`HostError::Closed`] if the host is shut down.
    /// - [`HostError::DuplicateInstance`] if `id` is already installed.
    /// - [`HostError::Kernway`] if Kernway rejects the recipe (for example an
    ///   empty id). A failed install does not consume a generation or emit
    ///   events.
    pub fn install(&mut self, id: &str, plugin: Plugin) -> Result<InstanceHandle, HostError> {
        self.ensure_open()?;
        if self.entries.contains_key(id) {
            return Err(HostError::DuplicateInstance(id.to_string()));
        }
        let state = self
            .runtime
            .install(id, plugin)
            .map_err(HostError::Kernway)?;
        let generation = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        let state = map_state(&state);
        let at_unix_secs = self.now();
        self.entries.insert(
            id.to_string(),
            Entry {
                generation,
                state: state.clone(),
            },
        );
        self.emit(HostEvent::Installed {
            id: id.to_string(),
            generation,
            at_unix_secs,
        });
        self.emit(HostEvent::StateChanged {
            id: id.to_string(),
            state,
            at_unix_secs,
        });
        self.refresh_states(at_unix_secs);
        Ok(InstanceHandle {
            id: id.to_string(),
            generation,
        })
    }

    /// Remove an instance.
    ///
    /// Kernway stops affected dependents before the instance itself; the host
    /// emits [`HostEvent::Removed`] and then [`HostEvent::StateChanged`] for
    /// each dependent whose state changed (ascending id order). Returns `false`
    /// when the host is closed or the instance is unknown.
    pub fn remove(&mut self, id: &str) -> bool {
        if self.closed || !self.entries.contains_key(id) {
            return false;
        }
        if !self.runtime.remove(id) {
            return false;
        }
        self.entries.remove(id);
        let at_unix_secs = self.now();
        self.emit(HostEvent::Removed {
            id: id.to_string(),
            at_unix_secs,
        });
        self.refresh_states(at_unix_secs);
        true
    }

    /// Invoke a host-mediated call against a typed service.
    ///
    /// The checks run in this order:
    ///
    /// 1. host is open ([`HostError::Closed`]);
    /// 2. the handle's instance exists ([`HostError::UnknownInstance`]);
    /// 3. the handle generation is current ([`HostError::StaleHandle`]);
    /// 4. the instance is `Active` ([`HostError::Unavailable`] with the
    ///    instance id);
    /// 5. the injected policy allows `caller`/`capability` (policy errors pass
    ///    through unchanged);
    /// 6. `runtime.service::<T>()` yields a service; if absent,
    ///    [`HostError::Unavailable`] with the capability name.
    ///
    /// # Security boundary
    ///
    /// This method mediates only host-initiated calls. Kernway has no
    /// authorization hook for direct plugin-to-plugin `ctx.service::<T>()`
    /// access; see the crate-level documentation (K-01/K-04).
    pub fn call<T: 'static, R>(
        &self,
        handle: &InstanceHandle,
        caller: &str,
        capability: &str,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, HostError> {
        self.ensure_open()?;
        let entry = self
            .entries
            .get(&handle.id)
            .ok_or_else(|| HostError::UnknownInstance(handle.id.clone()))?;
        if entry.generation != handle.generation {
            return Err(HostError::StaleHandle {
                id: handle.id.clone(),
                expected: entry.generation,
                actual: handle.generation,
            });
        }
        if entry.state != InstanceState::Active {
            return Err(HostError::Unavailable(handle.id.clone()));
        }
        self.env.policy.check(caller, capability)?;
        let service = self
            .runtime
            .service::<T>()
            .ok_or_else(|| HostError::Unavailable(capability.to_string()))?;
        Ok(f(service))
    }

    /// Grant a capability to a caller through the injected policy.
    ///
    /// On success emits [`HostEvent::CapabilityGranted`]; policy errors pass
    /// through unchanged and emit no event. Does not change instance state.
    pub fn grant(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.ensure_open()?;
        self.env.policy.grant(caller, capability)?;
        let at_unix_secs = self.now();
        self.emit(HostEvent::CapabilityGranted {
            caller: caller.to_string(),
            capability: capability.to_string(),
            at_unix_secs,
        });
        Ok(())
    }

    /// Revoke a capability from a caller through the injected policy.
    ///
    /// On success emits [`HostEvent::CapabilityRevoked`]; policy errors pass
    /// through unchanged and emit no event. Does not change instance state; the
    /// next host-mediated call or resource access is re-checked.
    pub fn revoke(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.ensure_open()?;
        self.env.policy.revoke(caller, capability)?;
        let at_unix_secs = self.now();
        self.emit(HostEvent::CapabilityRevoked {
            caller: caller.to_string(),
            capability: capability.to_string(),
            at_unix_secs,
        });
        Ok(())
    }

    /// Authorize and open a named resource through the injected provider.
    ///
    /// # Errors
    ///
    /// [`HostError::Closed`] if shut down; otherwise the policy's error or the
    /// provider's error is returned unchanged.
    pub fn open_resource(
        &self,
        caller: &str,
        capability: &str,
        name: &str,
    ) -> Result<ResourceHandle, HostError> {
        self.ensure_open()?;
        self.env.policy.check(caller, capability)?;
        self.env.resources.open(name)
    }

    /// Authorize and read a byte range from an open resource.
    ///
    /// # Errors
    ///
    /// [`HostError::Closed`] if shut down; otherwise the policy's error or the
    /// provider's error is returned unchanged.
    pub fn read_resource(
        &self,
        caller: &str,
        capability: &str,
        handle: ResourceHandle,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, HostError> {
        self.ensure_open()?;
        self.env.policy.check(caller, capability)?;
        self.env.resources.read_at(handle, offset, len)
    }

    /// Authorize and close an open resource handle.
    ///
    /// The provider's boolean result is returned as `Ok(bool)`.
    ///
    /// # Errors
    ///
    /// [`HostError::Closed`] if shut down; otherwise the policy's error is
    /// returned unchanged.
    pub fn close_resource(
        &self,
        caller: &str,
        capability: &str,
        handle: ResourceHandle,
    ) -> Result<bool, HostError> {
        self.ensure_open()?;
        self.env.policy.check(caller, capability)?;
        Ok(self.env.resources.close(handle))
    }

    /// Authorize and open a resource as a managed v2 session.
    ///
    /// The handle returned here is only valid for the v2 methods
    /// ([`CoreHost::read_resource_chunk`], [`CoreHost::read_resource_next`],
    /// [`CoreHost::resource_info`], [`CoreHost::release_resource`]); the legacy
    /// methods do not see the lease. The open session records the caller and
    /// capability, so another caller (or another capability) cannot use the
    /// handle. Each read re-checks the injected policy.
    ///
    /// # Errors
    ///
    /// [`HostError::Closed`], [`HostError::Cancelled`] (checked before the
    /// provider is touched), a policy error, or the provider's `open`/`info`
    /// error. If the token is cancelled after `provider.open` succeeded, the
    /// handle is closed and `Cancelled` is returned. An `info` failure is not
    /// fatal: the session records unknown size and random access.
    pub fn open_resource_v2(
        &self,
        caller: &str,
        capability: &str,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<OpenedResource, HostError> {
        self.ensure_open()?;
        cancel.check()?;
        self.env.policy.check(caller, capability)?;
        let handle = self.env.resources.open(name)?;
        if cancel.is_cancelled() {
            let _ = self.env.resources.close(handle);
            return Err(HostError::Cancelled);
        }
        let info = self.env.resources.info(handle).unwrap_or(ResourceInfo {
            size: ResourceSize::Unknown,
            access: ResourceAccess::Random,
        });
        self.leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                handle,
                ResourceLease {
                    caller: caller.to_string(),
                    capability: capability.to_string(),
                    info,
                    next_offset: 0,
                },
            );
        Ok(OpenedResource { handle, info })
    }

    /// Re-check the policy and lease, returning the current metadata.
    ///
    /// The provider is asked again; a provider error is returned unchanged.
    /// Caller/capability mismatches are reported as `PermissionDenied` (the
    /// caller may not use this handle), and unknown/released handles as
    /// `StaleResourceHandle`.
    pub fn resource_info(
        &self,
        caller: &str,
        capability: &str,
        handle: ResourceHandle,
    ) -> Result<ResourceInfo, HostError> {
        self.ensure_open()?;
        self.env.policy.check(caller, capability)?;
        self.verify_lease(handle, caller, capability)?;
        let info = self.env.resources.info(handle)?;
        if let Some(lease) = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_mut(&handle)
        {
            lease.info = info;
        }
        Ok(info)
    }

    /// Read from an explicit offset in a managed v2 session.
    ///
    /// Semantics (half-open `[offset, offset + len)`):
    ///
    /// - `len == 0`: an empty read; with a known size, `offset > size` is
    ///   `RangeOutOfBounds`, otherwise `eof = offset >= size`; never calls the
    ///   provider and never moves the cursor. Allowed at any offset on a
    ///   sequential stream.
    /// - `offset + len` overflowing `u64` (with `len > 0`) is `RangeOverflow`.
    /// - Known size: `offset > size` is `RangeOutOfBounds`; `offset == size`
    ///   returns an empty `eof` chunk without calling the provider; a range
    ///   crossing the end is truncated to a short read ending at `size` with
    ///   `eof = true`.
    /// - Unknown size: no up-front bound; EOF is reported by the provider.
    /// - Sequential access: a `len > 0` read at `offset != cursor` is
    ///   `Unsupported`; a successful read advances the cursor by the returned
    ///   bytes.
    /// - The cursor advances only after bytes were read; errors and
    ///   cancellation leave it unchanged.
    /// - Provider bytes longer than the requested length are truncated
    ///   defensively. An empty chunk from an unknown-size provider with
    ///   `eof == false` is treated as EOF to prevent unbounded loops.
    ///
    /// Cancellation observed before or after the provider call discards any
    /// bytes, closes the handle, removes the lease and returns `Cancelled`;
    /// later reads of that handle are `StaleResourceHandle`.
    pub fn read_resource_chunk(
        &self,
        caller: &str,
        capability: &str,
        handle: ResourceHandle,
        offset: u64,
        len: u64,
        cancel: &CancelToken,
    ) -> Result<ReadChunk, HostError> {
        self.ensure_open()?;
        self.env.policy.check(caller, capability)?;
        self.read_resource_chunk_authorized(caller, capability, handle, offset, len, cancel)
    }

    /// Read up to `max_len` bytes from the session cursor, advancing it.
    ///
    /// Equivalent to an explicit read at the current cursor; re-checks the
    /// policy and lease on every call.
    pub fn read_resource_next(
        &self,
        caller: &str,
        capability: &str,
        handle: ResourceHandle,
        max_len: u64,
        cancel: &CancelToken,
    ) -> Result<ReadChunk, HostError> {
        self.ensure_open()?;
        self.env.policy.check(caller, capability)?;
        let offset = {
            let leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match leases.get(&handle) {
                Some(lease) if lease.caller == caller && lease.capability == capability => {
                    lease.next_offset
                }
                Some(_) => {
                    return Err(HostError::PermissionDenied {
                        caller: caller.to_string(),
                        capability: capability.to_string(),
                    })
                }
                None => return Err(HostError::StaleResourceHandle),
            }
        };
        self.read_resource_chunk_authorized(caller, capability, handle, offset, max_len, cancel)
    }

    /// Release a managed v2 session without requiring the capability.
    ///
    /// Cleanup must still work after a capability was withdrawn or a read was
    /// cancelled, so this method checks only that the lease exists and was
    /// opened by `caller`. It removes the lease atomically and calls
    /// `provider.close` exactly once; returns the provider's answer (whether
    /// the resource was open) or `false` when there was no matching lease.
    /// It never reads data.
    pub fn release_resource(&self, caller: &str, handle: ResourceHandle) -> bool {
        if self.closed {
            return false;
        }
        let removed = {
            let mut leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match leases.get(&handle) {
                Some(lease) if lease.caller == caller => leases.remove(&handle),
                _ => None,
            }
        };
        if removed.is_some() {
            self.env.resources.close(handle)
        } else {
            false
        }
    }

    fn read_resource_chunk_authorized(
        &self,
        caller: &str,
        capability: &str,
        handle: ResourceHandle,
        offset: u64,
        len: u64,
        cancel: &CancelToken,
    ) -> Result<ReadChunk, HostError> {
        cancel.check()?;
        let info = self.verify_lease(handle, caller, capability)?;
        if len > 0 && offset.checked_add(len).is_none() {
            return Err(HostError::RangeOverflow { offset, len });
        }
        if info.access == ResourceAccess::Sequential && len > 0 {
            let cursor = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&handle)
                .map(|lease| lease.next_offset)
                .ok_or(HostError::StaleResourceHandle)?;
            if offset != cursor {
                return Err(HostError::Unsupported(
                    "random access on sequential resource".to_string(),
                ));
            }
        }
        if len == 0 {
            let eof = match info.size {
                ResourceSize::Known(size) => {
                    if offset > size {
                        return Err(HostError::RangeOutOfBounds { offset, len, size });
                    }
                    offset >= size
                }
                ResourceSize::Unknown => false,
            };
            return Ok(ReadChunk {
                bytes: Vec::new(),
                eof,
            });
        }
        let (effective_len, known_size) = match info.size {
            ResourceSize::Known(size) => {
                if offset > size {
                    return Err(HostError::RangeOutOfBounds { offset, len, size });
                }
                if offset == size {
                    return Ok(ReadChunk {
                        bytes: Vec::new(),
                        eof: true,
                    });
                }
                ((size - offset).min(len), Some(size))
            }
            ResourceSize::Unknown => (len, None),
        };
        let chunk = self
            .env
            .resources
            .read_chunk(handle, offset, effective_len, cancel);
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(HostError::Cancelled) => {
                self.discard_lease(handle);
                return Err(HostError::Cancelled);
            }
            Err(error) => return Err(error),
        };
        if cancel.is_cancelled() {
            self.discard_lease(handle);
            return Err(HostError::Cancelled);
        }
        let mut bytes = chunk.bytes;
        if (bytes.len() as u64) > effective_len {
            bytes.truncate(effective_len as usize);
        }
        let eof = match known_size {
            Some(size) => chunk.eof || offset + (bytes.len() as u64) >= size,
            None => chunk.eof || bytes.is_empty(),
        };
        if !bytes.is_empty() {
            let mut leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(lease) = leases.get_mut(&handle) {
                lease.next_offset = offset + (bytes.len() as u64);
            }
        }
        Ok(ReadChunk { bytes, eof })
    }

    fn verify_lease(
        &self,
        handle: ResourceHandle,
        caller: &str,
        capability: &str,
    ) -> Result<ResourceInfo, HostError> {
        let leases = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match leases.get(&handle) {
            Some(lease) if lease.caller == caller && lease.capability == capability => {
                Ok(lease.info)
            }
            Some(_) => Err(HostError::PermissionDenied {
                caller: caller.to_string(),
                capability: capability.to_string(),
            }),
            None => Err(HostError::StaleResourceHandle),
        }
    }

    fn discard_lease(&self, handle: ResourceHandle) {
        let removed = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&handle);
        if removed.is_some() {
            let _ = self.env.resources.close(handle);
        }
    }

    /// Export the installed instance ids in ascending order.
    ///
    /// The snapshot contains no paths, configuration or credentials and is not
    /// persisted by the host. After shutdown it is empty.
    pub fn snapshot(&self) -> HostSnapshot {
        HostSnapshot {
            instances: self
                .entries
                .keys()
                .map(|id| SnapshotInstance { id: id.clone() })
                .collect(),
        }
    }

    /// Restore instances from a snapshot using caller-provided recipes.
    ///
    /// For each entry in `snapshot.instances`, in the order given, `recipe(id)`
    /// is called once:
    ///
    /// - `None` records the id in [`RestoreReport::missing`];
    /// - `Some(plugin)` calls [`CoreHost::install`]; `Ok` records the id in
    ///   [`RestoreReport::restored`] (even if the resulting state is `Pending`
    ///   or `Failed`), and `Err` records `(id, error.to_string())` in
    ///   [`RestoreReport::failed`].
    ///
    /// The host is not cleared first, so ids already installed fail with
    /// [`HostError::DuplicateInstance`] and are reported in `failed`; duplicate
    /// ids in the snapshot behave the same way. The host does not read or write
    /// files or a database.
    ///
    /// # Errors
    ///
    /// [`HostError::Closed`] if the host is shut down; in that case the recipe
    /// is not called.
    pub fn restore(
        &mut self,
        snapshot: &HostSnapshot,
        mut recipe: impl FnMut(&str) -> Option<Plugin>,
    ) -> Result<RestoreReport, HostError> {
        self.ensure_open()?;
        let mut report = RestoreReport::default();
        for instance in &snapshot.instances {
            match recipe(&instance.id) {
                None => report.missing.push(instance.id.clone()),
                Some(plugin) => match self.install(&instance.id, plugin) {
                    Ok(_) => report.restored.push(instance.id.clone()),
                    Err(error) => report.failed.push((instance.id.clone(), error.to_string())),
                },
            }
        }
        Ok(report)
    }

    /// Shut the host down.
    ///
    /// Idempotent. On the first call: marks the host closed, clears the
    /// Kernway runtime (running plugin cleanups once, in dependency order),
    /// forgets all instance records and emits [`HostEvent::Closed`] once. After
    /// shutdown, `install`/`grant`/`revoke`/resource operations/`restore`
    /// return [`HostError::Closed`], `remove` returns `false`, and
    /// `instance`/`instances`/`snapshot` are empty. [`Drop`] calls this method.
    pub fn shutdown(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let leases: Vec<ResourceHandle> = {
            let leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            leases.keys().copied().collect()
        };
        for handle in leases {
            self.discard_lease(handle);
        }
        self.runtime.clear();
        self.entries.clear();
        let at_unix_secs = self.now();
        self.emit(HostEvent::Closed { at_unix_secs });
    }

    fn ensure_open(&self) -> Result<(), HostError> {
        if self.closed {
            Err(HostError::Closed)
        } else {
            Ok(())
        }
    }

    fn now(&self) -> i64 {
        self.env.clock.now_unix_secs()
    }

    fn emit(&self, event: HostEvent) {
        self.env.events.emit(event);
    }

    fn refresh_states(&mut self, at_unix_secs: i64) {
        let ids: Vec<String> = self.entries.keys().cloned().collect();
        for id in ids {
            let Some(state) = self.runtime.state(&id).map(map_state) else {
                continue;
            };
            let changed = self
                .entries
                .get(&id)
                .is_some_and(|entry| entry.state != state);
            if changed {
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.state = state.clone();
                }
                self.emit(HostEvent::StateChanged {
                    id,
                    state,
                    at_unix_secs,
                });
            }
        }
    }
}

impl Drop for CoreHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn map_state(state: &State) -> InstanceState {
    match state {
        State::Pending(names) => {
            InstanceState::Pending(names.iter().map(|name| (*name).to_string()).collect())
        }
        State::Active => InstanceState::Active,
        State::Failed(message) => InstanceState::Failed(message.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_kernway_states_to_instance_states() {
        assert_eq!(
            map_state(&State::Pending(vec!["a::Service"])),
            InstanceState::Pending(vec!["a::Service".to_string()])
        );
        assert_eq!(map_state(&State::Active), InstanceState::Active);
        assert_eq!(
            map_state(&State::Failed("boom".to_string())),
            InstanceState::Failed("boom".to_string())
        );
    }

    #[test]
    fn error_display_carries_context() {
        let stale = HostError::StaleHandle {
            id: "demo".to_string(),
            expected: 2,
            actual: 1,
        };
        let text = stale.to_string();
        assert!(text.contains("demo"), "{text}");
        assert!(text.contains('2'), "{text}");
        assert!(text.contains('1'), "{text}");

        let denied = HostError::PermissionDenied {
            caller: "alice".to_string(),
            capability: "sim.echo".to_string(),
        };
        let text = denied.to_string();
        assert!(text.contains("alice"), "{text}");
        assert!(text.contains("sim.echo"), "{text}");

        let range = HostError::RangeOutOfBounds {
            offset: 8,
            len: 5,
            size: 10,
        };
        let text = range.to_string();
        assert!(text.contains('8'), "{text}");
        assert!(text.contains('5'), "{text}");
        assert!(text.contains("10"), "{text}");
    }

    #[test]
    fn host_error_implements_std_error() {
        fn assert_error<E: std::error::Error>() {}
        assert_error::<HostError>();
        let boxed: Box<dyn std::error::Error> = Box::new(HostError::Closed);
        assert_eq!(boxed.to_string(), "host is closed");
    }
}
