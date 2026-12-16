use std::fs;

use localreel_lifecycle::legacy::{
    InstallDirProbe, LegacyDiscovery, LegacyInventory, ServiceProbe, UninstallEntry,
};
use localreel_lifecycle::model::{current_arch, InstallIdentity};
use localreel_lifecycle::{
    backup_sqlite, classify_legacy, restore_sqlite, verify_backup, LifecycleError,
};
use rusqlite::Connection;
use tempfile::TempDir;

fn make_library(path: &std::path::Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    let mode: String = connection
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
    connection
        .execute_batch(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE media(id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE progress(user_id INTEGER, media_id INTEGER, position INTEGER);
             INSERT INTO users VALUES (1, 'alice'), (2, 'bob');
             INSERT INTO media VALUES (10, '旅行/夏天/a.mp4');
             INSERT INTO progress VALUES (1, 10, 1500), (2, 10, 800);",
        )
        .unwrap();
    // Leave the connection open so committed rows live in the WAL when the
    // backup starts. The online backup API must include them.
    connection
}

#[test]
fn full_text_index_survives_verification_without_mutating_the_archive() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("live.db");
    let live = make_library(&source);
    live.execute_batch(
        "CREATE VIRTUAL TABLE media_fts USING fts5(title);
         INSERT INTO media_fts VALUES ('summer adventure');",
    )
    .unwrap();
    let archive = temp.path().join("archive");
    backup_sqlite(&source, &archive).unwrap();
    let bytes = fs::read(archive.join("localreel.db")).unwrap();
    verify_backup(&archive).unwrap();
    let restored = temp.path().join("restored.db");
    restore_sqlite(&archive, &restored).unwrap();
    assert_eq!(fs::read(archive.join("localreel.db")).unwrap(), bytes);
    let count: i64 = Connection::open(restored)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM media_fts WHERE media_fts MATCH 'summer'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn sqlite_backup_includes_wal_and_restores_into_fresh_generation() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source").join("localreel.db");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let live = make_library(&source);

    let backup_dir = temp.path().join("backup");
    let report = backup_sqlite(&source, &backup_dir).unwrap();
    assert_eq!(report.manifest.integrity_check, "ok");
    let users = report
        .manifest
        .tables
        .iter()
        .find(|table| table.name == "users")
        .unwrap();
    assert_eq!(users.rows, 2);
    assert!(report.manifest.bytes > 0);
    assert_eq!(report.manifest.sha256.len(), 64);
    drop(live);

    let verified = verify_backup(&backup_dir).unwrap();
    assert_eq!(verified.sha256, report.manifest.sha256);
    let backup_db = backup_dir.join("localreel.db");
    let check = Connection::open(&backup_db).unwrap();
    let progress: i64 = check
        .query_row(
            "SELECT position FROM progress WHERE user_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(progress, 1500);
    drop(check);

    let target = temp.path().join("restored").join("localreel.db");
    let restored = restore_sqlite(&backup_dir, &target).unwrap();
    assert_eq!(restored.sha256, report.manifest.sha256);
    let restored_conn = Connection::open(&target).unwrap();
    let users: i64 = restored_conn
        .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))
        .unwrap();
    assert_eq!(users, 2);
    drop(restored_conn);

    // Restore never overwrites an existing library.
    let error = restore_sqlite(&backup_dir, &target).unwrap_err();
    assert_eq!(error.code(), "path.unsafe");
}

#[test]
fn backup_verification_detects_tampering_and_refuses_non_empty_destination() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("localreel.db");
    let live = make_library(&source);
    let backup_dir = temp.path().join("backup");
    backup_sqlite(&source, &backup_dir).unwrap();
    drop(live);

    // Non-empty destination is refused before touching it.
    let other = temp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("keep.txt"), "user file").unwrap();
    let error = backup_sqlite(&source, &other).unwrap_err();
    assert_eq!(error.code(), "path.unsafe");
    assert_eq!(
        fs::read_to_string(other.join("keep.txt")).unwrap(),
        "user file"
    );

    let backup_db = backup_dir.join("localreel.db");
    let mut bytes = fs::read(&backup_db).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    fs::write(&backup_db, &bytes).unwrap();
    let error = verify_backup(&backup_dir).unwrap_err();
    assert_eq!(error.code(), "payload.mismatch");

    // Appending changes size and is also rejected.
    let mut bytes = fs::read(&backup_db).unwrap();
    bytes.push(0);
    fs::write(&backup_db, &bytes).unwrap();
    let error = verify_backup(&backup_dir).unwrap_err();
    assert!(matches!(
        error,
        LifecycleError::PayloadMismatch { .. } | LifecycleError::Database { .. }
    ));
}

