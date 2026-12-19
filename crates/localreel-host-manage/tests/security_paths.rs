//! T18/18ar F1 regression tests: `stage`/`install` path-safety.
//!
//! A package manifest version used to be interpolated directly into file names
//! under `<install_root>/packages/<id>/`, so a version such as
//! `./../../../escape` could write outside the install root. These tests build
//! raw packages (deliberately bypassing `pack`, which now refuses unsafe
//! manifests) and assert that:
//!
//! * unsafe ids/versions are rejected by `stage` for both signed and unsigned
//!   packages, with no file created or left behind;
//! * `install` rejects unsafe request coordinates and tampered/mismatched
//!   sidecar metadata, and re-validates the staged package manifest;
//! * safe versions (including semver `+build` metadata) still stage/install.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use localreel_host_manage::config::HostPaths;
use localreel_host_manage::manager::HostManager;
use localreel_host_manage::HostError;
use serde_json::{json, Value};

const SEED: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const PUBLISHER: &str = "fixture-publisher";

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Build a minimal stored (uncompressed) ZIP archive. Used only to create
/// deliberately malformed packages that `pack` refuses to produce.
fn raw_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let name_bytes = name.as_bytes();
        let size = data.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Raw package with arbitrary (possibly unsafe) `version`; optionally signed.
fn raw_package(
    root: &Path,
    file_name: &str,
    version: &str,
    sign: bool,
) -> (PathBuf, String, String) {
    let manifest = json!({
        "id": "fixture",
        "name": "fixture",
        "version": version,
        "api_version": localreel_plugin::API_VERSION,
        "kind": "storage",
        "entry": {"program": "bin/plugin-fixture.exe", "args": [], "transport": "stdio"},
        "permissions": [],
        "capabilities": []
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let bytes = raw_zip(&[
        ("manifest.json", manifest_bytes.as_slice()),
        ("bin/plugin-fixture.exe", b"fixture"),
    ]);
    let path = root.join(file_name);
    fs::write(&path, bytes).unwrap();
    if sign {
        let (public_key, signature) = localreel_plugin::sign_package(&path, SEED).unwrap();
        (path, public_key, signature)
    } else {
        (path, String::new(), String::new())
    }
}

fn write_config(data: &Path, publisher_id: &str, public_key: &str) {
    fs::create_dir_all(data).unwrap();
    let config = format!(
        "# operator comment\n[data]\ndir = \"{}\"\n\n[[publishers]]\nid = \"{publisher_id}\"\npublic_key = \"{public_key}\"\n",
        data.to_string_lossy().replace('\\', "/")
    );
    fs::write(data.join("localreel.toml"), config).unwrap();
}

fn open_manager(data: &Path) -> HostManager {
    HostManager::open(HostPaths::new(data, None, None)).unwrap()
}

fn snapshot(root: &Path) -> BTreeSet<PathBuf> {
    fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            out.insert(path.clone());
            if path.is_dir() {
                walk(&path, out);
            }
        }
    }
    let mut out = BTreeSet::new();
    out.insert(root.to_path_buf());
    walk(root, &mut out);
    out
}

fn assert_rejected_without_writes(
    root: &Path,
    before: &BTreeSet<PathBuf>,
    result: Result<(), HostError>,
    context: &str,
) {
    assert!(result.is_err(), "{context}: expected rejection");
    let snapshot_after = snapshot(root);
    assert_eq!(
        &snapshot_after, before,
        "{context}: rejected operation must not create or delete any file"
    );
    for escape in [
        "escape.lrplug",
        "escape.json",
        "data/escape.lrplug",
        "data/escape.json",
        "data/plugins/escape.lrplug",
    ] {
        assert!(
            !root.join(escape).exists(),
            "{context}: escape path {} must not exist",
            escape
        );
    }
}

