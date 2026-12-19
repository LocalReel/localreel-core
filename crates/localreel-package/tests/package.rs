//! Public tests for the unified package format, legacy read-only adapters and
//! the side-effect-free preview (T15/15a2, candidate §4.2/§4.4).

use std::io::Write;

use localreel_package::*;
use serde_json::{json, Value};

const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn file_entry(path: &str) -> Value {
    json!({ "path": path, "bytes": 1, "sha256": ZERO })
}

fn base_manifest(components: Value) -> Value {
    json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": "lr.test.mixed",
        "version": "1.0.0",
        "publisher": "lr.test",
        "name": { "en": "Test package" },
        "files": [
            file_entry("srv/plugin.exe"),
            file_entry("web/panel.js"),
            file_entry("exp/experience.json"),
            file_entry("assets/icon.svg")
        ],
        "components": components
    })
}

fn manifest_with_id(id: &str, components: Value) -> Value {
    let mut manifest = base_manifest(components);
    manifest["id"] = json!(id);
    manifest
}

fn pkg(value: Value) -> ParsedPackage {
    parse_unified_manifest(value.to_string().as_bytes()).expect("manifest parses")
}

fn manifest_error(value: Value) -> PackageError {
    parse_unified_manifest(value.to_string().as_bytes()).unwrap_err()
}

fn caps(names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|name| json!({ "name": name, "version": "1.0.0" }))
        .collect()
}

fn environment(role: &str, platform: &str, arch: &str, host_api: &str) -> Value {
    json!({
        "role": role,
        "platform": platform,
        "arch": arch,
        "host_api": host_api,
        "subject": "alice",
        "source": "local",
        "device": "device-1",
        "supported_runtimes": ["process", "declarative", "web"],
        "host_capabilities": caps(&[
            "media.read", "library.browse", "playback.prepare", "state.read", "state.write",
            "discovery.read", "history.read", "history.write", "account.read",
            "preferences.read", "preferences.write"
        ]),
        "paired_services": [],
        "installed": [],
        "grants": [],
        "preferences": {},
        "permission_decisions": { "denied": [] }
    })
}

fn env_from(value: Value) -> Environment {
    serde_json::from_value(value).expect("environment parses")
}

fn server_env() -> Environment {
    env_from(environment("server", "windows", "x64", "1.0.0"))
}

fn web_env() -> Environment {
    env_from(environment("web", "windows", "x64", "1.0.0"))
}

fn android_env() -> Environment {
    env_from(environment("android", "android", "arm64", "1.0.0"))
}

fn desktop_env() -> Environment {
    env_from(environment("desktop", "windows", "x64", "1.0.0"))
}

fn selected_ids(report: &Preview) -> Vec<&str> {
    report
        .selected
        .iter()
        .map(|selected| selected.component.as_str())
        .collect()
}

fn rejected_reason<'a>(report: &'a Preview, component: &str) -> Option<&'a str> {
    report
        .rejected
        .iter()
        .find(|entry| entry.component == component)
        .map(|entry| entry.reason.as_str())
}

fn skipped_reason<'a>(report: &'a Preview, component: &str) -> Option<&'a str> {
    report
        .skipped
        .iter()
        .find(|entry| entry.component == component)
        .map(|entry| entry.reason.as_str())
}

fn group_outcome(report: &Preview, group: &str) -> GroupOutcome {
    report
        .groups
        .iter()
        .find(|entry| entry.group == group)
        .unwrap_or_else(|| panic!("group {group} missing from report"))
        .outcome
}

fn dependency<'a>(report: &'a Preview, component: &str, capability: &str) -> &'a DependencyReport {
    report
        .dependencies
        .iter()
        .find(|entry| entry.required_by == component && entry.capability == capability)
        .unwrap_or_else(|| panic!("dependency {component}/{capability} missing"))
}

fn minimal_experience(id: &str) -> Value {
    json!({
        "schema": "localreel.experience/v1",
        "id": id,
        "api": 1
    })
}

fn mixed_components() -> Value {
    json!([
        {
            "id": "server",
            "title": { "en": "Server service" },
            "group": "service",
            "required": true,
            "roles": ["server", "desktop"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "args": ["--serve"], "transport": "http" },
            "provides": [ { "capability": "storage.provider", "version": "1.0.0" } ],
            "permissions": [ { "name": "network" }, { "name": "storage:read" } ],
            "icon": "assets/icon.svg"
        },
        {
            "id": "web-panel",
            "title": { "en": "Web panel" },
            "group": "web-ui",
            "required": true,
            "roles": ["web"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "path": "web/panel.js" },
            "requires": [
                { "capability": "library.browse", "range": "^1.0.0", "source": "local" },
                { "capability": "storage.provider", "range": "^1.0.0", "source": "any" }
            ],
            "permissions": [ { "name": "history.record" } ]
        },
        {
            "id": "lr.test.experience",
            "title": { "en": "Experience" },
            "group": "experience",
            "required": true,
            "roles": ["android"],
            "runtime": "declarative",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["android"],
            "entry": { "path": "exp/experience.json" },
            "requires": [
                { "capability": "media.read", "range": "^1.0.0", "source": "local" },
                { "capability": "state.read", "range": "^1.0.0", "source": "local" }
            ],
            "permissions": []
        }
    ])
}

// -------------------------------------------------------------- validation --

#[test]
fn unified_manifest_parses_and_reports_identity() {
    let parsed = pkg(base_manifest(mixed_components()));
    assert_eq!(parsed.format, PackageFormat::Unified);
    assert_eq!(parsed.id, "lr.test.mixed");
    assert_eq!(parsed.publisher.as_deref(), Some("lr.test"));
    assert_eq!(parsed.components.len(), 3);
    assert!(parsed.manifest.is_some());
    assert_eq!(parsed.origin(), "localreel.package/v1");
    assert_eq!(parsed.format_name(), "localreel.package");
    assert_eq!(parsed.format_version(), 1);
}

#[test]
fn unknown_fields_and_format_conflicts_are_rejected() {
    let mut value = base_manifest(mixed_components());
    value["components"][0]["surprise"] = json!(true);
    assert_eq!(manifest_error(value).code, "unknown_field");

    let mut value = base_manifest(mixed_components());
    value["format_version"] = json!(2);
    assert_eq!(manifest_error(value).code, "format_unsupported");

    let mut value = base_manifest(mixed_components());
    value["id"] = json!("Bad_ID");
    assert_eq!(manifest_error(value).code, "invalid_id");

    let mut value = base_manifest(mixed_components());
    value["publisher"] = json!("");
    assert_eq!(manifest_error(value).code, "invalid_field");

    let mut value = base_manifest(mixed_components());
    value["components"][0]["entry"]["program"] = json!("../escape.exe");
    assert_eq!(manifest_error(value).code, "unsafe_path");
}

#[test]
fn files_entries_groups_and_capabilities_are_validated() {
    let mut value = base_manifest(mixed_components());
    value["components"][0]["entry"]["program"] = json!("srv/missing.exe");
    assert_eq!(manifest_error(value).code, "entry_not_in_files");

    let mut value = base_manifest(mixed_components());
    value["files"][0]["path"] = json!("../escape");
    assert_eq!(manifest_error(value).code, "unsafe_path");

    let mut value = base_manifest(mixed_components());
    value["files"][1]["path"] = json!("srv/plugin.exe");
    assert_eq!(manifest_error(value).code, "duplicate_entry");

    let mut value = base_manifest(mixed_components());
    value["components"][1]["required"] = json!(false);
    value["components"][0]["roles"] = json!(["web"]);
    value["components"][1]["group"] = json!("service");
    assert_eq!(manifest_error(value).code, "group_required_mismatch");

    // Capability names must be dot-separated lowercase names.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["provides"][0]["capability"] = json!("Storage");
    assert_eq!(manifest_error(value).code, "capability_invalid");

    let mut value = base_manifest(mixed_components());
    value["components"][1]["requires"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "capability": "storage.provider",
            "range": "^1.0.0"
        }));
    assert_eq!(manifest_error(value).code, "invalid_field");

    // Declarative components are android/ios only and platforms must match roles.
    let mut value = base_manifest(mixed_components());
    value["components"][2]["roles"] = json!(["server"]);
    value["components"][2]["platforms"] = json!(["windows"]);
    assert_eq!(manifest_error(value).code, "invalid_field");

    let mut value = base_manifest(mixed_components());
    value["components"][2]["platforms"] = json!(["android", "ios"]);
    assert_eq!(manifest_error(value).code, "invalid_field");

    // Process interpreter/args rules.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["entry"]["interpreter"] = json!("node");
    pkg(value);
    let mut value = base_manifest(mixed_components());
    value["components"][0]["entry"]["interpreter"] = json!("../node");
    assert_eq!(manifest_error(value).code, "invalid_field");
    let mut value = base_manifest(mixed_components());
    value["components"][0]["entry"]["args"] = json!(vec!["--serve"; 33]);
    assert_eq!(manifest_error(value).code, "invalid_field");

    // Component conflicts must not target the package itself.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["conflicts"] = json!([{ "id": "lr.test.mixed", "range": "*" }]);
    assert_eq!(manifest_error(value).code, "invalid_field");

    // Icon must exist, have an image extension and stay under the limit.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["icon"] = json!("assets/missing.svg");
    assert_eq!(manifest_error(value).code, "entry_not_in_files");
    let mut value = base_manifest(mixed_components());
    value["components"][0]["icon"] = json!("srv/plugin.exe");
    assert_eq!(manifest_error(value).code, "invalid_field");
    let mut value = base_manifest(mixed_components());
    value["files"][3]["bytes"] = json!(512 * 1024 + 1);
    assert_eq!(manifest_error(value).code, "limit_exceeded");
}

#[test]
fn permission_catalog_domains_and_forbidden_names_are_enforced() {
    // `network` is a process permission and cannot be requested by a web component.
    let mut value = base_manifest(mixed_components());
    value["components"][1]["permissions"] = json!([{ "name": "network" }]);
    assert_eq!(manifest_error(value).code, "permission_domain_mismatch");

    // A process component cannot request an experience consent permission.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["permissions"] = json!([{ "name": "history.record" }]);
    assert_eq!(manifest_error(value).code, "permission_domain_mismatch");

    // Invented permissions are rejected.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["permissions"] = json!([{ "name": "everything" }]);
    assert_eq!(manifest_error(value).code, "permission_unknown");

    // Forbidden names are rejected in every domain.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["permissions"] = json!([{ "name": "process.spawn" }]);
    assert_eq!(manifest_error(value).code, "permission_forbidden");

    // Baseline permissions do not accept a scope; broker permissions do.
    let mut value = base_manifest(mixed_components());
    value["components"][0]["permissions"] = json!([{ "name": "network", "scope": { "x": 1 } }]);
    assert_eq!(manifest_error(value).code, "invalid_field");
    let mut value = base_manifest(mixed_components());
    value["components"][0]["permissions"] =
        json!([{ "name": "net.fetch", "scope": { "hosts": ["cdn.example"] } }]);
    pkg(value);
}

// ---------------------------------------------------------------- archives --

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn unified_entries() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("srv/plugin.exe", b"server".to_vec()),
        ("web/panel.js", b"panel".to_vec()),
        (
            "exp/experience.json",
            serde_json::to_vec(&minimal_experience("lr.test.experience")).unwrap(),
        ),
        ("assets/icon.svg", b"icon".to_vec()),
    ]
}

fn build_unified(entries: &[(&'static str, Vec<u8>)], manifest: &Value) -> Vec<u8> {
    let manifest_bytes = serde_json::to_vec(manifest).unwrap();
    let mut slices: Vec<(&str, &[u8])> = Vec::new();
    slices.push(("manifest.json", manifest_bytes.as_slice()));
    for (path, bytes) in entries {
        slices.push((path, bytes.as_slice()));
    }
    zip_bytes(&slices)
}

fn unified_package_with_entries() -> (Vec<u8>, Vec<(&'static str, Vec<u8>)>) {
    let entries = unified_entries();
    let files: Vec<Value> = entries
        .iter()
        .map(|(path, bytes)| {
            json!({
                "path": path,
                "bytes": bytes.len(),
                "sha256": digest_bytes(bytes)
            })
        })
        .collect();
    let mut manifest = base_manifest(mixed_components());
    manifest["files"] = json!(files);
    let zip = build_unified(&entries, &manifest);
    (zip, entries)
}

#[test]
fn archive_inspection_verifies_file_list_and_digests() {
    let (zip, _) = unified_package_with_entries();
    let parsed = inspect_bytes(&zip).unwrap();
    assert_eq!(parsed.format, PackageFormat::Unified);
    assert_eq!(parsed.digest, digest_bytes(&zip));
    assert_eq!(parsed.digest.len(), 64);

    // Missing a listed file.
    let entries = unified_entries();
    let truncated: Vec<(&str, &[u8])> = entries
        .iter()
        .filter(|(path, _)| *path != "assets/icon.svg")
        .map(|(path, bytes)| (*path, bytes.as_slice()))
        .collect();
    let manifest = parsed.manifest.clone().unwrap();
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let mut slices: Vec<(&str, &[u8])> = vec![("manifest.json", manifest_bytes.as_slice())];
    slices.extend(truncated.iter().map(|(p, b)| (*p, *b)));
    let truncated_zip = zip_bytes(&slices);
    assert_eq!(
        inspect_bytes(&truncated_zip).unwrap_err().code,
        "files_mismatch"
    );

    // Tampered file content.
    let mut tampered: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(path, bytes)| (*path, bytes.as_slice()))
        .collect();
    tampered[0].1 = b"different";
    let mut slices: Vec<(&str, &[u8])> = vec![("manifest.json", manifest_bytes.as_slice())];
    slices.extend(tampered);
    let bad = zip_bytes(&slices);
    assert_eq!(inspect_bytes(&bad).unwrap_err().code, "digest_mismatch");

    // Unsafe entry path.
    let mut unsafe_entries: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(path, bytes)| (*path, bytes.as_slice()))
        .collect();
    unsafe_entries.push(("../escape.txt", b"x"));
    let mut slices: Vec<(&str, &[u8])> = vec![("manifest.json", manifest_bytes.as_slice())];
    slices.extend(unsafe_entries);
    let bad = zip_bytes(&slices);
    assert_eq!(inspect_bytes(&bad).unwrap_err().code, "unsafe_path");

    // Missing manifest.
    let no_manifest = zip_bytes(&[("srv/plugin.exe", b"server")]);
    assert_eq!(
        inspect_bytes(&no_manifest).unwrap_err().code,
        "manifest_missing"
    );

    // Unified manifest mixed with a legacy schema marker is a conflict.
    let mut value = serde_json::to_value(&manifest).unwrap();
    value["schema"] = json!("localreel.experience/v1");
    let mixed_manifest = serde_json::to_vec(&value).unwrap();
    let mixed_zip = zip_bytes(&[("manifest.json", mixed_manifest.as_slice())]);
    assert_eq!(
        inspect_bytes(&mixed_zip).unwrap_err().code,
        "format_conflict"
    );
}

#[test]
fn declarative_documents_are_validated_without_execution() {
    // The valid archive passes.
    let (zip, _) = unified_package_with_entries();
    assert_eq!(inspect_bytes(&zip).unwrap().components.len(), 3);

    // A document that is not valid JSON is rejected.
    let mut entries = unified_entries();
    entries[2].1 = b"not json".to_vec();
    let files: Vec<Value> = entries
        .iter()
        .map(|(path, bytes)| {
            json!({ "path": path, "bytes": bytes.len(), "sha256": digest_bytes(bytes) })
        })
        .collect();
    let mut manifest = base_manifest(mixed_components());
    manifest["files"] = json!(files);
    let bad = build_unified(&entries, &manifest);
    assert_eq!(inspect_bytes(&bad).unwrap_err().code, "document_invalid");

    // A valid document with the wrong id is rejected.
    let mut entries = unified_entries();
    entries[2].1 = serde_json::to_vec(&minimal_experience("lr.test.other")).unwrap();
    let files: Vec<Value> = entries
        .iter()
        .map(|(path, bytes)| {
            json!({ "path": path, "bytes": bytes.len(), "sha256": digest_bytes(bytes) })
        })
        .collect();
    let mut manifest = base_manifest(mixed_components());
    manifest["files"] = json!(files);
    let bad = build_unified(&entries, &manifest);
    assert_eq!(
        inspect_bytes(&bad).unwrap_err().code,
        "document_id_mismatch"
    );

    // A document over 512 KiB is rejected.
    let mut entries = unified_entries();
    let mut oversized = serde_json::to_vec(&minimal_experience("lr.test.experience")).unwrap();
    oversized.resize(512 * 1024 + 1, b' ');
    entries[2].1 = oversized;
    let files: Vec<Value> = entries
        .iter()
        .map(|(path, bytes)| {
            json!({ "path": path, "bytes": bytes.len(), "sha256": digest_bytes(bytes) })
        })
        .collect();
    let mut manifest = base_manifest(mixed_components());
    manifest["files"] = json!(files);
    let bad = build_unified(&entries, &manifest);
    assert_eq!(inspect_bytes(&bad).unwrap_err().code, "limit_exceeded");
}

#[test]
fn signature_verification_matches_the_legacy_digest_scheme() {
    use ed25519_dalek::{Signer, SigningKey};

    let (zip, _) = unified_package_with_entries();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    let digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&zip)
    };
    let signature = signing.sign(&digest);
    let signature_hex: String = signature
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let public_hex: String = signing
        .verifying_key()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    verify_signature_bytes(&zip, &signature_hex, &public_hex).unwrap();
    assert_eq!(
        verify_signature_bytes(&zip, &signature_hex, &"00".repeat(32))
            .unwrap_err()
            .code,
        "signature_invalid"
    );
    assert_eq!(
        verify_signature_bytes(&zip, "00", &public_hex)
            .unwrap_err()
            .code,
        "signature_invalid"
    );
}

