//! Table ownership map for the single `localreel.db` file.
//!
//! 18a keeps **one** database file with one writer connection. The
//! infrastructure owns the migration runner / `sys_migrations` and (through
//! `localreel-jobs`) `sys_jobs`; each business domain still owns its own
//! tables and its own migration stream, with the historical scope names and
//! version numbers unchanged. This map names the logical owner of each table
//! created by the current migrations.
//!
//! Ownership is a contract, not enforcement: the table does not add triggers or
//! schema. `created_by` is the migration stream that creates the table today;
//! `writer` is the current runtime writer(s).
//!
//! The media library
//! (`media.library@1.0.0`) is the sole writer of `sources`/`media`/`media_fts`/
//! `media_metadata`; the scanner (`media.scanner@1.0.0`) is the sole writer of
//! `scan_runs`/`scan_issues` and has zero SQL against the media tables;
//! `media_variants`/`media_tracks` (and the 18c `media_variant_provenance`
//! table) belong to `media.processing`; 18c moved their SQL into
//! `localreel-media-processing`. The library/scanner still have 0 SQL against
//! them and call the `DerivedStatePort` inside their transactions; the legacy
//! service facade only delegates to the processing owner. `media_state` stays
//! with `account.state` (T19) and the library only joins it read-only through
//! its `state_read` contract. **Direct SQL writers** for the legacy remaining
//! cross-owner flows are `localreel-media/src/{service.rs,legacy.rs}` for
//! `media_state`/import paths; `backup.rs` import, `restore.rs` and
//! `state_migration.rs` are delegated flows that call `MediaService`/other
//! services and do not issue owner-table DML themselves.

/// One row of the table-owner map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableOwner {
    pub table: &'static str,
    /// Logical owner in capability/component terms.
    pub owner: &'static str,
    /// Migration stream (`scope/version`) that creates the table today.
    pub created_by: &'static str,
    /// Current runtime writers (transitional where later batches split them).
    pub writer: &'static str,
    pub note: &'static str,
}

