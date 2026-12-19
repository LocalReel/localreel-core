//! End-to-end tests for the legacy `PluginHost` -> capability catalog adapter.
//!
//! A real `plugin-demo` sidecar binary is packed into an old-format `.lrplug`
//! package (plugin API v1, `permissions`, default HTTP transport) and started
//! through the real `PluginHost` supervisor. The sink under test is
//! `CatalogProviderSink` using `localreel_media::capability::storage_binding`;
//! a built-in `LocalStorage` is registered in the same catalog as the reference
//! second provider.
//!
//! These tests cover the adapter side of J02/J04/J06 and C08/C10: provider
//! registration, both providers serving reads, switching, restart/upgrade
//! generations and stale handles, revocation, disable/remove/failure isolation
//! of the local storage, and the failure/overwrite paths of the adapter.
//! Full dual-transport/STRM coverage remains T06's accepted evidence; no
//! locked package is read, repacked or modified here.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use localreel_capabilities::{
    AuthorizationDecision, Availability, CallRequest, CapabilityCatalog, CatalogError, Grant,
    ProviderDeclaration, ProviderHandle, ProviderLifecycle, ProviderSource, ResolveRequest,
    Selection, Viewer,
};
use localreel_kernel::db::Database;
use localreel_kernel::error::KernelError;
use localreel_kernel::migrations;
use localreel_kernel::storage::{LocalStorage, MediaUri, Storage};
use localreel_media::capability::{
    register_builtin_storage, storage_binding, CatalogStorage, MAX_OPEN_RANGE_BYTES,
    STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION, STORAGE_OPERATION_STAT,
};
use localreel_plugin::audit;
use localreel_plugin::capability_catalog::{
    default_storage_declaration, CatalogProviderSink, DeclarationFactory, SourceRootsProvider,
    StorageBindingFactory, DEFAULT_STORAGE_ROLES, STORAGE_CAPABILITY as PLUGIN_STORAGE_CAPABILITY,
    STORAGE_CAPABILITY_VERSION as PLUGIN_STORAGE_CAPABILITY_VERSION,
};
use localreel_plugin::{
    inspect, PluginDescriptor, PluginHost, PluginSpec, PluginState, ProviderSink,
};
use serde_json::json;
use tempfile::TempDir;

const DEMO: &str = env!("CARGO_BIN_EXE_plugin-demo");
const CALLER: &str = "user:alice";
const LOCAL_PROVIDER: &str = "storage.local";
const DEMO_PROVIDER: &str = "demo";
const RANGE_START: u64 = 2;
const RANGE_LEN: u64 = 3;
const RANGE_BYTES: &[u8] = b"234";

// ---------------------------------------------------------------------------
// Package fixture (copied from tests/supervisor.rs; old-format package)
// ---------------------------------------------------------------------------

fn build_package(path: &Path) {
    build_package_version(path, "0.1.0");
}

fn build_package_version(path: &Path, version: &str) {
    write_package(path, version, &std::fs::read(DEMO).unwrap());
}

