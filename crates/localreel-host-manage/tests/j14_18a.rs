//! T18/18a J14 scenarios for DB-free host management.
//!
//! These tests drive the host management library the way the CLI does: package
//! directory + host TOML + host file ledger only. No database is opened by any
//! of the install/enable/disable/restart/uninstall/grant/revoke/capabilities
//! calls; the legacy import and migration tests are the only ones that open a
//! database (read-only for the import).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use localreel_host_manage::config::HostPaths;
use localreel_host_manage::manager::HostManager;
use localreel_host_manage::migrate;
use localreel_host_manage::HostError;
use localreel_plugin::host_ledger::grants_path_in;
use serde_json::{json, Value};

const SEED: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const PUBLISHER: &str = "fixture-publisher";

/// Pack and sign a legacy `.lrplug` fixture (minimal storage plugin; the entry
/// program is a placeholder that cannot start, which is enough to exercise
/// DB-free management states without spawning a real sidecar).
fn make_package(root: &Path, id: &str, version: &str, seed: &str) -> (PathBuf, String, String) {
    let source = root.join(format!("src-{id}-{version}"));
    fs::create_dir_all(source.join("bin")).unwrap();
    fs::write(source.join("bin").join("plugin-fixture.exe"), b"fixture").unwrap();
    let manifest = json!({
        "id": id,
        "name": format!("{id} fixture"),
        "version": version,
        "api_version": localreel_plugin::API_VERSION,
        "kind": "storage",
        "entry": {"program": "bin/plugin-fixture.exe", "args": [], "transport": "stdio"},
        "permissions": [],
        "capabilities": [{"name": "net.fetch", "scope": {"hosts": ["nas.local"]}}]
    });
    fs::write(
        source.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let package = root.join(format!("{id}-{version}.lrplug"));
    localreel_plugin::package::pack(&source, &package).unwrap();
    let (public_key, signature) = localreel_plugin::sign_package(&package, seed).unwrap();
    (package, public_key, signature)
}

fn write_config(data: &Path, publisher_id: &str, public_key: &str) {
    fs::create_dir_all(data).unwrap();
    let config = format!(
        "# operator-kept comment\n[data]\ndir = \"{}\"\n\n[[publishers]]\nid = \"{publisher_id}\"\npublic_key = \"{public_key}\"\n",
        data.to_string_lossy().replace('\\', "/")
    );
    fs::write(data.join("localreel.toml"), config).unwrap();
}

fn open_manager(data: &Path) -> HostManager {
    HostManager::open(HostPaths::new(data, None, None)).unwrap()
}

fn wait_for(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn json_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn db_free_management_lifecycle_keeps_data_and_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let package = make_package(dir.path(), "fixture", "0.1.0", SEED);
    write_config(&data, PUBLISHER, &package.1);
    let mut manager = open_manager(&data);

    // Nothing is created just by opening the manager or listing.
    assert!(!grants_path_in(&data).exists());
    assert!(!data.join("user").exists());
    assert!(!data.join("localreel.db").exists());
    let list = manager.list().unwrap();
    assert!(list.config_exists);
    assert_eq!(list.plugins.len(), 0);
    assert!(!list.database_opened);
    assert_eq!(list.grants_source, "ledger");
    assert!(!data.join("localreel.db").exists());

    let inspected = manager
        .inspect(&package.0, Some(PUBLISHER), Some(&package.2))
        .unwrap();
    assert!(inspected.signature_verified);
    assert_eq!(inspected.manifest.id, "fixture");
    assert!(inspected.capabilities.contains(&"net.fetch".to_string()));
    assert_eq!(
        inspected.sha256,
        localreel_plugin::digest(&package.0).unwrap()
    );

    let staged = manager
        .stage(
            &package.0,
            Some(PUBLISHER),
            Some(&package.2),
            Some(&inspected.sha256),
        )
        .unwrap();
    assert!(staged.signature_verified);
    assert!(Path::new(&staged.staged_path).is_file());
    assert!(Path::new(&staged.metadata_path).is_file());
    assert_eq!(
        localreel_plugin::digest(Path::new(&staged.staged_path)).unwrap(),
        inspected.sha256
    );

    let installed = manager.install("fixture", "0.1.0").unwrap();
    assert!(installed.installed);
    assert!(!installed.config_created);
    assert!(!installed.restarted);
    assert!(installed.restart_required);
    assert_eq!(installed.state, None);
    assert!(installed.error.is_none());
    let config_text = fs::read_to_string(data.join("localreel.toml")).unwrap();
    assert!(config_text.contains("# operator-kept comment"));
    assert!(config_text.contains("[[publishers]]"));
    assert!(config_text.contains("[[plugins]]"));
    assert!(config_text.contains("0.1.0.lrplug"));
    // Installing wrote no database and no ledger.
    assert!(!data.join("localreel.db").exists());
    assert!(!grants_path_in(&data).exists());

    // Live DB-free host: one entry, supervisor running, no database, all
    // optional stores reported unavailable.
    let started = manager.start_runtime().unwrap();
    assert!(started.runtime_started);
    assert_eq!(started.configured, 1);
    assert_eq!(started.enabled_specs, 1);
    assert_eq!(started.disabled_specs, 0);
    assert!(
        started
            .failures
            .iter()
            .all(|failure| failure.id == "fixture"),
        "{:?}",
        started.failures
    );
    wait_for(Duration::from_secs(5), || {
        manager
            .status("fixture")
            .ok()
            .and_then(|view| view.state)
            .is_some_and(|state| state != localreel_plugin::PluginState::Starting)
    });
    let view = manager.status("fixture").unwrap();
    assert!(view.configured);
    assert!(view.package_exists);
    assert!(view.signed);
    // The fixture's entry program is a placeholder, so the sidecar cannot
    // start; the host still reports a definite state and error, DB-free.
    assert_eq!(view.state, Some(localreel_plugin::PluginState::Failed));
    assert!(view.error.is_some());
    assert!(!view.running);

    let runtime_host = manager.host().expect("runtime host");
    assert!(runtime_host.audit().is_none());
    assert!(runtime_host.secrets().is_none());
    assert!(runtime_host.catalog().is_none());
    assert!(runtime_host.schedules().is_none());
    assert!(runtime_host.blobs().is_none());
    assert!(runtime_host.verifications().is_none());
    assert!(runtime_host.grants().is_some());
    assert!(runtime_host.grants().unwrap().as_ledger().is_some());
    let features = runtime_host.feature_availability();
    assert!(!features.database);
    assert_eq!(features.grants_source, "ledger");
    assert!(features.available.contains(&"package_directory"));
    assert!(features.available.contains(&"grant_ledger"));
    assert!(features.available.contains(&"host_management"));
    let unavailable: Vec<&str> = features
        .unavailable
        .iter()
        .map(|feature| feature.feature)
        .collect();
    for expected in [
        "audit",
        "secrets",
        "catalog_drafts",
        "collections",
        "schedules",
        "blobs",
        "verifications",
    ] {
        assert!(
            unavailable.contains(&expected),
            "missing {expected}: {unavailable:?}"
        );
    }
    assert!(runtime_host.run_due_schedules().unwrap() == 0);
    assert!(!data.join("localreel.db").exists());

    // DB-free grant, capability disclosure and ledger files.
    let grant = manager
        .grant(
            "fixture",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            Some(1),
            None,
        )
        .unwrap();
    assert_eq!(grant.tier, 2);
    assert_eq!(grant.scope["methods"][0], "GET");
    assert_eq!(grant.scope_digest.len(), 64);
    assert!(grants_path_in(&data).is_file());
    assert!(data.join("user").join("grants.meta.json").is_file());
    assert!(!data.join("localreel.db").exists());
    let report = manager.capabilities("fixture").unwrap();
    assert!(!report.requires_grant, "pending: {:?}", report.pending);
    assert!(report
        .granted
        .iter()
        .any(|grant| grant.capability == "net.fetch"));
    let view = manager.status("fixture").unwrap();
    assert!(view
        .grants
        .iter()
        .any(|grant| grant.capability == "net.fetch" && grant.active));

    // Persist + apply disable, then enable, through the DB-free host.
    let disabled = manager.set_enabled("fixture", false).unwrap();
    assert!(disabled.persisted);
    assert!(disabled.runtime_applied);
    assert!(!disabled.enabled);
    assert!(fs::read_to_string(data.join("localreel.toml"))
        .unwrap()
        .contains("enabled = false"));
    let enabled = manager.set_enabled("fixture", true).unwrap();
    assert!(enabled.persisted);
    assert!(enabled.runtime_applied);
    assert!(enabled.enabled);
    assert!(fs::read_to_string(data.join("localreel.toml"))
        .unwrap()
        .contains("enabled = true"));

    // Restart the (failing) fixture: the operation is attempted on a new
    // generation; the placeholder program still fails and that is reported.
    let restarted = manager.restart("fixture").unwrap();
    assert!(restarted.runtime_started);
    assert_eq!(restarted.state, Some(localreel_plugin::PluginState::Failed));
    assert!(restarted.error.is_some());
    assert_eq!(manager.list().unwrap().plugins.len(), 1);

    // Uninstall: config entry and package/generation dirs are removed; user
    // data and the grant ledger stay.
    let ledger_before = fs::read(grants_path_in(&data)).unwrap();
    let uninstalled = manager.uninstall("fixture").unwrap();
    assert!(uninstalled.config_removed);
    assert!(uninstalled.package_removed);
    assert!(uninstalled.runtime_removed);
    assert!(uninstalled.data_preserved);
    assert!(uninstalled.grants_preserved);
    assert!(!data
        .join("plugins")
        .join("packages")
        .join("fixture")
        .exists());
    assert!(!data.join("plugins").join("fixture").exists());
    assert!(!fs::read_to_string(data.join("localreel.toml"))
        .unwrap()
        .contains("fixture.lrplug"));
    assert_eq!(fs::read(grants_path_in(&data)).unwrap(), ledger_before);
    assert!(manager
        .ledger()
        .is_active("fixture", "0.1.0", "net.fetch")
        .unwrap());

    // Reinstall the same package while the maintenance host is live: the
    // previously granted permission is still there, no re-grant needed.
    let staged_again = manager
        .stage(&package.0, Some(PUBLISHER), Some(&package.2), None)
        .unwrap();
    assert!(staged_again.signature_verified);
    let reinstalled = manager.install("fixture", "0.1.0").unwrap();
    assert!(reinstalled.installed);
    // F4: the placeholder package fails to start, so a committed `replace`
    // must not be reported as a healthy restart.
    assert!(
        !reinstalled.restarted,
        "failing placeholder package must not report restarted=true"
    );
    assert_eq!(
        reinstalled.state,
        Some(localreel_plugin::PluginState::Failed)
    );
    assert!(reinstalled.error.is_some());
    assert!(reinstalled.restart_required);
    wait_for(Duration::from_secs(3), || {
        manager
            .status("fixture")
            .ok()
            .and_then(|view| view.state)
            .is_some()
    });
    let report = manager.capabilities("fixture").unwrap();
    assert!(
        !report.requires_grant,
        "installed ledger grant must survive uninstall/reinstall: pending={:?}",
        report.pending
    );
    assert!(manager
        .status("fixture")
        .unwrap()
        .grants
        .iter()
        .any(|grant| { grant.capability == "net.fetch" && grant.active }));
    manager.shutdown_runtime();
    assert!(!data.join("localreel.db").exists());
}

#[test]
fn revocation_survives_uninstall_reinstall_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let pkg_1 = make_package(dir.path(), "fixture", "0.1.0", SEED);
    let pkg_2 = make_package(dir.path(), "fixture", "0.2.0", SEED);
    write_config(&data, PUBLISHER, &pkg_1.1);
    let mut manager = open_manager(&data);

    for pkg in [&pkg_1, &pkg_2] {
        manager
            .stage(&pkg.0, Some(PUBLISHER), Some(&pkg.2), None)
            .unwrap();
    }
    manager.install("fixture", "0.1.0").unwrap();
    manager
        .grant(
            "fixture",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            None,
            None,
        )
        .unwrap();
    manager.install("fixture", "0.2.0").unwrap();
    manager
        .grant(
            "fixture",
            "0.2.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            None,
            None,
        )
        .unwrap();
    assert!(manager
        .ledger()
        .is_active("fixture", "0.1.0", "net.fetch")
        .unwrap());
    assert!(manager
        .ledger()
        .is_active("fixture", "0.2.0", "net.fetch")
        .unwrap());

    // Revoke the capability; both versions are denied immediately.
    let revoked = manager.revoke("fixture", "net.fetch").unwrap();
    assert!(revoked.changed);
    assert!(!manager
        .ledger()
        .is_active("fixture", "0.1.0", "net.fetch")
        .unwrap());
    assert!(!manager
        .ledger()
        .is_active("fixture", "0.2.0", "net.fetch")
        .unwrap());

    // A rollback (reinstall 0.1.0) does not revive the revoked permission.
    let uninstalled = manager.uninstall("fixture").unwrap();
    assert!(uninstalled.grants_preserved);
    manager
        .stage(&pkg_1.0, Some(PUBLISHER), Some(&pkg_1.2), None)
        .unwrap();
    manager.install("fixture", "0.1.0").unwrap();
    let report = manager.capabilities("fixture").unwrap();
    assert!(report.requires_grant);
    assert!(report.pending.contains(&"net.fetch".to_string()));
    assert!(!report.granted.iter().any(|grant| {
        grant.capability == "net.fetch" && grant.is_active_at(localreel_kernel::time::now_secs())
    }));

    // Explicit regrant of 0.1.0 is a new administrator decision; 0.2.0 stays revoked.
    manager
        .grant(
            "fixture",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            Some(7),
            None,
        )
        .unwrap();
    let report_1 = manager.capabilities("fixture").unwrap();
    assert!(!report_1.requires_grant, "pending={:?}", report_1.pending);
    manager
        .stage(&pkg_2.0, Some(PUBLISHER), Some(&pkg_2.2), None)
        .unwrap();
    manager.install("fixture", "0.2.0").unwrap();
    let report_2 = manager.capabilities("fixture").unwrap();
    assert!(report_2.requires_grant);
    assert!(report_2.pending.contains(&"net.fetch".to_string()));
    assert!(!manager
        .ledger()
        .is_active("fixture", "0.2.0", "net.fetch")
        .unwrap());
    // The uninstall never deleted the ledger.
    let ledger_doc = json_file(&grants_path_in(&data));
    assert_eq!(ledger_doc["schema"], "localreel.grant-ledger/v1");
    assert!(ledger_doc["revoked"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["subject"] == "plugin:fixture:0.2.0"
            && entry["capability"] == "net.fetch"));
}