fn desktop_dir(path: &str, files: &[&str]) -> InstallDirProbe {
    InstallDirProbe {
        path: path.to_string(),
        exists: true,
        is_reparse: false,
        files: files.iter().map(|file| file.to_string()).collect(),
        owner_verified: true,
        self_setup_verified: false,
    }
}

fn entry(version: &str, code: &str, upgrade: &str, location: &str) -> UninstallEntry {
    UninstallEntry {
        product_name: if upgrade
            .eq_ignore_ascii_case(localreel_lifecycle::legacy::LEGACY_DESKTOP_UPGRADE_CODE)
        {
            "LocalReel Desktop".into()
        } else {
            "LocalReel".into()
        },
        product_version: version.into(),
        product_code: code.into(),
        upgrade_code: upgrade.into(),
        scope: "user".into(),
        uninstall_string: "MsiExec.exe /X{0000}".into(),
        install_location: location.into(),
        display_icon: String::new(),
    }
}

#[test]
fn classifies_verified_legacy_msi_families_and_refuses_service_or_desktop_only_swap() {
    let base = LegacyInventory::default();
    let decision = classify_legacy(&base);
    assert_eq!(decision.discovery, LegacyDiscovery::NoInstall);
    assert_eq!(decision.required_flow, "I01");
    assert!(!decision.can_auto_migrate);

    let dir = r"C:\Users\tester\AppData\Local\Programs\LocalReel";
    let files = [
        "localreel.exe",
        "localreel-desktop.exe",
        "desktop/LocalReel.exe",
    ];
    let mut inventory = LegacyInventory {
        uninstall_entries: vec![entry(
            "0.5.6",
            "{8CCA3C20-CAA8-41E8-85D7-DEA4957C97AA}",
            localreel_lifecycle::legacy::LEGACY_UPGRADE_CODE,
            dir,
        )],
        install_dirs: vec![desktop_dir(dir, &files)],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::LegacySingleMsiDesktop);
    assert_eq!(decision.required_flow, "M01");
    assert!(decision.can_auto_migrate);
    assert_eq!(decision.detected_version.as_deref(), Some("0.5.6"));
    assert!(decision.preserve.iter().any(|item| item == "progress"));

    // Same entry but only the server component: a service install is not taken over.
    inventory.install_dirs = vec![desktop_dir(dir, &["localreel.exe"])];
    let decision = classify_legacy(&inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::ServiceOnly);
    assert_eq!(decision.required_flow, "M04");
    assert!(!decision.can_auto_migrate);

    // Dedicated old desktop MSI family.
    let desktop_inventory = LegacyInventory {
        uninstall_entries: vec![entry(
            "0.5.6",
            "{AF983D21-8E4A-4113-8131-D8D7B98A80F7}",
            localreel_lifecycle::legacy::LEGACY_DESKTOP_UPGRADE_CODE,
            dir,
        )],
        install_dirs: vec![desktop_dir(dir, &files)],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&desktop_inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::LegacyDesktopMsi);
    assert_eq!(decision.required_flow, "M01");
    assert!(decision.can_auto_migrate);
}