#[test]
fn stage_rejects_unsafe_versions_for_unsigned_and_signed_packages() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (_, public_key, _) = raw_package(dir.path(), "safe-probe.lrplug", "0.1.0", true);
    write_config(&data, PUBLISHER, &public_key);
    let manager = open_manager(&data);

    let unsafe_versions = [
        "./../../../escape",
        "../escape",
        "../../escape",
        "a/b",
        "a\\b",
        "./0.2.0",
        "..",
        ".",
        ".../..",
        "/abs",
        "C:\\evil",
        "C:evil",
        "0.2.0.",
    ];
    for (index, version) in unsafe_versions.iter().enumerate() {
        for signed in [false, true] {
            let file_name = format!("malicious-{index}-{signed}.lrplug");
            let (package, _, signature) = raw_package(dir.path(), &file_name, version, signed);
            let before = snapshot(dir.path());
            let result = manager.stage(
                &package,
                signed.then_some(PUBLISHER),
                signed.then_some(signature.as_str()),
                None,
            );
            let label = format!("version {version:?} signed={signed}");
            assert_rejected_without_writes(dir.path(), &before, result.map(|_| ()), &label);
            let error = manager
                .stage(
                    &package,
                    signed.then_some(PUBLISHER),
                    signed.then_some(signature.as_str()),
                    None,
                )
                .unwrap_err();
            assert!(
                matches!(error, HostError::InvalidInput(_)),
                "{label}: expected invalid_input, got {error:?}"
            );
            assert!(
                error.code() == "invalid_input",
                "{label}: stable error code must be invalid_input"
            );
        }
    }

    // Safe semver versions, including `+build` metadata, still stage under the
    // install root with the original version as the file name.
    for version in ["0.1.0+build.7", "0.1.0_build", "1.0.0-beta.1"] {
        let file_name = format!("safe-{}.lrplug", version.replace('+', "_"));
        let (package, _, signature) = raw_package(dir.path(), &file_name, version, true);
        let staged = manager
            .stage(&package, Some(PUBLISHER), Some(&signature), None)
            .unwrap_or_else(|error| panic!("safe version {version:?} must stage: {error}"));
        assert_eq!(staged.version, version);
        let staged_path = PathBuf::from(&staged.staged_path);
        assert!(staged_path.is_file());
        assert!(staged_path.starts_with(data.join("plugins").join("packages").join("fixture")));
        assert!(staged_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == format!("{version}.lrplug")));
        assert!(Path::new(&staged.metadata_path).is_file());
    }
}

