//! Contract tests for `localreel-media-contract` (v1 DTO shapes, discovery and
//! probe contracts, frozen capability declarations, `format` re-export).

use localreel_media_contract::contracts::{
    valid_capability_name, valid_semver, ACCOUNT_STATE_READ_CONTRACT, DERIVED_STATE_PORT_OWNER,
    MEDIA_CAPABILITIES, MEDIA_CONTRACT_DATA, MEDIA_CONTRACT_DESCRIPTOR, MEDIA_LIBRARY,
    MEDIA_LIBRARY_DATA, MEDIA_PROCESSING_DATA, MEDIA_READ_CONTRACTS, MEDIA_SCANNER,
    MEDIA_SCANNER_DATA, MEDIA_TRACKS_DATA,
};
use localreel_media_contract::format;
use localreel_media_contract::v1::*;
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn contract_version_and_schema_are_v1() {
    assert_eq!(MEDIA_CONTRACT_SCHEMA, "localreel.media.contract/v1");
    assert_eq!(MEDIA_CONTRACT_VERSION, 1);
    assert!(supports_version(1));
    assert!(!supports_version(0));
    assert!(!supports_version(2));
    assert!(!supports_version(u32::MAX));
    assert_eq!(MEDIA_SCANNER_UNAVAILABLE, "media_scanner_unavailable");
    assert_eq!(MEDIA_LIBRARY_UNAVAILABLE, "media_library_unavailable");
    assert_eq!(MEDIA_CONTRACT_DATA.owner, "media.contract");
    assert_eq!(MEDIA_CONTRACT_DATA.format, "localreel.media.contract");
    assert_eq!(MEDIA_CONTRACT_DATA.version, 1);
}

#[test]
fn v1_media_keeps_the_legacy_json_shape() {
    let media = Media {
        id: 7,
        uid: "uid-7".into(),
        source_id: 2,
        uri: "file:///D:/library/Show/ep01.mp4".into(),
        canonical_path: r"D:\library\Show\ep01.mp4".into(),
        filename: "ep01.mp4".into(),
        title: Some("ep01".into()),
        duration: Some(42.5),
        width: Some(1920),
        height: Some(1080),
        file_size: 1024,
        modified_at: 1700000000,
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate: Some(900_000),
        thumbnail_path: Some("thumb.jpg".into()),
        missing_at: None,
        created_at: 11,
        updated_at: 12,
        series_key: Some("d:/library/show".into()),
        series_title: Some("Show".into()),
        episode: Some(1),
        series_id: Some("0123456789abcdef".into()),
    };
    let value = serde_json::to_value(&media).unwrap();
    let keys: BTreeSet<&str> = value
        .as_object()
        .expect("media is a JSON object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: BTreeSet<&str> = [
        "id",
        "uid",
        "source_id",
        "uri",
        "canonical_path",
        "filename",
        "title",
        "duration",
        "width",
        "height",
        "file_size",
        "modified_at",
        "video_codec",
        "audio_codec",
        "bitrate",
        "thumbnail_path",
        "missing_at",
        "created_at",
        "updated_at",
        "series_key",
        "series_title",
        "episode",
        "series_id",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        keys, expected,
        "the legacy Media row has 23 fields and 18b must not add/remove any"
    );
    let decoded: Media = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, media);
    // Optional fields serialize as explicit nulls, like the legacy struct.
    assert!(serde_json::to_value(&media).unwrap()["missing_at"].is_null());
}

#[test]
fn scan_types_keep_the_legacy_json_shape() {
    let run = ScanRun {
        id: 1,
        source_id: 2,
        source_uri: "file:///D:/videos".into(),
        started_at: 10,
        finished_at: Some(11),
        status: "completed".into(),
        discovered: 3,
        added: 2,
        updated: 0,
        unchanged: 1,
        removed: 0,
        failed: 0,
    };
    let run_json = serde_json::to_value(&run).unwrap();
    assert_eq!(
        run_json,
        json!({
            "id": 1, "source_id": 2, "source_uri": "file:///D:/videos",
            "started_at": 10, "finished_at": 11, "status": "completed",
            "discovered": 3, "added": 2, "updated": 0, "unchanged": 1,
            "removed": 0, "failed": 0
        })
    );
    let issue = ScanIssue {
        id: 4,
        run_id: 1,
        source_id: 2,
        path: "file:///D:/videos/bad.mp4".into(),
        message: "invalid media uri".into(),
        created_at: 12,
    };
    let issue_json = serde_json::to_value(&issue).unwrap();
    assert_eq!(
        issue_json,
        json!({
            "id": 4, "run_id": 1, "source_id": 2,
            "path": "file:///D:/videos/bad.mp4", "message": "invalid media uri",
            "created_at": 12
        })
    );
    let discovery = ScanDiscovery {
        run_id: 1,
        source_id: 2,
        status: "completed".into(),
        discovered: 3,
        added: 2,
        updated: 0,
        unchanged: 1,
        missing: 0,
        failed: 0,
    };
    let discovery_json = serde_json::to_value(&discovery).unwrap();
    assert_eq!(
        discovery_json,
        json!({
            "run_id": 1, "source_id": 2, "status": "completed",
            "discovered": 3, "added": 2, "updated": 0, "unchanged": 1,
            "missing": 0, "failed": 0
        })
    );
    let decoded: ScanDiscovery = discovery;
    assert_eq!(decoded.discovered, 3);
}

