//! Host grant ledger tests: T17 shape/canonical bytes, scope/expiry semantics,
//! conservative metadata handling and corruption behaviour.

use std::fs;
use std::path::Path;

use localreel_kernel::time::now_secs;
use localreel_plugin::host_ledger::{
    grants_path_in, meta_path_in, HostGrantLedger, GRANT_LEDGER_SCHEMA,
};
use localreel_plugin::{ActiveProvider, PluginGrants};
use serde_json::{json, Value};

fn data_dir_of(temp: &tempfile::TempDir) -> std::path::PathBuf {
    temp.path().join("data")
}

fn write_user_file(data: &Path, name: &str, contents: &str) {
    let user = data.join("user");
    fs::create_dir_all(&user).unwrap();
    fs::write(user.join(name), contents).unwrap();
}

#[test]
fn grants_json_is_t17_canonical_and_sorted() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    // Grant out of sorted order to prove deterministic ordering.
    ledger
        .grant_service("viewer", "storage.provider", "webdav")
        .unwrap();
    ledger
        .grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            Some(1),
            None,
        )
        .unwrap();
    let text = fs::read_to_string(grants_path_in(&data)).unwrap();
    let expected = "{\n  \"active\": [\n    {\n      \"capability\": \"net.fetch\",\n      \"provider\": \"core\",\n      \"subject\": \"plugin:webdav:0.1.0\"\n    },\n    {\n      \"capability\": \"storage.provider\",\n      \"provider\": \"webdav\",\n      \"subject\": \"viewer\"\n    }\n  ],\n  \"revision\": 2,\n  \"revoked\": [],\n  \"schema\": \"localreel.grant-ledger/v1\"\n}\n";
    assert_eq!(text, expected, "grants.json must be T17 canonical JSON");
    assert!(!text.contains('\r'));
    assert!(text.ends_with("}\n"));

    // No-op services/grants do not bump the revision or rewrite the file.
    let again = ledger
        .grant_service("viewer", "storage.provider", "webdav")
        .unwrap();
    assert!(!again.changed);
    assert_eq!(again.revision, 2);
    assert_eq!(fs::read_to_string(grants_path_in(&data)).unwrap(), text);

    // T17-shaped document is readable and strict.
    let doc = ledger.ledger_value().unwrap();
    assert_eq!(doc["schema"], GRANT_LEDGER_SCHEMA);
    assert_eq!(doc["revision"], 2);
    assert_eq!(doc["active"].as_array().unwrap().len(), 2);
    assert_eq!(doc["revoked"].as_array().unwrap().len(), 0);
}

#[test]
fn expiry_and_version_scope_follow_the_old_store() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    let now = now_secs();

    // Per-version grant: v0.1.0 never authorizes v0.2.0.
    ledger
        .grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            None,
            None,
        )
        .unwrap();
    assert!(ledger.is_active("webdav", "0.1.0", "net.fetch").unwrap());
    assert!(!ledger.is_active("webdav", "0.2.0", "net.fetch").unwrap());

    // Expired grants are not active but are still listed as historical rows.
    ledger
        .grant(
            "expired",
            "0.1.0",
            "blob.read",
            json!({"quota_bytes": 1048576}),
            None,
            Some(now - 10),
        )
        .unwrap();
    assert!(!ledger.is_active("expired", "0.1.0", "blob.read").unwrap());
    assert!(ledger.active("expired", "0.1.0").unwrap().is_empty());
    let listed = ledger.list(Some("expired")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].expires_at, Some(now - 10));
    assert!(!listed[0].is_active_at(now));

    // Unknown / forbidden capabilities are rejected before any file write.
    let before = fs::read(grants_path_in(&data)).unwrap();
    assert!(ledger
        .grant("webdav", "0.1.0", "nope", json!({}), None, None)
        .is_err());
    assert!(ledger
        .grant("webdav", "0.1.0", "process.spawn", json!({}), None, None)
        .is_err());
    assert!(ledger
        .grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": []}),
            None,
            None
        )
        .is_err());
    assert_eq!(fs::read(grants_path_in(&data)).unwrap(), before);
}

