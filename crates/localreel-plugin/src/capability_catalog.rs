//! Adapter from the legacy `PluginHost` to the capability catalog (T07/07b).
//!
//! The legacy sidecar host ([`PluginHost`]) stays the lifecycle owner: it
//! spawns, health-checks, retries, drains and kills sidecar processes. This
//! module translates the events it already publishes through [`ProviderSink`]
//! into catalog registrations:
//!
//! | `PluginHost` event / `ProviderSink` call | Catalog call |
//! |---|---|
//! | `register(kind, storage)` when a generation becomes ready | `register_bound` (first generation) or `replace_bound` (next generation) |
//! | `unregister(kind)` when a generation stops, crashes or is removed | `remove` (leaves a tombstone for diagnostics) |
//! | `state_changed(Running)` | `enable` |
//! | `state_changed(Disabled \| Stopped)` | `disable` |
//! | `state_changed(Failed \| Unhealthy)` | `report_failure` with the descriptor error (or the state text when it is empty) |
//! | `state_changed(Starting)` | none (the next generation arrives through `register`) |
//! | `roots(kind)` | delegated to the optional roots provider closure |
//!
//! It does **not** start, stop, restart, retry, supervise or spawn anything,
//! and it does not touch the old [`localreel_kernel::storage::Storage`] routing:
//! the old `StorageRegistry`, `PluginStorage`, sidecar protocol and packages
//! keep working unchanged. A host that adopts this adapter registers the
//! sidecar storage provider here as well; it must route each request through
//! only one of the old registry or the catalog (no double dispatch). T07/07b
//! does not wire the adapter into the server or API.
//!
//! # Declarations
//!
//! The default declaration for a plugin kind is built by
//! [`default_storage_declaration`]: provider id = plugin kind (the old plugin
//! id, stable across restarts), provider version = the manifest version,
//! source = `ProviderSource::Sidecar { plugin_id: kind }`, offers
//! `storage.provider` version `1.0.0` with no required dependencies, default
//! T15 roles (`server`, `desktop`), no platform/architecture restriction and
//! **no package identity** (`package: None`) — old package manifests carry no
//! T15 package identity. A future host wiring T15 components can supply one
//! with [`CatalogProviderSink::with_declaration`].
//!
//! The catalog generation is assigned by the catalog (and increases on every
//! replacement); the old provider id never encodes it. The sidecar's own
//! plugin generation is not copied into the declaration; it visibly maps to a
//! catalog `replace_bound`/`register_bound` while the provider id stays put.
//!
//! # Errors
//!
//! `ProviderSink` methods cannot return errors, so failures (missing host or
//! manifest, invalid declaration, a panicking factory/roots closure, catalog
//! rejections) are recorded in [`CatalogProviderSink::errors`] and never
//! panic. A failed registration or replacement leaves any previous handle and
//! provider intact; other providers are not affected. `state_changed` and
//! `unregister` for a kind without a handle are ignored.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, Weak};

use localreel_capabilities::{
    CapabilityCatalog, ProviderBinding, ProviderDeclaration, ProviderHandle, ProviderSource,
};
use localreel_kernel::storage::Storage;

use crate::host::{PluginDescriptor, PluginHost, PluginState};
use crate::manifest::Manifest;
use crate::supervisor::ProviderSink;

/// Capability name every sidecar storage provider offers (`storage.provider`).
///
/// Mirrors `localreel_media::capability::STORAGE_CAPABILITY`; the plugin crate
/// cannot depend on the media crate in normal dependencies (the media crate is
/// only a test dependency), so the value is restated here.
pub const STORAGE_CAPABILITY: &str = "storage.provider";

/// Version of the `storage.provider` capability offered by sidecar providers.
///
/// Mirrors `localreel_media::capability::STORAGE_CAPABILITY_VERSION`.
pub const STORAGE_CAPABILITY_VERSION: &str = "1.0.0";

/// Default T15 roles for a sidecar storage provider. Old plugin manifests
/// carry no role metadata; the default covers both native LocalReel hosts.
pub const DEFAULT_STORAGE_ROLES: &[&str] = &["server", "desktop"];