// ------------------------------------------------------------------- trust --

fn signed_package(seed: u8, issuer_publisher: Option<&str>) -> (Vec<u8>, String, String) {
    use ed25519_dalek::{Signer, SigningKey};

    let (mut zip, _) = unified_package_with_entries();
    if let Some(issuer) = issuer_publisher {
        // Rebuild with a different publisher in the manifest.
        let entries = unified_entries();
        let files: Vec<Value> = entries
            .iter()
            .map(|(path, bytes)| {
                json!({ "path": path, "bytes": bytes.len(), "sha256": digest_bytes(bytes) })
            })
            .collect();
        let mut manifest = base_manifest(mixed_components());
        manifest["publisher"] = json!(issuer);
        manifest["files"] = json!(files);
        zip = build_unified(&entries, &manifest);
    }
    let signing = SigningKey::from_bytes(&[seed; 32]);
    let digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&zip)
    };
    let signature = signing.sign(&digest);
    let signature_hex: String = signature
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let public_hex: String = signing
        .verifying_key()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    (zip, signature_hex, public_hex)
}

#[test]
fn trust_reports_signature_status_and_blocks_untrusted_signatures() {
    let (zip, signature, public_key) = signed_package(7, None);
    let parsed = inspect_bytes(&zip).unwrap();
    let env = server_env();

    // No trust material: reported unverified, never blocking.
    let report = preview(&parsed, &env).unwrap();
    assert_eq!(report.package.signature, SignatureStatus::Unverified);
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert!(report.blocked_reasons.is_empty());

    let trust = |publisher: &str,
                 keys: Vec<TrustedPublisherKey>,
                 signature: Option<String>,
                 now: Option<i64>| Trust {
        expected_digest: None,
        signature,
        publisher: Some(publisher.to_string()),
        keys,
        now,
    };
    let key = TrustedPublisherKey {
        publisher: "lr.test".to_string(),
        public_key: public_key.clone(),
        revoked: false,
        not_after: None,
    };

    // Verified with the matching trusted key.
    let verified = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![key.clone()],
            Some(signature.clone()),
            None,
        )),
    )
    .unwrap();
    assert_eq!(verified.package.signature, SignatureStatus::Verified);
    assert_eq!(verified.status, PreviewStatus::Applicable);

    // A malformed/incorrect signature is invalid and blocks.
    let invalid = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![key.clone()],
            Some("00".repeat(64)),
            None,
        )),
    )
    .unwrap();
    assert_eq!(invalid.package.signature, SignatureStatus::Invalid);
    assert_eq!(invalid.status, PreviewStatus::Blocked);
    assert!(invalid
        .blocked_reasons
        .contains(&"signature_invalid".to_string()));

    // No key for the publisher: key_unknown.
    let other_key = TrustedPublisherKey {
        publisher: "lr.other".to_string(),
        public_key: public_key.clone(),
        revoked: false,
        not_after: None,
    };
    let unknown = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![other_key],
            Some(signature.clone()),
            None,
        )),
    )
    .unwrap();
    assert_eq!(unknown.package.signature, SignatureStatus::KeyUnknown);
    assert!(unknown
        .blocked_reasons
        .contains(&"signature_key_unknown".to_string()));

    // Revoked key: key_revoked.
    let mut revoked_key = key.clone();
    revoked_key.revoked = true;
    let revoked = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![revoked_key],
            Some(signature.clone()),
            None,
        )),
    )
    .unwrap();
    assert_eq!(revoked.package.signature, SignatureStatus::KeyRevoked);
    assert!(revoked
        .blocked_reasons
        .contains(&"signature_key_revoked".to_string()));

    // Expired key is only expired when the evaluation time is supplied.
    let mut expired_key = key.clone();
    expired_key.not_after = Some(1_000);
    let still_active = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![expired_key.clone()],
            Some(signature.clone()),
            None,
        )),
    )
    .unwrap();
    assert_eq!(still_active.package.signature, SignatureStatus::Verified);
    let expired = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![expired_key],
            Some(signature.clone()),
            Some(2_000),
        )),
    )
    .unwrap();
    assert_eq!(expired.package.signature, SignatureStatus::KeyExpired);
    assert!(expired
        .blocked_reasons
        .contains(&"signature_key_expired".to_string()));

    // Key rotation: one revoked key and one active key that verifies.
    let mut old_key = key.clone();
    old_key.revoked = true;
    let rotated = preview_with_trust(
        &parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![old_key, key.clone()],
            Some(signature.clone()),
            None,
        )),
    )
    .unwrap();
    assert_eq!(rotated.package.signature, SignatureStatus::Verified);

    // Manifest publisher different from the expected trusted publisher.
    let (other_zip, other_signature, other_public) = signed_package(9, Some("lr.someone"));
    let other_parsed = inspect_bytes(&other_zip).unwrap();
    let other_key = TrustedPublisherKey {
        publisher: "lr.test".to_string(),
        public_key: other_public,
        revoked: false,
        not_after: None,
    };
    let mismatch = preview_with_trust(
        &other_parsed,
        &env,
        Some(&trust(
            "lr.test",
            vec![other_key],
            Some(other_signature),
            None,
        )),
    )
    .unwrap();
    assert_eq!(mismatch.status, PreviewStatus::Blocked);
    assert!(mismatch
        .blocked_reasons
        .contains(&"publisher_mismatch".to_string()));

    // A missing signature with trust material stays unverified and non-blocking.
    let unsigned = preview_with_trust(
        &parsed,
        &env,
        Some(&trust("lr.test", vec![key], None, None)),
    )
    .unwrap();
    assert_eq!(unsigned.package.signature, SignatureStatus::Unverified);
    assert_eq!(unsigned.status, PreviewStatus::Applicable);
}

#[test]
fn digest_pin_mismatch_is_a_hard_validation_failure() {
    let (zip, _) = unified_package_with_entries();
    let parsed = inspect_bytes(&zip).unwrap();
    let env = server_env();
    let digest = parsed.digest.clone();

    let ok = preview_with_trust(
        &parsed,
        &env,
        Some(&Trust {
            expected_digest: Some(digest.clone()),
            ..Trust::default()
        }),
    )
    .unwrap();
    assert_eq!(ok.package.digest, digest);

    let error = preview_with_trust(
        &parsed,
        &env,
        Some(&Trust {
            expected_digest: Some("00".repeat(32)),
            ..Trust::default()
        }),
    )
    .unwrap_err();
    assert_eq!(error.code, "digest_mismatch");
}

// ------------------------------------------------------------------ legacy --

fn old_plugin_zip(manifest: &Value, extra: &[(&str, &[u8])]) -> Vec<u8> {
    let manifest_bytes = serde_json::to_vec(manifest).unwrap();
    let mut slices: Vec<(&str, &[u8])> = vec![("manifest.json", manifest_bytes.as_slice())];
    slices.extend(extra.iter().copied());
    zip_bytes(&slices)
}

#[test]
fn legacy_plugin_manifests_are_adapted_read_only() {
    let scope = json!({ "roots": ["C:/media"] });
    let legacy = json!({
        "id": "strm",
        "name": "Strm provider",
        "version": "0.1.0",
        "api_version": "localreel.plugin/v1",
        "kind": "storage",
        "entry": { "program": "bin/plugin.exe", "args": [], "transport": "http", "runtime": "node" },
        "permissions": ["network"],
        "capabilities": [ { "name": "fs.read", "scope": scope } ]
    });
    let zip = old_plugin_zip(
        &legacy,
        &[
            ("bin/plugin.exe", b"old-binary"),
            ("assets/icon.svg", b"icon"),
        ],
    );
    let parsed = inspect_bytes(&zip).unwrap();
    assert_eq!(parsed.format, PackageFormat::LegacyPlugin);
    assert_eq!(parsed.id, "strm");
    assert_eq!(parsed.version, "0.1.0");
    assert!(parsed.publisher.is_none());
    assert_eq!(parsed.digest, digest_bytes(&zip));
    assert_eq!(parsed.origin(), "legacy.plugin/v1");
    assert_eq!(parsed.format_name(), "localreel.plugin");
    assert_eq!(parsed.components.len(), 1);
    let component = &parsed.components[0];
    // Old identity is preserved: component id == old package id, group "legacy".
    assert_eq!(component.id, "strm");
    assert_eq!(component.group, "legacy");
    assert_eq!(component.roles, vec![Role::Server, Role::Desktop]);
    assert_eq!(component.entry.interpreter.as_deref(), Some("node"));
    assert_eq!(component.provides[0].capability, "storage.provider");
    let fs_read = component
        .permissions
        .iter()
        .find(|permission| permission.name == "fs.read")
        .expect("scoped capability mapped to a permission");
    assert_eq!(fs_read.scope.as_ref(), Some(&scope));
    let names: Vec<&str> = component
        .permissions
        .iter()
        .map(|permission| permission.name.as_str())
        .collect();
    assert!(names.contains(&"network"));
    assert!(names.contains(&"storage:read"));
    assert!(names.contains(&"fs.read"));
    match &parsed.legacy {
        Some(LegacyInfo::Plugin {
            kind,
            permissions,
            capabilities,
        }) => {
            assert_eq!(kind, "storage");
            assert_eq!(
                permissions,
                &vec![
                    "fs.read".to_string(),
                    "network".to_string(),
                    "storage:read".to_string()
                ]
            );
            assert_eq!(capabilities.len(), 1);
            assert_eq!(capabilities[0].name, "fs.read");
            assert_eq!(capabilities[0].scope.as_ref(), Some(&scope));
        }
        other => panic!("unexpected legacy info: {other:?}"),
    }

    let report = preview(&parsed, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(
        report.package.format, "localreel.plugin",
        "legacy adapters report their old family"
    );
    assert_eq!(report.package.origin, "legacy.plugin/v1");
    assert_eq!(report.package.publisher, None);
    assert_eq!(
        report.package.signature,
        SignatureStatus::NotApplicableLegacy
    );
    assert_eq!(report.package.format_version, 1);
    let legacy_report = report.package.legacy.as_ref().unwrap();
    assert_eq!(legacy_report.kind, "storage");
    assert_eq!(
        legacy_report.effective_permissions,
        vec![
            "fs.read".to_string(),
            "network".to_string(),
            "storage:read".to_string()
        ]
    );
    assert_eq!(legacy_report.capabilities.len(), 1);
    assert_eq!(legacy_report.capabilities[0].scope.as_ref(), Some(&scope));
    assert_eq!(
        selected_ids(&report),
        vec!["strm"],
        "selected keeps the old identity"
    );
    assert_eq!(report.selected[0].group, "legacy");
    assert_eq!(report.selected[0].runtime, RuntimeKind::Process);
    assert_eq!(report.selected[0].match_kind, "exact");
    assert_eq!(group_outcome(&report, "legacy"), GroupOutcome::Selected);
    assert_eq!(
        report.permissions.added,
        vec![
            "fs.read".to_string(),
            "network".to_string(),
            "storage:read".to_string()
        ]
    );
    assert!(report.permissions.requires_confirmation);

    // Old packages are not applicable on Android; all components are skipped.
    let android = preview(&parsed, &android_env()).unwrap();
    assert_eq!(android.status, PreviewStatus::NotApplicable);
    assert_eq!(
        skipped_reason(&android, "strm"),
        Some("role_not_applicable")
    );
    assert_eq!(
        android.package.signature,
        SignatureStatus::NotApplicableLegacy
    );

    // Old capability scope is preserved in the permission identity: a grant
    // with the old ledger digest (materialized defaults: read_only=true) makes
    // `fs.read` existing. The old `GrantStore` persisted exactly this digest.
    let scope_digest = capability_scope_digest("fs.read", Some(&scope)).unwrap();
    assert_eq!(
        scope_digest,
        "e3f8b67080d30049008910e9c3a067079f99d5d9205dfa3af5dad131c1b8a30e"
    );
    let raw_scope_digest = digest_bytes(serde_json::to_string(&scope).unwrap().as_bytes());
    assert_ne!(scope_digest, raw_scope_digest);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["grants"] = json!([
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "strm/strm", "permission": "fs.read", "scope_digest": scope_digest },
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "strm/strm", "permission": "network" }
    ]);
    let report = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(report.permissions.existing, vec!["fs.read", "network"]);
    assert_eq!(report.permissions.added, vec!["storage:read"]);
    assert!(report.permissions.requires_confirmation);
}

fn old_experience_zip(manifest: &Value, document: &Value, resources: &[(&str, &[u8])]) -> Vec<u8> {
    let manifest_bytes = serde_json::to_vec(manifest).unwrap();
    let doc_bytes = serde_json::to_vec(document).unwrap();
    let mut slices: Vec<(&str, &[u8])> = vec![
        ("manifest.json", manifest_bytes.as_slice()),
        ("experience.json", doc_bytes.as_slice()),
    ];
    slices.extend(resources.iter().copied());
    zip_bytes(&slices)
}

fn old_experience_manifest() -> Value {
    json!({
        "schema": "localreel.experience/v1",
        "id": "lr.official.episodes",
        "version": "1.0.0",
        "kind": "experience",
        "platforms": ["android"],
        "host": { "min": "1.0.0", "max": "2.0.0" },
        "name": { "en": "Episode playback", "zh": "剧集播放" },
        "publisher": "LocalReel",
        "capabilities": ["media.read", "library.browse"],
        "permissions": ["progress.write"],
        "requires": [ { "id": "lr.official.base", "range": "^1.0.0" } ],
        "conflicts": ["lr.official.legacy"],
        "entry": "experience.json"
    })
}