#[test]
fn discovery_and_probe_contracts_round_trip() {
    let batch = DiscoveryBatch {
        source_id: 2,
        source_uri: "file:///D:/videos".into(),
        candidates: vec![DiscoveryCandidate {
            uri: "file:///D:/videos/Show/ep01.mp4".into(),
            canonical_path: r"D:\videos\Show\ep01.mp4".into(),
            filename: "ep01.mp4".into(),
            file_size: 10,
            modified_at: 20,
        }],
        traversal: TraversalCompleteness::Complete,
        scanner: Some("media.scanner.local@1.0.0".into()),
    };
    let value = serde_json::to_value(&batch).unwrap();
    let decoded: DiscoveryBatch = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, batch);
    // `scanner` is optional and defaults to None for old/unknown producers.
    let minimal: DiscoveryBatch = serde_json::from_value(json!({
        "source_id": 2,
        "source_uri": "file:///D:/videos",
        "candidates": [],
        "traversal": "incomplete"
    }))
    .unwrap();
    assert_eq!(minimal.scanner, None);
    assert!(!minimal.traversal.is_complete());
    assert_eq!(
        serde_json::to_value(TraversalCompleteness::Complete).unwrap(),
        json!("complete")
    );

    let report = DiscoveryApplyReport {
        discovered: 2,
        added: 1,
        updated: 1,
        unchanged: 0,
        missing: 1,
        conflicts: vec![DiscoveryConflict {
            uri: "http://plugin.local/x.mp4".into(),
            source_id: 9,
            message: "already indexed by source 9".into(),
        }],
        duplicates: 1,
        invalidated_variants: 1,
        invalidated_tracks: 1,
        deferred_invalidation: false,
    };
    let decoded: DiscoveryReport =
        serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
    assert_eq!(decoded, report);

    let probe = ProbeSnapshot {
        duration: Some(60.0),
        width: Some(1920),
        height: Some(1080),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate: Some(1_000_000),
        tracks: vec![ProbeTrack {
            stream_index: 1,
            format: Some("aac".into()),
            language: Some("ja".into()),
            title: None,
            channels: Some(2),
            is_default: true,
            is_forced: false,
        }],
    };
    let decoded: ProbeSnapshot =
        serde_json::from_value(serde_json::to_value(&probe).unwrap()).unwrap();
    assert_eq!(decoded, probe);
    let applied = ProbeApplyReport {
        applied: true,
        tracks_written: 1,
        deferred_invalidation: false,
    };
    let decoded: AppliedProbe =
        serde_json::from_value(serde_json::to_value(applied).unwrap()).unwrap();
    assert_eq!(decoded, applied);
}

#[test]
fn format_is_re_exported_through_the_contract() {
    assert_eq!(
        format::BACKUP_FORMAT_VERSION,
        localreel_format::BACKUP_FORMAT_VERSION
    );
    assert_eq!(format::BACKUP_FORMAT_VERSION, 3);
    let backup = format::Backup::new();
    assert_eq!(backup.version, format::BACKUP_FORMAT_VERSION);
    let name =
        format::artifact_file_name("uid", format::ArtifactKind::Thumbnail, "default", 10, 20);
    assert!(name.starts_with("thumb_uid_default_10_20"));
    assert!(name.ends_with(".jpg"));
}