/// Factory that wraps the sidecar's legacy [`Storage`] provider in a catalog
/// [`ProviderBinding`].
///
/// For `storage.provider@1.0.0` this is
/// `localreel_media::capability::storage_binding` (supplied by the host/test as
/// a dev-dependency; the plugin crate itself is protocol-agnostic about the
/// binding's operations).
pub type StorageBindingFactory =
    Arc<dyn Fn(Arc<dyn Storage>) -> Arc<dyn ProviderBinding> + Send + Sync>;

/// Source-roots provider: returns the roots a plugin kind owns when the
/// supervisor spawns a generation.
pub type SourceRootsProvider = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;

/// Declaration override: builds the catalog declaration for a plugin kind from
/// its manifest and optional descriptor.
pub type DeclarationFactory =
    Arc<dyn Fn(&str, &Manifest, Option<&PluginDescriptor>) -> ProviderDeclaration + Send + Sync>;

/// The default catalog declaration for a sidecar storage plugin.
///
/// Provider id is the plugin kind, provider version is the manifest version,
/// source is `Sidecar { plugin_id: kind }`, it provides
/// `storage.provider@1.0.0` and requires nothing. `package` is deliberately
/// `None`: old packages carry no T15 package identity.
pub fn default_storage_declaration(kind: &str, manifest: &Manifest) -> ProviderDeclaration {
    ProviderDeclaration::new(kind, manifest.version.clone())
        .with_source(ProviderSource::Sidecar {
            plugin_id: kind.to_string(),
        })
        .with_roles(DEFAULT_STORAGE_ROLES.iter().copied())
        .provide(STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION)
}

/// A [`ProviderSink`] that mirrors legacy `PluginHost` storage provider events
/// into a [`CapabilityCatalog`].
///
/// Construct it with the catalog, a [`Weak`] reference to the host it adapts,
/// and a binding factory (for sidecar storage: `storage_binding`). The sink
/// keeps a handle map keyed by plugin kind and an error log; both are
/// protected by poison-safe mutexes. No catalog lock is held while the
/// binding factory, declaration override or roots provider run, and no binding
/// is invoked by this type at all — the catalog owns invocation.
///
/// All methods are safe to call from the supervisor thread and from host
/// control paths; concurrent calls are serialized by the handle map and the
/// catalog's own locks. `CatalogProviderSink` is `Send + Sync` and is consumed
/// as `Arc<dyn ProviderSink>` by `PluginHost::start`.
pub struct CatalogProviderSink {
    catalog: CapabilityCatalog,
    host: Weak<PluginHost>,
    binding_factory: StorageBindingFactory,
    roots_provider: Option<SourceRootsProvider>,
    declaration_factory: Option<DeclarationFactory>,
    handles: Mutex<BTreeMap<String, ProviderHandle>>,
    errors: Mutex<Vec<String>>,
}

impl CatalogProviderSink {
    /// Build the adapter.
    ///
    /// * `catalog` is the directory to register sidecar providers in.
    /// * `host` must be the [`PluginHost`] that drives this sink; `register`
    ///   reads `manifest(kind)` and `descriptor(kind)` from it through a weak
    ///   reference, so the sink never extends the host's lifetime.
    /// * `binding_factory` turns the sidecar's `Arc<dyn Storage>` into the
    ///   catalog binding that implements the `storage.provider` operations.
    pub fn new(
        catalog: CapabilityCatalog,
        host: Weak<PluginHost>,
        binding_factory: StorageBindingFactory,
    ) -> Self {
        Self {
            catalog,
            host,
            binding_factory,
            roots_provider: None,
            declaration_factory: None,
            handles: Mutex::new(BTreeMap::new()),
            errors: Mutex::new(Vec::new()),
        }
    }

    /// Delegate `ProviderSink::roots` to `roots`, keeping the legacy
    /// per-plugin source roots contract. Without it, `roots` returns an empty
    /// list.
    pub fn with_roots(mut self, roots: SourceRootsProvider) -> Self {
        self.roots_provider = Some(roots);
        self
    }

