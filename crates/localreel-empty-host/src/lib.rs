//! Host-side examples and test doubles for the empty LocalReel host.
//!
//! This crate is deliberately small: it contains no database, HTTP server,
//! media handling or process management. It demonstrates how an embedder
//! supplies an authorization policy, an event sink and a resource provider to
//! [`localreel_runtime::CoreHost`], and includes one simulated capability
//! plugin ([`echo_plugin`], capability [`ECHO_CAPABILITY`], service
//! [`EchoService`]).
//!
//! All state in this crate is in memory. None of the examples writes files,
//! opens sockets, starts subprocesses or reads default paths.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use localreel_runtime::{
    AuthorizationPolicy, EventSink, HostError, HostEvent, Plugin, ResourceHandle, ResourceProvider,
};

// ---------------------------------------------------------------------------
// MemoryPolicy
// ---------------------------------------------------------------------------

/// In-memory authorization policy: default deny, explicit `(caller, capability)`
/// grants.
///
/// The policy is intentionally caller-aware: granting `alice` the `sim.echo`
/// capability does not grant it to `bob`. There is no wildcard and no
/// implicit allow; a pair is allowed only after [`MemoryPolicy::grant`] (or
/// [`AuthorizationPolicy::grant`]).
#[derive(Debug, Default)]
pub struct MemoryPolicy {
    grants: Mutex<BTreeSet<(String, String)>>,
}

impl MemoryPolicy {
    /// Create a policy that denies every caller and capability.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the currently granted pairs in deterministic sorted order.
    pub fn grants(&self) -> Vec<(String, String)> {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Return whether `(caller, capability)` is currently granted.
    pub fn is_granted(&self, caller: &str, capability: &str) -> bool {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&(caller.to_string(), capability.to_string()))
    }

    /// Remove every grant. Used by demos/tests; the runtime itself never calls
    /// this.
    pub fn clear(&self) {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

impl AuthorizationPolicy for MemoryPolicy {
    fn check(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        if self.is_granted(caller, capability) {
            Ok(())
        } else {
            Err(HostError::PermissionDenied {
                caller: caller.to_string(),
                capability: capability.to_string(),
            })
        }
    }

    fn grant(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert((caller.to_string(), capability.to_string()));
        Ok(())
    }

    fn revoke(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&(caller.to_string(), capability.to_string()));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// RecordingEvents
// ---------------------------------------------------------------------------

/// Test event sink that records every [`HostEvent`] in emission order.
#[derive(Debug, Default)]
pub struct RecordingEvents {
    events: Mutex<Vec<HostEvent>>,
}

impl RecordingEvents {
    /// Create an empty recorder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Copy of all recorded events, in emission order.
    pub fn events(&self) -> Vec<HostEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Number of recorded events.
    pub fn len(&self) -> usize {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether no event has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drop all recorded events (the sink itself is reused by adding more).
    pub fn clear(&self) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Number of recorded [`HostEvent::Closed`] events.
    pub fn closed_count(&self) -> usize {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|event| matches!(event, HostEvent::Closed { .. }))
            .count()
    }
}

impl EventSink for RecordingEvents {
    fn emit(&self, event: HostEvent) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }
}

// ---------------------------------------------------------------------------
// MemoryResources
// ---------------------------------------------------------------------------

/// Call counters for [`MemoryResources`], useful for proving that a denied
/// request never reached the provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceCounters {
    /// Number of `open` calls that reached the provider.
    pub opens: u64,
    /// Number of `read_at` calls that reached the provider.
    pub reads: u64,
    /// Number of `close` calls that reached the provider.
    pub closes: u64,
}

#[derive(Debug)]
struct OpenResource {
    generation: u32,
    bytes: Arc<[u8]>,
}

#[derive(Debug, Default)]
struct ResourceState {
    resources: BTreeMap<String, Arc<[u8]>>,
    open: BTreeMap<u64, OpenResource>,
    next_id: u64,
    next_generation: u32,
    counters: ResourceCounters,
}

/// In-memory [`ResourceProvider`] for the empty host and its tests.
///
/// Each [`open`](ResourceProvider::open) returns a fresh [`ResourceHandle`]
/// with a unique id and a generation. The handle snapshots the resource bytes,
/// so replacing a named resource later does not change an existing handle.
///
/// Reads are strict range reads:
///
/// - `offset` and `len` must satisfy `offset <= size` and
///   `offset + len <= size` (with `len == 0` allowed at `offset == size`);
/// - overflow or any range past the end returns
///   [`HostError::RangeOutOfBounds`];
/// - a handle whose id is unknown, has been closed, or whose generation does
///   not match returns [`HostError::StaleResourceHandle`];
/// - opening an unknown name returns [`HostError::UnknownResource`].
///
/// This is a T14 placeholder seam; the real byte/range/cancel contract belongs
/// to T03/K03.
#[derive(Debug, Default)]
pub struct MemoryResources {
    state: Mutex<ResourceState>,
}

impl MemoryResources {
    /// Create a provider with no named resources.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a named resource with the given bytes.
    pub fn insert(&self, name: impl Into<String>, bytes: impl Into<Vec<u8>>) {
        let bytes: Vec<u8> = bytes.into();
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .resources
            .insert(name.into(), Arc::from(bytes));
    }

