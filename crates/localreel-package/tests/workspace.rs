//! T11/11a: `localreel.workspace/v1` strict schema, import preview and safe
//! member reading. These tests are pure: no host, no filesystem outside
//! tempfiles, no installation, no grants.

use std::collections::BTreeMap;
use std::io::Write;

use localreel_package::{
    digest_bytes, inspect_bytes, read_member_bytes, validate_workspace, workspace_import_preview,
    PackageFormat, PreferenceValue, Workspace, WorkspaceAvailable, WorkspaceError,
    WorkspaceExperience, WorkspaceHost, WorkspaceLayout, WorkspaceTab, WORKSPACE_SCHEMA,
};
use serde_json::{json, Value};

fn valid_workspace() -> Value {
    json!({
        "schema": WORKSPACE_SCHEMA,
        "host": {
            "role": "android",
            "host_api": "1.0.0",
            "platform": "android",
            "arch": "arm64"
        },
        "experiences": [
            {
                "id": "lr.test.unified",
                "version": "1.0.0",
                "digest": "620500c1f46ec58d8a55d2a2353b80316ec9cd59796c7e7b90b81ae20d4c7902",
                "component": "lr.test.unified.exp",
                "main": true
            }
        ],
        "layout": {
            "startup": "last",
            "last_tab": "home",
            "end_policy": "nextEpisode",
            "tabs": [
                { "key": "library", "visible": true },
                { "key": "home", "visible": false }
            ]
        },
        "preferences": {
            "language": "zh",
            "theme": "dark",
            "autoNext": true,
            "watchVolume": 60
        }
    })
}

fn parse_error(value: &Value) -> WorkspaceError {
    validate_workspace(&serde_json::to_vec(value).unwrap()).unwrap_err()
}

#[test]
fn workspace_accepts_public_refs_layout_and_canonicalizes() {
    let mut value = valid_workspace();
    // A second experience out of order proves canonical sorting.
    value["experiences"].as_array_mut().unwrap().push(json!({
        "id": "lr.test.other",
        "version": "0.1.0",
        "digest": "0000000000000000000000000000000000000000000000000000000000000000"
    }));
    let workspace = validate_workspace(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(workspace.schema, WORKSPACE_SCHEMA);
    assert_eq!(workspace.host.role, localreel_package::Role::Android);
    assert_eq!(workspace.host.host_api, "1.0.0");
    assert_eq!(workspace.host.platform.as_deref(), Some("android"));
    assert_eq!(workspace.experiences.len(), 2);
    assert_eq!(workspace.experiences[0].id, "lr.test.other");
    assert_eq!(workspace.experiences[1].id, "lr.test.unified");
    assert!(workspace.experiences[1].main);
    assert_eq!(workspace.main_experience().unwrap().id, "lr.test.unified");
    let layout = workspace.layout.as_ref().unwrap();
    assert_eq!(layout.startup.as_deref(), Some("last"));
    assert_eq!(layout.last_tab.as_deref(), Some("home"));
    assert_eq!(layout.end_policy.as_deref(), Some("nextEpisode"));
    assert_eq!(layout.tabs[0].key, "home");
    assert!(!layout.tabs[0].visible);
    assert_eq!(layout.tabs[1].key, "library");
    assert_eq!(
        workspace.preferences.get("language"),
        Some(&PreferenceValue::Text("zh".to_string()))
    );
    assert_eq!(
        workspace.preferences.get("watchVolume"),
        Some(&PreferenceValue::Integer(60))
    );

    // Canonical JSON round-trips and carries only the public fields.
    let text = workspace.to_json().unwrap();
    let reparsed = validate_workspace(text.as_bytes()).unwrap();
    assert_eq!(reparsed, workspace);
    assert_eq!(reparsed.to_json().unwrap(), text);
    for forbidden in [
        "token",
        "grant",
        "permission",
        "server",
        "account",
        "device",
        "path",
        "url",
        "scope",
    ] {
        assert!(
            !text.contains(&format!("\"{forbidden}\"")),
            "canonical workspace leaked {forbidden}: {text}"
        );
    }
}

#[test]
fn workspace_rejects_paths_tokens_grants_and_devices() {
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "top-level token",
            {
                let mut value = valid_workspace();
                value["token"] = json!("secret");
                value
            },
            "token",
        ),
        (
            "top-level server id",
            {
                let mut value = valid_workspace();
                value["serverId"] = json!("srv-1");
                value
            },
            "serverId",
        ),
        (
            "nested device on host",
            {
                let mut value = valid_workspace();
                value["host"]["device"] = json!("phone-a");
                value
            },
            "host.device",
        ),
        (
            "path on an experience",
            {
                let mut value = valid_workspace();
                value["experiences"][0]["path"] = json!("C:/Users/me/secret");
                value
            },
            "experiences[0].path",
        ),
        (
            "grants list",
            {
                let mut value = valid_workspace();
                value["grants"] = json!(["history.record"]);
                value
            },
            "grants",
        ),
        (
            "permissions list",
            {
                let mut value = valid_workspace();
                value["experiences"][0]["permissions"] = json!(["history.record"]);
                value
            },
            "experiences[0].permissions",
        ),
        (
            "url on a tab",
            {
                let mut value = valid_workspace();
                value["layout"]["tabs"][0]["url"] = json!("https://example.com");
                value
            },
            "layout.tabs[0].url",
        ),
        (
            "account on preferences",
            {
                let mut value = valid_workspace();
                value["preferences"]["account"] = json!("alice");
                value
            },
            "preferences.account",
        ),
        (
            "private key",
            {
                let mut value = valid_workspace();
                value["private_key"] = json!("00112233");
                value
            },
            "private_key",
        ),
        (
            "authorization header",
            {
                let mut value = valid_workspace();
                value["authorization"] = json!("Bearer x");
                value
            },
            "authorization",
        ),
        (
            "file path",
            {
                let mut value = valid_workspace();
                value["file"] = json!("experience.json");
                value
            },
            "file",
        ),
        (
            "scope digest",
            {
                let mut value = valid_workspace();
                value["experiences"][0]["scope_digest"] = json!("abc");
                value
            },
            "experiences[0].scope_digest",
        ),
        (
            "source",
            {
                let mut value = valid_workspace();
                value["source"] = json!("remote");
                value
            },
            "source",
        ),
    ];
    for (label, value, expected_field) in cases {
        let error = parse_error(&value);
        assert_eq!(error.code, "forbidden_field", "{label}: {error}");
        assert_eq!(
            error.field.as_deref(),
            Some(expected_field),
            "{label}: {error}"
        );
    }
}

