//! Sidecar plugins for LocalReel.
//!
//! A plugin package is a zip with a `manifest.json` at its root. The manifest is
//! validated before extraction or execution; the host then starts the entry
//! program as a child process and talks to it over loopback HTTP. Storage
//! plugins implement the [`localreel_kernel::storage::Storage`] contract through
//! [`PluginStorage`].
//!
//! [`PluginHost`] owns the configured set and supervises it: failures become
//! reported states, crashes are retried with backoff, stops drain in-flight
//! requests before the process is killed, and the child's process tree dies with
//! the host.

pub mod audit;
pub mod blob;
pub mod broker;
pub mod broker_client;
pub mod capability;
pub mod capability_catalog;
pub mod catalog;
pub mod fs_broker;
mod gate;
pub mod grants;
pub mod host;
pub mod host_ledger;
pub mod http;
pub mod limits;
pub mod manifest;
pub mod package;
mod platform;
pub mod runtime;
pub mod schedule;
pub mod secrets;
pub mod server;
pub mod stdio;
pub mod storage;
mod supervisor;
pub mod verification;

pub use audit::{AuditEntry, AuditEvent, AuditLog};
pub use blob::{BlobMeta, BlobStore};
pub use broker::{BrokerError, BrokerRequest, BrokerResponse};
pub use broker_client::{BrokerClient, BrokerReply};
pub use capability::{
    scope_digest, CapabilityDescriptor, CapabilityRequest, NetFetchScope, RequestedCapability,
    CAPABILITIES,
};
pub use capability_catalog::{
    default_storage_declaration, CatalogProviderSink, DeclarationFactory, SourceRootsProvider,
    StorageBindingFactory, STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION,
};
pub use catalog::{CatalogDraft, CatalogDraftStore};
pub use fs_broker::{FsEntry, FsRequest};
pub use gate::Gate;
pub use grants::{CapabilityGrant, GrantStore, PluginGrants};
pub use host::{
    CapabilityReport, FeatureAvailability, HostFeature, PluginDescriptor, PluginFailure,
    PluginHost, PluginSpec, PluginState, ProxyResponse, UnavailableFeature,
};
pub use host_ledger::{
    AccessDecision, ActiveProvider, GrantChange, GrantEntry, GrantLedgerSnapshot, HostGrantLedger,
    ImportedFrom, LegacyImportReport, LegacyRejection, GRANT_LEDGER_SCHEMA, GRANT_META_SCHEMA,
};
pub use limits::PluginLimits;
pub use manifest::{
    safe_artifact_segment, Manifest, PluginError, PluginKind, API_VERSION, PERMISSION_NETWORK,
    PERMISSION_STORAGE_READ,
};
pub use package::{digest, extract, inspect, sign_package, verify_signature};
pub use runtime::{PluginRuntime, PluginSandbox};
pub use schedule::{PluginSchedule, ScheduleStore};
pub use secrets::{SecretHandle, SecretStore};
pub use storage::PluginStorage;
pub use supervisor::ProviderSink;
pub use verification::{PackageVerification, VerificationAnchor, VerificationStore};
