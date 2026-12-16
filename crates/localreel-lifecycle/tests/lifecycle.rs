use std::fs;
use std::path::{Path, PathBuf};

use localreel_lifecycle::lock::MaintenanceLock;
use localreel_lifecycle::{
    ApplyOptions, FaultPoint, Installation, JournalPhase, LifecycleError, RecoveryAction,
};
use tempfile::TempDir;

fn fixture_dir() -> TempDir {
    // macOS exposes its temp directory through /var -> /private/var. Resolve
    // the system prefix only, so production checks still reject fixture links.
    let base = std::env::temp_dir();
    #[cfg(target_os = "macos")]
    let base = base.canonicalize().unwrap();
    TempDir::new_in(base).unwrap()
}

fn write_payload(root: &Path, version: &str) {
    fs::create_dir_all(root.join("web")).unwrap();
    fs::write(
        root.join("localreel.exe"),
        format!("fake desktop {version}"),
    )
    .unwrap();
    fs::write(
        root.join("web").join("index.html"),
        format!("<html><body>{version}</body></html>"),
    )
    .unwrap();
    fs::write(root.join("payload.dat"), format!("payload {version}")).unwrap();
}

fn package(root: &Path, name: &str, version: &str) -> PathBuf {
    let source = root.join(format!("source-{name}"));
    write_payload(&source, version);
    let out = root.join(format!("package-{name}"));
    Installation::build_package(&source, &out, version, "stable", "localreel.exe").unwrap();
    out
}

fn options(fault: Option<FaultPoint>) -> ApplyOptions {
    ApplyOptions {
        shortcut: false,
        data_root_id: "test-data".into(),
        fail_health: false,
        fault,
    }
}

fn active_version(installation: &Installation) -> String {
    installation
        .status()
        .unwrap()
        .active
        .unwrap()
        .current
        .version
}

#[test]
fn setup_never_locks_an_unowned_journal_or_damaged_identity() {
    let temp = fixture_dir();
    let root = temp.path().join("unknown");
    let install = Installation::open(&root).unwrap();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("journal.json"), b"invalid").unwrap();
    assert!(install.recover_for_setup().is_err());
    assert!(!state.join("maintenance.lock").exists());
    assert!(!root.join("releases").exists());
    let owned = Installation::open(&temp.path().join("owned")).unwrap();
    let pkg = package(temp.path(), "sample", "1.0.0");
    assert!(owned
        .apply(&pkg, &options(Some(FaultPoint::AfterActiveSwitch)))
        .is_err());
    let journal = fs::read(owned.root().join("state/journal.json")).unwrap();
    fs::write(state.join("journal.json"), &journal).unwrap();
    assert!(install.recover_for_setup().is_err());
    fs::write(state.join("identity.json"), b"{}").unwrap();
    assert!(install.recover_for_setup().is_err());
    assert!(!state.join("maintenance.lock").exists());
    assert_eq!(fs::read(state.join("journal.json")).unwrap(), journal);
    owned.recover_for_setup().unwrap();
}

#[cfg(unix)]
#[test]
fn state_file_links_are_refused_before_any_write() {
    let temp = fixture_dir();
    let root = temp.path().join("install");
    fs::create_dir_all(root.join("state")).unwrap();
    let outside = temp.path().join("keep");
    fs::write(&outside, b"keep").unwrap();
    for name in [
        "desktop.lock",
        "maintenance.lock",
        "journal.json",
        "identity.json",
    ] {
        let link = root.join("state").join(name);
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(Installation::open(&root).is_err());
        fs::remove_file(link).unwrap();
    }
    assert_eq!(fs::read(outside).unwrap(), b"keep");
}

