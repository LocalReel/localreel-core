//! The contract fixtures, read by the server implementation.
//!
//! The same directory is copied into the CLI and the phone. If this test and
//! theirs disagree, the copies have drifted — which is exactly what the
//! workspace copy check is for.

use std::path::{Path, PathBuf};

use localreel_experience::{document::Document, manifest::Manifest, Code};

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/contracts/experience-v1/fixtures")
}

fn cases() -> Vec<(String, serde_json::Value)> {
    let text = std::fs::read_to_string(fixture_root().join("index.json")).expect("index.json");
    let index: serde_json::Value = serde_json::from_str(&text).expect("index parses");
    index["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().expect("path").to_string(),
                entry.clone(),
            )
        })
        .collect()
}

fn code_of(value: &serde_json::Value) -> Code {
    let raw = value["code"].as_str().expect("code");
    // The index names the code; match it against the enum so a typo in the
    // fixture fails here rather than in three implementations.
    ALL_CODES
        .iter()
        .copied()
        .find(|candidate| candidate.as_str() == raw)
        .unwrap_or_else(|| panic!("{raw} is not a contract code"))
}

const ALL_CODES: &[Code] = &[
    Code::ManifestTooLarge,
    Code::ManifestJson,
    Code::SchemaUnsupported,
    Code::IdInvalid,
    Code::VersionInvalid,
    Code::KindInvalid,
    Code::NameInvalid,
    Code::DescriptionInvalid,
    Code::PlatformUnsupported,
    Code::HostRangeInvalid,
    Code::HostIncompatible,
    Code::CapabilityUnknown,
    Code::PermissionUnknown,
    Code::DependencyInvalid,
    Code::DependencyCycle,
    Code::ConflictSelf,
    Code::EntryInvalid,
    Code::EntryMissing,
    Code::ResourceMissing,
    Code::ResourceUnsafe,
    Code::ResourceDigestMismatch,
    Code::DocumentJson,
    Code::PageUnknown,
    Code::NodeUnknown,
    Code::ActionInvalid,
    Code::BindingUnknown,
    Code::TreeTooDeep,
    Code::TreeTooBig,
    Code::DuplicateKey,
    Code::PackageTooLarge,
    Code::UnsafeEntry,
    Code::ArchiveInvalid,
    Code::TooManyEntries,
    Code::ExtractedTooLarge,
    Code::BytesMismatch,
];

#[test]
fn every_valid_fixture_is_accepted() {
    let mut checked = 0;
    for (path, case) in cases() {
        if case["valid"] != serde_json::Value::Bool(true) {
            continue;
        }
        let directory = fixture_root().join(&path);
        let manifest_bytes = std::fs::read(directory.join("manifest.json")).expect("manifest");
        let manifest =
            Manifest::parse(&manifest_bytes).unwrap_or_else(|error| panic!("{path}: {error}"));
        let document_bytes = std::fs::read(directory.join("experience.json")).expect("document");
        let document =
            Document::parse(&document_bytes).unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_eq!(
            document.id, manifest.id,
            "{path}: document id must match the manifest"
        );
        manifest
            .validate_for("1.0.0", "android")
            .unwrap_or_else(|error| panic!("{path}: {error}"));
        checked += 1;
    }
    assert_eq!(checked, 6, "the valid fixture set changed size");
}

#[test]
fn every_invalid_fixture_is_refused_with_its_code() {
    let mut checked = 0;
    for (path, case) in cases() {
        if case["valid"] == serde_json::Value::Bool(true) {
            continue;
        }
        let directory = fixture_root().join(&path);
        let stage = case["stage"].as_str().expect("stage");
        let expected = code_of(&case);
        let manifest_bytes = std::fs::read(directory.join("manifest.json")).expect("manifest");
        let manifest = Manifest::parse(&manifest_bytes);
        match stage {
            "manifest" => {
                let error = manifest.unwrap_err();
                assert_eq!(error.code(), expected, "{path}: {}", error.wire());
            }
            "document" => {
                let manifest = manifest.unwrap_or_else(|error| panic!("{path}: {error}"));
                let bytes =
                    std::fs::read(directory.join("experience.json")).expect("document file");
                let document = Document::parse(&bytes);
                let error = match document {
                    Err(error) => error,
                    Ok(document) if document.id != manifest.id => {
                        localreel_experience::ExperienceError::new(
                            Code::DocumentJson,
                            "document id does not match the manifest",
                        )
                    }
                    Ok(_) => panic!("{path}: expected {expected:?}, but the document was accepted"),
                };
                assert_eq!(error.code(), expected, "{path}: {}", error.wire());
            }
            other => panic!("{path}: unknown stage {other}"),
        }
        checked += 1;
    }
    assert_eq!(checked, 27, "the invalid fixture set changed size");
}

#[test]
fn the_copy_carries_a_manifest_of_its_own_files() {
    let sums = std::fs::read_to_string(fixture_root().join("sha256sums.txt")).expect("sums");
    let listed = sums.lines().filter(|line| !line.trim().is_empty()).count();
    assert!(
        listed >= 90,
        "the sums file should cover every fixture file"
    );
    assert!(
        sums.lines().any(|line| line.ends_with("index.json")),
        "index.json must be covered too"
    );
}
