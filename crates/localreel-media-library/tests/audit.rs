//! Static SQL audit for the library's production sources (mirrors the
//! `check_media_writes.py` evidence script; the frozen legacy migration SQL and
//! the test crates are excluded by construction).
//!
//! The library must:
//! * never write `media_state` (T19), `media_variants`/`media_tracks` (18c) or
//!   `scan_runs`/`scan_issues` (scanner);
//! * never delete `media` rows (scans mark missing); T19 adds exactly one
//!   owner API, `delete_source_row`, which is the sole `sources` DELETE used by
//!   the compatibility-layer `delete_source` orchestration;
//! * keep every `media_state` join in `state_read.rs` and use it from the read
//!   models;
//! * never reference scanner tables in SQL.

const SOURCES: &[(&str, &str)] = &[
    ("lib.rs", include_str!("../src/lib.rs")),
    ("contracts.rs", include_str!("../src/contracts.rs")),
    ("discovery.rs", include_str!("../src/discovery.rs")),
    ("feed.rs", include_str!("../src/feed.rs")),
    ("library.rs", include_str!("../src/library.rs")),
    ("metadata.rs", include_str!("../src/metadata.rs")),
    ("ports.rs", include_str!("../src/ports.rs")),
    ("read.rs", include_str!("../src/read.rs")),
    ("series.rs", include_str!("../src/series.rs")),
    ("state_read.rs", include_str!("../src/state_read.rs")),
    ("works.rs", include_str!("../src/works.rs")),
];

const FORBIDDEN_WRITES: &[&str] = &[
    "insert into media_state",
    "update media_state",
    "delete from media_state",
    "insert into media_variants",
    "update media_variants",
    "delete from media_variants",
    "insert into media_tracks",
    "update media_tracks",
    "delete from media_tracks",
    "insert into scan_runs",
    "update scan_runs",
    "delete from scan_runs",
    "insert into scan_issues",
    "update scan_issues",
    "delete from scan_issues",
    "delete from media",
    "insert into media_fts",
    "update media_fts",
    "delete from media_fts",
];

fn normalized(source: &str) -> String {
    source.to_ascii_lowercase()
}

#[test]
fn library_never_writes_forbidden_owner_tables() {
    for (name, source) in SOURCES {
        let lower = normalized(source);
        for forbidden in FORBIDDEN_WRITES {
            assert!(
                !lower.contains(forbidden),
                "{name} contains forbidden write `{forbidden}`"
            );
        }
    }
}

#[test]
fn media_state_is_only_joined_through_state_read() {
    let mut raw_joins = Vec::new();
    for (name, source) in SOURCES {
        if *name == "state_read.rs" {
            continue;
        }
        let lower = normalized(source);
        if lower.contains("left join media_state") {
            raw_joins.push(*name);
        }
    }
    assert!(
        raw_joins.is_empty(),
        "media_state joins outside state_read.rs: {raw_joins:?}"
    );

    let state_read = normalized(
        SOURCES
            .iter()
            .find(|(name, _)| *name == "state_read.rs")
            .unwrap()
            .1,
    );
    assert!(state_read.contains("left join media_state"));
    for write in ["insert", "update", "delete"] {
        assert!(
            !state_read.contains(&format!("{write} media_state")),
            "state_read must stay read-only"
        );
    }
    let read = normalized(
        SOURCES
            .iter()
            .find(|(name, _)| *name == "read.rs")
            .unwrap()
            .1,
    );
    let works = normalized(
        SOURCES
            .iter()
            .find(|(name, _)| *name == "works.rs")
            .unwrap()
            .1,
    );
    assert!(
        read.contains("state_read::state_left_join"),
        "read.rs must use state_read"
    );
    assert!(
        works.contains("state_read::state_left_join"),
        "works.rs must use state_read"
    );
}

#[test]
fn library_has_no_scanner_table_sql_and_only_the_expected_media_writes() {
    for (name, source) in SOURCES {
        let lower = normalized(source);
        for statement in [
            "from scan_runs",
            "from scan_issues",
            "into scan_runs",
            "into scan_issues",
            "scan_runs set",
            "scan_issues set",
        ] {
            assert!(
                !lower.contains(statement),
                "{name} contains scanner SQL `{statement}`"
            );
        }
    }
    // The discovery apply owns the INSERT/UPDATE media SQL and reset paths.
    let discovery = normalized(
        SOURCES
            .iter()
            .find(|(name, _)| *name == "discovery.rs")
            .unwrap()
            .1,
    );
    for expected in [
        "insert into media (",
        "update media set",
        "select source_id from media where uri = ?1",
        "select uri, id, file_size, modified_at from media where source_id = ?1",
    ] {
        assert!(
            discovery.contains(expected),
            "discovery.rs missing `{expected}`"
        );
    }
    // No DELETE against media anywhere: a scan marks missing, never deletes.
    for (name, source) in SOURCES {
        assert!(
            !normalized(source).contains("delete from media"),
            "{name} deletes media rows"
        );
    }
}

#[test]
fn state_read_contract_owner_and_columns_match_the_frozen_declaration() {
    let state_read = normalized(
        SOURCES
            .iter()
            .find(|(name, _)| *name == "state_read.rs")
            .unwrap()
            .1,
    );
    for column in [
        "media_id",
        "user_id",
        "liked",
        "favorite",
        "position",
        "duration",
        "updated_at",
    ] {
        assert!(
            state_read.contains(&format!("\"{column}\"")),
            "state_read missing {column}"
        );
    }
    assert!(state_read.contains("localreel.media-state"));
    assert!(state_read.contains("account.state"));
}
