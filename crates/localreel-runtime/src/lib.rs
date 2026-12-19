//! Minimal embeddable LocalReel host runtime built on Kernway.
//!
//! This crate is the T14 minimal library. It keeps only generic host
//! mechanisms: instance registration and removal (delegated to
//! [`kernway::Runtime`]), injected clock and authorization policy, a resource
//! access seam, generic host events, instance-generation guards, idempotent
//! shutdown and a small snapshot/restore interface.
//!
//! It deliberately does **not** include SQLite, migrations, persistent jobs,
//! FFmpeg or other tool processes, product configuration or default paths,
//! HTTP servers, UI, `.lrplug` package handling or sidecar process management.
//! Those remain in the legacy crates (`localreel-kernel`, `localreel-plugin`,
//! `localreel-api`, `localreel-server`, `localreel-media`) and are not
//! dependencies of this crate. [`CoreHost::new`] does not read the environment,
//! configuration, files or the network.
//!
//! # Security boundary
//!
//! Kernway currently runs trusted, statically linked plugins in-process. It has
//! no permission hooks inside service resolution: a plugin that calls
//! `ctx.service::<T>()` in its own activation function bypasses the host's
//! [`AuthorizationPolicy`]. [`CoreHost::call`] and the resource methods check
//! the injected policy before resolving a service or touching a resource, so
//! capability enforcement applies to *host-mediated* calls. Per-call framework
//! authorization, scopes, resource leases and provider-to-instance ownership
//! are outside the embedded runtime's plugin-to-plugin interface.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use localreel_runtime::{CoreHost, HostEnvironment, SystemClock};
//! # use localreel_runtime::{AuthorizationPolicy, EventSink, HostEvent, HostError, ResourceHandle, ResourceProvider};
//! # struct Policy;
//! # impl AuthorizationPolicy for Policy {
//! #     fn check(&self, _c: &str, _k: &str) -> Result<(), HostError> { Ok(()) }
//! #     fn grant(&self, _c: &str, _k: &str) -> Result<(), HostError> { Ok(()) }
//! #     fn revoke(&self, _c: &str, _k: &str) -> Result<(), HostError> { Ok(()) }
//! # }
//! # struct Events;
//! # impl EventSink for Events { fn emit(&self, _e: HostEvent) {} }
//! # struct Resources;
//! # impl ResourceProvider for Resources {
//! #     fn open(&self, _n: &str) -> Result<ResourceHandle, HostError> { Err(HostError::UnknownResource(_n.into())) }
//! #     fn read_at(&self, _h: ResourceHandle, _o: u64, _l: u64) -> Result<Vec<u8>, HostError> { Err(HostError::StaleResourceHandle) }
//! #     fn close(&self, _h: ResourceHandle) -> bool { false }
//! # }
//! let mut host = CoreHost::new(HostEnvironment::new(
//!     Arc::new(SystemClock),
//!     Arc::new(Policy),
//!     Arc::new(Events),
//!     Arc::new(Resources),
//! ));
//! assert!(host.is_empty());
//! host.shutdown();
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod clock;
pub mod events;
pub mod host;
pub mod policy;
pub mod resources;

pub use clock::{Clock, SystemClock};
pub use events::{EventSink, HostEvent, InstanceState};
// Re-exported so host consumers (for example localreel-empty-host) can build
// recipes without depending on Kernway directly.
pub use host::{
    CoreHost, HostEnvironment, HostError, HostSnapshot, InstanceHandle, InstanceInfo,
    RestoreReport, SnapshotInstance,
};
pub use kernway::{Plugin, State};
pub use policy::AuthorizationPolicy;
pub use resources::{
    CancelToken, OpenedResource, ReadChunk, ResourceAccess, ResourceHandle, ResourceInfo,
    ResourceProvider, ResourceSize,
};