fn write_package(path: &Path, version: &str, binary: &[u8]) {
    let program = format!("bin/plugin-demo{}", std::env::consts::EXE_SUFFIX);
    let manifest = json!({
        "id": "demo",
        "name": "Reference storage plugin",
        "version": version,
        "api_version": localreel_plugin::API_VERSION,
        "kind": "storage",
        "entry": { "program": program, "args": [] },
        "permissions": ["network"]
    });
    let file = File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    writer
        .start_file("manifest.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    writer
        .write_all(serde_json::to_vec(&manifest).unwrap().as_slice())
        .unwrap();
    writer
        .start_file(program, zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(binary).unwrap();
    writer.finish().unwrap();
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn host_for_db(dir: &TempDir) -> Arc<PluginHost> {
    let db = Database::open(dir.path().join("plugins.db").to_str().unwrap(), 1).unwrap();
    migrations::apply(&db, "plugin", audit::migrations()).unwrap();
    Arc::new(PluginHost::with_options(
        db,
        dir.path().join("installed"),
        Duration::from_secs(2),
    ))
}

fn grant_provider(catalog: &CapabilityCatalog, provider_id: &str) {
    catalog
        .grant(Grant::new(CALLER, STORAGE_CAPABILITY).for_provider(provider_id))
        .unwrap();
}

fn read_all(mut reader: Box<dyn Read + Send>) -> Vec<u8> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    bytes
}

fn read_range(storage: &dyn Storage, uri: &MediaUri, start: u64, len: u64) -> Vec<u8> {
    read_all(storage.open_range(uri, start, len).unwrap())
}

fn expect_kernel_error<T>(result: localreel_kernel::error::Result<T>, what: &str) -> KernelError {
    match result {
        Ok(_) => panic!("{what} should have failed"),
        Err(error) => error,
    }
}

fn uri_string(path: &Path) -> String {
    MediaUri::Local(path.to_path_buf()).to_uri()
}

fn wait_for(
    host: &PluginHost,
    id: &str,
    what: &str,
    timeout: Duration,
    predicate: impl Fn(&PluginDescriptor) -> bool,
) -> PluginDescriptor {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(descriptor) = host.descriptor(id) {
            if predicate(&descriptor) {
                return descriptor;
            }
        }
        if Instant::now() > deadline {
            panic!(
                "timed out waiting for {what}; last state: {:?}",
                host.descriptor(id)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if condition() {
            return;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_handle_change(stack: &Stack, previous_generation: u64) -> ProviderHandle {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(handle) = stack.sink.handle(DEMO_PROVIDER) {
            if handle.generation != previous_generation {
                return handle;
            }
        }
        if Instant::now() > deadline {
            panic!(
                "timed out waiting for the catalog provider generation to move past {previous_generation}; current handle {:?}, descriptor {:?}",
                stack.sink.handle(DEMO_PROVIDER),
                stack.host.descriptor(DEMO_PROVIDER)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Fixture: real PluginHost + CatalogProviderSink + builtin LocalStorage
// ---------------------------------------------------------------------------

struct Stack {
    dir: TempDir,
    host: Arc<PluginHost>,
    catalog: CapabilityCatalog,
    sink: Arc<CatalogProviderSink>,
    library: PathBuf,
    local_handle: ProviderHandle,
}

fn stack() -> Stack {
    stack_with(|sink| sink)
}

fn stack_with(sink_setup: impl FnOnce(CatalogProviderSink) -> CatalogProviderSink) -> Stack {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("demo.lrplug");
    build_package(&package);

    // The demo provider canonicalises its root during startup.
    let library = dir.path().join("library");
    std::fs::create_dir_all(library.join("sub")).unwrap();
    std::fs::write(library.join("a.mp4"), b"0123456789").unwrap();
    std::fs::write(library.join("sub").join("b.mkv"), b"abcde").unwrap();

    let host = host_for_db(&dir);
    let catalog = CapabilityCatalog::new();
    grant_provider(&catalog, LOCAL_PROVIDER);
    grant_provider(&catalog, DEMO_PROVIDER);
    let local = Arc::new(LocalStorage::new([library.clone()]).unwrap());
    let local_handle = register_builtin_storage(&catalog, LOCAL_PROVIDER, "1.0.0", local)
        .expect("the builtin local provider registers");
    let binding_factory: StorageBindingFactory = Arc::new(storage_binding);
    let sink: Arc<CatalogProviderSink> = Arc::new(sink_setup(CatalogProviderSink::new(
        catalog.clone(),
        Arc::downgrade(&host),
        binding_factory,
    )));

    let manifest = inspect(&package).unwrap();
    let failures = host.start(
        vec![PluginSpec::new(
            package,
            manifest,
            json!({ "root": library.clone() }),
            true,
        )],
        sink.clone(),
    );
    assert!(
        failures.is_empty(),
        "the demo plugin must start through the catalog sink: {failures:?}"
    );
    wait_for(
        &host,
        DEMO_PROVIDER,
        "the first running generation",
        Duration::from_secs(15),
        |descriptor| descriptor.state == PluginState::Running,
    );
    Stack {
        dir,
        host,
        catalog,
        sink,
        library,
        local_handle,
    }
}

impl Stack {
    fn a(&self) -> MediaUri {
        MediaUri::Local(self.library.join("a.mp4"))
    }

    fn root(&self) -> MediaUri {
        MediaUri::Local(self.library.clone())
    }

    fn sidecar(&self) -> CatalogStorage {
        CatalogStorage::new(
            self.catalog.clone(),
            CALLER,
            DEMO_PROVIDER,
            Selection::for_provider(DEMO_PROVIDER),
        )
    }

    fn local_storage(&self) -> CatalogStorage {
        CatalogStorage::new(
            self.catalog.clone(),
            CALLER,
            "local",
            Selection::for_provider(LOCAL_PROVIDER),
        )
    }

    fn storage_with(&self, kind: &'static str, selection: Selection) -> CatalogStorage {
        CatalogStorage::new(self.catalog.clone(), CALLER, kind, selection)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn sidecar_and_builtin_storage_are_callable_through_the_catalog() {
    let stack = stack();
    let a = stack.a();
    let root = stack.root();
    let sidecar = stack.sidecar();
    let local = stack.local_storage();

    // The package fixture is the old manifest shape, built from plugin-demo at
    // test time: no T15 package metadata, no repacking of any locked package.
    let package = stack.dir.path().join("demo.lrplug");
    let manifest = inspect(&package).unwrap();
    assert_eq!(manifest.api_version, "localreel.plugin/v1");
    assert_eq!(manifest.id, DEMO_PROVIDER);
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.entry.transport, "http");
    assert!(manifest.permissions.iter().any(|value| value == "network"));

    // The plugin adapter and the media binding agree on the protocol constants.
    assert_eq!(PLUGIN_STORAGE_CAPABILITY, STORAGE_CAPABILITY);
    assert_eq!(
        PLUGIN_STORAGE_CAPABILITY_VERSION,
        STORAGE_CAPABILITY_VERSION
    );

    // The sidecar provider appears in the catalog with the default declaration.
    let sidecar_handle = stack
        .sink
        .handle(DEMO_PROVIDER)
        .expect("the running sidecar must be registered");
    assert_eq!(sidecar_handle.provider_id, DEMO_PROVIDER);
    assert_eq!(stack.sink.handles(), vec![sidecar_handle.clone()]);
    assert_eq!(stack.sink.handle(LOCAL_PROVIDER), None);
    assert_eq!(stack.local_handle.provider_id, LOCAL_PROVIDER);
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, sidecar_handle);
    assert_eq!(status.declaration.provider_id, DEMO_PROVIDER);
    assert_eq!(status.declaration.version, "0.1.0");
    assert_eq!(
        status.declaration.source,
        ProviderSource::Sidecar {
            plugin_id: DEMO_PROVIDER.into()
        }
    );
    assert_eq!(status.declaration.package, None);
    assert_eq!(
        status.declaration.offered_version(STORAGE_CAPABILITY),
        Some(STORAGE_CAPABILITY_VERSION)
    );
    assert!(status.declaration.requires.is_empty());
    let roles: Vec<&str> = status
        .declaration
        .roles
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(roles, DEFAULT_STORAGE_ROLES);
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert!(status.has_binding);
    assert_eq!(
        status.declaration,
        default_storage_declaration(DEMO_PROVIDER, &manifest)
    );

    // Both providers are discovered and callable for alice.
    let described = stack
        .catalog
        .describe_capability(STORAGE_CAPABILITY, Some(&Viewer::new(CALLER)))
        .unwrap();
    let ids: Vec<&str> = described
        .providers
        .iter()
        .map(|candidate| candidate.provider_id.as_str())
        .collect();
    assert_eq!(ids, vec![DEMO_PROVIDER, LOCAL_PROVIDER]);
    assert!(described
        .providers
        .iter()
        .all(|candidate| candidate.callable));
    assert_eq!(
        described.providers[0].offered_version,
        STORAGE_CAPABILITY_VERSION
    );

    // stat/list/open_range/walk through the catalog reach the sidecar and read
    // the same bytes as the builtin local provider.
    let sidecar_stat = sidecar.stat(&a).unwrap();
    let local_stat = local.stat(&a).unwrap();
    assert_eq!(sidecar_stat.size, 10);
    assert_eq!(local_stat.size, 10);
    assert!(!sidecar_stat.is_dir);
    assert!(!local_stat.is_dir);
    assert!(local_stat.modified.is_some());

    let names = |entries: &[localreel_kernel::storage::StorageEntry]| {
        let mut names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
        names.sort();
        names
    };
    assert_eq!(names(&sidecar.list(&root).unwrap()), vec!["a.mp4", "sub"]);
    assert_eq!(names(&local.list(&root).unwrap()), vec!["a.mp4", "sub"]);

    for (start, len) in [(0u64, 4u64), (2, 3), (8, 100), (10, 5)] {
        assert_eq!(
            read_range(&sidecar, &a, start, len),
            read_range(&local, &a, start, len),
            "range {start}+{len} must be identical through both providers"
        );
    }
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);

    let walk = |storage: &dyn Storage| {
        let mut files: Vec<String> = storage
            .walk(&root)
            .unwrap()
            .map(|item| item.expect("walk must not yield an error"))
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.name)
            .collect();
        files.sort();
        files
    };
    assert_eq!(walk(&sidecar), vec!["a.mp4", "b.mkv"]);
    assert_eq!(walk(&local), vec!["a.mp4", "b.mkv"]);

    // The protocol cap applies through the catalog too: an over-limit range is
    // rejected as invalid input without reaching the plugin.
    let error = expect_kernel_error(
        sidecar.open_range(&a, 0, MAX_OPEN_RANGE_BYTES + 1),
        "over-limit range",
    );
    assert!(matches!(error, KernelError::InvalidInput(_)), "{error:?}");

    // Explicit provider selection and strict preference lists.
    for (selection, expected_provider) in [
        (Selection::for_provider(DEMO_PROVIDER), DEMO_PROVIDER),
        (Selection::for_provider(LOCAL_PROVIDER), LOCAL_PROVIDER),
        (
            Selection::preferred([DEMO_PROVIDER, LOCAL_PROVIDER]),
            DEMO_PROVIDER,
        ),
        (
            Selection::preferred([LOCAL_PROVIDER, DEMO_PROVIDER]),
            LOCAL_PROVIDER,
        ),
    ] {
        let resolved = stack
            .catalog
            .resolve(
                ResolveRequest::new(CALLER, STORAGE_CAPABILITY).with_selection(selection.clone()),
            )
            .unwrap();
        assert_eq!(resolved.handle.provider_id, expected_provider);
        let storage = stack.storage_with("switch", selection);
        assert_eq!(
            read_range(&storage, &a, RANGE_START, RANGE_LEN),
            RANGE_BYTES
        );
    }

    // An unpinned selection with two eligible providers is ambiguous; it never
    // silently picks one, and pinning continues to work.
    let unpinned = CatalogStorage::new(stack.catalog.clone(), CALLER, "any", Selection::new());
    let error = expect_kernel_error(unpinned.stat(&a), "unpinned stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("equally eligible"), "{error}");
    match stack
        .catalog
        .resolve(ResolveRequest::new(CALLER, STORAGE_CAPABILITY))
    {
        Err(CatalogError::AmbiguousSelection {
            capability,
            candidates,
        }) => {
            assert_eq!(capability, STORAGE_CAPABILITY);
            assert_eq!(
                candidates,
                vec![DEMO_PROVIDER.to_string(), LOCAL_PROVIDER.to_string()]
            );
        }
        other => panic!("expected an ambiguous selection, got {other:?}"),
    }
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);

    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());
    stack.host.shutdown();
}

#[test]
fn restart_and_upgrade_create_new_generations_and_stale_old_handles() {
    let stack = stack();
    let a = stack.a();
    let sidecar = stack.sidecar();
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    let old_handle = stack
        .sink
        .handle(DEMO_PROVIDER)
        .expect("the first generation is registered");
    let old_generation = old_handle.generation;

    // Restart: the supervisor unregisters the old generation and registers a
    // new one; the catalog generation increases and the old handle goes stale.
    stack.host.restart(DEMO_PROVIDER).unwrap();
    let new_handle = wait_for_handle_change(&stack, old_generation);
    assert!(new_handle.generation > old_generation);
    let running = wait_for(
        &stack.host,
        DEMO_PROVIDER,
        "the restarted generation",
        Duration::from_secs(15),
        |descriptor| descriptor.state == PluginState::Running && descriptor.generation >= 2,
    );
    assert!(running.generation >= 2);
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, new_handle);
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);

    let stale = stack
        .catalog
        .call(
            CallRequest::new(CALLER, STORAGE_CAPABILITY, STORAGE_OPERATION_STAT)
                .with_payload(json!({ "uri": uri_string(&stack.library.join("a.mp4")) }))
                .with_handle(old_handle.clone()),
        )
        .unwrap_err();
    match stale {
        CatalogError::StaleHandle {
            provider_id,
            expected_generation,
            actual_generation,
        } => {
            assert_eq!(provider_id, DEMO_PROVIDER);
            assert_eq!(expected_generation, new_handle.generation);
            assert_eq!(actual_generation, old_generation);
        }
        other => panic!("expected StaleHandle, got {other:?}"),
    }
    assert!(matches!(
        stack.catalog.disable(&old_handle),
        Err(CatalogError::StaleHandle { .. })
    ));
    let outcome = stack
        .catalog
        .call(
            CallRequest::new(CALLER, STORAGE_CAPABILITY, STORAGE_OPERATION_STAT)
                .with_payload(json!({ "uri": uri_string(&stack.library.join("a.mp4")) }))
                .with_handle(new_handle.clone()),
        )
        .unwrap();
    assert_eq!(outcome.provider_id, DEMO_PROVIDER);
    assert_eq!(outcome.generation, new_handle.generation);
    assert_eq!(outcome.value["size"].as_u64(), Some(10));
    // The dynamic CatalogStorage selection now serves from the new generation.
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Upgrade: host.replace swaps in a 0.2.0 package. The provider id stays
    // stable; the catalog replaces the declaration/binding in a new generation
    // and both earlier handles are stale.
    let package = stack.dir.path().join("demo-0.2.0.lrplug");
    build_package_version(&package, "0.2.0");
    let manifest = inspect(&package).unwrap();
    stack
        .host
        .replace(PluginSpec::new(
            package,
            manifest,
            json!({ "root": stack.library.clone() }),
            true,
        ))
        .unwrap();
    let upgraded = wait_for(
        &stack.host,
        DEMO_PROVIDER,
        "the 0.2.0 generation",
        Duration::from_secs(15),
        |descriptor| descriptor.version == "0.2.0" && descriptor.state == PluginState::Running,
    );
    assert!(upgraded.generation > running.generation);
    let upgraded_handle = wait_for_handle_change(&stack, new_handle.generation);
    assert!(upgraded_handle.generation > new_handle.generation);
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, upgraded_handle);
    assert_eq!(status.declaration.version, "0.2.0");
    assert_eq!(
        status.declaration.source,
        ProviderSource::Sidecar {
            plugin_id: DEMO_PROVIDER.into()
        }
    );
    for stale_handle in [&old_handle, &new_handle] {
        let stale = stack
            .catalog
            .call(
                CallRequest::new(CALLER, STORAGE_CAPABILITY, STORAGE_OPERATION_STAT)
                    .with_payload(json!({ "uri": uri_string(&stack.library.join("a.mp4")) }))
                    .with_handle(stale_handle.clone()),
            )
            .unwrap_err();
        assert!(
            matches!(stale, CatalogError::StaleHandle { .. }),
            "{stale:?}"
        );
    }
    let outcome = stack
        .catalog
        .call(
            CallRequest::new(CALLER, STORAGE_CAPABILITY, STORAGE_OPERATION_STAT)
                .with_payload(json!({ "uri": uri_string(&stack.library.join("a.mp4")) }))
                .with_handle(upgraded_handle.clone()),
        )
        .unwrap();
    assert_eq!(outcome.generation, upgraded_handle.generation);
    assert_eq!(outcome.value["size"].as_u64(), Some(10));
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );
    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());
    stack.host.shutdown();
}

#[test]
fn revoking_the_sidecar_grant_denies_the_next_call_while_local_stays_readable() {
    let stack = stack();
    let a = stack.a();
    let sidecar = stack.sidecar();
    let local = stack.local_storage();
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Provider-scoped grants: this is what lets one provider be revoked alone.
    assert_eq!(
        stack
            .catalog
            .authorization_status(CALLER, STORAGE_CAPABILITY, Some(DEMO_PROVIDER), None)
            .unwrap(),
        AuthorizationDecision::Granted
    );
    assert_eq!(
        stack
            .catalog
            .authorization_status(CALLER, STORAGE_CAPABILITY, Some(LOCAL_PROVIDER), None)
            .unwrap(),
        AuthorizationDecision::Granted
    );

    assert!(stack
        .catalog
        .revoke_provider(CALLER, STORAGE_CAPABILITY, DEMO_PROVIDER)
        .unwrap());

    // The next call on the sidecar fails with PermissionDenied; the builtin
    // local provider keeps serving the same bytes.
    let error = expect_kernel_error(sidecar.stat(&a), "stat after revoke");
    assert!(
        matches!(error, KernelError::PermissionDenied(_)),
        "{error:?}"
    );
    let error = expect_kernel_error(sidecar.open_range(&a, 0, 4), "open_range after revoke");
    assert!(
        matches!(error, KernelError::PermissionDenied(_)),
        "{error:?}"
    );
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);

    let status = stack
        .catalog
        .provider_status(DEMO_PROVIDER, Some(&Viewer::new(CALLER)))
        .unwrap();
    assert_eq!(
        status.capabilities[0].authorization,
        Some(AuthorizationDecision::Unknown)
    );
    assert!(!status.capabilities[0].callable);
    let local_status = stack
        .catalog
        .provider_status(LOCAL_PROVIDER, Some(&Viewer::new(CALLER)))
        .unwrap();
    assert!(local_status.capabilities.iter().all(|entry| entry.callable));

    // A direct handle call reports Unauthorized as well.
    let handle = stack
        .sink
        .handle(DEMO_PROVIDER)
        .expect("the sidecar provider is registered");
    let denied = stack
        .catalog
        .call(
            CallRequest::new(CALLER, STORAGE_CAPABILITY, STORAGE_OPERATION_STAT)
                .with_payload(json!({ "uri": uri_string(&stack.library.join("a.mp4")) }))
                .with_handle(handle),
        )
        .unwrap_err();
    assert!(
        matches!(denied, CatalogError::Unauthorized { .. }),
        "{denied:?}"
    );

    // Re-granting restores the sidecar path.
    grant_provider(&stack.catalog, DEMO_PROVIDER);
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );
    assert_eq!(
        stack
            .catalog
            .authorization_status(CALLER, STORAGE_CAPABILITY, Some(DEMO_PROVIDER), None)
            .unwrap(),
        AuthorizationDecision::Granted
    );
    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());
    stack.host.shutdown();
}

