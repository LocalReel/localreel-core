//! Generic host states and events.

/// Lifecycle state of one installed instance.
///
/// This is the runtime's public mirror of [`kernway::State`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceState {
    /// Waiting for required services; holds the missing type names.
    Pending(Vec<String>),

    /// All required services were satisfied and activation committed.
    Active,

    /// Activation failed; the instance stays registered for diagnostics.
    Failed(String),
}

/// Observation emitted by the host.
///
/// Events are stamped with the injected [`crate::Clock`] and are emitted in a
/// deterministic order for each host operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// A new instance was installed; always emitted before its first
    /// [`HostEvent::StateChanged`].
    Installed {
        /// Instance identifier.
        id: String,
        /// Generation assigned to this instance by the host.
        generation: u64,
        /// Injected clock time in seconds since the Unix epoch.
        at_unix_secs: i64,
    },

    /// An instance state changed, including the initial state reported right
    /// after installation and changes caused by dependency activation/removal.
    StateChanged {
        /// Instance identifier.
        id: String,
        /// New state of the instance.
        state: InstanceState,
        /// Injected clock time in seconds since the Unix epoch.
        at_unix_secs: i64,
    },

    /// An instance was removed.
    Removed {
        /// Instance identifier.
        id: String,
        /// Injected clock time in seconds since the Unix epoch.
        at_unix_secs: i64,
    },

    /// A capability grant was accepted by the injected policy.
    CapabilityGranted {
        /// Caller that received the capability.
        caller: String,
        /// Capability that was granted.
        capability: String,
        /// Injected clock time in seconds since the Unix epoch.
        at_unix_secs: i64,
    },

    /// A capability revocation was accepted by the injected policy.
    CapabilityRevoked {
        /// Caller that lost the capability.
        caller: String,
        /// Capability that was revoked.
        capability: String,
        /// Injected clock time in seconds since the Unix epoch.
        at_unix_secs: i64,
    },

    /// The host was shut down; emitted exactly once.
    Closed {
        /// Injected clock time in seconds since the Unix epoch.
        at_unix_secs: i64,
    },
}

/// Sink that receives host events.
///
/// Implementations must be thread-safe; the runtime invokes `emit`
/// synchronously on the caller's thread.
pub trait EventSink: Send + Sync {
    /// Emit one host event.
    fn emit(&self, event: HostEvent);
}
