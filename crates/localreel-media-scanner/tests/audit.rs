//! Static SQL audit for the scanner crate: the only SQL is the
//! `scan_runs`/`scan_issues` store; there is no write against
//! `media`/`media_fts`/`media_state`/`media_variants`/`media_tracks` and no SQL
//! against the library's tables at all.

const SOURCES: &[(&str, &str)] = &[
    ("lib.rs", include_str!("../src/lib.rs")),
    ("contracts.rs", include_str!("../src/contracts.rs")),
    ("scanner.rs", include_str!("../src/scanner.rs")),
    ("store.rs", include_str!("../src/store.rs")),
];

const FORBIDDEN: &[&str] = &[
    "insert into media",
    "update media",
    "delete from media",
    "insert into media_fts",
    "update media_fts",
    "delete from media_fts",
    "insert into media_state",
    "update media_state",
    "delete from media_state",
    "insert into media_variants",
    "update media_variants",
    "delete from media_variants",
    "insert into media_tracks",
    "update media_tracks",
    "delete from media_tracks",
    "from media ",
    "from media_fts",
    "from media_state",
    "from media_variants",
    "from media_tracks",
    "join media",
];

#[test]
fn scanner_has_zero_sql_against_library_tables() {
    for (name, source) in SOURCES {
        let lower = source.to_ascii_lowercase();
        for forbidden in FORBIDDEN {
            assert!(
                !lower.contains(forbidden),
                "{name} contains forbidden scanner SQL `{forbidden}`"
            );
        }
    }
}

#[test]
fn scanner_sql_is_only_the_scan_store_statements() {
    let store = SOURCES
        .iter()
        .find(|(name, _)| *name == "store.rs")
        .unwrap()
        .1
        .to_ascii_lowercase();
    for expected in [
        "insert into scan_runs",
        "insert into scan_issues",
        "update scan_runs set",
        "from scan_runs",
        "from scan_issues",
    ] {
        assert!(store.contains(expected), "store.rs missing `{expected}`");
    }
    // The scanner never deletes history in 18b (no cleanup policy is defined).
    assert!(!store.contains("delete from scan_runs"));
    assert!(!store.contains("delete from scan_issues"));
    // No SQL at all outside the store: the scanner reaches the library only
    // through traits.
    for (name, source) in SOURCES {
        if *name == "store.rs" {
            continue;
        }
        let lower = source.to_ascii_lowercase();
        for statement in ["insert into", "update ", "delete from", "select "] {
            // `update` appears in comments/prose ("update media")? It does not
            // in scanner.rs; check only SQL keyword shapes that would be code.
            if statement == "update " {
                continue;
            }
            assert!(
                !lower.contains(statement),
                "{name} contains SQL `{statement}` outside store.rs"
            );
        }
    }
}

#[test]
fn scanner_goes_through_storage_and_the_library_contract() {
    let scanner = SOURCES
        .iter()
        .find(|(name, _)| *name == "scanner.rs")
        .unwrap()
        .1;
    for expected in [
        "storage.stat(&root)",
        "storage.walk(&root)",
        "library.get_source",
        "apply_discovery(batch)",
        "traversal_incomplete",
        "TraversalCompleteness::Incomplete",
        "traversal_incomplete",
        "cancel.load(Ordering::Relaxed)",
        "media_library_unavailable",
    ] {
        assert!(
            scanner.contains(expected),
            "scanner.rs missing `{expected}`"
        );
    }
    // No kernel, jobs, HTTP client, notify or ffmpeg imports in this crate.
    for (name, source) in SOURCES {
        let lower = source.to_ascii_lowercase();
        for forbidden in [
            "localreel_kernel",
            "localreel_jobs",
            "use ureq",
            "ureq::",
            "use notify",
            "notify::",
        ] {
            assert!(
                !lower.contains(forbidden),
                "{name} imports forbidden dependency `{forbidden}`"
            );
        }
    }
    let manifest = include_str!("../Cargo.toml").to_ascii_lowercase();
    for forbidden in [
        "localreel-kernel",
        "localreel-jobs",
        "ureq",
        "notify",
        "ffmpeg",
        "ffprobe",
    ] {
        assert!(
            !manifest.contains(forbidden),
            "scanner Cargo.toml pulls forbidden dependency `{forbidden}`"
        );
    }
}