#[test]
fn missing_metadata_is_conservative_and_corruption_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    ledger
        .grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            Some(4),
            None,
        )
        .unwrap();
    // Delete only the metadata: grants.json still says active, but without the
    // approved scope the host must treat the permission as not granted.
    fs::remove_file(meta_path_in(&data)).unwrap();
    let reopened = HostGrantLedger::open(&data).unwrap();
    assert!(!reopened.is_active("webdav", "0.1.0", "net.fetch").unwrap());
    assert!(reopened.active("webdav", "0.1.0").unwrap().is_empty());
    assert!(reopened.list(Some("webdav")).unwrap().is_empty());
    let decision = reopened
        .check_access("plugin:webdav:0.1.0", "net.fetch", "core", &[])
        .unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reason, "grant-metadata-missing");
    assert_eq!(decision.ledger, "granted");
    // Re-granting repairs the metadata (explicit administrator decision).
    // It is unchanged in grants.json but missing in meta, so it is rewritten.
    reopened
        .grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            Some(4),
            None,
        )
        .unwrap();
    assert!(reopened.is_active("webdav", "0.1.0", "net.fetch").unwrap());

    // Corrupt grants.json is an error, never silently replaced.
    let corrupt = tempfile::tempdir().unwrap();
    let corrupt_data = data_dir_of(&corrupt);
    write_user_file(&corrupt_data, "grants.json", "{ not json");
    assert!(HostGrantLedger::open(&corrupt_data).is_err());
    assert_eq!(
        fs::read_to_string(grants_path_in(&corrupt_data)).unwrap(),
        "{ not json"
    );

    // A T17 entry with an extra field violates the strict entry shape.
    let extra = tempfile::tempdir().unwrap();
    let extra_data = data_dir_of(&extra);
    write_user_file(
        &extra_data,
        "grants.json",
        r#"{
  "schema": "localreel.grant-ledger/v1",
  "revision": 1,
  "active": [
    {"subject": "plugin:webdav:0.1.0", "capability": "net.fetch", "provider": "core", "scope": {}}
  ],
  "revoked": []
}
"#,
    );
    assert!(HostGrantLedger::open(&extra_data).is_err());

    // Active and revoked entries must be disjoint.
    let overlap = tempfile::tempdir().unwrap();
    let overlap_data = data_dir_of(&overlap);
    write_user_file(
        &overlap_data,
        "grants.json",
        r#"{
  "schema": "localreel.grant-ledger/v1",
  "revision": 1,
  "active": [{"subject": "viewer", "capability": "storage.provider", "provider": "webdav"}],
  "revoked": [{"subject": "viewer", "capability": "storage.provider", "provider": "webdav"}]
}
"#,
    );
    assert!(HostGrantLedger::open(&overlap_data).is_err());

    // A corrupt metadata file is also an error (identity is in grants.json, but
    // a torn metadata document must not be silently discarded and rewritten).
    let bad_meta = tempfile::tempdir().unwrap();
    let bad_meta_data = data_dir_of(&bad_meta);
    write_user_file(
        &bad_meta_data,
        "grants.json",
        &fs::read_to_string(grants_path_in(&data)).unwrap(),
    );
    write_user_file(&bad_meta_data, "grants.meta.json", "{ broken");
    assert!(HostGrantLedger::open(&bad_meta_data).is_err());
}

#[test]
fn check_access_handles_plugin_permissions_and_service_triples() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    ledger
        .grant(
            "webdav",
            "0.1.0",
            "net.fetch",
            json!({"hosts": ["nas.local"]}),
            None,
            None,
        )
        .unwrap();

    // Plugin permissions are host-provided (`provider = core`), so the T17
    // provider view is not consulted; T17's own check_access does not cover
    // this category (OD-11).
    let plugin = ledger
        .check_access("plugin:webdav:0.1.0", "net.fetch", "core", &[])
        .unwrap();
    assert!(plugin.allowed);
    assert_eq!(plugin.reason, "granted");
    let missing = ledger
        .check_access("plugin:webdav:0.2.0", "net.fetch", "core", &[])
        .unwrap();
    assert!(!missing.allowed);
    assert_eq!(missing.reason, "not-granted");

    // Service triples follow T17's order: provider active first, then ledger.
    let webdav = ActiveProvider::new("webdav", &["storage.provider"]);
    ledger
        .grant_service("viewer", "storage.provider", "webdav")
        .unwrap();
    let allowed = ledger
        .check_access(
            "viewer",
            "storage.provider",
            "webdav",
            std::slice::from_ref(&webdav),
        )
        .unwrap();
    assert!(allowed.allowed && allowed.reason == "granted");
    let no_provider = ledger
        .check_access("viewer", "storage.provider", "webdav", &[])
        .unwrap();
    assert!(!no_provider.allowed && no_provider.reason == "provider-not-active");
    let stranger = ledger
        .check_access(
            "stranger",
            "storage.provider",
            "webdav",
            std::slice::from_ref(&webdav),
        )
        .unwrap();
    assert!(!stranger.allowed && stranger.reason == "not-granted");
    ledger
        .revoke_service("viewer", "storage.provider", "webdav")
        .unwrap();
    let revoked = ledger
        .check_access(
            "viewer",
            "storage.provider",
            "webdav",
            std::slice::from_ref(&webdav),
        )
        .unwrap();
    assert!(!revoked.allowed && revoked.reason == "grant-revoked");

    // Device subjects need device reporting/selection (not wired in 18a).
    ledger
        .grant_service("device:tv", "storage.provider", "webdav")
        .unwrap();
    let device = ledger
        .check_access("device:tv", "storage.provider", "webdav", &[webdav])
        .unwrap();
    assert!(!device.allowed);
    assert_eq!(device.reason, "device-selection-required");
    assert_eq!(device.ledger, "granted");
}