#[test]
fn workspace_rejects_paths_urls_and_identity_values_even_in_allowed_fields() {
    // Every allowed string field is constrained so a path, URL or device id
    // cannot travel as a value either.
    let mut value = valid_workspace();
    value["host"]["platform"] = json!("/etc/passwd");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["host"]["arch"] = json!("https://example.com");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["host"]["host_api"] = json!("1.0.0; rm -rf /");
    assert_eq!(parse_error(&value).code, "invalid_host_api");

    let mut value = valid_workspace();
    value["experiences"][0]["id"] = json!("../lr.test.unified");
    assert_eq!(parse_error(&value).code, "invalid_id");

    let mut value = valid_workspace();
    value["experiences"][0]["digest"] = json!("../../secret");
    assert_eq!(parse_error(&value).code, "invalid_digest");

    let mut value = valid_workspace();
    value["experiences"][0]["component"] = json!("a/b");
    assert_eq!(parse_error(&value).code, "invalid_id");

    let mut value = valid_workspace();
    value["layout"]["last_tab"] = json!("../home");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["layout"]["tabs"][0]["key"] = json!("a/b");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["layout"]["startup"] = json!("file:///etc/passwd");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["layout"]["end_policy"] = json!("exec");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["preferences"]["language"] = json!("../../en");
    assert_eq!(parse_error(&value).code, "invalid_preference");

    let mut value = valid_workspace();
    value["preferences"]["theme"] = json!("https://evil.example");
    assert_eq!(parse_error(&value).code, "invalid_preference");
}