#[test]
fn disabling_and_removing_the_plugin_leave_the_builtin_storage_working() {
    let stack = stack();
    let a = stack.a();
    let sidecar = stack.sidecar();
    let local = stack.local_storage();
    let first_handle = stack
        .sink
        .handle(DEMO_PROVIDER)
        .expect("the first generation is registered");
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Disable: the supervisor stops the provider and calls unregister, so the
    // catalog records a tombstone; the local provider is untouched.
    stack.host.set_enabled(DEMO_PROVIDER, false).unwrap();
    let disabled = wait_for(
        &stack.host,
        DEMO_PROVIDER,
        "the disabled plugin",
        Duration::from_secs(15),
        |descriptor| descriptor.state == PluginState::Disabled,
    );
    assert!(!disabled.running);
    wait_until("the sidecar handle to be removed", || {
        stack.sink.handle(DEMO_PROVIDER).is_none()
    });
    let error = expect_kernel_error(sidecar.stat(&a), "stat after disable");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("removed"), "{error}");
    assert!(matches!(
        stack.catalog.provider_status(DEMO_PROVIDER, None),
        Err(CatalogError::ProviderRemoved { .. })
    ));
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);
    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());

    // Re-enable: a new generation registers under the same provider id.
    stack.host.set_enabled(DEMO_PROVIDER, true).unwrap();
    let running = wait_for(
        &stack.host,
        DEMO_PROVIDER,
        "the re-enabled plugin",
        Duration::from_secs(15),
        |descriptor| descriptor.state == PluginState::Running,
    );
    assert!(running.generation > 1);
    let second_handle = wait_for_handle_change(&stack, first_handle.generation);
    assert!(second_handle.generation > first_handle.generation);
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, second_handle);
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Remove: the entry and provider are gone; the local provider still reads.
    stack.host.remove(DEMO_PROVIDER).unwrap();
    wait_until("the plugin entry to be removed", || {
        stack.host.descriptor(DEMO_PROVIDER).is_none()
    });
    wait_until("the sidecar handle to be removed", || {
        stack.sink.handle(DEMO_PROVIDER).is_none()
    });
    let error = expect_kernel_error(sidecar.stat(&a), "stat after remove");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(matches!(
        stack.catalog.provider_status(DEMO_PROVIDER, None),
        Err(CatalogError::ProviderRemoved { .. })
    ));
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);
    let described = stack
        .catalog
        .describe_capability(STORAGE_CAPABILITY, Some(&Viewer::new(CALLER)))
        .unwrap();
    let ids: Vec<&str> = described
        .providers
        .iter()
        .map(|candidate| candidate.provider_id.as_str())
        .collect();
    assert_eq!(ids, vec![LOCAL_PROVIDER]);
    assert!(described.providers[0].callable);
    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());
    stack.host.shutdown();
}

