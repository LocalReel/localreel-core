//! The frozen legacy `media` scope: 1..12, same names, same tables, no new DDL,
//! idempotent re-apply (0 migrations on an up-to-date DB).

use localreel_db::Database;
use localreel_media_library::legacy_media_scope::{self, LATEST_VERSION, SCOPE};

const EXPECTED_NAMES: &[&str] = &[
    "media",
    "media_sources_archived",
    "media_series",
    "media_series_rev",
    "accounts",
    "media_tracks",
    "media_metadata",
    "media_share",
    "admin_audit",
    "devices",
    "watch_events",
    "watch_deletions",
];

#[test]
fn scope_is_frozen_at_twelve_versions_with_legacy_names() {
    assert_eq!(SCOPE, "media");
    assert_eq!(LATEST_VERSION, 12);
    let list = legacy_media_scope::list();
    assert_eq!(list.len(), 12);
    let versions: Vec<i64> = list.iter().map(|migration| migration.version).collect();
    assert_eq!(versions, (1..=12).collect::<Vec<_>>());
    let names: Vec<&str> = list.iter().map(|migration| migration.name).collect();
    assert_eq!(names, EXPECTED_NAMES);
    assert_eq!(legacy_media_scope::scope_versions().len(), 12);
    for (scope, version) in legacy_media_scope::scope_versions() {
        assert_eq!(scope, "media");
        assert!((1..=12).contains(&version));
    }
}

#[test]
fn applying_twice_adds_nothing_the_second_time_and_creates_only_old_tables() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("scope.db").to_str().unwrap(), 1).unwrap();
    localreel_db::migrations::apply(&db, SCOPE, legacy_media_scope::list()).unwrap();
    localreel_db::migrations::apply(&db, SCOPE, legacy_media_scope::list()).unwrap();

    let ledger: Vec<(i64, String)> = db
        .with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT version, name FROM sys_migrations WHERE scope = 'media' ORDER BY version",
            )?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(ledger.len(), 12);
    assert_eq!(
        ledger.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        (1..=12).collect::<Vec<_>>()
    );
    assert_eq!(
        ledger
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>(),
        EXPECTED_NAMES
    );

    let tables: Vec<String> = db
        .with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();
    let expected: Vec<&str> = vec![
        "admin_audit",
        "devices",
        "media",
        "media_fts",
        "media_fts_config",
        "media_fts_data",
        "media_fts_docsize",
        "media_fts_idx",
        "media_metadata",
        "media_share",
        "media_state",
        "media_tracks",
        "media_variants",
        "scan_issues",
        "scan_runs",
        "sessions",
        "sources",
        "sys_migrations",
        "users",
        "watch_deletions",
        "watch_events",
    ];
    assert_eq!(tables, expected, "18b adds no table to the legacy scope");

    // New columns come only from the frozen migrations 3/4.
    let media_columns: Vec<String> = db
        .with_read(|connection| {
            let mut statement = connection.prepare("PRAGMA table_info(media)")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();
    for column in [
        "series_key",
        "series_title",
        "episode",
        "is_extra",
        "series_rev",
    ] {
        assert!(
            media_columns.iter().any(|name| name == column),
            "missing {column}"
        );
    }
    assert!(!media_columns.iter().any(|name| name.contains("18b")));
}