#[test]
fn legacy_experience_manifests_are_adapted_read_only() {
    let legacy = old_experience_manifest();
    let doc = minimal_experience("lr.official.episodes");
    let zip = old_experience_zip(&legacy, &doc, &[]);
    let parsed = inspect_bytes(&zip).unwrap();
    assert_eq!(parsed.format, PackageFormat::LegacyExperience);
    assert_eq!(parsed.id, "lr.official.episodes");
    assert_eq!(parsed.publisher.as_deref(), Some("LocalReel"));
    assert_eq!(parsed.origin(), "legacy.experience/v1");
    assert_eq!(parsed.format_name(), "localreel.experience");
    assert_eq!(parsed.components.len(), 1);
    let component = &parsed.components[0];
    assert_eq!(component.id, "lr.official.episodes");
    assert_eq!(component.group, "legacy");
    assert_eq!(component.runtime, RuntimeKind::Declarative);
    assert_eq!(component.roles, vec![Role::Android]);
    assert_eq!(component.entry.path.as_deref(), Some("experience.json"));
    assert_eq!(component.requires.len(), 2);
    assert!(component
        .permissions
        .iter()
        .any(|permission| permission.name == "progress.write"));
    // Old conflicts are mapped to package-level conflicts.
    assert_eq!(parsed.conflicts.len(), 1);
    assert_eq!(parsed.conflicts[0].id, "lr.official.legacy");
    assert_eq!(parsed.conflicts[0].range, "*");

    let report = preview(&parsed, &android_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["lr.official.episodes"]);
    assert_eq!(report.package.format, "localreel.experience");
    assert_eq!(report.package.origin, "legacy.experience/v1");
    assert_eq!(
        report.package.signature,
        SignatureStatus::NotApplicableLegacy
    );
    let legacy_report = report.package.legacy.as_ref().unwrap();
    assert_eq!(legacy_report.kind, "experience");
    assert_eq!(
        legacy_report.requires,
        vec![LegacyDependencyReport {
            id: "lr.official.base".to_string(),
            range: "^1.0.0".to_string()
        }]
    );
    assert_eq!(
        legacy_report.conflicts,
        vec![LegacyConflictReport {
            id: "lr.official.legacy".to_string(),
            range: "*".to_string()
        }]
    );
    assert!(legacy_report.bundle.is_none());
    assert_eq!(report.permissions.added, vec!["progress.write".to_string()]);
    assert!(report.permissions.requires_confirmation);

    // Old conflicts still participate in the installed-package conflict check.
    let mut env = environment("android", "android", "arm64", "1.0.0");
    env["installed"] = json!([{
        "package": "lr.official.legacy",
        "version": "1.0.0",
        "publisher": "LocalReel",
        "components": []
    }]);
    let conflicted = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(conflicted.status, PreviewStatus::Blocked);
    assert!(conflicted.blocked_reasons.contains(&"conflict".to_string()));
    assert_eq!(conflicted.conflicts.len(), 1);
    assert_eq!(conflicted.conflicts[0].declared_by, "lr.official.episodes");
    assert_eq!(conflicted.conflicts[0].target, "lr.official.legacy");

    // Old experience with a document id mismatch is rejected read-only.
    let bad_doc = minimal_experience("lr.official.other");
    let bad_zip = old_experience_zip(&legacy, &bad_doc, &[]);
    assert_eq!(
        inspect_bytes(&bad_zip).unwrap_err().code,
        "legacy_experience_invalid"
    );

    // Mixing schema and api_version is a conflict.
    let mixed = json!({
        "schema": "localreel.experience/v1",
        "api_version": "localreel.plugin/v1",
        "id": "x", "version": "1.0.0", "kind": "experience"
    });
    let zip = zip_bytes(&[("manifest.json", mixed.to_string().as_bytes())]);
    assert_eq!(inspect_bytes(&zip).unwrap_err().code, "format_conflict");
}

#[test]
fn legacy_bundles_report_the_old_route_and_are_not_applicable() {
    let bundle_manifest = json!({
        "schema": "localreel.experience/v1",
        "id": "lr.official.set",
        "version": "1.0.0",
        "kind": "bundle",
        "platforms": ["android"],
        "host": { "min": "1.0.0", "max": "2.0.0" },
        "name": { "en": "Starter set" },
        "capabilities": ["media.read"],
        "permissions": [],
        "entry": "experience.json",
        "bundle": { "members": [
            { "id": "lr.official.episodes", "version": "1.0.0" },
            { "id": "lr.official.base", "version": "1.0.0" }
        ] }
    });
    let doc = minimal_experience("lr.official.set");
    let zip = old_experience_zip(&bundle_manifest, &doc, &[]);
    let parsed = inspect_bytes(&zip).unwrap();
    assert_eq!(
        parsed.origin(),
        "legacy.experience/v1#bundle",
        "bundle origin carries the #bundle marker"
    );
    assert!(parsed.components.is_empty());

    for env in [android_env(), server_env()] {
        let report = preview(&parsed, &env).unwrap();
        assert_eq!(report.status, PreviewStatus::NotApplicable);
        assert!(report.selected.is_empty());
        assert!(report.would_activate.is_empty());
        assert!(report.blocked_reasons.is_empty());
        assert_eq!(report.package.origin, "legacy.experience/v1#bundle");
        assert_eq!(
            report.package.signature,
            SignatureStatus::NotApplicableLegacy
        );
        let legacy = report.package.legacy.as_ref().unwrap();
        assert_eq!(legacy.kind, "bundle");
        assert_eq!(legacy.route.as_deref(), Some("experience-manager"));
        assert_eq!(
            legacy.bundle.as_ref().unwrap().members,
            vec![
                LegacyBundleMemberReport {
                    id: "lr.official.episodes".to_string(),
                    version: "1.0.0".to_string()
                },
                LegacyBundleMemberReport {
                    id: "lr.official.base".to_string(),
                    version: "1.0.0".to_string()
                }
            ]
        );
        assert!(report.groups.is_empty());
    }
}

// ----------------------------------------------------------------- preview --

fn mixed_package() -> ParsedPackage {
    pkg(base_manifest(mixed_components()))
}

#[test]
fn mixed_package_selects_one_component_per_role() {
    let package = mixed_package();

    let server = server_env();
    let report = preview(&package, &server).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["server"]);
    assert_eq!(report.would_activate, vec!["server"]);
    assert_eq!(report.environment.role, Role::Server);
    assert_eq!(report.environment.platform, "windows");
    assert_eq!(report.environment.arch, "x64");
    assert_eq!(report.environment.host_api, "1.0.0");
    assert_eq!(report.package.format, "localreel.package");
    assert_eq!(report.package.format_version, 1);
    assert_eq!(report.package.origin, "localreel.package/v1");
    assert_eq!(report.package.id, "lr.test.mixed");
    assert_eq!(report.package.version, "1.0.0");
    assert_eq!(report.package.publisher.as_deref(), Some("lr.test"));
    assert_eq!(report.package.signature, SignatureStatus::Unverified);
    assert!(report.package.legacy.is_none());
    assert_eq!(
        report.selected,
        vec![SelectedComponent {
            component: "server".to_string(),
            group: "service".to_string(),
            runtime: RuntimeKind::Process,
            match_kind: "exact".to_string(),
            required: true,
        }]
    );
    assert_eq!(
        report.permissions,
        PermissionsReport {
            added: vec!["network".to_string(), "storage:read".to_string()],
            existing: Vec::new(),
            removed: Vec::new(),
            requires_confirmation: true,
        }
    );
    assert!(report.blocked_reasons.is_empty());
    assert_eq!(
        skipped_reason(&report, "web-panel"),
        Some("role_not_applicable")
    );
    assert_eq!(
        skipped_reason(&report, "lr.test.experience"),
        Some("role_not_applicable")
    );
    assert!(report.rejected.is_empty());
    assert_eq!(report.groups.len(), 1);
    assert_eq!(
        report.groups[0],
        GroupReport {
            role: Role::Server,
            group: "service".to_string(),
            required: true,
            outcome: GroupOutcome::Selected,
            component: Some("server".to_string()),
        }
    );
    assert!(report.dependencies.is_empty());
    assert!(report.conflicts.is_empty());

    // Desktop selects the server component; the web panel is role-not-applicable.
    let report = preview(&package, &desktop_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["server"]);

    // Android selects only the declarative experience.
    let report = preview(&package, &android_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["lr.test.experience"]);
    assert_eq!(report.selected[0].runtime, RuntimeKind::Declarative);
    assert!(report.permissions.added.is_empty());
    assert!(!report.permissions.requires_confirmation);
    assert_eq!(
        dependency(&report, "lr.test.experience", "media.read").status,
        DependencyState::Satisfied
    );
    assert_eq!(
        dependency(&report, "lr.test.experience", "media.read")
            .provider_source
            .as_deref(),
        Some("host")
    );

    // Android without the required host capabilities is blocked.
    let mut bare = environment("android", "android", "arm64", "1.0.0");
    bare["host_capabilities"] = json!([]);
    let report = preview(&package, &env_from(bare)).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["missing_required_capability"]);
    assert!(report.selected.is_empty());
    assert!(report.would_activate.is_empty());
    assert!(report.permissions.added.is_empty());
    assert!(!report.permissions.requires_confirmation);
    assert_eq!(
        rejected_reason(&report, "lr.test.experience"),
        Some("missing_required_capability")
    );
    assert_eq!(
        group_outcome(&report, "experience"),
        GroupOutcome::NoMatchingVariant
    );
    assert_eq!(
        dependency(&report, "lr.test.experience", "media.read").status,
        DependencyState::Missing
    );
    assert_eq!(
        dependency(&report, "lr.test.experience", "state.read").status,
        DependencyState::Missing
    );
}

#[test]
fn web_panel_waits_for_a_storage_provider_or_a_paired_service() {
    let package = mixed_package();

    let web = web_env();
    let report = preview(&package, &web).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["missing_required_capability"]);
    assert!(report.selected.is_empty());
    assert_eq!(
        rejected_reason(&report, "web-panel"),
        Some("missing_required_capability")
    );
    assert_eq!(
        group_outcome(&report, "web-ui"),
        GroupOutcome::NoMatchingVariant
    );
    let storage = dependency(&report, "web-panel", "storage.provider");
    assert_eq!(storage.status, DependencyState::Missing);
    assert_eq!(storage.provider, None);
    assert_eq!(storage.source, "any");
    assert!(storage.required);
    // A provider exists in the package but targets another role: cross-role hint.
    let hint = storage.hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains("provider component `server` targets role `server`"),
        "unexpected hint: {hint:?}"
    );
    assert_eq!(
        dependency(&report, "web-panel", "library.browse").status,
        DependencyState::Satisfied
    );

    // A paired remote storage provider satisfies source "any" without being
    // installed locally; the provider identity comes from the snapshot.
    let mut paired = environment("web", "windows", "x64", "1.0.0");
    paired["paired_services"] = json!([{
        "provider": "remote.pc",
        "capability": "storage.provider",
        "version": "1.0.0"
    }]);
    let report = preview(&package, &env_from(paired)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["web-panel"]);
    assert_eq!(report.permissions.added, vec!["history.record".to_string()]);
    assert!(report.permissions.requires_confirmation);
    let storage = dependency(&report, "web-panel", "storage.provider");
    assert_eq!(storage.status, DependencyState::Satisfied);
    assert_eq!(storage.provider.as_deref(), Some("remote.pc"));
    assert_eq!(storage.provider_source.as_deref(), Some("paired"));
    assert!(storage.hint.is_none());

    // An old flat installed provider also satisfies it.
    let mut installed = environment("web", "windows", "x64", "1.0.0");
    installed["installed"] = json!([{
        "id": "lr.storage",
        "version": "1.0.0",
        "provides": [{ "capability": "storage.provider", "version": "1.0.0" }]
    }]);
    let report = preview(&package, &env_from(installed)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    let storage = dependency(&report, "web-panel", "storage.provider");
    assert_eq!(storage.provider.as_deref(), Some("lr.storage"));
    assert_eq!(storage.provider_source.as_deref(), Some("local/installed"));

    // Candidate installed form: only active components provide capabilities.
    let mut installed = environment("web", "windows", "x64", "1.0.0");
    installed["installed"] = json!([
        {
            "package": "lr.storage",
            "version": "1.0.0",
            "publisher": "lr.storage",
            "legacy": "plugin/v1",
            "components": [
                { "id": "storage", "active": true,
                  "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] },
                { "id": "inactive", "active": false,
                  "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] }
            ]
        },
        {
            "package": "lr.other",
            "version": "1.0.0",
            "components": [
                { "id": "off", "active": false,
                  "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] }
            ]
        }
    ]);
    let report = preview(&package, &env_from(installed)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    let storage = dependency(&report, "web-panel", "storage.provider");
    assert_eq!(storage.provider.as_deref(), Some("lr.storage/storage"));
    assert_eq!(storage.provider_source.as_deref(), Some("local/installed"));
    assert_eq!(storage.candidates, Vec::<String>::new());

    // A host API outside the declared range blocks the required group.
    let too_new = env_from(environment("server", "windows", "x64", "3.0.0"));
    let report = preview(&package, &too_new).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["no_matching_variant"]);
    assert_eq!(
        rejected_reason(&report, "server"),
        Some("host_api_unsatisfied")
    );
    assert_eq!(skipped_reason(&report, "server"), None);
    assert_eq!(
        group_outcome(&report, "service"),
        GroupOutcome::NoMatchingVariant
    );
    assert_eq!(
        skipped_reason(&report, "web-panel"),
        Some("role_not_applicable")
    );
}

fn variant_package(ambiguous: bool) -> ParsedPackage {
    let mut components = vec![
        json!({
            "id": "decoder-x64",
            "group": "decoder",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "media.decode.h264", "version": "1.0.0" } ],
            "arch": ["x64"]
        }),
        json!({
            "id": "decoder-arm64",
            "group": "decoder",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "media.decode.h264", "version": "1.0.0" } ],
            "arch": ["arm64"]
        }),
        json!({
            "id": "decoder-generic",
            "group": "decoder",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "media.decode.h264", "version": "1.0.0" } ]
        }),
    ];
    if ambiguous {
        components.push(json!({
            "id": "decoder-x64-b",
            "group": "decoder",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "media.decode.h264", "version": "1.0.0" } ],
            "arch": ["x64"]
        }));
    }
    pkg(manifest_with_id("lr.test.decoder", json!(components)))
}

#[test]
fn architecture_variants_pick_exact_then_generic_and_detect_ambiguity() {
    let package = variant_package(false);
    let x64 = server_env();
    let report = preview(&package, &x64).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["decoder-x64"]);
    assert_eq!(report.selected[0].match_kind, "exact");
    assert_eq!(
        rejected_reason(&report, "decoder-arm64"),
        Some("arch_unsupported")
    );
    assert_eq!(
        rejected_reason(&report, "decoder-generic"),
        Some("lower_specificity")
    );
    assert_eq!(group_outcome(&report, "decoder"), GroupOutcome::Selected);

    // x86 has no specific variant: the generic variant is a fallback.
    let x86 = env_from(environment("server", "windows", "x86", "1.0.0"));
    let report = preview(&package, &x86).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["decoder-generic"]);
    assert_eq!(report.selected[0].match_kind, "fallback");
    assert_eq!(
        rejected_reason(&report, "decoder-x64"),
        Some("arch_unsupported")
    );
    assert_eq!(
        rejected_reason(&report, "decoder-arm64"),
        Some("arch_unsupported")
    );

    // A lone generic variant is an exact match, not a fallback.
    let generic_only = pkg(manifest_with_id(
        "lr.test.generic",
        json!([{
            "id": "decoder",
            "group": "decoder",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
        }]),
    ));
    let report = preview(&generic_only, &x86).unwrap();
    assert_eq!(selected_ids(&report), vec!["decoder"]);
    assert_eq!(report.selected[0].match_kind, "exact");

    // Two tied x64 variants: ambiguous, nothing activates.
    let ambiguous = variant_package(true);
    let report = preview(&ambiguous, &x64).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["ambiguous_candidates"]);
    assert!(report.selected.is_empty());
    assert_eq!(
        rejected_reason(&report, "decoder-x64"),
        Some("ambiguous_candidates")
    );
    assert_eq!(
        rejected_reason(&report, "decoder-x64-b"),
        Some("ambiguous_candidates")
    );
    assert_eq!(
        rejected_reason(&report, "decoder-generic"),
        Some("lower_specificity")
    );
    assert_eq!(
        group_outcome(&report, "decoder"),
        GroupOutcome::AmbiguousCandidates
    );

    // With x86, only the generic variant is eligible; no ambiguity.
    let report = preview(&ambiguous, &x86).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["decoder-generic"]);
    assert_eq!(report.selected[0].match_kind, "fallback");
}