    /// Replace the default declaration with one built by `declaration`.
    ///
    /// The override receives the plugin kind, the manifest and the current
    /// descriptor (the host may report `Starting` when a fresh generation is
    /// first registered). It is expected to keep `provider_id` stable across
    /// generations (the default is the plugin kind) and to offer
    /// `storage.provider@1.0.0`. If it panics or produces an invalid
    /// declaration, the error is recorded and the previous provider (if any)
    /// stays untouched.
    pub fn with_declaration(mut self, declaration: DeclarationFactory) -> Self {
        self.declaration_factory = Some(declaration);
        self
    }

    /// The current catalog handle for `kind`, if it is registered through this
    /// sink.
    pub fn handle(&self, kind: &str) -> Option<ProviderHandle> {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(kind)
            .cloned()
    }

    /// All handles currently held by this sink, sorted by provider id.
    pub fn handles(&self) -> Vec<ProviderHandle> {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Errors recorded by this sink since construction, oldest first.
    ///
    /// Normal lifecycle events record nothing; errors come from missing host
    /// or manifest state, panicking factories/closures, rejected declarations
    /// and catalog rejections (stale/removed handles, duplicate ids, ...).
    pub fn errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record_error(&self, message: impl Into<String>) {
        let message = message.into();
        self.errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(message);
    }
}

impl ProviderSink for CatalogProviderSink {
    fn register(&self, kind: &str, storage: Arc<dyn Storage>) {
        let Some(host) = self.host.upgrade() else {
            self.record_error(format!(
                "cannot register provider {kind:?}: the plugin host is no longer alive"
            ));
            return;
        };
        let Some(manifest) = host.manifest(kind) else {
            self.record_error(format!(
                "cannot register provider {kind:?}: the plugin host has no manifest for it"
            ));
            return;
        };
        let descriptor = host.descriptor(kind);
        drop(host);

        let declaration = match &self.declaration_factory {
            Some(factory) => {
                match catch_unwind(AssertUnwindSafe(|| {
                    factory(kind, &manifest, descriptor.as_ref())
                })) {
                    Ok(declaration) => declaration,
                    Err(_) => {
                        self.record_error(format!(
                            "cannot register provider {kind:?}: the declaration factory panicked"
                        ));
                        return;
                    }
                }
            }
            None => default_storage_declaration(kind, &manifest),
        };
        let binding = match catch_unwind(AssertUnwindSafe(|| {
            (self.binding_factory)(Arc::clone(&storage))
        })) {
            Ok(binding) => binding,
            Err(_) => {
                self.record_error(format!(
                    "cannot register provider {kind:?}: the binding factory panicked"
                ));
                return;
            }
        };

        let existing = self.handle(kind);
        let had_handle = existing.is_some();
        let result = match existing {
            Some(handle) => self.catalog.replace_bound(&handle, declaration, binding),
            None => self.catalog.register_bound(declaration, binding),
        };
        match result {
            Ok(handle) => {
                self.handles
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(kind.to_string(), handle);
            }
            Err(error) => {
                let action = if had_handle { "replace" } else { "register" };
                self.record_error(format!("cannot {action} provider {kind:?}: {error}"));
            }
        }
    }

    fn unregister(&self, kind: &str) {
        let handle = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(kind);
        let Some(handle) = handle else {
            return;
        };
        if let Err(error) = self.catalog.remove(&handle) {
            self.record_error(format!("cannot remove provider {kind:?}: {error}"));
        }
    }

    fn roots(&self, kind: &str) -> Vec<String> {
        let Some(provider) = &self.roots_provider else {
            return Vec::new();
        };
        match catch_unwind(AssertUnwindSafe(|| provider(kind))) {
            Ok(roots) => roots,
            Err(_) => {
                self.record_error(format!(
                    "the roots provider panicked while resolving provider {kind:?}"
                ));
                Vec::new()
            }
        }
    }