/// The table-owner map.
pub const TABLE_OWNERS: &[TableOwner] = &[
    TableOwner {
        table: "sys_migrations",
        owner: "persistence.database",
        created_by: "runner",
        writer: "localreel-db migrations::apply",
        note: "migration ledger; infrastructure-owned, never written by business modules",
    },
    TableOwner {
        table: "sys_jobs",
        owner: "persistence.jobs",
        created_by: "kernel/1",
        writer: "localreel-jobs JobQueue/JobWorker",
        note: "migration file moved to localreel-jobs; historical scope 'kernel' version 1 kept",
    },
    TableOwner {
        table: "sources",
        owner: "media.library",
        created_by: "media/1, media/2",
        writer: "localreel-media-library MediaLibrary (compat facade delegates); delete_source cascade stays compat (T19)",
        note: "18b: single library writer; source ids preserved; cross-owner delete/import stays in compat until T19 (D2)",
    },
    TableOwner {
        table: "media",
        owner: "media.library",
        created_by: "media/1, media/3, media/4",
        writer: "localreel-media-library MediaLibrary (apply_discovery/apply_probe/remap); compat direct SQL: service.rs delete_source, legacy.rs import; delegated flows: state_migration/backup/restore via services (T19)",
        note: "18b: scanner has 0 SQL against media; library single writer; cross-owner compat writers documented (D2)",
    },
    TableOwner {
        table: "media_fts",
        owner: "media.library",
        created_by: "media/1",
        writer: "media triggers on media (maintained by media.library writes)",
        note: "FTS5 index maintained by triggers; library owns media and therefore its FTS index; no direct SQL needed",
    },
    TableOwner {
        table: "scan_runs",
        owner: "media.scanner",
        created_by: "media/1",
        writer: "localreel-media-scanner ScanStore/MediaScanner",
        note: "18b: scanner sole writer; old media scope kept; readable without an active scanner",
    },
    TableOwner {
        table: "scan_issues",
        owner: "media.scanner",
        created_by: "media/1",
        writer: "localreel-media-scanner ScanStore/MediaScanner",
        note: "18b: scanner sole writer; old media scope kept",
    },
    TableOwner {
        table: "media_variants",
        owner: "media.processing (18c)",
        created_by: "media/1",
        writer: "localreel-media-processing variants module (record/touch/gc/find); legacy MediaService delegates to it",
        note: "18c artifact owner; library/scanner have 0 SQL against this table; invalidation via DerivedStatePort inside the library transaction; stale fingerprints fail closed",
    },
    TableOwner {
        table: "media_tracks",
        owner: "media.processing (18c tracks; T02 probe-sensitive)",
        created_by: "media/6",
        writer: "localreel-media-processing tracks module; legacy MediaService delegates; MediaDerivedState is a compatibility facade",
        note: "18c tracks owner; library/scanner have 0 SQL against this table; probe replace/invalidation via DerivedStatePort in the same transaction; T02 guard in library apply_probe",
    },
    TableOwner {
        table: "media_variant_provenance",
        owner: "media.processing (18c)",
        created_by: "media.processing/1",
        writer: "localreel-media-processing variants module (record/invalidate/GC)",
        note: "18c fingerprint provenance (file_size + modified_at) for media_variants; library/scanner have 0 SQL against this table",
    },
    TableOwner {
        table: "media_metadata",
        owner: "media.library",
        created_by: "media/7",
        writer: "localreel-media-library MediaLibrary (upsert); TMDB provider adapter stays in compat",
        note: "18b: library sole writer; optional metadata provider; network adapter not in library",
    },
    TableOwner {
        table: "media_state",
        owner: "account.state",
        created_by: "media/1, rebuilt by media/5",
        writer: "localreel-media MediaService (T19 transitional: save/patch/legacy/state_migration)",
        note: "T19 user state; 18b library reads it only through state_read (account.state read contract v1, read-only join); library/scanner have 0 write SQL",
    },
    TableOwner {
        table: "users",
        owner: "account",
        created_by: "media/5",
        writer: "localreel-media account.rs / API auth",
        note: "T19; old media scope kept",
    },
    TableOwner {
        table: "sessions",
        owner: "account",
        created_by: "media/5",
        writer: "localreel-media account.rs / API auth",
        note: "T19; old media scope kept",
    },
    TableOwner {
        table: "devices",
        owner: "account",
        created_by: "media/10",
        writer: "localreel-media account.rs",
        note: "T19; old media scope kept",
    },
    TableOwner {
        table: "media_share",
        owner: "share",
        created_by: "media/8",
        writer: "localreel-media share.rs",
        note: "T19; old media scope kept",
    },
    TableOwner {
        table: "admin_audit",
        owner: "host.audit",
        created_by: "media/9",
        writer: "localreel-media audit.rs / API package events",
        note: "T19; DB-free host management does not write it",
    },
    TableOwner {
        table: "watch_events",
        owner: "history",
        created_by: "media/11",
        writer: "localreel-media history.rs",
        note: "T19; old media scope kept",
    },
    TableOwner {
        table: "watch_deletions",
        owner: "history",
        created_by: "media/12",
        writer: "localreel-media history.rs",
        note: "T19; old media scope kept",
    },
    TableOwner {
        table: "plugin_audit",
        owner: "host.plugins",
        created_by: "plugin/1",
        writer: "localreel-plugin AuditLog",
        note: "optional DB store; unavailable without a database",
    },
    TableOwner {
        table: "plugin_grants",
        owner: "host.authorization",
        created_by: "plugin/2",
        writer: "legacy GrantStore only (frozen after import)",
        note: "18a: plugin permission grants move to <data_dir>/user/grants.json; table kept read-only for legacy tests and one-time import",
    },
    TableOwner {
        table: "plugin_secrets",
        owner: "host.plugins",
        created_by: "plugin/3",
        writer: "localreel-plugin SecretStore",
        note: "optional DB store",
    },
    TableOwner {
        table: "plugin_catalog_drafts",
        owner: "host.plugins",
        created_by: "plugin/4",
        writer: "localreel-plugin CatalogDraftStore",
        note: "optional DB store",
    },
    TableOwner {
        table: "plugin_schedules",
        owner: "host.plugins",
        created_by: "plugin/5",
        writer: "localreel-plugin ScheduleStore",
        note: "optional DB store",
    },
    TableOwner {
        table: "plugin_blobs",
        owner: "host.plugins",
        created_by: "plugin/6",
        writer: "localreel-plugin BlobStore",
        note: "optional DB store",
    },
    TableOwner {
        table: "plugin_package_verifications",
        owner: "host.plugins",
        created_by: "plugin/7, plugin/8",
        writer: "localreel-plugin VerificationStore",
        note: "optional DB store; plugin/8 adds chain_hash",
    },
    TableOwner {
        table: "plugin_verification_anchors",
        owner: "host.plugins",
        created_by: "plugin/9",
        writer: "localreel-plugin VerificationStore",
        note: "optional DB store",
    },
    TableOwner {
        table: "plugin_collections",
        owner: "host.plugins",
        created_by: "plugin/10",
        writer: "localreel-plugin collections / catalog store",
        note: "optional DB store",
    },
    TableOwner {
        table: "plugin_collection_items",
        owner: "host.plugins",
        created_by: "plugin/10",
        writer: "localreel-plugin collections / catalog store",
        note: "optional DB store",
    },
];