#[test]
fn optional_groups_degrade_without_blocking_required_groups() {
    let manifest = base_manifest(json!([
        {
            "id": "backend",
            "group": "backend",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "storage.provider", "version": "1.2.0" } ],
            "permissions": [ { "name": "storage:read" }, { "name": "net.fetch", "scope": { "hosts": ["cdn.example"] } } ]
        },
        {
            "id": "panel",
            "group": "panel",
            "required": true,
            "roles": ["web"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "path": "web/panel.js" },
            "requires": [ { "capability": "library.browse", "range": "^1.0.0", "source": "local" } ],
            "permissions": [ { "name": "history.record" } ]
        },
        {
            "id": "theme",
            "group": "theme",
            "required": false,
            "roles": ["web"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "path": "web/panel.js" },
            "requires": [ { "capability": "ui.theme.pack", "range": "^1.0.0", "source": "local" } ],
            "permissions": []
        }
    ]));
    let package = pkg(manifest);

    // Server: selects backend.
    let report = preview(&package, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["backend"]);
    assert_eq!(
        report.permissions.added,
        vec!["net.fetch".to_string(), "storage:read".to_string()]
    );
    assert!(report.permissions.requires_confirmation);

    // Web: required panel is satisfied; optional theme lacks ui.theme.pack and
    // degrades without blocking.
    let report = preview(&package, &web_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["panel"]);
    assert_eq!(report.permissions.added, vec!["history.record".to_string()]);
    assert!(report.blocked_reasons.is_empty());
    assert_eq!(
        skipped_reason(&report, "theme"),
        Some("optional_group_unavailable")
    );
    assert_eq!(
        rejected_reason(&report, "theme"),
        Some("missing_required_capability")
    );
    assert_eq!(
        group_outcome(&report, "theme"),
        GroupOutcome::OptionalGroupUnavailable
    );
    let theme_dep = dependency(&report, "theme", "ui.theme.pack");
    assert_eq!(theme_dep.status, DependencyState::Missing);
    assert!(theme_dep.required);

    // An optional dependency on a selected component is only a warning.
    let manifest = base_manifest(json!([
        {
            "id": "panel",
            "group": "panel",
            "required": true,
            "roles": ["web"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "path": "web/panel.js" },
            "requires": [
                { "capability": "library.browse", "range": "^1.0.0", "source": "local" },
                { "capability": "ui.theme.pack", "range": "^1.0.0", "optional": true, "source": "local" }
            ]
        }
    ]));
    let report = preview(&pkg(manifest), &web_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["panel"]);
    let theme_dep = dependency(&report, "panel", "ui.theme.pack");
    assert_eq!(theme_dep.status, DependencyState::OptionalDependencyMissing);
    assert!(!theme_dep.required);
    assert!(report.blocked_reasons.is_empty());

    // Android declares no role -> not applicable.
    let report = preview(&package, &android_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::NotApplicable);
    assert!(report.blocked_reasons.is_empty());
    assert_eq!(
        skipped_reason(&report, "backend"),
        Some("role_not_applicable")
    );
}

#[test]
fn optional_filter_ambiguity_and_provider_choice_degrade_the_group() {
    let manifest = base_manifest(json!([
        {
            "id": "base",
            "group": "base",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
        },
        {
            "id": "linux-only",
            "group": "filter",
            "required": false,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["linux"],
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
        },
        {
            "id": "ambig-a",
            "group": "ambig",
            "required": false,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "arch": ["x64"],
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
        },
        {
            "id": "ambig-b",
            "group": "ambig",
            "required": false,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "arch": ["x64"],
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
        },
        {
            "id": "chooser",
            "group": "chooser",
            "required": false,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "requires": [ { "capability": "cap.remote", "range": "*", "source": "local" } ]
        }
    ]));
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["host_capabilities"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "cap.remote", "version": "1.0.0" }));
    env["host_capabilities"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "cap.remote", "version": "2.0.0" }));
    let report = preview(&pkg(manifest), &env_from(env)).unwrap();

    // The required component still activates; every optional group degrades.
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["base"]);
    assert!(report.blocked_reasons.is_empty());

    assert_eq!(
        rejected_reason(&report, "linux-only"),
        Some("platform_unsupported")
    );
    assert_eq!(
        rejected_reason(&report, "ambig-a"),
        Some("ambiguous_candidates")
    );
    assert_eq!(
        rejected_reason(&report, "ambig-b"),
        Some("ambiguous_candidates")
    );
    assert_eq!(
        rejected_reason(&report, "chooser"),
        Some("provider_choice_required")
    );
    for component in ["linux-only", "ambig-a", "ambig-b", "chooser"] {
        assert_eq!(
            skipped_reason(&report, component),
            Some("optional_group_unavailable"),
            "{component}"
        );
    }
    for group in ["filter", "ambig", "chooser"] {
        assert_eq!(
            group_outcome(&report, group),
            GroupOutcome::OptionalGroupUnavailable,
            "{group}"
        );
    }
    let dep = dependency(&report, "chooser", "cap.remote");
    assert_eq!(dep.status, DependencyState::ProviderChoiceRequired);
    assert_eq!(dep.provider, None);
    assert_eq!(
        dep.candidates,
        vec![
            "host:cap.remote@1.0.0".to_string(),
            "host:cap.remote@2.0.0".to_string()
        ]
    );
}

#[test]
fn preview_is_deterministic_and_canonical() {
    let package = mixed_package();
    let mut env = environment("web", "windows", "x64", "1.0.0");
    env["paired_services"] = json!([{
        "provider": "remote.pc",
        "capability": "storage.provider",
        "version": "1.0.0"
    }]);
    let parsed_env = env_from(env);
    let first = preview(&package, &parsed_env).unwrap();
    let second = preview(&package, &parsed_env).unwrap();
    assert_eq!(first, second);
    let first_json = serde_json::to_string(&first).unwrap();
    let second_json = serde_json::to_string(&second).unwrap();
    assert_eq!(first_json, second_json);
    // The report round-trips through its own schema.
    let round_trip: Preview = serde_json::from_str(&first_json).unwrap();
    assert_eq!(round_trip, first);
    // Field order is fixed by the struct definition: `status` first, then
    // `blocked_reasons`, then the identity block before the selection lists.
    assert!(first_json.starts_with("{\"status\":"), "{first_json}");
    let blocked_at = first_json.find("\"blocked_reasons\":").unwrap();
    let package_at = first_json.find("\"package\":").unwrap();
    let environment_at = first_json.find("\"environment\":").unwrap();
    let selected_at = first_json.find("\"selected\":").unwrap();
    let would_activate_at = first_json.find("\"would_activate\":").unwrap();
    assert!(blocked_at < package_at);
    assert!(package_at < environment_at);
    assert!(environment_at < selected_at);
    assert!(selected_at < would_activate_at);
}

#[test]
fn role_skipped_grants_are_not_removed_and_unknown_shorthand_is_removed() {
    let package = mixed_package();
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["grants"] = json!([
        // Declared by the web panel, which does not target this role: the
        // package still declares it, so it is not "removed".
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/web-panel", "permission": "history.record", "scope_digest": "" },
        // Legacy shorthand for a permission the package no longer declares.
        "legacy.shorthand"
    ]);
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["server"]);
    assert_eq!(report.permissions.existing, Vec::<String>::new());
    assert_eq!(
        report.permissions.added,
        vec!["network".to_string(), "storage:read".to_string()]
    );
    assert_eq!(
        report.permissions.removed,
        vec!["legacy.shorthand".to_string()]
    );
}

#[test]
fn permission_identity_grants_and_removed_are_tracked() {
    let scope_a = json!({ "hosts": ["a.example"] });
    let scope_b = json!({ "hosts": ["b.example"] });
    let manifest = base_manifest(json!([
        {
            "id": "alpha",
            "group": "alpha",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [
                { "name": "network" },
                { "name": "net.fetch", "scope": scope_a }
            ]
        },
        {
            "id": "beta",
            "group": "beta",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "network" } ]
        }
    ]));
    let package = pkg(manifest);
    // Materialized old-ledger digest: scope_a omits net.fetch defaults.
    let scope_a_digest = capability_scope_digest("net.fetch", Some(&scope_a)).unwrap();
    let raw_scope_a_digest = digest_bytes(serde_json::to_string(&scope_a).unwrap().as_bytes());
    assert_ne!(scope_a_digest, raw_scope_a_digest);

    // One structured grant for alpha only: beta's `network` is still added.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["grants"] = json!([
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/alpha", "permission": "network", "scope_digest": "" },
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/alpha", "permission": "net.fetch", "scope_digest": scope_a_digest }
    ]);
    let report = preview(&package, &env_from(env.clone())).unwrap();
    assert_eq!(report.permissions.added, vec!["network"]);
    assert_eq!(report.permissions.existing, vec!["net.fetch", "network"]);
    assert!(report.permissions.requires_confirmation);

    // Grants for a different subject/source/device do not count.
    let mut wrong_subject = env.clone();
    wrong_subject["grants"] = json!([
        { "subject": "bob", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/alpha", "permission": "network", "scope_digest": "" }
    ]);
    wrong_subject["grants"].as_array_mut().unwrap().extend(
        env["grants"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| g["permission"] == "net.fetch")
            .cloned(),
    );
    let report = preview(&package, &env_from(wrong_subject)).unwrap();
    assert_eq!(report.permissions.existing, vec!["net.fetch"]);
    assert_eq!(report.permissions.added, vec!["network"]);

    // The candidate shorthand ("permission name only") still matches by name.
    let mut shorthand = environment("server", "windows", "x64", "1.0.0");
    shorthand["grants"] = json!(["network", "net.fetch"]);
    let report = preview(&package, &env_from(shorthand)).unwrap();
    assert_eq!(report.permissions.added, Vec::<String>::new());
    assert_eq!(report.permissions.existing, vec!["net.fetch", "network"]);
    assert!(!report.permissions.requires_confirmation);

    // A scope change is a new permission identity; the old grant is removed.
    let manifest = base_manifest(json!([
        {
            "id": "alpha",
            "group": "alpha",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [
                { "name": "network" },
                { "name": "net.fetch", "scope": scope_a }
            ]
        },
        {
            "id": "beta",
            "group": "beta",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "network" } ]
        }
    ]));
    let package_v2 = pkg(manifest);
    let scope_b_digest = capability_scope_digest("net.fetch", Some(&scope_b)).unwrap();
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["grants"] = json!([
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/alpha", "permission": "net.fetch", "scope_digest": scope_b_digest },
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/alpha", "permission": "legacy.only", "scope_digest": "" },
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/alpha", "permission": "network", "scope_digest": "" }
    ]);
    let report = preview(&package_v2, &env_from(env)).unwrap();
    // The declared `net.fetch` scope differs from the granted one: that
    // identity is added while the stale grant is reported as removed. `network`
    // is existing for alpha but added for beta (identities are per component);
    // the unknown grant is removed too. Nothing is revoked by preview.
    assert_eq!(report.permissions.added, vec!["net.fetch", "network"]);
    assert_eq!(report.permissions.existing, vec!["network"]);
    assert_eq!(
        report.permissions.removed,
        vec!["legacy.only".to_string(), "net.fetch".to_string()]
    );
    assert!(report.permissions.requires_confirmation);
}

#[test]
fn denied_permissions_block_required_components_and_degrade_optional_ones() {
    // Required component denied -> blocked.
    let manifest = base_manifest(json!([
        {
            "id": "server",
            "group": "service",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "network" } ]
        },
        {
            "id": "theme",
            "group": "theme",
            "required": false,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "network" } ]
        }
    ]));
    let package = pkg(manifest);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["permission_decisions"] = json!({ "denied": ["network"] });
    let report = preview(&package, &env_from(env.clone())).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert!(report
        .blocked_reasons
        .contains(&"permission_denied".to_string()));
    assert_eq!(
        rejected_reason(&report, "server"),
        Some("permission_denied")
    );
    assert_eq!(rejected_reason(&report, "theme"), Some("permission_denied"));
    assert_eq!(
        group_outcome(&report, "theme"),
        GroupOutcome::OptionalGroupUnavailable
    );
    assert_eq!(
        skipped_reason(&report, "theme"),
        Some("optional_group_unavailable")
    );
    assert!(report.selected.is_empty());

    // Only the optional component is denied -> it degrades, required activates.
    let manifest = base_manifest(json!([
        {
            "id": "server",
            "group": "service",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "storage:read" } ]
        },
        {
            "id": "theme",
            "group": "theme",
            "required": false,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "net.fetch", "scope": { "hosts": ["x.example"] } } ]
        }
    ]));
    let package = pkg(manifest);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["permission_decisions"] = json!({ "denied": ["net.fetch"] });
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["server"]);
    assert_eq!(rejected_reason(&report, "theme"), Some("permission_denied"));
    assert_eq!(
        skipped_reason(&report, "theme"),
        Some("optional_group_unavailable")
    );
    assert!(report.blocked_reasons.is_empty());
}

fn single_component_package(id: &str, components: Value) -> ParsedPackage {
    pkg(manifest_with_id(id, components))
}

#[test]
fn installed_same_id_checks_publisher_and_digest() {
    let (zip, _) = unified_package_with_entries();
    let parsed = inspect_bytes(&zip).unwrap();
    let digest = parsed.digest.clone();

    // Same id, version, publisher and digest: idempotent, no block.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = json!([{
        "package": "lr.test.mixed",
        "version": "1.0.0",
        "publisher": "lr.test",
        "digest": digest
    }]);
    let report = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert!(report.blocked_reasons.is_empty());

    // Same id and version, different publisher: blocked and grants not inherited.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = json!([{
        "package": "lr.test.mixed",
        "version": "1.0.0",
        "publisher": "lr.other",
        "digest": digest
    }]);
    env["grants"] = json!([
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/server", "permission": "network", "scope_digest": "" },
        { "subject": "alice", "source": "local", "device": "device-1",
          "component": "lr.test.mixed/server", "permission": "storage:read", "scope_digest": "" }
    ]);
    let report = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["publisher_mismatch"]);
    assert!(report.selected.is_empty());
    assert!(report.permissions.added.is_empty());
    assert!(!report.permissions.requires_confirmation);

    // Same id and version, same publisher, different digest: digest_changed.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = json!([{
        "package": "lr.test.mixed",
        "version": "1.0.0",
        "publisher": "lr.test",
        "digest": "11".repeat(32)
    }]);
    let report = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["digest_changed"]);
    assert!(report.selected.is_empty());

    // Same publisher, older installed version: an upgrade is allowed and new
    // permissions must be confirmed again.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = json!([{
        "package": "lr.test.mixed",
        "version": "0.9.0",
        "publisher": "lr.test",
        "digest": "22".repeat(32)
    }]);
    let report = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["server"]);
    assert_eq!(
        report.permissions.added,
        vec!["network".to_string(), "storage:read".to_string()]
    );
    assert!(report.permissions.requires_confirmation);

    // An old flat installed entry without publisher/digest is tolerated.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = json!([{
        "id": "lr.test.mixed",
        "version": "1.0.0",
        "provides": []
    }]);
    let report = preview(&parsed, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
}

fn conflict_package(component_conflicts: bool, optional_group: bool) -> ParsedPackage {
    let required = !optional_group;
    let mut component = json!({
        "id": "worker",
        "group": "worker",
        "required": required,
        "roles": ["server"],
        "runtime": "process",
        "host_api": { "min": "1.0.0", "max": "2.0.0" },
        "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
    });
    let mut manifest = if component_conflicts {
        component["conflicts"] = json!([{ "id": "lr.other", "range": "^1.0.0" }]);
        let components = if optional_group {
            json!([
                component,
                {
                    "id": "base",
                    "group": "base",
                    "required": true,
                    "roles": ["server"],
                    "runtime": "process",
                    "host_api": { "min": "1.0.0", "max": "2.0.0" },
                    "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
                }
            ])
        } else {
            json!([component])
        };
        manifest_with_id("lr.test.conflict", components)
    } else {
        let mut manifest = manifest_with_id("lr.test.conflict", json!([component]));
        manifest["conflicts"] = json!([{ "id": "lr.other", "range": "^1.0.0" }]);
        manifest
    };
    manifest["publisher"] = json!("lr.test");
    pkg(manifest)
}

fn installed_other() -> Value {
    json!([{
        "package": "lr.other",
        "version": "1.2.0",
        "publisher": "lr.other",
        "components": []
    }])
}