    fn state_changed(&self, descriptor: &PluginDescriptor) {
        let kind = descriptor.id.as_str();
        let Some(handle) = self.handle(kind) else {
            return;
        };
        let result = match descriptor.state {
            PluginState::Starting => return,
            PluginState::Running => self.catalog.enable(&handle),
            PluginState::Disabled | PluginState::Stopped => self.catalog.disable(&handle),
            PluginState::Failed | PluginState::Unhealthy => self
                .catalog
                .report_failure(&handle, failure_reason(descriptor)),
        };
        if let Err(error) = result {
            self.record_error(format!(
                "cannot apply state {:?} to provider {kind:?}: {error}",
                descriptor.state.as_str()
            ));
        }
    }
}

/// Build a valid `report_failure` reason from a descriptor.
///
/// The descriptor's error text is used when present; control characters are
/// replaced with spaces and the text is truncated to 512 bytes (the catalog
/// limit). An empty error falls back to `plugin state is <state>`.
fn failure_reason(descriptor: &PluginDescriptor) -> String {
    let raw = descriptor.error.as_deref().unwrap_or("");
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return format!("plugin state is {}", descriptor.state.as_str());
    }
    let mut truncated = String::new();
    for ch in cleaned.chars() {
        if truncated.len() + ch.len_utf8() > 512 {
            break;
        }
        truncated.push(ch);
    }
    let truncated = truncated.trim();
    if truncated.is_empty() {
        format!("plugin state is {}", descriptor.state.as_str())
    } else {
        truncated.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(state: PluginState, error: Option<&str>) -> PluginDescriptor {
        PluginDescriptor {
            id: "demo".into(),
            name: "Demo".into(),
            version: "0.1.0".into(),
            permissions: Vec::new(),
            network: false,
            running: false,
            state,
            enabled: true,
            error: error.map(str::to_string),
            restarts: 0,
            generation: 1,
            started_at: None,
            package: "demo.lrplug".into(),
            transport: "http".into(),
            sandbox: "none".into(),
        }
    }

    #[test]
    fn failure_reasons_prefer_the_host_error_and_fall_back_to_the_state() {
        assert_eq!(
            failure_reason(&descriptor(PluginState::Failed, Some("start failed"))),
            "start failed"
        );
        assert_eq!(
            failure_reason(&descriptor(PluginState::Unhealthy, Some("  "))),
            "plugin state is unhealthy"
        );
        assert_eq!(
            failure_reason(&descriptor(PluginState::Failed, None)),
            "plugin state is failed"
        );
        assert_eq!(
            failure_reason(&descriptor(PluginState::Failed, Some("a\nb\tc"))),
            "a b c"
        );
    }

    #[test]
    fn failure_reasons_are_bounded_to_the_catalog_limit() {
        let long = "x".repeat(600);
        let reason = failure_reason(&descriptor(PluginState::Failed, Some(&long)));
        assert_eq!(reason.len(), 512);
        let multibyte = "界".repeat(300);
        let reason = failure_reason(&descriptor(PluginState::Failed, Some(&multibyte)));
        assert!(reason.len() <= 512);
        assert!(reason.chars().all(|ch| ch == '界'));
    }

    #[test]
    fn the_default_declaration_offers_storage_provider_without_package_identity() {
        let manifest = Manifest::parse(
            br#"{
                "id": "demo",
                "name": "Demo",
                "version": "0.2.0",
                "api_version": "localreel.plugin/v1",
                "kind": "storage",
                "entry": { "program": "bin/plugin" }
            }"#,
        )
        .unwrap();
        let declaration = default_storage_declaration("demo", &manifest);
        assert_eq!(declaration.provider_id, "demo");
        assert_eq!(declaration.version, "0.2.0");
        assert_eq!(declaration.package, None);
        assert_eq!(
            declaration.source,
            ProviderSource::Sidecar {
                plugin_id: "demo".into()
            }
        );
        assert_eq!(
            declaration.offered_version(STORAGE_CAPABILITY),
            Some(STORAGE_CAPABILITY_VERSION)
        );
        assert!(declaration.requires.is_empty());
        let roles: Vec<&str> = declaration.roles.iter().map(String::as_str).collect();
        assert_eq!(roles, DEFAULT_STORAGE_ROLES);
    }
}