#[test]
fn plugin_grants_enum_exposes_the_same_methods_as_the_legacy_store() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    let grants = PluginGrants::Ledger(ledger);
    assert!(grants.as_db().is_none());
    assert!(grants.as_ledger().is_some());
    let grant = grants
        .grant(
            "webdav",
            "0.1.0",
            "fs.read",
            json!({"roots": ["/library"], "read_only": true}),
            Some(3),
            None,
        )
        .unwrap();
    assert_eq!(grant.tier, 2);
    assert!(grants.is_active("webdav", "0.1.0", "fs.read").unwrap());
    assert_eq!(grants.active("webdav", "0.1.0").unwrap().len(), 1);
    assert_eq!(grants.list(Some("webdav")).unwrap().len(), 1);
    assert!(grants.revoke("webdav", "0.1.0", "fs.read").unwrap());
    assert!(!grants.is_active("webdav", "0.1.0", "fs.read").unwrap());
    assert_eq!(grants.list(Some("webdav")).unwrap().len(), 1);
}

#[test]
fn revoked_token_collisions_do_not_merge_or_revive_versions() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    let scope = json!({"hosts": ["nas.local"]});
    // `0.1.0+build` and `0.1.0_build` map to the same T17 token.
    ledger
        .grant(
            "webdav",
            "0.1.0+build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .unwrap();
    let active_conflict = ledger
        .grant(
            "webdav",
            "0.1.0_build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .unwrap_err();
    assert!(
        active_conflict
            .to_string()
            .contains("same T17 version token"),
        "active-token conflict must be rejected: {active_conflict}"
    );
    assert!(ledger.active("webdav", "0.1.0_build").unwrap().is_empty());
    assert_eq!(ledger.active("webdav", "0.1.0+build").unwrap().len(), 1);

    // Revoke the original version. The tombstone keeps `0.1.0+build`; granting
    // the token-squatting `0.1.0_build` must not be accepted and must not clear
    // the tombstone or authorize a rollback to `0.1.0+build`.
    assert!(ledger.revoke("webdav", "", "net.fetch").unwrap());
    let revoked_conflict = ledger
        .grant(
            "webdav",
            "0.1.0_build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .unwrap_err();
    assert!(
        revoked_conflict.to_string().contains("0.1.0+build"),
        "revoked-token conflict must name the original version: {revoked_conflict}"
    );
    assert!(ledger.active("webdav", "0.1.0_build").unwrap().is_empty());
    assert!(ledger.active("webdav", "0.1.0+build").unwrap().is_empty());
    assert!(!ledger
        .is_active("webdav", "0.1.0_build", "net.fetch")
        .unwrap());
    assert!(!ledger
        .is_active("webdav", "0.1.0+build", "net.fetch")
        .unwrap());
    let meta: Value = serde_json::from_slice(&fs::read(meta_path_in(&data)).unwrap()).unwrap();
    let tombstone = &meta["revokedEntries"]["plugin:webdav:0.1.0_build|net.fetch|core"];
    assert_eq!(tombstone["pluginVersion"], "0.1.0+build");
    let decision = ledger
        .check_access("plugin:webdav:0.1.0_build", "net.fetch", "core", &[])
        .unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reason, "grant-revoked");

    // Explicit re-grant of the original version clears the tombstone and
    // authorizes only that exact version.
    let regranted = ledger
        .grant(
            "webdav",
            "0.1.0+build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .unwrap();
    assert_eq!(regranted.plugin_version, "0.1.0+build");
    assert!(ledger.active("webdav", "0.1.0_build").unwrap().is_empty());
    assert_eq!(ledger.active("webdav", "0.1.0+build").unwrap().len(), 1);
    assert!(ledger
        .is_active("webdav", "0.1.0+build", "net.fetch")
        .unwrap());
    assert!(!ledger
        .is_active("webdav", "0.1.0_build", "net.fetch")
        .unwrap());

    // Rollback/reopen: revoke again, reopen the ledger, and confirm the
    // tombstone still blocks the token-squatting version while an explicit
    // re-grant of the original version remains possible.
    assert!(ledger.revoke("webdav", "", "net.fetch").unwrap());
    let reopened = HostGrantLedger::open(&data).unwrap();
    assert!(reopened.active("webdav", "0.1.0+build").unwrap().is_empty());
    assert!(reopened.active("webdav", "0.1.0_build").unwrap().is_empty());
    assert!(!reopened
        .is_active("webdav", "0.1.0+build", "net.fetch")
        .unwrap());
    assert!(reopened
        .grant(
            "webdav",
            "0.1.0_build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .is_err());
    let meta_after: Value =
        serde_json::from_slice(&fs::read(meta_path_in(&data)).unwrap()).unwrap();
    assert_eq!(
        meta_after["revokedEntries"]["plugin:webdav:0.1.0_build|net.fetch|core"]["pluginVersion"],
        "0.1.0+build"
    );
    reopened
        .grant("webdav", "0.1.0+build", "net.fetch", scope, Some(2), None)
        .unwrap();
    assert!(reopened
        .is_active("webdav", "0.1.0+build", "net.fetch")
        .unwrap());
    assert!(!reopened
        .is_active("webdav", "0.1.0_build", "net.fetch")
        .unwrap());
}

#[test]
fn t17_written_revocation_preserves_original_version_for_regrant() {
    let temp = tempfile::tempdir().unwrap();
    let data = data_dir_of(&temp);
    let ledger = HostGrantLedger::open(&data).unwrap();
    let scope = json!({"hosts": ["nas.local"]});
    ledger
        .grant(
            "webdav",
            "0.1.0+build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .unwrap();

    // Simulate T17 tooling moving the triple from `active` to `revoked`
    // without touching `grants.meta.json` (T17 only knows the T17 ledger).
    let grants_path = grants_path_in(&data);
    let mut doc: Value = serde_json::from_slice(&fs::read(&grants_path).unwrap()).unwrap();
    let moved = doc["active"].as_array_mut().unwrap().remove(0);
    doc["revoked"].as_array_mut().unwrap().push(moved);
    doc["revision"] = json!(doc["revision"].as_u64().unwrap() + 1);
    fs::write(&grants_path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    let reopened = HostGrantLedger::open(&data).unwrap();
    assert!(!reopened
        .is_active("webdav", "0.1.0+build", "net.fetch")
        .unwrap());
    assert!(reopened.active("webdav", "0.1.0+build").unwrap().is_empty());
    // The original version is carried into the tombstone: the token-squatting
    // version is still rejected and the revoked row shows the original version.
    let revoked_rows = reopened.list(Some("webdav")).unwrap();
    assert!(revoked_rows
        .iter()
        .any(|grant| grant.plugin_version == "0.1.0+build" && grant.revoked_at.is_some()));
    let conflict = reopened
        .grant(
            "webdav",
            "0.1.0_build",
            "net.fetch",
            scope.clone(),
            Some(1),
            None,
        )
        .unwrap_err();
    assert!(conflict.to_string().contains("0.1.0+build"), "{conflict}");

    // Explicit re-grant of the original version still works after the T17 write.
    reopened
        .grant("webdav", "0.1.0+build", "net.fetch", scope, Some(2), None)
        .unwrap();
    assert!(reopened
        .is_active("webdav", "0.1.0+build", "net.fetch")
        .unwrap());
    assert!(!reopened
        .is_active("webdav", "0.1.0_build", "net.fetch")
        .unwrap());
}