#[test]
fn conflicts_against_installed_packages_block_or_degrade() {
    // Package-level conflict: always blocks and reports the hit.
    let package = conflict_package(false, false);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = installed_other();
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["conflict"]);
    assert!(report.selected.is_empty());
    assert_eq!(
        report.conflicts,
        vec![ConflictReport {
            id: "lr.other".to_string(),
            range: "^1.0.0".to_string(),
            declared_by: "lr.test.conflict".to_string(),
            target: "lr.other".to_string(),
            target_version: "1.2.0".to_string(),
        }]
    );
    assert_eq!(
        group_outcome(&report, "worker"),
        GroupOutcome::NoMatchingVariant
    );
    assert_eq!(skipped_reason(&report, "worker"), Some("blocked"));

    // Component-level conflict on a required component blocks.
    let package = conflict_package(true, false);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = installed_other();
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["conflict"]);
    assert_eq!(rejected_reason(&report, "worker"), Some("conflict"));
    assert_eq!(report.conflicts[0].declared_by, "worker");

    // Component-level conflict on an optional component degrades it only.
    let package = conflict_package(true, true);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = installed_other();
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["base"]);
    assert_eq!(rejected_reason(&report, "worker"), Some("conflict"));
    assert_eq!(
        skipped_reason(&report, "worker"),
        Some("optional_group_unavailable")
    );
    assert_eq!(
        group_outcome(&report, "worker"),
        GroupOutcome::OptionalGroupUnavailable
    );
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].declared_by, "worker");

    // Inactive installed packages neither provide nor conflict.
    let package = conflict_package(false, false);
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["installed"] = json!([{
        "package": "lr.other",
        "version": "1.2.0",
        "components": [{ "id": "off", "active": false }]
    }]);
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert!(report.conflicts.is_empty());
}

#[test]
fn dependency_cycles_are_reported_and_optional_cycles_degrade() {
    // Required cycle between two components: blocked with path.
    let cycle_components = |optional: bool| {
        json!([
            {
                "id": "alpha",
                "group": "alpha",
                "required": !optional,
                "roles": ["server"],
                "runtime": "process",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
                "provides": [ { "capability": "cap.alpha", "version": "1.0.0" } ],
                "requires": [ { "capability": "cap.beta", "range": "^1.0.0", "source": "local" } ]
            },
            {
                "id": "beta",
                "group": "beta",
                "required": !optional,
                "roles": ["server"],
                "runtime": "process",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
                "provides": [ { "capability": "cap.beta", "version": "1.0.0" } ],
                "requires": [ { "capability": "cap.alpha", "range": "^1.0.0", "source": "local" } ]
            }
        ])
    };
    let package = single_component_package("lr.test.cycle", cycle_components(false));
    let report = preview(&package, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert!(report
        .blocked_reasons
        .contains(&"dependency_cycle".to_string()));
    assert_eq!(rejected_reason(&report, "alpha"), Some("dependency_cycle"));
    assert_eq!(rejected_reason(&report, "beta"), Some("dependency_cycle"));
    assert!(report.selected.is_empty());
    let alpha_dep = dependency(&report, "alpha", "cap.beta");
    assert_eq!(alpha_dep.status, DependencyState::DependencyCycle);
    let path = alpha_dep.cycle.as_deref().unwrap();
    assert!(path.contains("alpha"), "{path:?}");
    assert!(path.contains("beta"), "{path:?}");
    assert!(path.contains("--cap.beta-->"), "{path:?}");
    assert_eq!(rejected_reason(&report, "alpha"), Some("dependency_cycle"));

    // Optional-only cycle: degrades both optional groups, nothing blocks.
    let package = single_component_package("lr.test.cycle", cycle_components(true));
    let report = preview(&package, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::NotApplicable);
    assert!(report.blocked_reasons.is_empty());
    assert_eq!(rejected_reason(&report, "alpha"), Some("dependency_cycle"));
    assert_eq!(rejected_reason(&report, "beta"), Some("dependency_cycle"));
    assert_eq!(
        skipped_reason(&report, "alpha"),
        Some("optional_group_unavailable")
    );
    assert_eq!(
        skipped_reason(&report, "beta"),
        Some("optional_group_unavailable")
    );
    assert_eq!(
        dependency(&report, "alpha", "cap.beta").status,
        DependencyState::DependencyCycle
    );

    // An optional group cycle plus an independent required component: the
    // required component activates, the optional groups degrade.
    let mut components = cycle_components(true);
    components.as_array_mut().unwrap().push(json!({
        "id": "base",
        "group": "base",
        "required": true,
        "roles": ["server"],
        "runtime": "process",
        "host_api": { "min": "1.0.0", "max": "2.0.0" },
        "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
    }));
    let package = single_component_package("lr.test.cycle", components);
    let report = preview(&package, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["base"]);
    assert!(report.blocked_reasons.is_empty());

    // Self-dependency via a component's own `provides` is a cycle.
    let package = single_component_package(
        "lr.test.self",
        json!([{
            "id": "selfie",
            "group": "selfie",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "cap.self", "version": "1.0.0" } ],
            "requires": [ { "capability": "cap.self", "range": "^1.0.0", "source": "local" } ]
        }]),
    );
    let report = preview(&package, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert!(report
        .blocked_reasons
        .contains(&"dependency_cycle".to_string()));
    let self_dep = dependency(&report, "selfie", "cap.self");
    assert_eq!(self_dep.status, DependencyState::DependencyCycle);
    assert_eq!(
        self_dep.cycle.as_deref(),
        Some("selfie --cap.self--> selfie")
    );

    // A cycle mixing a required and an optional component is a required cycle:
    // it blocks and is reported as dependency_cycle, not hidden by degrading
    // the optional group.
    let package = single_component_package(
        "lr.test.mixedcycle",
        json!([
            {
                "id": "alpha",
                "group": "alpha",
                "required": true,
                "roles": ["server"],
                "runtime": "process",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
                "provides": [ { "capability": "cap.alpha", "version": "1.0.0" } ],
                "requires": [ { "capability": "cap.beta", "range": "^1.0.0", "source": "local" } ]
            },
            {
                "id": "beta",
                "group": "beta",
                "required": false,
                "roles": ["server"],
                "runtime": "process",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
                "provides": [ { "capability": "cap.beta", "version": "1.0.0" } ],
                "requires": [ { "capability": "cap.alpha", "range": "^1.0.0", "source": "local" } ]
            }
        ]),
    );
    let report = preview(&package, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["dependency_cycle"]);
    assert!(report
        .blocked_reasons
        .contains(&"dependency_cycle".to_string()));
    assert_eq!(rejected_reason(&report, "alpha"), Some("dependency_cycle"));
    assert_eq!(rejected_reason(&report, "beta"), Some("dependency_cycle"));
    assert_eq!(
        group_outcome(&report, "alpha"),
        GroupOutcome::NoMatchingVariant
    );
    assert_eq!(
        group_outcome(&report, "beta"),
        GroupOutcome::OptionalGroupUnavailable
    );
    assert_eq!(
        skipped_reason(&report, "beta"),
        Some("optional_group_unavailable")
    );
}

#[test]
fn provider_choice_preference_and_priority_are_resolved() {
    let consumer = |required: bool| {
        json!([
            {
                "id": "consumer",
                "group": "consumer",
                "required": true,
                "roles": ["web", "server"],
                "runtime": "web",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "path": "web/panel.js" },
                "requires": [{
                    "capability": "storage.provider",
                    "range": "^1.0.0",
                    "optional": !required,
                    "source": "local"
                }]
            }
        ])
    };
    let package = single_component_package("lr.test.consumer", consumer(true));

    // Two installed providers, no preference: provider_choice_required blocks.
    let mut env = environment("web", "windows", "x64", "1.0.0");
    env["installed"] = json!([
        { "package": "lr.alpha", "version": "1.0.0", "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] },
        { "package": "lr.beta", "version": "1.0.0", "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] }
    ]);
    let report = preview(&package, &env_from(env.clone())).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["provider_choice_required"]);
    assert_eq!(
        rejected_reason(&report, "consumer"),
        Some("provider_choice_required")
    );
    let dep = dependency(&report, "consumer", "storage.provider");
    assert_eq!(dep.status, DependencyState::ProviderChoiceRequired);
    assert_eq!(dep.provider, None);
    assert_eq!(dep.candidates, vec!["lr.alpha", "lr.beta"]);
    assert_eq!(
        group_outcome(&report, "consumer"),
        GroupOutcome::NoMatchingVariant
    );

    // A publisher preference picks one.
    let mut preferred = env.clone();
    preferred["preferences"] = json!({ "providers": { "storage.provider": ["lr.beta"] } });
    let report = preview(&package, &env_from(preferred)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    let dep = dependency(&report, "consumer", "storage.provider");
    assert_eq!(dep.status, DependencyState::Satisfied);
    assert_eq!(dep.provider.as_deref(), Some("lr.beta"));
    assert_eq!(dep.provider_source.as_deref(), Some("local/installed"));

    // Shorthand preference map is accepted too.
    let mut flat = env.clone();
    flat["preferences"] = json!({ "storage.provider": "lr.alpha" });
    let report = preview(&package, &env_from(flat)).unwrap();
    assert_eq!(
        dependency(&report, "consumer", "storage.provider")
            .provider
            .as_deref(),
        Some("lr.alpha")
    );

    // Priority ①: an already selected component beats a paired provider, even
    // when the preference names the paired service.
    let package = single_component_package(
        "lr.test.providers",
        json!([
            {
                "id": "providersvc",
                "group": "provider",
                "required": true,
                "roles": ["web"],
                "runtime": "web",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "path": "web/panel.js" },
                "provides": [ { "capability": "storage.provider", "version": "1.0.0" } ]
            },
            {
                "id": "consumer",
                "group": "consumer",
                "required": true,
                "roles": ["web"],
                "runtime": "web",
                "host_api": { "min": "1.0.0", "max": "2.0.0" },
                "entry": { "path": "web/panel.js" },
                "requires": [ { "capability": "storage.provider", "range": "^1.0.0", "source": "local" } ]
            }
        ]),
    );
    let mut env = environment("web", "windows", "x64", "1.0.0");
    env["paired_services"] = json!([{
        "provider": "remote.pc",
        "capability": "storage.provider",
        "version": "1.0.0"
    }]);
    env["preferences"] = json!({ "providers": { "storage.provider": ["remote.pc"] } });
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["consumer", "providersvc"]);
    let dep = dependency(&report, "consumer", "storage.provider");
    assert_eq!(
        dep.provider.as_deref(),
        Some("lr.test.providers/providersvc")
    );
    assert_eq!(dep.provider_source.as_deref(), Some("local/component"));

    // Optional requirement with several providers: warning only, no block.
    let package = single_component_package("lr.test.consumer", consumer(false));
    let mut env = environment("web", "windows", "x64", "1.0.0");
    env["installed"] = json!([
        { "package": "lr.alpha", "version": "1.0.0", "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] },
        { "package": "lr.beta", "version": "1.0.0", "provides": [{ "capability": "storage.provider", "version": "1.0.0" }] }
    ]);
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["consumer"]);
    let dep = dependency(&report, "consumer", "storage.provider");
    assert_eq!(dep.status, DependencyState::ProviderChoiceRequired);
    assert!(!dep.required);
    assert!(report.blocked_reasons.is_empty());
}

#[test]
fn reserved_capabilities_and_runtime_defaults_are_enforced() {
    // A component providing a host-provided capability is rejected.
    let package = single_component_package(
        "lr.test.reserved",
        json!([{
            "id": "fake",
            "group": "fake",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "provides": [ { "capability": "library.browse", "version": "1.0.0" } ]
        }]),
    );
    let error = preview(&package, &server_env()).unwrap_err();
    assert_eq!(error.code, "capability_reserved");

    // Empty supported_runtimes uses the role matrix: server only supports
    // process, so a web-runtime component targeting server is unsupported.
    let package = single_component_package(
        "lr.test.runtime",
        json!([{
            "id": "panel",
            "group": "panel",
            "required": true,
            "roles": ["server", "desktop"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "path": "web/panel.js" }
        }]),
    );
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env.as_object_mut().unwrap().remove("supported_runtimes");
    let report = preview(&package, &env_from(env.clone())).unwrap();
    assert_eq!(report.status, PreviewStatus::Blocked);
    assert_eq!(report.blocked_reasons, vec!["no_matching_variant"]);
    assert_eq!(
        rejected_reason(&report, "panel"),
        Some("runtime_unsupported")
    );

    let mut desktop = env.clone();
    desktop["role"] = json!("desktop");
    let report = preview(&package, &env_from(desktop)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(selected_ids(&report), vec!["panel"]);

    // Subject/source/device default to `local` on both the environment and
    // structured grants.
    let package = single_component_package(
        "lr.test.defaults",
        json!([{
            "id": "worker",
            "group": "worker",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": [ { "name": "storage:read" } ]
        }]),
    );
    let env = json!({
        "role": "server",
        "platform": "windows",
        "arch": "x64",
        "host_api": "1.0.0",
        "grants": [{
            "component": "lr.test.defaults/worker",
            "permission": "storage:read"
        }]
    });
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.environment.role, Role::Server);
    assert_eq!(report.permissions.existing, vec!["storage:read"]);
    assert!(report.permissions.added.is_empty());
    assert!(!report.permissions.requires_confirmation);
}

#[test]
fn invalid_environment_version_is_rejected() {
    let package = mixed_package();
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["host_api"] = json!("not-a-version");
    let error = preview(&package, &env_from(env)).unwrap_err();
    assert_eq!(error.code, "version_invalid");
}

// --------------------------------------------- capability scope schemas ----

fn permission_package(permissions: Value) -> Value {
    manifest_with_id(
        "lr.test.scope",
        json!([{
            "id": "worker",
            "group": "worker",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
            "permissions": permissions
        }]),
    )
}

fn permission_error(permission: Value) -> PackageError {
    manifest_error(permission_package(json!([permission])))
}

fn web_permission_package(permissions: Value) -> Value {
    manifest_with_id(
        "lr.test.webscope",
        json!([{
            "id": "panel",
            "group": "panel",
            "required": true,
            "roles": ["web"],
            "runtime": "web",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "path": "web/panel.js" },
            "permissions": permissions
        }]),
    )
}

#[test]
fn capability_scope_schemas_accept_valid_scopes() {
    let valid = [
        // fs.read: defaults materialize read_only=true and empty roots.
        ("fs.read", json!({})),
        (
            "fs.read",
            json!({ "roots": ["C:/media", "D:/movies"], "read_only": true }),
        ),
        // net.fetch: only hosts is strictly required; methods default to GET.
        ("net.fetch", json!({ "hosts": ["api.example.com"] })),
        (
            "net.fetch",
            json!({
                "hosts": ["api.example.com", "*.cdn.example.com"],
                "methods": ["GET", "HEAD"],
                "max_bytes": 1_048_576,
                "timeout_secs": 120,
                "redirects": 3,
                "rate_per_min": 600
            }),
        ),
        // secret.use: inject/name/prefix defaults; handles+hosts required.
        (
            "secret.use",
            json!({ "handles": ["api-key"], "hosts": ["api.example.com"] }),
        ),
        (
            "secret.use",
            json!({
                "handles": ["api_key-1"],
                "hosts": ["api.example.com", "*.example.org"],
                "inject": "query",
                "name": "X-Api-Key",
                "prefix": "Token "
            }),
        ),
        // schedule.request: defaults are 3600..=86400.
        ("schedule.request", json!({})),
        (
            "schedule.request",
            json!({ "min_interval_secs": 60, "max_interval_secs": 2_592_000 }),
        ),
        // catalog.write: defaults are draft + 2000; publish is allowed.
        ("catalog.write", json!({})),
        (
            "catalog.write",
            json!({ "mode": "publish", "max_items_per_run": 100_000 }),
        ),
        // blob.read / blob.write: default quota is 100 MiB.
        ("blob.read", json!({})),
        ("blob.write", json!({ "quota_bytes": 1_048_576 })),
        ("blob.read", json!({ "quota_bytes": 10_737_418_240u64 })),
    ];
    for (name, scope) in valid {
        let permission = json!({ "name": name, "scope": scope });
        pkg(permission_package(json!([permission])));
    }

    // Existing baseline / consent permissions keep their old (no-scope) rules
    // and are not touched by the deep scope schemas.
    pkg(permission_package(json!([
        { "name": "network" },
        { "name": "storage:read" }
    ])));
    pkg(web_permission_package(json!([
        { "name": "history.record" },
        { "name": "notifications" }
    ])));
}