    /// Remove a named resource. Existing open handles keep their snapshot.
    pub fn remove_resource(&self, name: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .resources
            .remove(name)
            .is_some()
    }

    /// Named resources in deterministic sorted order.
    pub fn names(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .resources
            .keys()
            .cloned()
            .collect()
    }

    /// Number of handles that are currently open.
    pub fn open_handle_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .open
            .len()
    }

    /// Copy of the provider call counters.
    pub fn counters(&self) -> ResourceCounters {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .counters
    }
}

impl ResourceProvider for MemoryResources {
    fn open(&self, name: &str) -> Result<ResourceHandle, HostError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.counters.opens += 1;
        let Some(bytes) = state.resources.get(name).cloned() else {
            return Err(HostError::UnknownResource(name.to_string()));
        };
        state.next_id = state.next_id.wrapping_add(1);
        state.next_generation = state.next_generation.wrapping_add(1).max(1);
        let id = state.next_id;
        let generation = state.next_generation;
        state.open.insert(id, OpenResource { generation, bytes });
        Ok(ResourceHandle { id, generation })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.counters.reads += 1;
        let Some(open) = state.open.get(&handle.id) else {
            return Err(HostError::StaleResourceHandle);
        };
        if open.generation != handle.generation {
            return Err(HostError::StaleResourceHandle);
        }
        let size = open.bytes.len() as u64;
        let end =
            offset
                .checked_add(len)
                .ok_or(HostError::RangeOutOfBounds { offset, len, size })?;
        if offset > size || end > size {
            return Err(HostError::RangeOutOfBounds { offset, len, size });
        }
        Ok(open.bytes[offset as usize..end as usize].to_vec())
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.counters.closes += 1;
        match state.open.get(&handle.id) {
            Some(open) if open.generation == handle.generation => {
                state.open.remove(&handle.id);
                true
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Simulated Echo capability plugin
// ---------------------------------------------------------------------------

/// Capability name checked by the host for the simulated Echo plugin.
pub const ECHO_CAPABILITY: &str = "sim.echo";

/// The capability exposed by the simulated plugin.
///
/// The plugin provides an `Arc<dyn Echo>` service; a host call obtains it with
/// `CoreHost::call::<EchoService, _>(...)` after policy authorization.
pub trait Echo: Send + Sync {
    /// Return the plugin's response for `input`.
    fn echo(&self, input: &str) -> String;
}

/// Service type provided by the simulated Echo plugin.
pub type EchoService = Arc<dyn Echo>;

/// Default [`Echo`] implementation: prefixes every input with `"echo:"` unless
/// another prefix is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EchoImpl {
    prefix: String,
}

impl EchoImpl {
    /// Create an Echo implementation with the default `"echo:"` prefix.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an Echo implementation with a custom prefix.
    pub fn with_prefix(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
        }
    }
}

impl Default for EchoImpl {
    fn default() -> Self {
        Self {
            prefix: "echo:".to_string(),
        }
    }
}

impl Echo for EchoImpl {
    fn echo(&self, input: &str) -> String {
        format!("{}{input}", self.prefix)
    }
}

/// Build the eager simulated Echo plugin.
///
/// The plugin declares no dependencies, provides one [`EchoService`] and is
/// therefore `Active` as soon as it is installed. When `cleanups` is supplied,
/// an `on_stop` callback increments it exactly once per activation stop
/// (removal, replacement, or host shutdown).
pub fn echo_plugin(cleanups: Option<Arc<AtomicUsize>>) -> Plugin {
    echo_plugin_with("echo:", cleanups)
}

/// Build the eager simulated Echo plugin with a custom response prefix.
pub fn echo_plugin_with(prefix: impl Into<String>, cleanups: Option<Arc<AtomicUsize>>) -> Plugin {
    let prefix = prefix.into();
    Plugin::new(move |ctx| {
        if let Some(counter) = cleanups.clone() {
            ctx.on_stop(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }
        let service: EchoService = Arc::new(EchoImpl::with_prefix(prefix.clone()));
        ctx.provide::<EchoService>(service)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_policy_denies_by_default_and_scopes_to_caller_and_capability() {
        let policy = MemoryPolicy::new();
        assert_eq!(
            policy.check("alice", ECHO_CAPABILITY),
            Err(HostError::PermissionDenied {
                caller: "alice".into(),
                capability: ECHO_CAPABILITY.into(),
            })
        );
        policy.grant("alice", ECHO_CAPABILITY).unwrap();
        assert!(policy.check("alice", ECHO_CAPABILITY).is_ok());
        assert!(matches!(
            policy.check("bob", ECHO_CAPABILITY),
            Err(HostError::PermissionDenied { .. })
        ));
        assert!(matches!(
            policy.check("alice", "sim.other"),
            Err(HostError::PermissionDenied { .. })
        ));
        assert_eq!(
            policy.grants(),
            vec![("alice".to_string(), ECHO_CAPABILITY.to_string())]
        );
        policy.revoke("alice", ECHO_CAPABILITY).unwrap();
        assert!(matches!(
            policy.check("alice", ECHO_CAPABILITY),
            Err(HostError::PermissionDenied { .. })
        ));
        // Revoking an absent grant is harmless.
        policy.revoke("alice", ECHO_CAPABILITY).unwrap();
    }

    #[test]
    fn memory_resources_read_ranges_and_reject_bad_handles() {
        let resources = MemoryResources::new();
        resources.insert("clip", b"0123456789".to_vec());
        let handle = resources.open("clip").unwrap();
        assert_eq!(resources.read_at(handle, 0, 4).unwrap(), b"0123");
        assert_eq!(resources.read_at(handle, 5, 5).unwrap(), b"56789");
        assert_eq!(resources.read_at(handle, 10, 0).unwrap(), b"");
        assert_eq!(
            resources.read_at(handle, 8, 5),
            Err(HostError::RangeOutOfBounds {
                offset: 8,
                len: 5,
                size: 10,
            })
        );
        assert_eq!(
            resources.read_at(handle, u64::MAX, 2),
            Err(HostError::RangeOutOfBounds {
                offset: u64::MAX,
                len: 2,
                size: 10,
            })
        );
        assert_eq!(
            resources.read_at(handle, 11, 0),
            Err(HostError::RangeOutOfBounds {
                offset: 11,
                len: 0,
                size: 10,
            })
        );
        assert!(resources.close(handle));
        assert_eq!(
            resources.read_at(handle, 0, 1),
            Err(HostError::StaleResourceHandle)
        );
        assert!(!resources.close(handle));
        assert!(matches!(
            resources.open("missing"),
            Err(HostError::UnknownResource(name)) if name == "missing"
        ));
        assert_eq!(
            resources.counters(),
            ResourceCounters {
                opens: 2,
                reads: 7,
                closes: 2,
            }
        );
    }

    #[test]
    fn memory_resources_handles_are_snapshots_and_generation_checked() {
        let resources = MemoryResources::new();
        resources.insert("clip", b"abcdef".to_vec());
        let first = resources.open("clip").unwrap();
        resources.insert("clip", b"XYZ".to_vec());
        let second = resources.open("clip").unwrap();
        assert_ne!(first, second);
        assert_eq!(resources.read_at(first, 0, 6).unwrap(), b"abcdef");
        assert_eq!(resources.read_at(second, 0, 3).unwrap(), b"XYZ");
        let forged = ResourceHandle {
            id: first.id,
            generation: first.generation.wrapping_add(1),
        };
        assert_eq!(
            resources.read_at(forged, 0, 1),
            Err(HostError::StaleResourceHandle)
        );
        assert!(!resources.close(forged));
        assert!(resources.close(first));
        assert_eq!(resources.open_handle_count(), 1);
    }

    #[test]
    fn recording_events_preserves_order_and_counts_closed() {
        let events = RecordingEvents::new();
        assert!(events.is_empty());
        events.emit(HostEvent::Installed {
            id: "echo".into(),
            generation: 1,
            at_unix_secs: 10,
        });
        events.emit(HostEvent::Closed { at_unix_secs: 11 });
        events.emit(HostEvent::Closed { at_unix_secs: 12 });
        assert_eq!(events.len(), 3);
        assert_eq!(events.closed_count(), 2);
        assert!(matches!(
            events.events()[0],
            HostEvent::Installed { ref id, .. } if id == "echo"
        ));
        events.clear();
        assert!(events.is_empty());
    }

    #[test]
    fn echo_impl_uses_prefix() {
        assert_eq!(EchoImpl::new().echo("hi"), "echo:hi");
        assert_eq!(EchoImpl::with_prefix("> ").echo("hi"), "> hi");
    }
}