#[test]
fn host_state_changes_map_to_catalog_lifecycle_and_isolate_the_local_storage() {
    let stack = stack();
    let a = stack.a();
    let sidecar = stack.sidecar();
    let local = stack.local_storage();
    let base = stack
        .host
        .descriptor(DEMO_PROVIDER)
        .expect("the running plugin has a descriptor");
    let handle = stack
        .sink
        .handle(DEMO_PROVIDER)
        .expect("the running plugin registers a provider");

    // Starting is a no-op while the current generation is active.
    let starting = PluginDescriptor {
        state: PluginState::Starting,
        running: false,
        ..base.clone()
    };
    stack.sink.state_changed(&starting);
    assert_eq!(
        stack
            .catalog
            .provider_status(DEMO_PROVIDER, None)
            .unwrap()
            .lifecycle,
        ProviderLifecycle::Active
    );
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Disabled: lifecycle and availability say disabled, authorization stays
    // separate, calls fail, and the local provider still reads.
    let disabled = PluginDescriptor {
        state: PluginState::Disabled,
        running: false,
        enabled: false,
        ..base.clone()
    };
    stack.sink.state_changed(&disabled);
    let status = stack
        .catalog
        .provider_status(DEMO_PROVIDER, Some(&Viewer::new(CALLER)))
        .unwrap();
    assert_eq!(status.lifecycle, ProviderLifecycle::Disabled);
    assert_eq!(status.availability, Availability::Disabled);
    assert!(status.capabilities.iter().all(|entry| !entry.callable));
    assert_eq!(
        status.capabilities[0].authorization,
        Some(AuthorizationDecision::Granted)
    );
    let error = expect_kernel_error(sidecar.stat(&a), "state-disabled stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);

    // Running enables the same generation again.
    let running = PluginDescriptor {
        state: PluginState::Running,
        running: true,
        enabled: true,
        error: None,
        ..base.clone()
    };
    stack.sink.state_changed(&running);
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Unhealthy reports a failure carrying the descriptor error.
    let unhealthy = PluginDescriptor {
        state: PluginState::Unhealthy,
        running: true,
        error: Some("health check is failing".into()),
        ..base.clone()
    };
    stack.sink.state_changed(&unhealthy);
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(
        status.lifecycle,
        ProviderLifecycle::Failed {
            reason: "health check is failing".into()
        }
    );
    let error = expect_kernel_error(sidecar.open_range(&a, 0, 3), "unhealthy open_range");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("health check is failing"),
        "{error}"
    );
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);

    // Failed: control characters in the error are sanitized, and an empty
    // error falls back to the state text.
    let failed = PluginDescriptor {
        state: PluginState::Failed,
        running: false,
        error: Some("line one\nline two".into()),
        ..base.clone()
    };
    stack.sink.state_changed(&failed);
    assert_eq!(
        stack
            .catalog
            .provider_status(DEMO_PROVIDER, None)
            .unwrap()
            .lifecycle,
        ProviderLifecycle::Failed {
            reason: "line one line two".into()
        }
    );
    let failed_empty = PluginDescriptor {
        state: PluginState::Failed,
        running: false,
        error: None,
        ..base.clone()
    };
    stack.sink.state_changed(&failed_empty);
    assert_eq!(
        stack
            .catalog
            .provider_status(DEMO_PROVIDER, None)
            .unwrap()
            .lifecycle,
        ProviderLifecycle::Failed {
            reason: "plugin state is failed".into()
        }
    );
    // Starting while failed does not clear the failure.
    stack.sink.state_changed(&starting);
    assert!(matches!(
        stack
            .catalog
            .provider_status(DEMO_PROVIDER, None)
            .unwrap()
            .lifecycle,
        ProviderLifecycle::Failed { .. }
    ));
    assert_eq!(read_range(&local, &a, RANGE_START, RANGE_LEN), RANGE_BYTES);

    // Running recovers the same generation; the handle never changed.
    stack.sink.state_changed(&running);
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, handle);
    assert_eq!(status.lifecycle, ProviderLifecycle::Active);
    assert_eq!(
        read_range(&sidecar, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );

    // Duplicate state events are idempotent and record no errors.
    stack.sink.state_changed(&running);
    stack.sink.state_changed(&running);
    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());
    stack.host.shutdown();
}