#[test]
fn workspace_rejects_unknown_fields_and_wrong_types() {
    let mut value = valid_workspace();
    value["extra"] = json!(true);
    let error = parse_error(&value);
    assert_eq!(error.code, "unknown_field", "{error}");

    let mut value = valid_workspace();
    value["host"]["extra"] = json!(true);
    assert_eq!(parse_error(&value).code, "unknown_field");

    let mut value = valid_workspace();
    value["experiences"][0]["extra"] = json!("x");
    assert_eq!(parse_error(&value).code, "unknown_field");

    let mut value = valid_workspace();
    value["layout"]["tabs"][0]["visible"] = json!("yes");
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["preferences"]["autoNext"] = json!("true");
    assert_eq!(parse_error(&value).code, "invalid_preference");

    let mut value = valid_workspace();
    value["preferences"]["watchVolume"] = json!(101);
    assert_eq!(parse_error(&value).code, "invalid_preference");

    let mut value = valid_workspace();
    value["preferences"]["watchVolume"] = json!(50.5);
    assert_eq!(parse_error(&value).code, "invalid_field");

    let mut value = valid_workspace();
    value["schema"] = json!("localreel.workspace/v2");
    assert_eq!(parse_error(&value).code, "schema_unsupported");

    let mut value = valid_workspace();
    value["host"].as_object_mut().unwrap().remove("role");
    assert_eq!(parse_error(&value).code, "missing_field");

    let error = validate_workspace(b"not json").unwrap_err();
    assert_eq!(error.code, "json_invalid");
    let error = validate_workspace(b"[]").unwrap_err();
    assert_eq!(error.code, "json_invalid");
}