#[test]
fn malformed_capability_scopes_are_rejected_per_capability() {
    // D-2 regression from 15c: wrong field types must be rejected.
    let error = permission_error(
        json!({ "name": "net.fetch", "scope": { "hosts": "not-a-list", "methods": 5 } }),
    );
    assert_eq!(error.code, "invalid_scope", "{error}");
    assert!(
        error
            .message
            .contains("invalid capability scope for \"net.fetch\""),
        "{error}"
    );

    // Unknown fields inside a scope are unknown fields (candidate §2 policy),
    // not silently ignored.
    let error = permission_error(
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "surprise": true } }),
    );
    assert_eq!(error.code, "unknown_field", "{error}");

    // Registered capabilities reject a missing or null scope, matching the old
    // `validate_request` (which deserialized a struct from null and failed),
    // even when `{}` would have valid defaults.
    for permission in [
        json!({ "name": "net.fetch" }),
        json!({ "name": "fs.read" }),
        json!({ "name": "schedule.request" }),
        json!({ "name": "blob.read" }),
        json!({ "name": "schedule.request", "scope": null }),
        json!({ "name": "blob.read", "scope": "nope" }),
        json!({ "name": "net.fetch", "scope": ["api.example.com"] }),
    ] {
        assert_eq!(
            permission_error(permission.clone()).code,
            "invalid_scope",
            "{permission}"
        );
    }

    // fs.read: read_only must be true; roots <= 32, each 1..=1024 chars.
    for permission in [
        json!({ "name": "fs.read", "scope": { "read_only": false } }),
        json!({ "name": "fs.read", "scope": { "roots": [""] } }),
        json!({ "name": "fs.read", "scope": { "roots": ["   "] } }),
        json!({ "name": "fs.read", "scope": { "roots": ["x".repeat(1025)] } }),
        json!({ "name": "fs.read", "scope": { "roots": vec!["C:/media"; 33] } }),
        json!({ "name": "fs.read", "scope": { "roots": "C:/media" } }),
        json!({ "name": "fs.read", "scope": { "read_only": "yes" } }),
    ] {
        assert_eq!(
            permission_error(permission.clone()).code,
            "invalid_scope",
            "{permission}"
        );
    }

    // net.fetch: hosts 1..=32 with bare-host rules, GET/HEAD only and bounded
    // limits (max_bytes 1..=64 MiB, timeout 1..=120, redirects <= 3,
    // rate_per_min 1..=600).
    for permission in [
        json!({ "name": "net.fetch", "scope": { "hosts": [] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": vec!["api.example.com"; 33] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["*"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["http://api.example.com"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com/path"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["user@api.example.com"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api example.com"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": [".api.example.com"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "methods": [] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "methods": ["DELETE"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "methods": ["get"] } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "max_bytes": 0 } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "max_bytes": 67_108_865u64 } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "timeout_secs": 0 } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "timeout_secs": 121 } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "redirects": 4 } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "rate_per_min": 0 } }),
        json!({ "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "rate_per_min": 601 } }),
    ] {
        assert_eq!(
            permission_error(permission.clone()).code,
            "invalid_scope",
            "{permission}"
        );
    }

    // secret.use: 1..=16 handles, 1..=32 hosts, safe names/prefix.
    for permission in [
        json!({ "name": "secret.use", "scope": { "handles": [], "hosts": ["api.example.com"] } }),
        json!({ "name": "secret.use", "scope": { "handles": vec!["h"; 17], "hosts": ["api.example.com"] } }),
        json!({ "name": "secret.use", "scope": { "handles": ["bad handle"], "hosts": ["api.example.com"] } }),
        json!({ "name": "secret.use", "scope": { "handles": ["x".repeat(65)], "hosts": ["api.example.com"] } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": [] } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": vec!["api.example.com"; 33] } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["*"] } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"], "inject": "cookie" } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"], "name": "Bad Header" } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"], "name": "X".repeat(65) } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"], "prefix": "x".repeat(65) } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"], "prefix": "Bearer\r\nX" } }),
        json!({ "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"], "extra": 1 } }),
    ] {
        let code = if permission.to_string().contains("\"extra\"") {
            "unknown_field"
        } else {
            "invalid_scope"
        };
        assert_eq!(
            permission_error(permission.clone()).code,
            code,
            "{permission}"
        );
    }

    // schedule.request: 60 <= min <= max <= 30 days.
    for permission in [
        json!({ "name": "schedule.request", "scope": { "min_interval_secs": 59 } }),
        json!({ "name": "schedule.request", "scope": { "min_interval_secs": 3600, "max_interval_secs": 60 } }),
        json!({ "name": "schedule.request", "scope": { "max_interval_secs": 2_592_001 } }),
    ] {
        assert_eq!(
            permission_error(permission.clone()).code,
            "invalid_scope",
            "{permission}"
        );
    }

    // catalog.write: draft/publish, 1..=100000 items per run.
    for permission in [
        json!({ "name": "catalog.write", "scope": { "mode": "delete" } }),
        json!({ "name": "catalog.write", "scope": { "max_items_per_run": 0 } }),
        json!({ "name": "catalog.write", "scope": { "max_items_per_run": 100_001 } }),
        json!({ "name": "catalog.write", "scope": { "max_items_per_run": "10" } }),
        json!({ "name": "catalog.write", "scope": { "mode": "publish", "extra": true } }),
    ] {
        let code = if permission.to_string().contains("\"extra\"") {
            "unknown_field"
        } else {
            "invalid_scope"
        };
        assert_eq!(
            permission_error(permission.clone()).code,
            code,
            "{permission}"
        );
    }

    // blob.read / blob.write: 1 MiB..=10 GiB.
    for name in ["blob.read", "blob.write"] {
        for scope in [
            json!({ "quota_bytes": 0 }),
            json!({ "quota_bytes": 1_048_575 }),
            json!({ "quota_bytes": 10_737_418_241u64 }),
            json!({ "quota_bytes": "1048576" }),
            json!({ "quota_bytes": 1_048_576, "extra": true }),
        ] {
            let permission = json!({ "name": name, "scope": scope });
            let code = if permission.to_string().contains("\"extra\"") {
                "unknown_field"
            } else {
                "invalid_scope"
            };
            assert_eq!(
                permission_error(permission.clone()).code,
                code,
                "{permission}"
            );
        }
    }

    // Old permission names keep their previous rules; deep scope validation
    // must not turn them into `invalid_scope`:
    // - `network`/`storage:read` stay scope-less baseline permissions;
    // - `history.record` stays a scope-less consent permission;
    // - `storage:write` is not in the v1 catalog and remains `permission_unknown`.
    assert_eq!(
        permission_error(json!({ "name": "network", "scope": { "x": 1 } })).code,
        "invalid_field"
    );
    assert_eq!(
        permission_error(json!({ "name": "storage:read", "scope": { "x": 1 } })).code,
        "invalid_field"
    );
    assert_eq!(
        permission_error(json!({ "name": "history.record" })).code,
        "permission_domain_mismatch"
    );
    assert_eq!(
        permission_error(json!({ "name": "storage:write", "scope": { "x": 1 } })).code,
        "permission_unknown"
    );
    let web_manifest =
        web_permission_package(json!([{ "name": "history.record", "scope": { "x": 1 } }]));
    assert_eq!(manifest_error(web_manifest).code, "invalid_field");
}

fn legacy_plugin_with_capabilities(capabilities: Value) -> Vec<u8> {
    let legacy = json!({
        "id": "scoped",
        "name": "Scoped provider",
        "version": "0.1.0",
        "api_version": "localreel.plugin/v1",
        "kind": "storage",
        "entry": { "program": "bin/plugin.exe", "args": [], "transport": "http" },
        "permissions": ["network"],
        "capabilities": capabilities
    });
    old_plugin_zip(&legacy, &[("bin/plugin.exe", b"old-binary")])
}

#[test]
fn legacy_plugin_capability_scopes_are_deeply_validated() {
    // Valid scopes (defaults included) are accepted and preserved.
    let valid = legacy_plugin_with_capabilities(json!([
        { "name": "fs.read", "scope": { "roots": ["C:/media"] } },
        { "name": "net.fetch", "scope": {
            "hosts": ["api.example.com"], "methods": ["GET"],
            "max_bytes": 1024, "timeout_secs": 5, "redirects": 0, "rate_per_min": 10
        } }
    ]));
    let parsed = inspect_bytes(&valid).unwrap();
    let report = preview(&parsed, &server_env()).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    let legacy = report.package.legacy.as_ref().unwrap();
    assert_eq!(legacy.capabilities.len(), 2);
    assert_eq!(legacy.capabilities[0].name, "fs.read");
    assert_eq!(
        legacy.capabilities[0].scope.as_ref(),
        Some(&json!({ "roots": ["C:/media"] }))
    );

    // Same deep rules as unified permissions: malformed types, unknown fields,
    // missing scopes and out-of-range values are rejected at inspect/preview
    // time. The old CLI `inspect` command keeps its own parser and output.
    let error = inspect_bytes(&legacy_plugin_with_capabilities(json!([
        { "name": "net.fetch", "scope": { "hosts": "not-a-list", "methods": 5 } }
    ])))
    .unwrap_err();
    assert_eq!(error.code, "invalid_scope", "{error}");
    assert!(
        error.message.contains("legacy plugin capability"),
        "{error}"
    );

    let error = inspect_bytes(&legacy_plugin_with_capabilities(json!([
        { "name": "fs.read", "scope": { "read_only": false } }
    ])))
    .unwrap_err();
    assert_eq!(error.code, "invalid_scope", "{error}");

    let error = inspect_bytes(&legacy_plugin_with_capabilities(json!([
        { "name": "net.fetch", "scope": { "hosts": ["api.example.com"], "extra": 1 } }
    ])))
    .unwrap_err();
    assert_eq!(error.code, "unknown_field", "{error}");

    let error = inspect_bytes(&legacy_plugin_with_capabilities(json!([
        { "name": "net.fetch" }
    ])))
    .unwrap_err();
    assert_eq!(error.code, "invalid_scope", "{error}");

    let error = inspect_bytes(&legacy_plugin_with_capabilities(json!([
        { "name": "blob.write", "scope": { "quota_bytes": 0 } }
    ])))
    .unwrap_err();
    assert_eq!(error.code, "invalid_scope", "{error}");
}

// ---------------------------------------------------------------- inspect --

#[test]
fn inspect_report_is_a_stable_sorted_description() {
    let (zip, entries) = unified_package_with_entries();
    let parsed = inspect_bytes(&zip).unwrap();
    let report = inspect_report(&parsed).unwrap();
    assert_eq!(report.format, "localreel.package");
    assert_eq!(report.format_version, 1);
    assert_eq!(report.origin, "localreel.package/v1");
    assert_eq!(report.id, "lr.test.mixed");
    assert_eq!(
        report.name,
        LocalizedText {
            en: "Test package".to_string(),
            zh: None
        }
    );
    assert_eq!(report.version, "1.0.0");
    assert_eq!(report.publisher.as_deref(), Some("lr.test"));
    assert_eq!(report.license, None);
    assert_eq!(report.description, None);
    assert_eq!(report.digest, digest_bytes(&zip));
    assert_eq!(report.digest.len(), 64);

    // Components are full objects sorted by component id.
    let component_ids: Vec<&str> = report
        .components
        .iter()
        .map(|component| component.id.as_str())
        .collect();
    assert_eq!(
        component_ids,
        vec!["lr.test.experience", "server", "web-panel"]
    );
    // Files are sorted by path and carry the manifest bytes/sha256.
    let file_paths: Vec<&str> = report.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(
        file_paths,
        vec![
            "assets/icon.svg",
            "exp/experience.json",
            "srv/plugin.exe",
            "web/panel.js"
        ]
    );
    for file in &report.files {
        let (_, bytes) = entries
            .iter()
            .find(|(path, _)| *path == file.path)
            .expect("fixture file");
        assert_eq!(file.bytes, bytes.len() as u64);
        assert_eq!(file.sha256, digest_bytes(bytes));
    }
    assert!(report.conflicts.is_empty());

    // Same input -> byte-identical canonical JSON; the JSON is one object with
    // the documented keys and round-trips through InspectReport.
    let first = inspect_json(&parsed).unwrap();
    let second = inspect_json(&parsed).unwrap();
    assert_eq!(first, second);
    assert!(
        first.starts_with("{\"format\":\"localreel.package\""),
        "{first}"
    );
    let value: Value = serde_json::from_str(&first).unwrap();
    assert!(value.is_object());
    for key in [
        "format",
        "format_version",
        "origin",
        "id",
        "name",
        "version",
        "publisher",
        "license",
        "description",
        "digest",
        "components",
        "files",
        "conflicts",
    ] {
        assert!(value.get(key).is_some(), "missing key {key}: {first}");
    }
    assert_eq!(value["id"], "lr.test.mixed");
    assert_eq!(value["name"]["en"], "Test package");
    assert_eq!(value["components"].as_array().unwrap().len(), 3);
    assert_eq!(value["files"].as_array().unwrap().len(), 4);
    let round_trip: InspectReport = serde_json::from_str(&first).unwrap();
    assert_eq!(round_trip, report);
    // Only one line (no pretty printing / embedded newlines).
    assert!(!first.contains('\n'));

    // Package conflicts are sorted by (id, range).
    let entries = unified_entries();
    let files: Vec<Value> = entries
        .iter()
        .map(|(path, bytes)| {
            json!({ "path": path, "bytes": bytes.len(), "sha256": digest_bytes(bytes) })
        })
        .collect();
    let mut manifest = base_manifest(mixed_components());
    manifest["files"] = json!(files);
    manifest["conflicts"] = json!([
        { "id": "lr.z", "range": "*" },
        { "id": "lr.a", "range": "^1.0.0" }
    ]);
    let zip = build_unified(&entries, &manifest);
    let report = inspect_report(&inspect_bytes(&zip).unwrap()).unwrap();
    let conflicts: Vec<(&str, &str)> = report
        .conflicts
        .iter()
        .map(|conflict| (conflict.id.as_str(), conflict.range.as_str()))
        .collect();
    assert_eq!(conflicts, vec![("lr.a", "^1.0.0"), ("lr.z", "*")]);

    // Legacy packages keep their old inspect output and have no unified JSON
    // description view.
    let legacy = old_plugin_zip(
        &json!({
            "id": "strm",
            "name": "Strm provider",
            "version": "0.1.0",
            "api_version": "localreel.plugin/v1",
            "kind": "storage",
            "entry": { "program": "bin/plugin.exe", "args": [], "transport": "http" },
            "permissions": ["network"]
        }),
        &[("bin/plugin.exe", b"old-binary")],
    );
    let legacy_parsed = inspect_bytes(&legacy).unwrap();
    assert_eq!(
        inspect_report(&legacy_parsed).unwrap_err().code,
        "format_unsupported"
    );
    assert_eq!(
        inspect_json(&legacy_parsed).unwrap_err().code,
        "format_unsupported"
    );
}

// --------------------------------------------------- 15e: scope materialize -