#[test]
fn fresh_install_upgrade_and_resolve() {
    let temp = fixture_dir();
    let install_root = temp.path().join("program");
    let data_root = temp.path().join("data");
    fs::create_dir_all(&data_root).unwrap();
    fs::write(data_root.join("library.db"), "user data must survive").unwrap();

    let pkg_v1 = package(temp.path(), "v1", "1.0.0");
    let pkg_v2 = package(temp.path(), "v2", "2.0.0");
    let installation = Installation::open(&install_root).unwrap();

    let outcome = installation.apply(&pkg_v1, &options(None)).unwrap();
    assert_eq!(outcome.operation, "install");
    assert_eq!(outcome.version, "1.0.0");
    let entry = installation.resolve_active_entry().unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), "fake desktop 1.0.0");
    let status = installation.status().unwrap();
    assert!(status.installed);
    assert!(status.active_release_valid);
    assert!(status.pending_transaction.is_none());
    assert_eq!(status.active.as_ref().unwrap().data_generation, "gen-1");
    let identity = status.identity.as_ref().unwrap();
    assert_eq!(identity.packaged_version, "1.0.0");
    assert_eq!(
        identity.install_id,
        status.active.as_ref().unwrap().install_id
    );
    assert!(!identity.shortcut);

    let outcome = installation.apply(&pkg_v2, &options(None)).unwrap();
    assert_eq!(outcome.operation, "upgrade");
    assert_eq!(outcome.version, "2.0.0");
    assert_eq!(outcome.previous_good.as_deref(), Some("1.0.0"));
    let status = installation.status().unwrap();
    assert!(status.active_release_valid);
    assert_eq!(status.active.as_ref().unwrap().current.version, "2.0.0");
    assert_eq!(
        status
            .active
            .as_ref()
            .unwrap()
            .previous_good
            .as_ref()
            .unwrap()
            .version,
        "1.0.0"
    );
    assert_eq!(status.active.as_ref().unwrap().data_generation, "gen-1");
    assert_eq!(status.identity.as_ref().unwrap().packaged_version, "2.0.0");
    assert!(status.pending_transaction.is_none());
    let entry = installation.resolve_active_entry().unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), "fake desktop 2.0.0");
    // The previous verified release stays on disk for recovery.
    let releases = install_root.join("releases");
    let directories: Vec<_> = fs::read_dir(&releases)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.path().is_dir() && !entry.file_name().to_string_lossy().starts_with('.')
        })
        .collect();
    assert_eq!(directories.len(), 2);
    assert_eq!(
        fs::read_to_string(data_root.join("library.db")).unwrap(),
        "user data must survive"
    );
}

#[test]
fn downgrade_and_same_version_different_digest_are_refused() {
    let temp = fixture_dir();
    let installation = Installation::open(&temp.path().join("program")).unwrap();
    let pkg_v2 = package(temp.path(), "v2", "2.0.0");
    let pkg_v1 = package(temp.path(), "v1", "1.0.0");
    installation.apply(&pkg_v2, &options(None)).unwrap();

    let error = installation.apply(&pkg_v1, &options(None)).unwrap_err();
    assert_eq!(error.code(), "version.regression");
    assert!(matches!(error, LifecycleError::VersionRegression { .. }));
    let status = installation.status().unwrap();
    assert_eq!(status.active.as_ref().unwrap().current.version, "2.0.0");
    assert!(status.active_release_valid);

    // Same version but different payload bytes is not a repair.
    let source = temp.path().join("source-v2-other");
    write_payload(&source, "2.0.0");
    fs::write(source.join("payload.dat"), "different bytes").unwrap();
    let other = temp.path().join("package-v2-other");
    Installation::build_package(&source, &other, "2.0.0", "stable", "localreel.exe").unwrap();
    let error = installation.apply(&other, &options(None)).unwrap_err();
    assert_eq!(error.code(), "version.same_different_digest");
    let status = installation.status().unwrap();
    assert_eq!(status.active.as_ref().unwrap().current.version, "2.0.0");
}

#[test]
fn repair_restores_missing_file_and_keeps_data_generation() {
    let temp = fixture_dir();
    let install_root = temp.path().join("program");
    let installation = Installation::open(&install_root).unwrap();
    let pkg = package(temp.path(), "v1", "1.0.0");
    installation.apply(&pkg, &options(None)).unwrap();
    let status_before = installation.status().unwrap();
    let release_dir = install_root
        .join("releases")
        .join(&status_before.active.as_ref().unwrap().current.release_id);
    fs::remove_file(release_dir.join("payload.dat")).unwrap();
    assert!(installation
        .status()
        .unwrap()
        .active_release_error
        .is_some());
    // damage another file to make sure repair copies it too
    fs::write(release_dir.join("web").join("index.html"), "corrupt").unwrap();

    let outcome = installation.apply(&pkg, &options(None)).unwrap();
    assert_eq!(outcome.operation, "repair");
    let status = installation.status().unwrap();
    assert!(status.active_release_valid);
    assert_eq!(status.active.as_ref().unwrap().data_generation, "gen-1");
    assert_eq!(
        status.active.as_ref().unwrap().current.release_id,
        status_before.active.as_ref().unwrap().current.release_id
    );
    assert_eq!(
        fs::read_to_string(release_dir.join("payload.dat")).unwrap(),
        "payload 1.0.0"
    );
    // No leftover old backup in staging.
    let staging = install_root.join("releases").join(".staging");
    if staging.exists() {
        assert_eq!(fs::read_dir(staging).unwrap().count(), 0);
    }
}