#[test]
fn workspace_checks_main_rules_and_limits() {
    let mut value = valid_workspace();
    value["experiences"].as_array_mut().unwrap().push(json!({
        "id": "lr.test.second",
        "version": "1.0.0",
        "digest": "1111111111111111111111111111111111111111111111111111111111111111",
        "main": true
    }));
    let error = parse_error(&value);
    assert_eq!(error.code, "multiple_main", "{error}");

    let mut value = valid_workspace();
    value["experiences"].as_array_mut().unwrap().push(json!({
        "id": "lr.test.unified",
        "version": "1.0.0",
        "digest": "1111111111111111111111111111111111111111111111111111111111111111"
    }));
    assert_eq!(parse_error(&value).code, "duplicate_experience");

    let mut value = valid_workspace();
    value["experiences"] = json!([]);
    let empty = validate_workspace(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(empty.experiences.is_empty());
    assert!(empty.main_experience().is_none());

    let mut value = valid_workspace();
    value["experiences"] = Value::Array(
        (0..129)
            .map(|index| {
                json!({
                    "id": format!("lr.test.p{index}"),
                    "version": "1.0.0",
                    "digest": "2222222222222222222222222222222222222222222222222222222222222222"
                })
            })
            .collect(),
    );
    assert_eq!(parse_error(&value).code, "limit_exceeded");

    let mut value = valid_workspace();
    value["layout"]["tabs"] = Value::Array(
        (0..65)
            .map(|index| json!({ "key": format!("tab{index}") }))
            .collect(),
    );
    assert_eq!(parse_error(&value).code, "limit_exceeded");

    let mut value = valid_workspace();
    value["layout"]["tabs"] = json!([
        { "key": "home" },
        { "key": "home" }
    ]);
    assert_eq!(parse_error(&value).code, "invalid_field");

    let oversized = vec![b' '; localreel_package::workspace::MAX_WORKSPACE_BYTES + 1];
    assert_eq!(
        validate_workspace(&oversized).unwrap_err().code,
        "limit_exceeded"
    );
}

#[test]
fn workspace_preferences_are_whitelisted_and_null_is_accepted() {
    let mut value = valid_workspace();
    value["preferences"] = json!({
        "language": "en-US",
        "theme": "system",
        "autoNext": false,
        "keepAwake": true,
        "compatible": true,
        "feedMuted": false,
        "watchMuted": true,
        "watchVolume": 0
    });
    let workspace = validate_workspace(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(workspace.preferences.len(), 8);

    let mut value = valid_workspace();
    value["preferences"] = json!({ "token": "x" });
    assert_eq!(parse_error(&value).code, "forbidden_field");

    let mut value = valid_workspace();
    value["preferences"] = json!({ "unknown": true });
    assert_eq!(parse_error(&value).code, "invalid_preference");

    let mut value = valid_workspace();
    value["preferences"] = Value::Null;
    let workspace = validate_workspace(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(workspace.preferences.is_empty());

    // Direct construction is validated on export too.
    let bad = Workspace {
        schema: WORKSPACE_SCHEMA.to_string(),
        host: WorkspaceHost {
            role: localreel_package::Role::Android,
            host_api: "1.0.0".to_string(),
            platform: Some("android".to_string()),
            arch: None,
        },
        experiences: vec![WorkspaceExperience {
            id: "lr.test.unified".to_string(),
            version: "1.0.0".to_string(),
            digest: "not-a-digest".to_string(),
            component: None,
            main: true,
        }],
        layout: None,
        preferences: BTreeMap::new(),
    };
    assert_eq!(bad.to_json().unwrap_err().code, "invalid_digest");
}

#[test]
fn workspace_import_preview_reports_resolved_missing_incompatible_and_digest_mismatch() {
    let digest_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let digest_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let workspace = Workspace::from_parts(
        WorkspaceHost {
            role: localreel_package::Role::Android,
            host_api: "1.0.0".to_string(),
            platform: Some("android".to_string()),
            arch: Some("arm64".to_string()),
        },
        vec![
            WorkspaceExperience {
                id: "lr.test.installed".to_string(),
                version: "1.0.0".to_string(),
                digest: digest_a.to_string(),
                component: Some("lr.test.installed.exp".to_string()),
                main: true,
            },
            WorkspaceExperience {
                id: "lr.test.offered".to_string(),
                version: "2.0.0".to_string(),
                digest: digest_b.to_string(),
                component: None,
                main: false,
            },
            WorkspaceExperience {
                id: "lr.test.missing".to_string(),
                version: "1.0.0".to_string(),
                digest: digest_a.to_string(),
                component: None,
                main: false,
            },
            WorkspaceExperience {
                id: "lr.test.changed".to_string(),
                version: "1.0.0".to_string(),
                digest: digest_a.to_string(),
                component: None,
                main: false,
            },
            WorkspaceExperience {
                id: "lr.test.wrongcomp".to_string(),
                version: "1.0.0".to_string(),
                digest: digest_a.to_string(),
                component: Some("lr.test.wrongcomp.missing".to_string()),
                main: false,
            },
            WorkspaceExperience {
                id: "lr.test.nocomp".to_string(),
                version: "1.0.0".to_string(),
                digest: digest_a.to_string(),
                component: None,
                main: false,
            },
        ],
        Some(WorkspaceLayout {
            startup: Some("last".to_string()),
            last_tab: Some("home".to_string()),
            end_policy: None,
            tabs: vec![WorkspaceTab {
                key: "home".to_string(),
                visible: true,
            }],
        }),
        BTreeMap::new(),
    )
    .unwrap();

    let installed = vec![
        WorkspaceAvailable {
            id: "lr.test.installed".to_string(),
            version: "1.0.0".to_string(),
            digest: digest_a.to_string(),
            components: vec!["lr.test.installed.exp".to_string()],
        },
        WorkspaceAvailable {
            id: "lr.test.changed".to_string(),
            version: "1.0.0".to_string(),
            digest: digest_b.to_string(),
            components: vec!["lr.test.changed.exp".to_string()],
        },
    ];
    let catalog = vec![
        WorkspaceAvailable {
            id: "lr.test.offered".to_string(),
            version: "2.0.0".to_string(),
            digest: digest_b.to_string(),
            components: vec!["lr.test.offered.exp".to_string()],
        },
        WorkspaceAvailable {
            id: "lr.test.wrongcomp".to_string(),
            version: "1.0.0".to_string(),
            digest: digest_a.to_string(),
            components: vec!["lr.test.wrongcomp.exp".to_string()],
        },
        WorkspaceAvailable {
            id: "lr.test.nocomp".to_string(),
            version: "1.0.0".to_string(),
            digest: digest_a.to_string(),
            components: Vec::new(),
        },
    ];
    let installed_before = installed.clone();
    let catalog_before = catalog.clone();

    let preview = workspace_import_preview(&workspace, &catalog, &installed);
    assert_eq!(preview.schema, WORKSPACE_SCHEMA);
    assert_eq!(preview.host.role, localreel_package::Role::Android);

    assert_eq!(preview.resolved.len(), 2);
    assert_eq!(preview.resolved[0].id, "lr.test.installed");
    assert!(preview.resolved[0].installed);
    assert!(preview.resolved[0].main);
    assert_eq!(preview.resolved[1].id, "lr.test.offered");
    assert!(!preview.resolved[1].installed);
    assert!(!preview.resolved[1].main);

    assert_eq!(preview.missing.len(), 1);
    assert_eq!(preview.missing[0].id, "lr.test.missing");

    assert_eq!(preview.digest_mismatch.len(), 1);
    assert_eq!(preview.digest_mismatch[0].id, "lr.test.changed");
    assert_eq!(preview.digest_mismatch[0].expected_digest, digest_a);
    assert_eq!(preview.digest_mismatch[0].actual_digest, digest_b);

    assert_eq!(preview.incompatible.len(), 2);
    assert_eq!(preview.incompatible[0].id, "lr.test.nocomp");
    assert_eq!(preview.incompatible[0].reason, "no_compatible_component");
    assert_eq!(preview.incompatible[1].id, "lr.test.wrongcomp");
    assert_eq!(preview.incompatible[1].reason, "component_unavailable");

    // The main experience resolved, so it is not missing.
    assert!(!preview.main_missing);

    // No side effects: the snapshots are untouched and the report carries no
    // grants, tokens or paths.
    assert_eq!(installed, installed_before);
    assert_eq!(catalog, catalog_before);
    let text = serde_json::to_string(&preview).unwrap();
    for forbidden in [
        "\"grants\"",
        "\"token\"",
        "\"path\"",
        "\"server\"",
        "\"device\"",
    ] {
        assert!(
            !text.contains(forbidden),
            "import preview leaked {forbidden}: {text}"
        );
    }
}

#[test]
fn workspace_import_preview_reports_main_missing_only_for_an_unresolved_main() {
    let digest = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let workspace = Workspace::from_parts(
        WorkspaceHost {
            role: localreel_package::Role::Android,
            host_api: "1.0.0".to_string(),
            platform: None,
            arch: None,
        },
        vec![WorkspaceExperience {
            id: "lr.test.unified".to_string(),
            version: "1.0.0".to_string(),
            digest: digest.to_string(),
            component: Some("lr.test.unified.exp".to_string()),
            main: true,
        }],
        None,
        BTreeMap::new(),
    )
    .unwrap();
    let none: Vec<WorkspaceAvailable> = Vec::new();
    let preview = workspace_import_preview(&workspace, &none, &none);
    assert_eq!(preview.missing.len(), 1);
    assert!(preview.main_missing);

    // An installed package with a different digest still counts as a missing
    // main (and leaves the package untouched).
    let installed = vec![WorkspaceAvailable {
        id: "lr.test.unified".to_string(),
        version: "1.0.0".to_string(),
        digest: "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd".to_string(),
        components: vec!["lr.test.unified.exp".to_string()],
    }];
    let preview = workspace_import_preview(&workspace, &none, &installed);
    assert_eq!(preview.digest_mismatch.len(), 1);
    assert!(preview.main_missing);

    // A workspace that never marks a main experience does not claim one.
    let no_main = Workspace::from_parts(
        WorkspaceHost {
            role: localreel_package::Role::Android,
            host_api: "1.0.0".to_string(),
            platform: None,
            arch: None,
        },
        vec![WorkspaceExperience {
            id: "lr.test.unified".to_string(),
            version: "1.0.0".to_string(),
            digest: digest.to_string(),
            component: None,
            main: false,
        }],
        None,
        BTreeMap::new(),
    )
    .unwrap();
    let preview = workspace_import_preview(&no_main, &none, &none);
    assert!(preview.missing.len() == 1);
    assert!(!preview.main_missing);
}

#[test]
fn workspace_export_is_deterministic_and_round_trips() {
    let host = WorkspaceHost {
        role: localreel_package::Role::Android,
        host_api: "1.0.0".to_string(),
        platform: Some("android".to_string()),
        arch: Some("arm64".to_string()),
    };
    let experiences = vec![
        WorkspaceExperience {
            id: "lr.test.b".to_string(),
            version: "1.0.0".to_string(),
            digest: "1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            component: None,
            main: false,
        },
        WorkspaceExperience {
            id: "lr.test.a".to_string(),
            version: "2.0.0".to_string(),
            digest: "2222222222222222222222222222222222222222222222222222222222222222".to_string(),
            component: Some("lr.test.a.exp".to_string()),
            main: true,
        },
    ];
    let first = Workspace::from_parts(host.clone(), experiences.clone(), None, BTreeMap::new())
        .unwrap()
        .to_json_pretty()
        .unwrap();
    let second = Workspace::from_parts(
        host,
        experiences.into_iter().rev().collect(),
        None,
        BTreeMap::new(),
    )
    .unwrap()
    .to_json_pretty()
    .unwrap();
    assert_eq!(first, second, "export order must not depend on input order");
    let parsed = validate_workspace(first.as_bytes()).unwrap();
    assert_eq!(parsed.to_json_pretty().unwrap(), first);
    assert_eq!(parsed.experiences[0].id, "lr.test.a");
    assert_eq!(parsed.experiences[1].id, "lr.test.b");
}

// --------------------------------------------------------------------------
// Safe member reading (read_member / read_member_bytes).
// --------------------------------------------------------------------------

fn unified_fixture(document_id: &str, with_asset: bool) -> Vec<u8> {
    build_unified(document_id, with_asset, false)
}

/// Same package, but the manifest declares a wrong digest for the asset so the
/// reader has to catch the mismatch even though the archive is well formed.
fn unified_fixture_with_bad_hash(document_id: &str) -> Vec<u8> {
    build_unified(document_id, true, true)
}

fn build_unified(document_id: &str, with_asset: bool, bad_hash: bool) -> Vec<u8> {
    let document = json!({
        "schema": "localreel.experience/v1",
        "id": document_id,
        "api": 1,
        "pages": {
            "home": { "node": { "type": "stack", "children": [
                { "type": "text", "text": { "en": "Hi" } }
            ] } }
        },
        "tabs": [{ "key": "home", "label": { "en": "Home" }, "icon": "clapperboard", "page": "home" }]
    });
    let document_bytes = serde_json::to_vec(&document).unwrap();
    let mut files: Vec<Value> = vec![json!({
        "path": "experience.json",
        "bytes": document_bytes.len(),
        "sha256": digest_bytes(&document_bytes)
    })];
    let asset = b"\x89PNG\r\n\x1a\nfake-png";
    if with_asset {
        let asset_sha256 = if bad_hash {
            "0000000000000000000000000000000000000000000000000000000000000000".to_string()
        } else {
            digest_bytes(asset)
        };
        files.push(json!({
            "path": "assets/logo.png",
            "bytes": asset.len(),
            "sha256": asset_sha256
        }));
    }
    let manifest = json!({
        "format": "localreel.package",
        "format_version": 1,
        "id": "lr.test.unified",
        "version": "1.0.0",
        "publisher": "lr.test",
        "name": { "en": "Unified test package" },
        "files": files,
        "components": [{
            "id": document_id,
            "group": "experience",
            "required": true,
            "roles": ["android"],
            "runtime": "declarative",
            "host_api": { "min": "1.0.0", "max": "2.0.0" },
            "platforms": ["android"],
            "entry": { "path": "experience.json" },
            "permissions": [{ "name": "history.record" }]
        }]
    });
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            .unix_permissions(0o644);
        writer.start_file("manifest.json", options).unwrap();
        writer
            .write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        writer.start_file("experience.json", options).unwrap();
        writer.write_all(&document_bytes).unwrap();
        if with_asset {
            writer.start_file("assets/logo.png", options).unwrap();
            writer.write_all(asset).unwrap();
        }
        writer.finish().unwrap();
    }
    buffer.into_inner()
}

fn legacy_fixture() -> Vec<u8> {
    let manifest = json!({
        "schema": "localreel.experience/v1",
        "id": "lr.test.legacy",
        "version": "1.0.0",
        "kind": "experience",
        "platforms": ["android"],
        "host": { "min": "1.0.0", "max": "2.0.0" },
        "name": { "en": "Legacy test package" },
        "entry": "experience.json",
        "capabilities": ["media.read"],
        "permissions": []
    });
    let document = json!({
        "schema": "localreel.experience/v1",
        "id": "lr.test.legacy",
        "api": 1,
        "pages": {
            "home": { "node": { "type": "stack", "children": [
                { "type": "text", "text": { "en": "Hi" } }
            ] } }
        },
        "tabs": [{ "key": "home", "label": { "en": "Home" }, "icon": "clapperboard", "page": "home" }]
    });
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        writer.start_file("manifest.json", options).unwrap();
        writer
            .write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        writer.start_file("experience.json", options).unwrap();
        writer
            .write_all(&serde_json::to_vec(&document).unwrap())
            .unwrap();
        writer.finish().unwrap();
    }
    buffer.into_inner()
}

#[test]
fn read_member_reads_only_listed_safe_members() {
    let package = unified_fixture("lr.test.unified.exp", true);
    let document = read_member_bytes(&package, "experience.json").unwrap();
    let parsed: Value = serde_json::from_slice(&document).unwrap();
    assert_eq!(parsed["id"], "lr.test.unified.exp");
    let asset = read_member_bytes(&package, "assets/logo.png").unwrap();
    assert_eq!(asset, b"\x89PNG\r\n\x1a\nfake-png");

    let error = read_member_bytes(&package, "assets/missing.png").unwrap_err();
    assert_eq!(error.code, "file_not_listed");
    let error = read_member_bytes(&package, "manifest.json").unwrap_err();
    assert_eq!(error.code, "unsafe_path");
}

#[test]
fn read_member_refuses_unsafe_or_unlisted_members() {
    let package = unified_fixture("lr.test.unified.exp", true);
    for path in [
        "../secret",
        "assets/../experience.json",
        "/etc/passwd",
        "C:/Windows/win.ini",
        "assets\\logo.png",
        "a/./b",
        "a//b",
        "assets/logo.png\0",
    ] {
        let error = read_member_bytes(&package, path).unwrap_err();
        assert_eq!(error.code, "unsafe_path", "path {path:?}: {error}");
    }
    // A path that is safe-looking but not listed is refused too.
    let error = read_member_bytes(&package, "assets/other.png").unwrap_err();
    assert_eq!(error.code, "file_not_listed");
}

#[test]
fn read_member_rejects_tampered_packages_and_legacy_packages() {
    // A package whose asset bytes do not match the manifest digest is refused
    // before any member is returned.
    let package = unified_fixture_with_bad_hash("lr.test.unified.exp");
    let error = read_member_bytes(&package, "assets/logo.png").unwrap_err();
    assert_eq!(error.code, "digest_mismatch");
    let error = read_member_bytes(&package, "experience.json").unwrap_err();
    assert_eq!(error.code, "digest_mismatch");

    // A truncated archive is not a package at all.
    let error = read_member_bytes(&package[..32], "experience.json").unwrap_err();
    assert_eq!(error.code, "archive_invalid");

    // Legacy packages keep their old inspection route and never expose the
    // member reader.
    let legacy = legacy_fixture();
    let parsed = inspect_bytes(&legacy).unwrap();
    assert_eq!(parsed.format, PackageFormat::LegacyExperience);
    assert_eq!(parsed.id, "lr.test.legacy");
    let error = read_member_bytes(&legacy, "experience.json").unwrap_err();
    assert_eq!(error.code, "format_unsupported");
}

#[test]
fn legacy_package_inspection_and_digest_behaviour_are_unchanged() {
    // The workspace/member additions must not change how old `.lrexp` packages
    // are inspected or how their whole-package digest is computed.
    let legacy = legacy_fixture();
    let digest = digest_bytes(&legacy);
    assert_eq!(digest.len(), 64);
    let parsed = inspect_bytes(&legacy).unwrap();
    assert_eq!(parsed.digest, digest);
    assert_eq!(parsed.format, PackageFormat::LegacyExperience);
    assert_eq!(parsed.components.len(), 1);
    assert_eq!(
        parsed.components[0].runtime,
        localreel_package::RuntimeKind::Declarative
    );
    assert!(parsed.manifest.is_none());
    assert!(parsed.legacy.is_some());
}