#[test]
fn install_without_config_has_fixed_behaviour() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (package, public_key, signature) = make_package(dir.path(), "fixture", "0.1.0", SEED);
    // Staging with a publisher needs a trust list; prepare one, stage, then
    // remove the config to simulate a fresh host with a staged package.
    write_config(&data, PUBLISHER, &public_key);
    let manager = open_manager(&data);
    manager
        .stage(&package, Some(PUBLISHER), Some(&signature), None)
        .unwrap();
    fs::remove_file(data.join("localreel.toml")).unwrap();
    let mut manager = open_manager(&data);

    // Fixed behaviour 1: no config + no bootstrap key => config_unavailable,
    // nothing written.
    let missing = manager.install("fixture", "0.1.0").unwrap_err();
    assert!(
        matches!(missing, HostError::ConfigUnavailable(_)),
        "{missing:?}"
    );
    assert!(!data.join("localreel.toml").exists());
    assert!(!grants_path_in(&data).exists());
    assert!(!data.join("localreel.db").exists());

    // Fixed behaviour 2: a bad bootstrap key fails without creating a config.
    let wrong_key = format!("{}01", "ff".repeat(31));
    let bad = manager
        .install_with_publisher_keys("fixture", "0.1.0", &[(PUBLISHER.to_string(), wrong_key)])
        .unwrap_err();
    assert!(
        matches!(
            bad,
            HostError::InvalidSignature(_) | HostError::UnknownPublisher(_)
        ),
        "{bad:?}"
    );
    assert!(
        !data.join("localreel.toml").exists(),
        "bad bootstrap key must not leave a config"
    );

    // Fixed behaviour 3: explicit bootstrap key => safe minimal config +
    // verified install.
    let installed = manager
        .install_with_publisher_keys("fixture", "0.1.0", &[(PUBLISHER.to_string(), public_key)])
        .unwrap();
    assert!(installed.installed);
    assert!(installed.config_created);
    assert!(installed.signature_verified);
    let text = fs::read_to_string(data.join("localreel.toml")).unwrap();
    assert!(text.contains("[data]"));
    assert!(text.contains("[[publishers]]"));
    assert!(text.contains(PUBLISHER));
    assert!(text.contains("[[plugins]]"));
    assert!(!data.join("localreel.db").exists());

    // A second install never overwrites the now-existing config.
    let installed_again = manager.install("fixture", "0.1.0").unwrap();
    assert!(!installed_again.config_created);
    assert_eq!(
        fs::read_to_string(data.join("localreel.toml")).unwrap(),
        text
    );

    // Unsigned packages are rejected before any config/ledger side effect.
    let other_dir = tempfile::tempdir().unwrap();
    let other_data = other_dir.path().join("data");
    let unsigned_src = other_dir.path().join("unsigned-src");
    fs::create_dir_all(unsigned_src.join("bin")).unwrap();
    fs::write(
        unsigned_src.join("bin").join("plugin-fixture.exe"),
        b"fixture",
    )
    .unwrap();
    fs::write(
        unsigned_src.join("manifest.json"),
        serde_json::to_vec(&json!({
            "id": "unsigned",
            "name": "Unsigned fixture",
            "version": "0.1.0",
            "api_version": localreel_plugin::API_VERSION,
            "kind": "storage",
            "entry": {"program": "bin/plugin-fixture.exe", "args": [], "transport": "stdio"},
            "permissions": []
        }))
        .unwrap(),
    )
    .unwrap();
    let unsigned_pkg = other_dir.path().join("unsigned.lrplug");
    localreel_plugin::package::pack(&unsigned_src, &unsigned_pkg).unwrap();
    let mut other_manager = open_manager(&other_data);
    let staged = other_manager
        .stage(&unsigned_pkg, None, None, None)
        .unwrap();
    assert!(!staged.signature_verified);
    let rejected = other_manager.install("unsigned", "0.1.0").unwrap_err();
    assert!(
        matches!(rejected, HostError::UnsignedPackage(_)),
        "{rejected:?}"
    );
    assert!(!other_data.join("localreel.toml").exists());
    assert!(!other_data.join("localreel.db").exists());
}

