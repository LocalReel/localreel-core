//! CLI-level smoke tests for `localreel-host-manage`.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn run(args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_localreel-host-manage"))
        .args(args)
        .output()
        .expect("run localreel-host-manage");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_json(args: &[&str]) -> (bool, Value, Value) {
    let (ok, stdout, stderr) = run(args);
    let out: Value = if stdout.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&stdout).unwrap_or_else(|error| {
            panic!("stdout is not JSON ({error}): {stdout:?} stderr={stderr:?}")
        })
    };
    let err: Value = if stderr.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&stderr)
            .unwrap_or_else(|error| panic!("stderr is not JSON ({error}): {stderr:?}"))
    };
    (ok, out, err)
}

fn data_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn contracts_command_prints_frozen_declarations() {
    let (ok, out, _) = run_json(&["contracts"]);
    assert!(ok);
    assert_eq!(out["ok"].as_bool(), Some(true));
    let catalog = out["result"]["catalog"].as_array().unwrap();
    assert_eq!(catalog.len(), 3);
    assert!(catalog
        .iter()
        .any(|entry| entry["capability"] == "persistence.database" && entry["version"] == "1.0.0"));
    assert!(catalog
        .iter()
        .any(|entry| entry["capability"] == "persistence.jobs" && entry["slot"] == "primary-jobs"));
    assert!(catalog
        .iter()
        .any(|entry| entry["provider"] == "storage.local" && entry["slot"] == "local-storage"));
    assert_eq!(
        out["result"]["host_authorization"]["ledger_schema"],
        "localreel.grant-ledger/v1"
    );
    assert_eq!(out["result"]["migrations"].as_array().unwrap().len(), 4);
    assert!(out["result"]["table_owners"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["table"] == "plugin_grants" && entry["owner"] == "host.authorization"));
}

#[test]
fn harness_profiles_pass_and_start_from_the_requested_profile() {
    for profile in ["legacy", "candidate", "alt"] {
        let (ok, out, _) = run_json(&["--profile", profile, "harness"]);
        assert!(ok, "harness {profile} failed: {out}");
        assert_eq!(out["ok"].as_bool(), Some(true));
        assert_eq!(out["result"]["passed"].as_bool(), Some(true));
        assert_eq!(out["result"]["requested_profile"], profile);
        let sequence: Vec<&str> = out["result"]["sequence"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(sequence.len(), 4);
        assert_eq!(sequence[0], profile);
        if profile == "legacy" {
            assert_eq!(sequence, vec!["legacy", "candidate", "alt", "candidate"]);
        }
        let scenarios = out["result"]["scenarios"].as_array().unwrap();
        assert!(scenarios
            .iter()
            .all(|scenario| scenario["passed"].as_bool() == Some(true)));
        assert!(out["result"]["counts"]["assertions"].as_u64().unwrap() > 40);
        assert_eq!(out["result"]["counts"]["db_opens"], 1);
    }
}

#[test]
fn cli_ledger_grant_revoke_check_access_and_missing_db_behaviour() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let data_text = data_arg(&data);
    let (ok, out, _) = run_json(&["--data-dir", &data_text, "list"]);
    assert!(ok);
    assert_eq!(out["result"]["database_opened"].as_bool(), Some(false));
    assert_eq!(out["result"]["plugins"].as_array().unwrap().len(), 0);
    assert!(!data.join("localreel.db").exists());

    // Ledger-only grant works without a config, package or database.
    let (ok, out, _) = run_json(&[
        "--data-dir",
        &data_text,
        "grant",
        "webdav",
        "0.1.0",
        "net.fetch",
        "--scope",
        r#"{"hosts":["nas.local"]}"#,
        "--granted-by",
        "1",
    ]);
    assert!(ok, "{out}");
    assert_eq!(out["result"]["capability"], "net.fetch");
    assert_eq!(out["result"]["tier"], 2);
    assert!(data.join("user").join("grants.json").is_file());
    assert!(data.join("user").join("grants.meta.json").is_file());
    assert!(!data.join("localreel.db").exists());

    let (ok, out, _) = run_json(&["--data-dir", &data_text, "grants", "webdav"]);
    assert!(ok);
    assert_eq!(out["result"]["revision"], 1);
    assert_eq!(out["result"]["grants"].as_array().unwrap().len(), 1);

    let (ok, out, _) = run_json(&[
        "--data-dir",
        &data_text,
        "check-access",
        "plugin:webdav:0.1.0",
        "net.fetch",
        "core",
    ]);
    assert!(ok);
    assert_eq!(out["result"]["allowed"].as_bool(), Some(true));
    assert_eq!(out["result"]["reason"], "granted");

    // Service triple + active provider view.
    let (ok, _, _) = run_json(&[
        "--data-dir",
        &data_text,
        "grant-service",
        "viewer",
        "storage.provider",
        "webdav",
    ]);
    assert!(ok);
    let (ok, out, _) = run_json(&[
        "--data-dir",
        &data_text,
        "check-access",
        "viewer",
        "storage.provider",
        "webdav",
        "--active-provider",
        "webdav:storage.provider",
    ]);
    assert!(ok);
    assert_eq!(out["result"]["allowed"].as_bool(), Some(true));

    let (ok, out, _) = run_json(&["--data-dir", &data_text, "revoke", "webdav", "net.fetch"]);
    assert!(ok);
    assert_eq!(out["result"]["changed"].as_bool(), Some(true));
    let (ok, out, _) = run_json(&[
        "--data-dir",
        &data_text,
        "check-access",
        "plugin:webdav:0.1.0",
        "net.fetch",
        "core",
    ]);
    assert!(ok);
    assert_eq!(out["result"]["allowed"].as_bool(), Some(false));
    assert_eq!(out["result"]["reason"], "grant-revoked");

    // Missing legacy DB: explicit error, database not created.
    let (ok, _, err) = run_json(&["--data-dir", &data_text, "import-legacy-grants"]);
    assert!(!ok);
    assert_eq!(err["error"]["code"], "database_unavailable");
    assert!(!data.join("localreel.db").exists());

    // Invalid profile is rejected before any command runs.
    let (ok, _, err) = run_json(&["--profile", "production", "list", "--data-dir", &data_text]);
    assert!(!ok);
    assert_eq!(err["error"]["code"], "invalid_input");
}