#[test]
fn install_rejects_tampered_sidecars_unsafe_ids_and_manifest_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (safe_package, public_key, safe_signature) =
        raw_package(dir.path(), "safe.lrplug", "0.1.0", true);
    write_config(&data, PUBLISHER, &public_key);
    let mut manager = open_manager(&data);

    // Install request coordinates are validated before any path is touched.
    for (id, version) in [
        ("fixture", "./../../../escape"),
        ("fixture", "../escape"),
        ("fixture", "a/b"),
        ("../evil", "0.1.0"),
        ("fixture", ""),
    ] {
        let before = snapshot(dir.path());
        let result = manager.install(id, version).map(|_| ());
        assert_rejected_without_writes(
            dir.path(),
            &before,
            result,
            &format!("install id={id:?} version={version:?}"),
        );
    }

    let staged = manager
        .stage(&safe_package, Some(PUBLISHER), Some(&safe_signature), None)
        .unwrap();
    let metadata_path = PathBuf::from(&staged.metadata_path);
    let good_metadata = fs::read(&metadata_path).unwrap();
    let config_path = data.join("localreel.toml");
    let config_before = fs::read(&config_path).unwrap();

    // Unsafe or mismatched sidecar coordinates must be rejected without
    // touching config or writing outside the install root.
    let tampered: Vec<(&str, Value)> = vec![
        ("unsafe version", json!("./../../../escape")),
        ("unsafe id", json!("../evil")),
        ("safe but mismatched version", json!("0.2.0")),
        ("safe but mismatched id", json!("other")),
    ];
    for (label, replacement) in tampered {
        let mut metadata: Value = serde_json::from_slice(&good_metadata).unwrap();
        if label.contains("version") {
            metadata["version"] = replacement;
        } else {
            metadata["id"] = replacement;
        }
        fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
        let before = snapshot(dir.path());
        let result = manager.install("fixture", "0.1.0").map(|_| ());
        assert_rejected_without_writes(dir.path(), &before, result, label);
        assert_eq!(
            fs::read(&config_path).unwrap(),
            config_before,
            "{label}: config must stay untouched"
        );
    }

    // Signed raw package with an unsafe manifest version, placed under a safe
    // staged file name ("disguised as 0.2.0"): install must inspect the staged
    // package manifest, not just trust the sidecar.
    let (malicious, _, malicious_signature) =
        raw_package(dir.path(), "malicious-0.2.0.lrplug", "./0.2.0", true);
    let staged_dir = data.join("plugins").join("packages").join("fixture");
    fs::create_dir_all(&staged_dir).unwrap();
    let disguised = staged_dir.join("0.2.0.lrplug");
    fs::copy(&malicious, &disguised).unwrap();
    let digest = localreel_plugin::digest(&disguised).unwrap();
    let disguised_meta = json!({
        "id": "fixture",
        "version": "0.2.0",
        "sha256": digest,
        "publisher": PUBLISHER,
        "signature": malicious_signature,
        "signature_verified": true,
        "staged_at": 1,
    });
    fs::write(
        staged_dir.join("0.2.0.json"),
        serde_json::to_vec(&disguised_meta).unwrap(),
    )
    .unwrap();
    let before = snapshot(dir.path());
    let disguised_result = manager.install("fixture", "0.2.0");
    let error =
        disguised_result.expect_err("unsafe manifest version disguised as 0.2.0 must be rejected");
    assert!(
        matches!(error, HostError::InvalidInput(_)),
        "expected invalid_input for disguised unsafe manifest, got {error:?}"
    );
    assert_eq!(
        snapshot(dir.path()),
        before,
        "disguised manifest rejection must not write anything"
    );
    assert_eq!(fs::read(&config_path).unwrap(), config_before);
    assert!(!fs::read_to_string(&config_path)
        .unwrap()
        .contains("plugins"));

    // Restoring the sidecar lets the safe package install again (no false
    // rejection) and a real package with safe version installs.
    fs::write(&metadata_path, &good_metadata).unwrap();
    let installed = manager.install("fixture", "0.1.0").unwrap();
    assert!(installed.installed);
    assert_eq!(installed.id, "fixture");
    assert_eq!(installed.version, "0.1.0");
    assert!(!installed.restarted);
    assert_eq!(installed.state, None);
    assert!(fs::read_to_string(&config_path)
        .unwrap()
        .contains("0.1.0.lrplug"));
}

#[test]
fn uninstall_rejects_unsafe_ids() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    write_config(&data, PUBLISHER, "00");
    let mut manager = open_manager(&data);
    for id in ["../fixture", "a/b", "..", "./x", ""] {
        let before = snapshot(dir.path());
        let error = manager
            .uninstall(id)
            .expect_err("unsafe uninstall id must be rejected");
        assert!(
            matches!(error, HostError::InvalidInput(_)),
            "id {id:?}: {error:?}"
        );
        assert_eq!(snapshot(dir.path()), before);
    }
}

#[test]
fn cli_stage_rejects_traversal_version_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (_, public_key, _) = raw_package(dir.path(), "safe-probe.lrplug", "0.1.0", true);
    write_config(&data, PUBLISHER, &public_key);
    let (malicious, _, _) = raw_package(
        dir.path(),
        "cli-malicious.lrplug",
        "./../../../escape",
        false,
    );
    let before = snapshot(dir.path());
    let output = Command::new(env!("CARGO_BIN_EXE_localreel-host-manage"))
        .arg("--data-dir")
        .arg(&data)
        .arg("stage")
        .arg(&malicious)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "CLI stage of traversal version must fail; stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: Value = serde_json::from_str(stderr.trim()).unwrap_or_else(|error| {
        panic!("CLI error must be JSON ({error}): {stderr}");
    });
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"]["code"], "invalid_input", "{stderr}");
    assert_eq!(
        snapshot(dir.path()),
        before,
        "CLI stage rejection must not create any file"
    );
}