#[test]
fn classifies_self_setup_services_data_only_and_unknown_residual() {
    let dir = r"C:\Users\tester\AppData\Local\Programs\LocalReel";
    let self_files = [
        "localreel.exe",
        "localreel-setup.exe",
        "desktop/LocalReel.exe",
    ];

    // Verified self-made setup can auto-migrate.
    let mut inventory = LegacyInventory {
        install_dirs: vec![desktop_dir(dir, &self_files)],
        ..LegacyInventory::default()
    };
    inventory.install_dirs[0].self_setup_verified = true;
    let decision = classify_legacy(&inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::LegacySelfSetup);
    assert_eq!(decision.required_flow, "M01");
    assert!(decision.can_auto_migrate);

    // Without proof of the old uninstaller, manual handling only.
    inventory.install_dirs[0].self_setup_verified = false;
    let decision = classify_legacy(&inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::UnknownResidual);
    assert_eq!(decision.required_flow, "M06");
    assert!(!decision.can_auto_migrate);

    // Server service / ZIP is never taken over.
    let service_inventory = LegacyInventory {
        services: vec![ServiceProbe {
            name: "LocalReelServer".into(),
            display_name: "LocalReel Server".into(),
            binary_path: "C:/srv/localreel.exe".into(),
            running: true,
        }],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&service_inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::ServiceOnly);
    assert_eq!(decision.required_flow, "M04");
    assert!(!decision.can_auto_migrate);
    assert!(!decision.stop_running_required);

    // Existing data without a program is a restore prompt, not an install.
    let data_inventory = LegacyInventory {
        data_roots: vec![localreel_lifecycle::legacy::DataRootProbe {
            path: r"C:\Users\tester\AppData\Local\LocalReel".into(),
            exists: true,
            is_reparse: false,
            database_present: true,
            database_bytes: 1024,
            profiles: vec!["alice".into()],
        }],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&data_inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::DataOnly);
    assert_eq!(decision.required_flow, "R04");
    assert!(!decision.can_auto_migrate);

    // Residual markers without a recognised product need manual diagnosis.
    let residual = LegacyInventory {
        markers: vec!["residual-uninstall-key".into()],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&residual);
    assert_eq!(decision.discovery, LegacyDiscovery::UnknownResidual);
    assert_eq!(decision.required_flow, "M06");
}

#[test]
fn machine_wide_duplicates_and_running_processes_are_flagged() {
    let dir = r"C:\Program Files\LocalReel";
    let files = ["localreel.exe", "desktop/LocalReel.exe"];
    let mut machine_entry = entry(
        "0.5.6",
        "{8CCA3C20-CAA8-41E8-85D7-DEA4957C97AA}",
        localreel_lifecycle::legacy::LEGACY_UPGRADE_CODE,
        dir,
    );
    machine_entry.scope = "machine".into();
    let inventory = LegacyInventory {
        uninstall_entries: vec![machine_entry],
        install_dirs: vec![desktop_dir(dir, &files)],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::UnknownResidual);
    assert_eq!(decision.required_flow, "M06");
    assert!(!decision.can_auto_migrate);

    let dir2 = r"C:\Users\tester\AppData\Local\Programs\LocalReel";
    let duplicate_inventory = LegacyInventory {
        uninstall_entries: vec![
            entry(
                "0.5.6",
                "{11111111-1111-1111-1111-111111111111}",
                localreel_lifecycle::legacy::LEGACY_UPGRADE_CODE,
                dir2,
            ),
            entry(
                "0.5.5",
                "{22222222-2222-2222-2222-222222222222}",
                localreel_lifecycle::legacy::LEGACY_DESKTOP_UPGRADE_CODE,
                dir2,
            ),
        ],
        install_dirs: vec![desktop_dir(dir2, &files)],
        running_processes: vec!["localreel.exe".into()],
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&duplicate_inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::UnknownResidual);
    assert_eq!(decision.required_flow, "M06");
    assert!(decision.stop_running_required);

    // A new-contract installation identity is recognised before any old entry.
    let identity = InstallIdentity {
        schema: 1,
        install_id: "11111111-2222-4333-8444-555555555555".into(),
        product: "localreel".into(),
        channel: "stable".into(),
        scope: "user".into(),
        arch: current_arch().into(),
        install_root: dir2.into(),
        data_root_id: "local-default".into(),
        shortcut: false,
        packaged_version: "0.6.0".into(),
    };
    let new_inventory = LegacyInventory {
        new_identity: Some(identity),
        uninstall_entries: duplicate_inventory.uninstall_entries.clone(),
        ..LegacyInventory::default()
    };
    let decision = classify_legacy(&new_inventory);
    assert_eq!(decision.discovery, LegacyDiscovery::NewInstall);
    assert_eq!(decision.required_flow, "I05");
}