#[test]
fn every_fault_point_reports_and_recovers() {
    // Upgrades interrupted at each boundary roll back to v1, except a committed
    // journal which finalizes v2.
    let cases = [
        (FaultPoint::AfterPrepared, "1.0.0"),
        (FaultPoint::AfterReleaseRename, "1.0.0"),
        (FaultPoint::AfterActiveSwitch, "1.0.0"),
        (FaultPoint::AfterVerifyBeforeCommit, "1.0.0"),
        (FaultPoint::AfterCommit, "2.0.0"),
    ];
    for (fault, expected_after_recovery) in cases {
        let temp = fixture_dir();
        let install_root = temp.path().join("program");
        let installation = Installation::open(&install_root).unwrap();
        let pkg_v1 = package(temp.path(), "v1", "1.0.0");
        let pkg_v2 = package(temp.path(), "v2", "2.0.0");
        installation.apply(&pkg_v1, &options(None)).unwrap();

        let error = installation
            .apply(&pkg_v2, &options(Some(fault)))
            .unwrap_err();
        assert_eq!(error.code(), "test.fault_injected", "fault {fault:?}");
        let pending = installation.status().unwrap();
        assert!(
            pending.pending_transaction.is_some(),
            "journal must survive the crash at {fault:?}"
        );

        let recovered = installation.recover().unwrap();
        if expected_after_recovery == "2.0.0" {
            assert_eq!(
                recovered.action,
                RecoveryAction::FinalizedCommitted,
                "{fault:?}"
            );
        } else {
            assert_eq!(recovered.action, RecoveryAction::RolledBack, "{fault:?}");
        }
        assert_eq!(
            active_version(&installation),
            expected_after_recovery,
            "{fault:?}"
        );
        let status = installation.status().unwrap();
        assert!(status.active_release_valid, "{fault:?}");
        assert!(status.pending_transaction.is_none(), "{fault:?}");
        assert_eq!(status.active.as_ref().unwrap().data_generation, "gen-1");
        // Idempotent second recovery.
        assert_eq!(
            installation.recover().unwrap().action,
            RecoveryAction::NoPending,
            "{fault:?}"
        );
        // The next update still works after recovery.
        if expected_after_recovery == "1.0.0" {
            let pkg_v3 = package(temp.path(), "v3", "3.0.0");
            let outcome = installation.apply(&pkg_v3, &options(None)).unwrap();
            assert_eq!(outcome.version, "3.0.0", "{fault:?}");
        }
    }
}

#[test]
fn fresh_install_faults_leave_nothing_active_and_can_retry() {
    for fault in [
        FaultPoint::AfterPrepared,
        FaultPoint::AfterReleaseRename,
        FaultPoint::AfterActiveSwitch,
        FaultPoint::AfterVerifyBeforeCommit,
    ] {
        let temp = fixture_dir();
        let install_root = temp.path().join("program");
        let installation = Installation::open(&install_root).unwrap();
        let pkg = package(temp.path(), "v1", "1.0.0");
        let error = installation.apply(&pkg, &options(Some(fault))).unwrap_err();
        assert_eq!(error.code(), "test.fault_injected", "{fault:?}");
        let recovered = installation.recover().unwrap();
        assert_eq!(
            recovered.action,
            RecoveryAction::DiscardedUncommitted,
            "{fault:?}"
        );
        let status = installation.status().unwrap();
        assert!(!status.installed, "{fault:?}");
        assert!(status.identity.is_none(), "{fault:?}");
        assert!(status.active.is_none(), "{fault:?}");
        assert!(!install_root.join("releases").join("0").exists());
        // Retry after recovery succeeds.
        installation.apply(&pkg, &options(None)).unwrap();
        assert_eq!(active_version(&installation), "1.0.0");
    }
}