#[test]
fn manager_read_only_legacy_import_and_missing_database() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let db_path = data.join("localreel.db");
    {
        let db = localreel_db::Database::open(&db_path.to_string_lossy(), 1).unwrap();
        localreel_db::migrations::apply(&db, "plugin", localreel_plugin::audit::migrations())
            .unwrap();
        let store = localreel_plugin::GrantStore::new(db.clone());
        store
            .grant(
                "legacy",
                "1.0.0",
                "net.fetch",
                json!({"hosts": ["nas.local"]}),
                Some(1),
                None,
            )
            .unwrap();
    }
    let manager = open_manager(&data);
    let report = manager.import_legacy_grants(None).unwrap();
    assert_eq!(report.status, "imported");
    assert_eq!(report.imported, 1);
    assert!(manager
        .ledger()
        .is_active("legacy", "1.0.0", "net.fetch")
        .unwrap());
    let again = manager.import_legacy_grants(None).unwrap();
    assert_eq!(again.status, "already-imported");
    assert_eq!(again.revision, report.revision);

    // The legacy row is still there and untouched (import opened the DB read-only).
    let db = localreel_db::Database::open_read_only(&db_path.to_string_lossy()).unwrap();
    let rows: i64 = db
        .with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM plugin_grants", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(rows, 1);

    // Missing database: explicit error, no database and no ledger created.
    let empty = tempfile::tempdir().unwrap();
    let empty_data = empty.path().join("data");
    let empty_manager = open_manager(&empty_data);
    let missing = empty_manager.import_legacy_grants(None).unwrap_err();
    assert!(
        matches!(missing, HostError::DatabaseUnavailable(_)),
        "{missing:?}"
    );
    assert!(!empty_data.join("localreel.db").exists());
    assert!(!grants_path_in(&empty_data).exists());
}