/// Owner of `table`, when it is in the 18a map.
pub fn owner_of(table: &str) -> Option<&'static TableOwner> {
    TABLE_OWNERS.iter().find(|entry| entry.table == table)
}

/// Every table whose logical owner starts with `prefix` (for example `"media."`).
pub fn tables_for_owner(prefix: &str) -> Vec<&'static TableOwner> {
    TABLE_OWNERS
        .iter()
        .filter(|entry| entry.owner.starts_with(prefix))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infrastructure_owns_runner_and_jobs_tables() {
        assert_eq!(
            owner_of("sys_migrations").unwrap().owner,
            "persistence.database"
        );
        assert_eq!(owner_of("sys_jobs").unwrap().owner, "persistence.jobs");
        assert!(owner_of("sys_jobs")
            .unwrap()
            .created_by
            .starts_with("kernel/"));
    }

    #[test]
    fn plugin_grants_moved_to_host_authorization() {
        let grants = owner_of("plugin_grants").unwrap();
        assert_eq!(grants.owner, "host.authorization");
        assert!(grants.note.contains("grants.json"));
    }

    #[test]
    fn media_owners_reflect_the_18b_library_scanner_split() {
        for table in ["sources", "media", "media_fts", "media_metadata"] {
            let entry = owner_of(table).unwrap();
            assert_eq!(entry.owner, "media.library", "{table}");
            assert!(
                entry.writer.contains("localreel-media-library")
                    || entry.writer.contains("media.library"),
                "{table} writer should name the library: {}",
                entry.writer
            );
        }
        for table in ["scan_runs", "scan_issues"] {
            let entry = owner_of(table).unwrap();
            assert_eq!(entry.owner, "media.scanner", "{table}");
            assert!(
                entry.writer.contains("localreel-media-scanner"),
                "{table} writer should name the scanner: {}",
                entry.writer
            );
        }
        for table in ["media_variants", "media_tracks"] {
            let entry = owner_of(table).unwrap();
            assert!(
                entry.owner.starts_with("media.processing"),
                "{table} belongs to 18c: {}",
                entry.owner
            );
            assert!(
                entry.note.contains("18c") && entry.note.contains("0 SQL"),
                "{table} note should state the 18b/18c seam: {}",
                entry.note
            );
        }
        let state = owner_of("media_state").unwrap();
        assert_eq!(state.owner, "account.state");
        assert!(state.note.contains("state_read"));
        assert!(state.note.contains("0 write SQL"));
        let media = owner_of("media").unwrap();
        assert!(media.note.contains("scanner has 0 SQL"));
        assert!(media.note.contains("D2"));
    }

    #[test]
    fn every_table_has_a_single_owner_entry() {
        let mut seen = std::collections::BTreeSet::new();
        for entry in TABLE_OWNERS {
            assert!(seen.insert(entry.table), "duplicate table {}", entry.table);
            assert!(!entry.owner.is_empty());
            assert!(!entry.created_by.is_empty());
        }
    }
}