#[test]
fn capabilities_and_data_contracts_are_frozen_and_well_formed() {
    assert_eq!(MEDIA_CAPABILITIES.len(), 2);
    let mut slots = BTreeSet::new();
    let mut names = BTreeSet::new();
    for descriptor in MEDIA_CAPABILITIES {
        assert!(
            valid_capability_name(descriptor.capability),
            "bad capability name: {}",
            descriptor.capability
        );
        assert!(
            valid_semver(descriptor.version),
            "bad semver: {}",
            descriptor.version
        );
        assert!(valid_capability_name(descriptor.provider));
        assert!(!descriptor.slot.is_empty());
        assert!(names.insert(descriptor.capability));
        assert!(slots.insert(descriptor.slot), "slot used twice");
        assert_eq!(descriptor.data_contract.version, 1);
        assert!(valid_capability_name(descriptor.data_contract.owner));
        assert!(descriptor
            .requires
            .iter()
            .all(|requirement| valid_capability_name(requirement.capability)));
    }
    assert_eq!(MEDIA_LIBRARY.capability, "media.library");
    assert_eq!(MEDIA_LIBRARY.version, "1.0.0");
    assert_eq!(MEDIA_LIBRARY.provider, "media.library.sqlite");
    assert_eq!(MEDIA_LIBRARY.slot, "media-library");
    assert_eq!(MEDIA_LIBRARY.crate_name, "localreel-media-library");
    assert_eq!(MEDIA_LIBRARY_DATA.owner, "media.library");
    assert_eq!(MEDIA_LIBRARY_DATA.format, "localreel.media");
    assert_eq!(MEDIA_LIBRARY_DATA.version, 1);
    assert_eq!(
        MEDIA_LIBRARY.writes_tables,
        &["sources", "media", "media_fts", "media_metadata"]
    );
    assert!(MEDIA_LIBRARY.reads_tables.contains(&"media_state"));
    assert_eq!(
        MEDIA_LIBRARY.reads_tables,
        &["media_state"],
        "library read declaration must not list scanner tables it never reads"
    );
    assert!(!MEDIA_LIBRARY.writes_tables.contains(&"media_state"));

    assert_eq!(MEDIA_SCANNER.capability, "media.scanner");
    assert_eq!(MEDIA_SCANNER.version, "1.0.0");
    assert_eq!(MEDIA_SCANNER.provider, "media.scanner.local");
    assert_eq!(MEDIA_SCANNER.slot, "media-scanner");
    assert_eq!(MEDIA_SCANNER.crate_name, "localreel-media-scanner");
    assert_eq!(MEDIA_SCANNER_DATA.owner, "media.scanner");
    assert_eq!(MEDIA_SCANNER_DATA.format, "localreel.media.scan");
    assert_eq!(MEDIA_SCANNER_DATA.version, 1);
    assert_eq!(MEDIA_SCANNER.writes_tables, &["scan_runs", "scan_issues"]);
    assert!(MEDIA_SCANNER
        .requires
        .iter()
        .any(|requirement| requirement.capability == "media.library"));

    assert_eq!(ACCOUNT_STATE_READ_CONTRACT.owner, "account.state");
    assert_eq!(ACCOUNT_STATE_READ_CONTRACT.format, "localreel.media-state");
    assert_eq!(ACCOUNT_STATE_READ_CONTRACT.version, 1);
    assert_eq!(MEDIA_READ_CONTRACTS, &[ACCOUNT_STATE_READ_CONTRACT]);
    assert!(MEDIA_LIBRARY
        .requires
        .iter()
        .any(|requirement| requirement.capability == "account.state" && requirement.read_only));
    assert_eq!(MEDIA_PROCESSING_DATA.owner, "media.processing");
    assert_eq!(MEDIA_PROCESSING_DATA.format, "localreel.media.variants");
    assert_eq!(MEDIA_TRACKS_DATA.format, "localreel.media.tracks");
    assert!(DERIVED_STATE_PORT_OWNER.contains("18c"));
    assert_eq!(MEDIA_CONTRACT_DESCRIPTOR.capabilities.len(), 2);
    assert_eq!(MEDIA_CONTRACT_DESCRIPTOR.read_contracts.len(), 1);
    assert!(MEDIA_CONTRACT_DESCRIPTOR.notes.contains("T07"));
}

#[test]
fn validators_reject_malformed_names() {
    assert!(valid_capability_name("media.library"));
    assert!(valid_capability_name("storage.provider"));
    assert!(!valid_capability_name("media-state"));
    assert!(valid_capability_name("media-state.provider"));
    assert!(!valid_capability_name("Media.library"));
    assert!(!valid_capability_name("media"));
    assert!(!valid_capability_name("media..library"));
    assert!(!valid_capability_name("media.library."));
    assert!(!valid_capability_name("media.library_x"));
    assert!(valid_semver("1.0.0"));
    assert!(valid_semver("10.20.30"));
    assert!(!valid_semver("1.0"));
    assert!(!valid_semver("1.0.0-beta"));
    assert!(!valid_semver("v1.0.0"));
}