/// Old-ledger digest vectors derived independently with the original
/// `localreel_plugin::capability::validate_request` used by `GrantStore::grant`.
/// Verify changes against that implementation.
#[test]
fn capability_scope_materialization_matches_old_ledger_vectors() {
    // One positive per controlled capability with optional fields omitted.
    let defaults: [(&str, Value, Value, &str); 7] = [
        (
            "fs.read",
            json!({}),
            json!({ "read_only": true, "roots": [] }),
            "783b636a34a32cebc54fcdc7aeaa35a4b88ea67d71501c70b45fb5d435d586db",
        ),
        (
            "net.fetch",
            json!({ "hosts": ["api.example.com"] }),
            json!({
                "hosts": ["api.example.com"],
                "max_bytes": 16 * 1024 * 1024,
                "methods": ["GET"],
                "rate_per_min": 60,
                "redirects": 0,
                "timeout_secs": 30
            }),
            "a4b7de79cf236d2b2d162e37e912d819e002cb8c8a1ba9e5068c012272647ba1",
        ),
        (
            "secret.use",
            json!({ "handles": ["api-key"], "hosts": ["api.example.com"] }),
            json!({
                "handles": ["api-key"],
                "hosts": ["api.example.com"],
                "inject": "header",
                "name": "Authorization",
                "prefix": "Bearer "
            }),
            "74836a03879e33857738c7726938a5c1aad28afe9ce413fbdb3decfd27a85965",
        ),
        (
            "schedule.request",
            json!({}),
            json!({ "max_interval_secs": 86_400, "min_interval_secs": 3_600 }),
            "1271f505384b6e781364855a1a786102683004ded4dc4cc66aafed5a5290783f",
        ),
        (
            "catalog.write",
            json!({}),
            json!({ "max_items_per_run": 2_000, "mode": "draft" }),
            "8321022152a88824ac22256784249685d7986dfab80afee3a22bddd733a2415b",
        ),
        (
            "blob.read",
            json!({}),
            json!({ "quota_bytes": 104_857_600u64 }),
            "b8a45e2f2f30e2ae1a5f9f7f59e20974208ebf840131488e10c16b7a591a35a9",
        ),
        (
            "blob.write",
            json!({}),
            json!({ "quota_bytes": 104_857_600u64 }),
            "b8a45e2f2f30e2ae1a5f9f7f59e20974208ebf840131488e10c16b7a591a35a9",
        ),
    ];
    for (name, raw, materialized, digest) in &defaults {
        let got = materialize_capability_scope(name, Some(raw)).unwrap();
        assert_eq!(&got, materialized, "{name}: materialized scope");
        assert_eq!(
            capability_scope_digest(name, Some(raw)).unwrap(),
            *digest,
            "{name}: old ledger digest"
        );
        // The digest is SHA-256 of the compact canonical materialized JSON.
        assert_eq!(
            digest_bytes(serde_json::to_string(materialized).unwrap().as_bytes()),
            *digest,
            "{name}: canonical digest"
        );
        // Existing validation entry point stays behavior-compatible.
        validate_capability_scope(name, Some(raw), "test").unwrap();
    }

    // Explicit defaults and key order hash to the same digest as omitted
    // defaults; non-default scopes hash to their own old-ledger vectors.
    let explicit: [(&str, Value, Value, &str); 8] = [
        (
            "fs.read",
            json!({ "roots": ["C:/media"] }),
            json!({ "read_only": true, "roots": ["C:/media"] }),
            "e3f8b67080d30049008910e9c3a067079f99d5d9205dfa3af5dad131c1b8a30e",
        ),
        (
            "net.fetch",
            json!({
                "hosts": ["api.example.com"],
                "methods": ["GET"],
                "max_bytes": 16 * 1024 * 1024,
                "timeout_secs": 30,
                "redirects": 0,
                "rate_per_min": 60
            }),
            json!({
                "hosts": ["api.example.com"],
                "max_bytes": 16 * 1024 * 1024,
                "methods": ["GET"],
                "rate_per_min": 60,
                "redirects": 0,
                "timeout_secs": 30
            }),
            "a4b7de79cf236d2b2d162e37e912d819e002cb8c8a1ba9e5068c012272647ba1",
        ),
        (
            "net.fetch",
            serde_json::from_str::<Value>(
                r#"{"rate_per_min":60,"timeout_secs":30,"redirects":0,"max_bytes":16777216,"methods":["GET"],"hosts":["api.example.com"]}"#,
            )
            .unwrap(),
            json!({
                "hosts": ["api.example.com"],
                "max_bytes": 16 * 1024 * 1024,
                "methods": ["GET"],
                "rate_per_min": 60,
                "redirects": 0,
                "timeout_secs": 30
            }),
            "a4b7de79cf236d2b2d162e37e912d819e002cb8c8a1ba9e5068c012272647ba1",
        ),
        (
            "net.fetch",
            json!({
                "hosts": ["api.example.com", "*.cdn.example.com"],
                "methods": ["GET", "HEAD"],
                "max_bytes": 1_048_576,
                "timeout_secs": 120,
                "redirects": 3,
                "rate_per_min": 600
            }),
            json!({
                "hosts": ["api.example.com", "*.cdn.example.com"],
                "max_bytes": 1_048_576,
                "methods": ["GET", "HEAD"],
                "rate_per_min": 600,
                "redirects": 3,
                "timeout_secs": 120
            }),
            "53ed549a4d0c5daedd3139c17ef407f51d9a635fae6e57dcb5eca58dafab4d39",
        ),
        (
            "secret.use",
            json!({
                "handles": ["api_key-1"],
                "hosts": ["api.example.com"],
                "inject": "query",
                "name": "X-Api-Key",
                "prefix": "Token "
            }),
            json!({
                "handles": ["api_key-1"],
                "hosts": ["api.example.com"],
                "inject": "query",
                "name": "X-Api-Key",
                "prefix": "Token "
            }),
            "ecda7b0fc2b1a212cd16b7b434dbcd3622284c9b738e8121309f4da27d007c76",
        ),
        (
            "catalog.write",
            json!({ "mode": "publish", "max_items_per_run": 100_000 }),
            json!({ "max_items_per_run": 100_000, "mode": "publish" }),
            "77232de84a0bce8846890b4ca21c5d1d259d0c7353a8d41cb26a1e2c910da3bf",
        ),
        (
            "blob.write",
            json!({ "quota_bytes": 1_048_576u64 }),
            json!({ "quota_bytes": 1_048_576u64 }),
            "7f3e65ce0326869be740ad5961e5aa230e7a51e688d7d3299fda10582d88f13a",
        ),
        (
            "schedule.request",
            json!({ "min_interval_secs": 3600, "max_interval_secs": 86400 }),
            json!({ "max_interval_secs": 86_400, "min_interval_secs": 3_600 }),
            "1271f505384b6e781364855a1a786102683004ded4dc4cc66aafed5a5290783f",
        ),
    ];
    for (name, raw, materialized, digest) in &explicit {
        assert_eq!(
            materialize_capability_scope(name, Some(raw)).unwrap(),
            *materialized,
            "{name}"
        );
        assert_eq!(
            capability_scope_digest(name, Some(raw)).unwrap(),
            *digest,
            "{name}"
        );
    }

    // One invalid case per controlled capability: the old validator rejected
    // all of them with the same code family, and the new one keeps rejecting.
    let invalids: [(&str, Value); 7] = [
        ("fs.read", json!({ "read_only": false })),
        ("net.fetch", json!({ "hosts": [] })),
        (
            "secret.use",
            json!({ "handles": [], "hosts": ["api.example.com"] }),
        ),
        ("schedule.request", json!({ "min_interval_secs": 59 })),
        ("catalog.write", json!({ "max_items_per_run": 0 })),
        ("blob.read", json!({ "quota_bytes": 0 })),
        ("blob.write", json!({ "quota_bytes": 0 })),
    ];
    for (name, raw) in &invalids {
        assert_eq!(
            materialize_capability_scope(name, Some(raw))
                .unwrap_err()
                .code,
            "invalid_scope",
            "{name}"
        );
        assert_eq!(
            capability_scope_digest(name, Some(raw)).unwrap_err().code,
            "invalid_scope",
            "{name}"
        );
        assert_eq!(
            validate_capability_scope(name, Some(raw), "test")
                .unwrap_err()
                .code,
            "invalid_scope",
            "{name}"
        );
    }

    // Unknown fields, missing scopes and null scopes stay rejected with the
    // established codes.
    let unknown = json!({ "hosts": ["api.example.com"], "surprise": true });
    assert_eq!(
        materialize_capability_scope("net.fetch", Some(&unknown))
            .unwrap_err()
            .code,
        "unknown_field"
    );
    assert_eq!(
        capability_scope_digest("net.fetch", Some(&unknown))
            .unwrap_err()
            .code,
        "unknown_field"
    );
    for name in [
        "fs.read",
        "net.fetch",
        "secret.use",
        "schedule.request",
        "catalog.write",
        "blob.read",
        "blob.write",
    ] {
        assert_eq!(
            materialize_capability_scope(name, None).unwrap_err().code,
            "invalid_scope",
            "{name}"
        );
        assert_eq!(
            capability_scope_digest(name, Some(&Value::Null))
                .unwrap_err()
                .code,
            "invalid_scope",
            "{name}"
        );
    }

    // Permission identity helpers: controlled capabilities use the materialized
    // old-ledger digest, scope-less baseline/consent permissions stay empty.
    let scoped = Permission {
        name: "net.fetch".to_string(),
        scope: Some(json!({ "hosts": ["api.example.com"] })),
    };
    assert_eq!(
        permission_scope_digest(&scoped).unwrap(),
        "a4b7de79cf236d2b2d162e37e912d819e002cb8c8a1ba9e5068c012272647ba1"
    );
    assert_eq!(
        permission_scope_digest(&Permission {
            name: "network".to_string(),
            scope: None,
        })
        .unwrap(),
        ""
    );
    assert_eq!(
        permission_scope_digest(&Permission {
            name: "history.record".to_string(),
            scope: None,
        })
        .unwrap(),
        ""
    );
}

#[test]
fn preview_permission_identity_matches_old_ledger_digest() {
    let scope = json!({ "hosts": ["api.example.com"] });
    let old_ledger_digest = "a4b7de79cf236d2b2d162e37e912d819e002cb8c8a1ba9e5068c012272647ba1";
    let raw_digest = digest_bytes(serde_json::to_string(&scope).unwrap().as_bytes());
    assert_ne!(old_ledger_digest, raw_digest);
    let manifest = base_manifest(json!([{
        "id": "server",
        "group": "service",
        "required": true,
        "roles": ["server"],
        "runtime": "process",
        "host_api": { "min": "1.0.0", "max": "2.0.0" },
        "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
        "permissions": [ { "name": "net.fetch", "scope": scope } ]
    }]));
    let package = pkg(manifest);

    // A grant recorded by the old ledger stores the materialized-scope digest:
    // the new unified package identity matches it and needs no confirmation.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["grants"] = json!([{
        "subject": "alice",
        "source": "local",
        "device": "device-1",
        "component": "lr.test.mixed/server",
        "permission": "net.fetch",
        "scope_digest": old_ledger_digest
    }]);
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(report.permissions.added, Vec::<String>::new());
    assert_eq!(report.permissions.existing, vec!["net.fetch"]);
    assert!(!report.permissions.requires_confirmation);

    // A raw-scope digest (the pre-15e identity) no longer matches: defaults are
    // materialized, so the raw digest is a different permission identity.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    env["grants"] = json!([{
        "subject": "alice",
        "source": "local",
        "device": "device-1",
        "component": "lr.test.mixed/server",
        "permission": "net.fetch",
        "scope_digest": raw_digest
    }]);
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.permissions.added, vec!["net.fetch"]);
    assert_eq!(report.permissions.existing, Vec::<String>::new());
    assert_eq!(report.permissions.removed, vec!["net.fetch"]);
    assert!(report.permissions.requires_confirmation);
}

// ----------------------------------------------------- 15e: trust gate ------

fn trust_key(
    publisher: &str,
    public_key: &str,
    revoked: bool,
    not_after: Option<i64>,
) -> TrustedPublisherKey {
    TrustedPublisherKey {
        publisher: publisher.to_string(),
        public_key: public_key.to_string(),
        revoked,
        not_after,
    }
}

fn trust_material(
    publisher: &str,
    signature: Option<String>,
    keys: Vec<TrustedPublisherKey>,
    now: Option<i64>,
) -> Trust {
    Trust {
        expected_digest: None,
        signature,
        publisher: Some(publisher.to_string()),
        keys,
        now,
    }
}