#[test]
fn roots_and_declaration_overrides_reach_the_catalog_provider() {
    type ObservedDeclarations = Vec<(String, String, Option<PluginState>)>;
    let seen: Arc<Mutex<ObservedDeclarations>> = Arc::new(Mutex::new(Vec::new()));
    let seen_by_override = seen.clone();
    let roots: SourceRootsProvider = Arc::new(|kind| {
        vec![
            format!("plugin:{kind}://library"),
            format!("plugin:{kind}://cache"),
        ]
    });
    let declaration: DeclarationFactory = Arc::new(move |kind, manifest, descriptor| {
        seen_by_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((
                kind.to_string(),
                manifest.version.clone(),
                descriptor.map(|descriptor| descriptor.state),
            ));
        ProviderDeclaration::new(kind, manifest.version.clone())
            .with_source(ProviderSource::Sidecar {
                plugin_id: kind.to_string(),
            })
            .with_package("localreel.demo", Some("sidecar"))
            .with_roles(["server", "desktop"])
            .with_platforms(["windows", "linux"])
            .with_arch(["x64", "arm64"])
            .provide(STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION)
    });
    let stack = stack_with(move |sink| sink.with_roots(roots).with_declaration(declaration));

    let handle = stack
        .sink
        .handle(DEMO_PROVIDER)
        .expect("the overridden declaration must register");
    let status = stack.catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, handle);
    let registered = &status.declaration;
    assert_eq!(registered.provider_id, DEMO_PROVIDER);
    assert_eq!(registered.version, "0.1.0");
    assert_eq!(
        registered
            .package
            .as_ref()
            .map(|package| package.package.as_str()),
        Some("localreel.demo")
    );
    assert_eq!(
        registered
            .package
            .as_ref()
            .and_then(|package| package.component.as_deref()),
        Some("sidecar")
    );
    assert_eq!(registered.platforms, vec!["windows", "linux"]);
    assert_eq!(registered.arch, vec!["x64", "arm64"]);
    assert_eq!(
        registered.offered_version(STORAGE_CAPABILITY),
        Some(STORAGE_CAPABILITY_VERSION)
    );

    // The roots closure is delegated to and keeps the legacy Vec<String> shape.
    assert_eq!(
        stack.sink.roots(DEMO_PROVIDER),
        vec![
            "plugin:demo://library".to_string(),
            "plugin:demo://cache".to_string()
        ]
    );
    assert_eq!(
        stack.sink.roots("other"),
        vec![
            "plugin:other://library".to_string(),
            "plugin:other://cache".to_string()
        ]
    );

    // The override saw the real manifest and the host descriptor.
    let observed = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].0, DEMO_PROVIDER);
    assert_eq!(observed[0].1, "0.1.0");
    assert!(
        observed[0].2.is_some(),
        "the declaration override must receive the host descriptor"
    );

    // The overridden metadata participates in catalog-side filtering.
    let a = stack.a();
    let matching = stack.storage_with(
        "demo",
        Selection::for_provider(DEMO_PROVIDER)
            .with_roles(["server"])
            .with_platform("windows")
            .with_arch("x64"),
    );
    assert_eq!(
        read_range(&matching, &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );
    let rejected = stack.storage_with(
        "demo",
        Selection::for_provider(DEMO_PROVIDER).with_platform("macos"),
    );
    let error = expect_kernel_error(rejected.stat(&a), "platform-filtered stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("platform"), "{error}");
    // The builtin local provider (default declaration, no platform restriction)
    // still reads.
    assert_eq!(
        read_range(&stack.local_storage(), &a, RANGE_START, RANGE_LEN),
        RANGE_BYTES
    );
    assert!(stack.sink.errors().is_empty(), "{:?}", stack.sink.errors());
    stack.host.shutdown();
}

#[test]
fn adapter_records_errors_without_panicking_or_breaking_other_providers() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("demo.lrplug");
    build_package(&package);
    let manifest = inspect(&package).unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let file = library.join("a.mp4");
    std::fs::write(&file, b"0123456789").unwrap();
    let a = MediaUri::Local(file.clone());

    let host = host_for_db(&dir);
    host.record_failed(&package, Some(&manifest), "injected failure");
    assert!(host.manifest(DEMO_PROVIDER).is_some());
    let descriptor = host
        .descriptor(DEMO_PROVIDER)
        .expect("the recorded failure is visible");
    let ghost_descriptor = PluginDescriptor {
        id: "ghost".into(),
        ..descriptor.clone()
    };

    let catalog = CapabilityCatalog::new();
    let local_storage: Arc<dyn Storage> = Arc::new(LocalStorage::new([library.clone()]).unwrap());
    let local_handle =
        register_builtin_storage(&catalog, LOCAL_PROVIDER, "1.0.0", local_storage.clone()).unwrap();
    grant_provider(&catalog, LOCAL_PROVIDER);
    let local = CatalogStorage::new(
        catalog.clone(),
        CALLER,
        "local",
        Selection::for_provider(LOCAL_PROVIDER),
    );
    assert_eq!(read_range(&local, &a, 0, 4), b"0123");

    let binding_factory: StorageBindingFactory = Arc::new(storage_binding);
    let sink = CatalogProviderSink::new(
        catalog.clone(),
        Arc::downgrade(&host),
        binding_factory.clone(),
    );

    // Missing manifest: an error is recorded and nothing is registered.
    sink.register("ghost", local_storage.clone());
    assert!(sink.handle("ghost").is_none());
    assert_eq!(sink.errors().len(), 1);
    assert!(sink.errors()[0].contains("ghost"), "{:?}", sink.errors());
    assert!(
        sink.errors()[0].contains("no manifest"),
        "{:?}",
        sink.errors()
    );

    // Unregister/state_changed for an unknown kind are safe no-ops.
    sink.unregister("ghost");
    sink.state_changed(&ghost_descriptor);
    assert_eq!(sink.roots("ghost"), Vec::<String>::new());
    assert_eq!(
        sink.errors().len(),
        1,
        "no error for a no-op unregister/state event"
    );

    // Normal registration reads the manifest through the weak host.
    sink.register(DEMO_PROVIDER, local_storage.clone());
    let handle = sink
        .handle(DEMO_PROVIDER)
        .expect("registration with a real manifest must succeed");
    let status = catalog.provider_status(DEMO_PROVIDER, None).unwrap();
    assert_eq!(status.handle, handle);
    assert_eq!(status.declaration.version, "0.1.0");
    assert_eq!(
        status.declaration.source,
        ProviderSource::Sidecar {
            plugin_id: DEMO_PROVIDER.into()
        }
    );
    assert_eq!(sink.errors().len(), 1);

    // The host's Failed descriptor is reported as a catalog failure; the local
    // provider keeps working.
    sink.state_changed(&descriptor);
    assert!(matches!(
        catalog
            .provider_status(DEMO_PROVIDER, None)
            .unwrap()
            .lifecycle,
        ProviderLifecycle::Failed { .. }
    ));
    let sidecar = CatalogStorage::new(
        catalog.clone(),
        CALLER,
        DEMO_PROVIDER,
        Selection::for_provider(DEMO_PROVIDER),
    );
    let error = expect_kernel_error(sidecar.stat(&a), "failed sidecar stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert_eq!(read_range(&local, &a, 0, 4), b"0123");
    assert_eq!(sink.errors().len(), 1);

    // An invalid declaration override is recorded; the existing provider is
    // not replaced or polluted.
    let bad_declaration: DeclarationFactory = Arc::new(|kind, manifest, _descriptor| {
        ProviderDeclaration::new("Not A Valid Id", manifest.version.clone())
            .with_source(ProviderSource::Sidecar {
                plugin_id: kind.to_string(),
            })
            .with_roles(["server"])
            .provide(STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION)
    });
    let bad_sink = CatalogProviderSink::new(
        catalog.clone(),
        Arc::downgrade(&host),
        binding_factory.clone(),
    )
    .with_declaration(bad_declaration);
    bad_sink.register(DEMO_PROVIDER, local_storage.clone());
    assert!(bad_sink.handle(DEMO_PROVIDER).is_none());
    assert_eq!(bad_sink.errors().len(), 1);
    assert!(
        bad_sink.errors()[0].contains("invalid provider id"),
        "{:?}",
        bad_sink.errors()
    );
    assert!(catalog.provider_status(DEMO_PROVIDER, None).is_ok());

    // A panicking declaration factory is caught and recorded.
    let panicking_declaration: DeclarationFactory =
        Arc::new(|_kind, _manifest, _descriptor| panic!("declaration exploded"));
    let declaration_panic_sink = CatalogProviderSink::new(
        catalog.clone(),
        Arc::downgrade(&host),
        binding_factory.clone(),
    )
    .with_declaration(panicking_declaration);
    declaration_panic_sink.register(DEMO_PROVIDER, local_storage.clone());
    assert!(declaration_panic_sink.handle(DEMO_PROVIDER).is_none());
    assert_eq!(declaration_panic_sink.errors().len(), 1);
    assert!(
        declaration_panic_sink.errors()[0].contains("declaration factory panicked"),
        "{:?}",
        declaration_panic_sink.errors()
    );

    // A panicking binding factory is caught and recorded.
    let panicking_factory: StorageBindingFactory =
        Arc::new(|_storage: Arc<dyn Storage>| panic!("binding factory exploded"));
    let binding_panic_sink =
        CatalogProviderSink::new(catalog.clone(), Arc::downgrade(&host), panicking_factory);
    binding_panic_sink.register(DEMO_PROVIDER, local_storage.clone());
    assert!(binding_panic_sink.handle(DEMO_PROVIDER).is_none());
    assert_eq!(binding_panic_sink.errors().len(), 1);
    assert!(
        binding_panic_sink.errors()[0].contains("binding factory panicked"),
        "{:?}",
        binding_panic_sink.errors()
    );

    // A panicking roots provider returns an empty root list and records the panic.
    let roots_panic_sink = CatalogProviderSink::new(
        catalog.clone(),
        Arc::downgrade(&host),
        binding_factory.clone(),
    )
    .with_roots(Arc::new(|_kind| panic!("roots exploded")));
    assert_eq!(roots_panic_sink.roots(DEMO_PROVIDER), Vec::<String>::new());
    assert_eq!(roots_panic_sink.errors().len(), 1);
    assert!(
        roots_panic_sink.errors()[0].contains("roots provider panicked"),
        "{:?}",
        roots_panic_sink.errors()
    );

    // A dead host reference is reported instead of panicking.
    let dead_sink = CatalogProviderSink::new(catalog.clone(), Weak::new(), binding_factory.clone());
    dead_sink.register(DEMO_PROVIDER, local_storage.clone());
    assert!(dead_sink.handle(DEMO_PROVIDER).is_none());
    assert_eq!(dead_sink.errors().len(), 1);
    assert!(
        dead_sink.errors()[0].contains("no longer alive"),
        "{:?}",
        dead_sink.errors()
    );

    // A failed replacement leaves the previous handle and provider intact, and
    // a failed unregister is recorded without panicking.
    let swap_registrations = Arc::new(Mutex::new(0usize));
    let swap_counter = swap_registrations.clone();
    let swap_declaration: DeclarationFactory = Arc::new(move |kind, manifest, _descriptor| {
        let mut registrations = swap_counter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *registrations += 1;
        let provider_id = if *registrations == 1 {
            kind.to_string()
        } else {
            "different.provider".to_string()
        };
        ProviderDeclaration::new(provider_id, manifest.version.clone())
            .with_source(ProviderSource::Sidecar {
                plugin_id: kind.to_string(),
            })
            .with_roles(["server"])
            .provide(STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION)
    });
    let swap_catalog = CapabilityCatalog::new();
    grant_provider(&swap_catalog, DEMO_PROVIDER);
    let swap_sink = CatalogProviderSink::new(
        swap_catalog.clone(),
        Arc::downgrade(&host),
        binding_factory.clone(),
    )
    .with_declaration(swap_declaration);
    swap_sink.register(DEMO_PROVIDER, local_storage.clone());
    let first_handle = swap_sink
        .handle(DEMO_PROVIDER)
        .expect("the first registration must succeed");
    assert_eq!(first_handle.provider_id, DEMO_PROVIDER);

    swap_sink.register(DEMO_PROVIDER, local_storage.clone());
    assert_eq!(swap_sink.handle(DEMO_PROVIDER), Some(first_handle.clone()));
    assert_eq!(swap_sink.errors().len(), 1);
    assert!(
        swap_sink.errors()[0].contains("cannot replace provider"),
        "{:?}",
        swap_sink.errors()
    );
    let swap_sidecar = CatalogStorage::new(
        swap_catalog.clone(),
        CALLER,
        "demo",
        Selection::for_provider(DEMO_PROVIDER),
    );
    assert_eq!(read_range(&swap_sidecar, &a, 0, 4), b"0123");

    swap_catalog.remove(&first_handle).unwrap();
    swap_sink.unregister(DEMO_PROVIDER);
    assert!(swap_sink.handle(DEMO_PROVIDER).is_none());
    assert_eq!(swap_sink.errors().len(), 2);
    assert!(
        swap_sink.errors()[1].contains("cannot remove provider"),
        "{:?}",
        swap_sink.errors()
    );

    // Everything above left the original provider and the local provider intact.
    assert_eq!(
        catalog
            .provider_status(LOCAL_PROVIDER, None)
            .unwrap()
            .handle,
        local_handle
    );
    assert_eq!(
        catalog.provider_status(DEMO_PROVIDER, None).unwrap().handle,
        handle
    );
    assert_eq!(read_range(&local, &a, 0, 4), b"0123");
    host.shutdown();
}