#[test]
fn failing_health_check_rolls_back_once_then_recovers_cleanly() {
    let temp = fixture_dir();
    let installation = Installation::open(&temp.path().join("program")).unwrap();
    let pkg_v1 = package(temp.path(), "v1", "1.0.0");
    let pkg_v2 = package(temp.path(), "v2", "2.0.0");
    installation.apply(&pkg_v1, &options(None)).unwrap();

    let mut failing = options(None);
    failing.fail_health = true;
    let error = installation.apply(&pkg_v2, &failing).unwrap_err();
    assert_eq!(error.code(), "health.failed");
    let status = installation.status().unwrap();
    assert_eq!(status.active.as_ref().unwrap().current.version, "1.0.0");
    assert!(status.active_release_valid);
    assert!(status.pending_transaction.is_none());
    assert_eq!(status.active.as_ref().unwrap().data_generation, "gen-1");
    let report: serde_json::Value = serde_json::from_slice(
        &fs::read(installation.root().join("state").join("last-recovery.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(report["action"], "rolled_back");

    // A failing version is not automatically installed again; an explicit
    // retry with a healthy package still works.
    let outcome = installation.apply(&pkg_v2, &options(None)).unwrap();
    assert_eq!(outcome.version, "2.0.0");
}

#[test]
fn lock_is_exclusive_and_released_on_drop() {
    let temp = fixture_dir();
    let state = temp.path().join("state");
    let lock = MaintenanceLock::acquire(&state).unwrap();
    let error = MaintenanceLock::acquire(&state).err().unwrap();
    assert_eq!(error.code(), "maintenance.locked");
    drop(lock);
    MaintenanceLock::acquire(&state).unwrap();
}

#[test]
fn manifest_and_package_validation_rejects_unsafe_input() {
    let temp = fixture_dir();
    let pkg = package(temp.path(), "v1", "1.0.0");

    // Extra unlisted payload is refused.
    fs::write(pkg.join("extra.bin"), "smuggled").unwrap();
    let error = Installation::read_package(&pkg).unwrap_err();
    assert_eq!(error.code(), "manifest.invalid");
    fs::remove_file(pkg.join("extra.bin")).unwrap();

    // Replaced payload is refused.
    fs::write(pkg.join("payload.dat"), "tampered").unwrap();
    let error = Installation::read_package(&pkg).unwrap_err();
    assert_eq!(error.code(), "payload.mismatch");
    fs::write(pkg.join("payload.dat"), "payload 1.0.0").unwrap();

    // Unsafe manifest path.
    let manifest_path = pkg.join("release.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["files"][0]["path"] = serde_json::Value::String("../outside".into());
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let error = Installation::read_package(&pkg).unwrap_err();
    assert_eq!(error.code(), "path.unsafe");

    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["files"][0]["path"] = serde_json::Value::String("C:/evil.exe".into());
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let error = Installation::read_package(&pkg).unwrap_err();
    assert_eq!(error.code(), "path.unsafe");
}

#[test]
fn uninstall_removes_only_owned_files_keeps_unknown_and_media() {
    let temp = fixture_dir();
    let install_root = temp.path().join("program");
    let data_root = temp.path().join("data");
    fs::create_dir_all(&data_root).unwrap();
    fs::write(data_root.join("movie.mp4"), "source media bytes").unwrap();
    fs::write(data_root.join("unknown.txt"), "user file").unwrap();

    let installation = Installation::open(&install_root).unwrap();
    let pkg_v1 = package(temp.path(), "v1", "1.0.0");
    let pkg_v2 = package(temp.path(), "v2", "2.0.0");
    installation.apply(&pkg_v1, &options(None)).unwrap();
    installation.apply(&pkg_v2, &options(None)).unwrap();
    let status = installation.status().unwrap();
    let current_dir = install_root
        .join("releases")
        .join(&status.active.as_ref().unwrap().current.release_id);
    fs::write(current_dir.join("user-note.txt"), "do not delete").unwrap();
    fs::write(
        install_root.join("releases").join("stray-file.bin"),
        "not in any manifest",
    )
    .unwrap();

    let report = installation.uninstall().unwrap();
    assert!(report.data_untouched);
    assert!(!report.removed_releases.is_empty());
    assert!(report
        .kept_unknown
        .iter()
        .any(|path| path.ends_with("user-note.txt")));
    assert!(current_dir.join("user-note.txt").is_file());
    assert!(!current_dir.join("payload.dat").exists());
    assert!(install_root
        .join("releases")
        .join("stray-file.bin")
        .is_file());
    assert!(!install_root.join("state").join("identity.json").exists());
    assert!(!install_root.join("state").join("active.json").exists());
    assert!(matches!(
        installation.uninstall().unwrap_err(),
        LifecycleError::NotInstalled(_)
    ));
    // Media and unknown data are untouched byte for byte.
    assert_eq!(
        fs::read(data_root.join("movie.mp4")).unwrap(),
        b"source media bytes".to_vec()
    );
    assert_eq!(
        fs::read_to_string(data_root.join("unknown.txt")).unwrap(),
        "user file"
    );
    // Reinstall after uninstall works.
    installation.apply(&pkg_v1, &options(None)).unwrap();
    assert_eq!(active_version(&installation), "1.0.0");
}

#[test]
fn uninstall_recovers_pending_upgrade_first() {
    let temp = fixture_dir();
    let install_root = temp.path().join("program");
    let installation = Installation::open(&install_root).unwrap();
    let pkg_v1 = package(temp.path(), "v1", "1.0.0");
    let pkg_v2 = package(temp.path(), "v2", "2.0.0");
    installation.apply(&pkg_v1, &options(None)).unwrap();
    let _ = installation
        .apply(&pkg_v2, &options(Some(FaultPoint::AfterActiveSwitch)))
        .unwrap_err();
    assert!(installation.status().unwrap().pending_transaction.is_some());
    let report = installation.uninstall().unwrap();
    assert_eq!(report.removed_releases.len(), 1);
    assert!(installation.status().unwrap().pending_transaction.is_none());
    assert!(!installation.status().unwrap().installed);
}

#[test]
fn journal_phases_are_serializable_stable_strings() {
    let value = serde_json::to_string(&JournalPhase::Verifying).unwrap();
    assert_eq!(value, "\"verifying\"");
}