#[test]
fn trust_gate_enforces_signature_policy_and_confirmation() {
    let (zip, signature, public_key) = signed_package(7, None);
    let parsed = inspect_bytes(&zip).unwrap();
    let env = server_env();
    let policy = TrustGatePolicy::default();
    let active_key = trust_key("lr.test", &public_key, false, None);

    // No trust material: preview is applicable and reports unverified, but the
    // default gate requires a verified signature. `confirmed` controls the
    // added-permissions check independently.
    let decision = evaluate_trust_gate(&parsed, &env, None, true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_unverified"]);
    assert_eq!(
        decision.preview.unwrap().package.signature,
        SignatureStatus::Unverified
    );
    let decision = evaluate_trust_gate(&parsed, &env, None, false, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(
        decision.reasons,
        vec!["permissions_unconfirmed", "signature_unverified"]
    );

    // Policy opt-out: unverified is allowed when not required, but added
    // permissions still need confirmation.
    let relaxed = TrustGatePolicy {
        require_verified_signature: false,
        ..TrustGatePolicy::default()
    };
    let decision = evaluate_trust_gate(&parsed, &env, None, true, &relaxed).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    assert!(decision.reasons.is_empty());
    let decision = evaluate_trust_gate(&parsed, &env, None, false, &relaxed).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["permissions_unconfirmed"]);

    // Verified signature with a trusted active key (no expiry): allowed once
    // the added permissions are confirmed.
    let valid_trust = trust_material(
        "lr.test",
        Some(signature.clone()),
        vec![active_key.clone()],
        None,
    );
    let decision = evaluate_trust_gate(&parsed, &env, Some(&valid_trust), true, &policy).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    let preview = decision.preview.unwrap();
    assert_eq!(preview.package.signature, SignatureStatus::Verified);
    assert_eq!(preview.status, PreviewStatus::Applicable);
    let decision = evaluate_trust_gate(&parsed, &env, Some(&valid_trust), false, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["permissions_unconfirmed"]);

    // Trust material without a signature stays unverified and is rejected.
    let no_signature = trust_material("lr.test", None, vec![active_key.clone()], None);
    let decision = evaluate_trust_gate(&parsed, &env, Some(&no_signature), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_unverified"]);

    // Invalid signature (hex well-formed but wrong).
    let invalid = trust_material(
        "lr.test",
        Some("00".repeat(64)),
        vec![active_key.clone()],
        None,
    );
    let decision = evaluate_trust_gate(&parsed, &env, Some(&invalid), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_invalid"]);
    // Negative verification results still reject even with the policy opt-out.
    let decision = evaluate_trust_gate(&parsed, &env, Some(&invalid), true, &relaxed).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_invalid"]);

    // Unknown key (no keys configured for the expected publisher).
    let unknown = trust_material("lr.test", Some(signature.clone()), Vec::new(), None);
    let decision = evaluate_trust_gate(&parsed, &env, Some(&unknown), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_key_unknown"]);

    // Revoked key never passes, even if it is the only valid signature key.
    let revoked = trust_key("lr.test", &public_key, true, None);
    let revoked_trust = trust_material(
        "lr.test",
        Some(signature.clone()),
        vec![revoked.clone()],
        None,
    );
    let decision = evaluate_trust_gate(&parsed, &env, Some(&revoked_trust), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_key_revoked"]);
    assert_eq!(
        decision.preview.unwrap().package.signature,
        SignatureStatus::KeyRevoked
    );
    // Key rotation: a revoked key plus an active key that verifies is allowed.
    let rotated = trust_material(
        "lr.test",
        Some(signature.clone()),
        vec![revoked, active_key.clone()],
        None,
    );
    let decision = evaluate_trust_gate(&parsed, &env, Some(&rotated), true, &policy).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    assert_eq!(
        decision.preview.unwrap().package.signature,
        SignatureStatus::Verified
    );

    // `not_after` boundaries: `now = not_after - 1` is active, `now = not_after`
    // is expired (matching the old `is_active_at`), and an expiry-carrying key
    // requires `Trust.now` for the gate even though preview treats a missing
    // `now` as "not evaluated".
    let expiring_key = trust_key("lr.test", &public_key, false, Some(1_000));
    let expiring_trust = |now: Option<i64>| {
        trust_material(
            "lr.test",
            Some(signature.clone()),
            vec![expiring_key.clone()],
            now,
        )
    };
    let missing_now = expiring_trust(None);
    let preview = preview_with_trust(&parsed, &env, Some(&missing_now)).unwrap();
    assert_eq!(preview.package.signature, SignatureStatus::Verified);
    assert!(preview.blocked_reasons.is_empty());
    let decision = evaluate_trust_gate(&parsed, &env, Some(&missing_now), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["trust_now_missing"]);
    let decision = evaluate_trust_gate(
        &parsed,
        &env,
        Some(&expiring_trust(Some(999))),
        true,
        &policy,
    )
    .unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    assert_eq!(
        decision.preview.unwrap().package.signature,
        SignatureStatus::Verified
    );
    let decision = evaluate_trust_gate(
        &parsed,
        &env,
        Some(&expiring_trust(Some(1_000))),
        true,
        &policy,
    )
    .unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_key_expired"]);
    let decision = evaluate_trust_gate(
        &parsed,
        &env,
        Some(&expiring_trust(Some(2_000))),
        true,
        &policy,
    )
    .unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_key_expired"]);

    // Policy switch: without the mandatory-now rule the gate follows preview
    // (missing now = active), while an explicit expiry still rejects.
    let no_now_policy = TrustGatePolicy {
        require_trust_now_for_expiry: false,
        ..TrustGatePolicy::default()
    };
    let decision =
        evaluate_trust_gate(&parsed, &env, Some(&missing_now), true, &no_now_policy).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    let decision = evaluate_trust_gate(
        &parsed,
        &env,
        Some(&expiring_trust(Some(2_000))),
        true,
        &no_now_policy,
    )
    .unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["signature_key_expired"]);

    // Publisher mismatch is rejected; it can coexist with a verified signature.
    let mismatched = trust_material(
        "lr.other",
        Some(signature.clone()),
        vec![trust_key("lr.other", &public_key, false, None)],
        None,
    );
    let decision = evaluate_trust_gate(&parsed, &env, Some(&mismatched), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["publisher_mismatch"]);
    let preview = decision.preview.unwrap();
    assert_eq!(preview.package.signature, SignatureStatus::Verified);
    assert_eq!(preview.status, PreviewStatus::Blocked);
    assert_eq!(preview.blocked_reasons, vec!["publisher_mismatch"]);
    // Keys for the declared publisher do not satisfy the mismatched expected
    // publisher: both reasons are reported.
    let mismatched_keys = trust_material(
        "lr.other",
        Some(signature.clone()),
        vec![active_key.clone()],
        None,
    );
    let decision =
        evaluate_trust_gate(&parsed, &env, Some(&mismatched_keys), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(
        decision.reasons,
        vec!["publisher_mismatch", "signature_key_unknown"]
    );

    // Whole-package pin mismatch: rejected before preview, no report.
    let pinned = Trust {
        expected_digest: Some("00".repeat(32)),
        ..valid_trust.clone()
    };
    let decision = evaluate_trust_gate(&parsed, &env, Some(&pinned), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["digest_mismatch"]);
    assert!(decision.preview.is_none());

    // Blocked preview reasons (permission denial) still reject with the
    // preview's own reason code.
    let mut denied_env = environment("server", "windows", "x64", "1.0.0");
    denied_env["permission_decisions"] = json!({ "denied": ["storage:read"] });
    let denied_env = env_from(denied_env);
    let decision =
        evaluate_trust_gate(&parsed, &denied_env, Some(&valid_trust), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["permission_denied"]);
    assert_eq!(decision.preview.unwrap().status, PreviewStatus::Blocked);

    // Not-applicable previews are rejected too.
    let server_only = single_component_package(
        "lr.test.serveronly",
        json!([{
            "id": "server",
            "group": "service",
            "required": true,
            "roles": ["server"],
            "runtime": "process",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "entry": { "program": "srv/plugin.exe", "transport": "stdio" }
        }]),
    );
    let decision = evaluate_trust_gate(&server_only, &web_env(), None, true, &relaxed).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["not_applicable"]);
    assert_eq!(
        decision.preview.unwrap().status,
        PreviewStatus::NotApplicable
    );
}

#[test]
fn trust_gate_handles_legacy_package_policy() {
    let zip = legacy_plugin_with_capabilities(json!([]));
    let parsed = inspect_bytes(&zip).unwrap();
    let env = server_env();
    let policy = TrustGatePolicy::default();
    assert_eq!(parsed.format, PackageFormat::LegacyPlugin);

    // allow_legacy=true (default): no new signature required; added
    // permissions still need confirmation and preview status still applies.
    let decision = evaluate_trust_gate(&parsed, &env, None, true, &policy).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    assert!(decision.reasons.is_empty());
    let preview = decision.preview.unwrap();
    assert_eq!(
        preview.package.signature,
        SignatureStatus::NotApplicableLegacy
    );
    assert_eq!(preview.status, PreviewStatus::Applicable);
    assert_eq!(preview.permissions.added, vec!["network", "storage:read"]);

    let decision = evaluate_trust_gate(&parsed, &env, None, false, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["permissions_unconfirmed"]);

    // allow_legacy=false: legacy packages are refused without running new
    // signature verification.
    let strict_new = TrustGatePolicy {
        allow_legacy: false,
        ..TrustGatePolicy::default()
    };
    let decision = evaluate_trust_gate(&parsed, &env, None, true, &strict_new).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["legacy_not_allowed"]);

    // A pin mismatch still rejects legacy packages (whole-package validation).
    let pinned = Trust {
        expected_digest: Some("00".repeat(32)),
        ..Trust::default()
    };
    let decision = evaluate_trust_gate(&parsed, &env, Some(&pinned), true, &policy).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["digest_mismatch"]);
    assert!(decision.preview.is_none());

    // New-format signature material is not applied to legacy packages: their
    // old loader policy stays responsible. A matching pin is accepted and the
    // signature stays `not_applicable_legacy`.
    let legacy_trust = Trust {
        expected_digest: Some(parsed.digest.clone()),
        signature: Some("00".repeat(64)),
        publisher: Some("lr.test".to_string()),
        keys: vec![trust_key("lr.test", &"11".repeat(32), false, None)],
        now: None,
    };
    let decision = evaluate_trust_gate(&parsed, &env, Some(&legacy_trust), true, &policy).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    assert_eq!(
        decision.preview.unwrap().package.signature,
        SignatureStatus::NotApplicableLegacy
    );

    // Legacy experience packages follow the same allow_legacy switch.
    let experience = old_experience_zip(
        &old_experience_manifest(),
        &minimal_experience("lr.official.episodes"),
        &[],
    );
    let experience = inspect_bytes(&experience).unwrap();
    assert_eq!(experience.format, PackageFormat::LegacyExperience);
    let android = env_from(environment("android", "android", "arm64", "1.0.0"));
    let decision = evaluate_trust_gate(&experience, &android, None, true, &policy).unwrap();
    assert!(decision.allowed, "{:?}", decision.reasons);
    let decision = evaluate_trust_gate(&experience, &android, None, true, &strict_new).unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reasons, vec!["legacy_not_allowed"]);
    assert_eq!(
        decision.preview.unwrap().package.signature,
        SignatureStatus::NotApplicableLegacy
    );
}

// --------------------------------------------------- 15e: grant revalidate --

fn grant_test_package() -> ParsedPackage {
    let manifest = base_manifest(json!([{
        "id": "server",
        "group": "service",
        "required": true,
        "roles": ["server"],
        "runtime": "process",
        "host_api": { "min": "1.0.0", "max": "2.0.0" },
        "entry": { "program": "srv/plugin.exe", "transport": "stdio" },
        "permissions": [
            { "name": "network" },
            { "name": "net.fetch", "scope": { "hosts": ["api.example.com"] } },
            { "name": "fs.read", "scope": { "roots": ["C:/media"] } },
            { "name": "secret.use", "scope": { "handles": ["api-key"], "hosts": ["api.example.com"] } },
            { "name": "schedule.request", "scope": {} },
            { "name": "catalog.write", "scope": {} },
            { "name": "blob.write", "scope": { "quota_bytes": 1048576 } }
        ]
    }]));
    pkg(manifest)
}

#[test]
fn grant_scope_revalidation_materializes_and_matches_declaration() {
    let package = grant_test_package();
    let net_scope = json!({ "hosts": ["api.example.com"] });
    let net_old_digest = "a4b7de79cf236d2b2d162e37e912d819e002cb8c8a1ba9e5068c012272647ba1";

    // Declared identities use the same materialized old-ledger digests as
    // preview, and the full component identity is `<package>/<component>`.
    let identity = declared_permission_identity(&package, "server", "net.fetch").unwrap();
    assert_eq!(
        identity,
        PermissionIdentity {
            component: "lr.test.mixed/server".to_string(),
            name: "net.fetch".to_string(),
            scope_digest: net_old_digest.to_string(),
        }
    );
    assert_eq!(
        declared_permission_identity(&package, "server", "fs.read")
            .unwrap()
            .scope_digest,
        "e3f8b67080d30049008910e9c3a067079f99d5d9205dfa3af5dad131c1b8a30e"
    );
    assert_eq!(
        declared_permission_identity(&package, "server", "secret.use")
            .unwrap()
            .scope_digest,
        "74836a03879e33857738c7726938a5c1aad28afe9ce413fbdb3decfd27a85965"
    );
    assert_eq!(
        declared_permission_identity(&package, "server", "schedule.request")
            .unwrap()
            .scope_digest,
        "1271f505384b6e781364855a1a786102683004ded4dc4cc66aafed5a5290783f"
    );
    assert_eq!(
        declared_permission_identity(&package, "server", "catalog.write")
            .unwrap()
            .scope_digest,
        "8321022152a88824ac22256784249685d7986dfab80afee3a22bddd733a2415b"
    );
    assert_eq!(
        declared_permission_identity(&package, "server", "blob.write")
            .unwrap()
            .scope_digest,
        "7f3e65ce0326869be740ad5961e5aa230e7a51e688d7d3299fda10582d88f13a"
    );
    assert_eq!(
        declared_permission_identity(&package, "server", "network")
            .unwrap()
            .scope_digest,
        ""
    );

    // A grant request omitting defaults is materialized and matches the
    // declaration; the returned scope carries the old default values.
    let grant = revalidate_grant_scope(&package, "server", "net.fetch", Some(&net_scope)).unwrap();
    assert_eq!(grant.identity, identity);
    assert_eq!(grant.scope_digest(), net_old_digest);
    assert_eq!(
        grant.scope,
        Some(json!({
            "hosts": ["api.example.com"],
            "max_bytes": 16 * 1024 * 1024,
            "methods": ["GET"],
            "rate_per_min": 60,
            "redirects": 0,
            "timeout_secs": 30
        }))
    );
    // Explicit defaults and reordered keys materialize to the same scope.
    let explicit = json!({
        "rate_per_min": 60,
        "timeout_secs": 30,
        "redirects": 0,
        "max_bytes": 16777216,
        "methods": ["GET"],
        "hosts": ["api.example.com"]
    });
    let grant_explicit =
        revalidate_grant_scope(&package, "server", "net.fetch", Some(&explicit)).unwrap();
    assert_eq!(grant_explicit.scope, grant.scope);
    assert_eq!(grant_explicit.scope_digest(), net_old_digest);
    assert!(declared_permission_matches(&package, "server", "net.fetch", Some(&explicit)).unwrap());

    // fs.read omitted defaults (read_only=true) and secret.use omitted defaults
    // materialize too.
    let fs_grant = revalidate_grant_scope(
        &package,
        "server",
        "fs.read",
        Some(&json!({ "roots": ["C:/media"] })),
    )
    .unwrap();
    assert_eq!(
        fs_grant.scope,
        Some(json!({ "read_only": true, "roots": ["C:/media"] }))
    );
    assert_eq!(
        fs_grant.scope_digest(),
        "e3f8b67080d30049008910e9c3a067079f99d5d9205dfa3af5dad131c1b8a30e"
    );
    let secret_grant = revalidate_grant_scope(
        &package,
        "server",
        "secret.use",
        Some(&json!({ "handles": ["api-key"], "hosts": ["api.example.com"] })),
    )
    .unwrap();
    assert_eq!(
        secret_grant.scope,
        Some(json!({
            "handles": ["api-key"],
            "hosts": ["api.example.com"],
            "inject": "header",
            "name": "Authorization",
            "prefix": "Bearer "
        }))
    );
    assert_eq!(
        secret_grant.scope_digest(),
        "74836a03879e33857738c7726938a5c1aad28afe9ce413fbdb3decfd27a85965"
    );

    // Scope-less baseline permission: no scope, empty digest; a scope object is
    // rejected.
    let network_grant = revalidate_grant_scope(&package, "server", "network", None).unwrap();
    assert_eq!(network_grant.scope, None);
    assert_eq!(network_grant.scope_digest(), "");
    assert!(declared_permission_matches(&package, "server", "network", None).unwrap());
    assert_eq!(
        revalidate_grant_scope(&package, "server", "network", Some(&json!({})))
            .unwrap_err()
            .code,
        "invalid_scope"
    );

    // Scope changes are a different identity: rejected, not silently granted.
    let different = json!({ "hosts": ["other.example"] });
    let error =
        revalidate_grant_scope(&package, "server", "net.fetch", Some(&different)).unwrap_err();
    assert_eq!(error.code, "scope_mismatch", "{error}");
    assert!(
        !declared_permission_matches(&package, "server", "net.fetch", Some(&different)).unwrap()
    );
    let error = revalidate_grant_scope(
        &package,
        "server",
        "fs.read",
        Some(&json!({ "roots": ["D:/other"] })),
    )
    .unwrap_err();
    assert_eq!(error.code, "scope_mismatch", "{error}");

    // Malformed scopes, unknown fields and missing scopes are rejected before
    // any comparison.
    for (permission, scope, code) in [
        (
            "net.fetch",
            json!({ "hosts": "not-a-list" }),
            "invalid_scope",
        ),
        (
            "net.fetch",
            json!({ "hosts": ["api.example.com"], "surprise": true }),
            "unknown_field",
        ),
        ("fs.read", json!({ "read_only": false }), "invalid_scope"),
        (
            "secret.use",
            json!({ "handles": [], "hosts": ["api.example.com"] }),
            "invalid_scope",
        ),
        ("blob.write", json!({ "quota_bytes": 0 }), "invalid_scope"),
    ] {
        let error =
            revalidate_grant_scope(&package, "server", permission, Some(&scope)).unwrap_err();
        assert_eq!(error.code, code, "{permission} {scope}: {error}");
        assert_eq!(
            declared_permission_matches(&package, "server", permission, Some(&scope))
                .unwrap_err()
                .code,
            code
        );
    }
    for permission in [
        "net.fetch",
        "fs.read",
        "secret.use",
        "schedule.request",
        "catalog.write",
        "blob.write",
    ] {
        assert_eq!(
            revalidate_grant_scope(&package, "server", permission, None)
                .unwrap_err()
                .code,
            "invalid_scope",
            "{permission}"
        );
        assert_eq!(
            revalidate_grant_scope(&package, "server", permission, Some(&Value::Null))
                .unwrap_err()
                .code,
            "invalid_scope",
            "{permission}"
        );
    }

    // Undeclared permission / component are explicit errors.
    assert_eq!(
        revalidate_grant_scope(&package, "server", "blob.read", Some(&json!({})))
            .unwrap_err()
            .code,
        "permission_not_declared"
    );
    assert_eq!(
        revalidate_grant_scope(&package, "missing", "net.fetch", Some(&net_scope))
            .unwrap_err()
            .code,
        "component_not_found"
    );

    // Preview uses the same identities: grants written with the old-ledger
    // digests make every declared permission existing, including the
    // scope-less baseline.
    let mut env = environment("server", "windows", "x64", "1.0.0");
    let grants: Vec<Value> = [
        ("network", ""),
        ("net.fetch", net_old_digest),
        (
            "fs.read",
            "e3f8b67080d30049008910e9c3a067079f99d5d9205dfa3af5dad131c1b8a30e",
        ),
        (
            "secret.use",
            "74836a03879e33857738c7726938a5c1aad28afe9ce413fbdb3decfd27a85965",
        ),
        (
            "schedule.request",
            "1271f505384b6e781364855a1a786102683004ded4dc4cc66aafed5a5290783f",
        ),
        (
            "catalog.write",
            "8321022152a88824ac22256784249685d7986dfab80afee3a22bddd733a2415b",
        ),
        (
            "blob.write",
            "7f3e65ce0326869be740ad5961e5aa230e7a51e688d7d3299fda10582d88f13a",
        ),
    ]
    .iter()
    .map(|(permission, digest)| {
        json!({
            "subject": "alice",
            "source": "local",
            "device": "device-1",
            "component": "lr.test.mixed/server",
            "permission": permission,
            "scope_digest": digest
        })
    })
    .collect();
    env["grants"] = json!(grants);
    let report = preview(&package, &env_from(env)).unwrap();
    assert_eq!(report.status, PreviewStatus::Applicable);
    assert_eq!(report.permissions.added, Vec::<String>::new());
    assert_eq!(
        report.permissions.existing,
        vec![
            "blob.write",
            "catalog.write",
            "fs.read",
            "net.fetch",
            "network",
            "schedule.request",
            "secret.use"
        ]
    );
    assert!(!report.permissions.requires_confirmation);
}