#[test]
fn migrate_applies_all_scopes_and_keeps_existing_data() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let db_path = data.join("localreel.db");
    // Simulate an older host DB: kernel + media applied, plugin and the 18c
    // processing provenance scope missing, plus an existing job row.
    {
        let db = localreel_db::Database::open(&db_path.to_string_lossy(), 1).unwrap();
        localreel_db::migrations::apply(&db, "kernel", localreel_jobs::jobs::migrations()).unwrap();
        localreel_db::migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
        db.with_write(|connection| {
            connection.execute(
                "INSERT INTO sys_jobs (id, kind, payload, payload_version, status, priority,
                     progress, attempts, max_attempts, available_at, created_at, cancel_requested)
                 VALUES ('job-keep-1', 'echo', '{}', 1, 'succeeded', 0, 1.0, 1, 3, 1, 1, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    }
    let manager = open_manager(&data);
    let (report, path) = manager.migrate(None).unwrap();
    assert_eq!(path, db_path.to_string_lossy());
    assert_eq!(report.streams.len(), 4);
    let kernel = &report.streams[0];
    let media = &report.streams[1];
    let plugin = &report.streams[2];
    let processing = &report.streams[3];
    assert_eq!(
        (kernel.scope, kernel.before, kernel.after),
        ("kernel", 1, 1)
    );
    assert_eq!((media.scope, media.before, media.after), ("media", 12, 12));
    assert_eq!(
        (plugin.scope, plugin.before, plugin.after),
        ("plugin", 0, 10)
    );
    assert_eq!(
        (processing.scope, processing.before, processing.after),
        ("media.processing", 0, 1)
    );
    assert_eq!(report.applied(), 11);
    let second = manager.migrate(None).unwrap().0;
    assert_eq!(second.applied(), 0);

    let db = localreel_db::Database::open_read_only(&db_path.to_string_lossy()).unwrap();
    let job: (String, String) = db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT id, status FROM sys_jobs WHERE id = 'job-keep-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(job, ("job-keep-1".to_string(), "succeeded".to_string()));
    let plugin_tables: i64 = db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'plugin_%'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert!(plugin_tables >= 10, "plugin scope tables: {plugin_tables}");
    let migrations: i64 = db
        .with_read(|connection| {
            Ok(
                connection
                    .query_row("SELECT COUNT(*) FROM sys_migrations", [], |row| row.get(0))?,
            )
        })
        .unwrap();
    assert_eq!(migrations, 1 + 12 + 10 + 1);

    // F6: read-only live status reflects applied versions without writing.
    let status = migrate::status(&db_path).unwrap();
    assert_eq!(status.len(), 4);
    assert_eq!(
        status
            .iter()
            .map(|scope| (scope.scope, scope.applied_version, scope.applied))
            .collect::<Vec<_>>(),
        vec![
            ("kernel", 1, true),
            ("media", 12, true),
            ("plugin", 10, true),
            ("media.processing", 1, true),
        ]
    );
    let missing_dir = tempfile::tempdir().unwrap();
    let missing_path = missing_dir.path().join("absent.db");
    let error = migrate::status(&missing_path).unwrap_err();
    assert!(
        matches!(error, HostError::DatabaseUnavailable(_)),
        "{error:?}"
    );
    assert!(
        !missing_path.exists(),
        "status must not create the database"
    );
}

#[test]
fn missing_package_falls_back_to_install_layout_id() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let install_root = data.join("plugins");
    let package = install_root
        .join("packages")
        .join("fixture")
        .join("0.1.0.lrplug");
    let config = format!(
        "[data]\ndir = \"{}\"\n\n[[plugins]]\npackage = \"{}\"\nenabled = true\n",
        data.to_string_lossy().replace('\\', "/"),
        package.to_string_lossy().replace('\\', "/")
    );
    fs::write(data.join("localreel.toml"), config).unwrap();
    let mut manager = open_manager(&data);

    // The package file is missing, but the standard layout still names the id,
    // so list/status/uninstall remain usable by the configured id (F5).
    let list = manager.list().unwrap();
    assert_eq!(list.plugins.len(), 1);
    assert_eq!(list.plugins[0].id, "fixture");
    assert!(!list.plugins[0].package_exists);
    let view = manager.status("fixture").unwrap();
    assert!(view.configured);
    assert_eq!(view.id, "fixture");
    assert!(!view.package_exists);

    let uninstalled = manager.uninstall("fixture").unwrap();
    assert_eq!(uninstalled.id, "fixture");
    assert!(uninstalled.config_removed);
    assert!(!uninstalled.package_removed);
    assert!(!fs::read_to_string(data.join("localreel.toml"))
        .unwrap()
        .contains("packages/fixture"));
}
