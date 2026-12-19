//! The frozen legacy `media` migration scope (versions 1..12).
//!
//! 18b moves the whole stream out of `localreel-media` into the library that
//! owns `sources`/`media`/`media_fts`/`media_metadata`. The scope name
//! (`media`), version numbers, file names and SQL bytes are **unchanged**: an
//! existing `sys_migrations` ledger with `(media, 1..12)` re-applies nothing.
//!
//! 18b adds **no DDL**: no new table, column or index, and no version is
//! appended to this scope. `localreel_media::migrations::list()` re-exports
//! [`list`] so existing callers (server `migrate`/`doctor`/`serve`, host-manage
//! plan, API/media tests) keep their exact path.
//!
//! Future owner migrations (e.g. `media.scanner`, `media.library`, or the T19
//! `account.state` split) must start their own scope at version 1; they must
//! never append to this stream or renumber it.

use localreel_db::migrations::Migration;

/// Historical scope name recorded in `sys_migrations`.
pub const SCOPE: &str = "media";

/// Highest version of the frozen stream (and the number of files).
pub const LATEST_VERSION: i64 = 12;

/// The 12 frozen `media` migrations, in the original order.
///
/// The SQL files live in `crates/localreel-media-library/migrations/` now; the
/// bytes are identical to the old `localreel-media/migrations/` copies.
pub fn list() -> &'static [Migration] {
    &[
        Migration {
            version: 1,
            name: "media",
            sql: include_str!("../migrations/0001_media.sql"),
        },
        Migration {
            version: 2,
            name: "media_sources_archived",
            sql: include_str!("../migrations/0002_sources_archived.sql"),
        },
        Migration {
            version: 3,
            name: "media_series",
            sql: include_str!("../migrations/0003_series.sql"),
        },
        Migration {
            version: 4,
            name: "media_series_rev",
            sql: include_str!("../migrations/0004_series_rev.sql"),
        },
        Migration {
            version: 5,
            name: "accounts",
            sql: include_str!("../migrations/0005_accounts.sql"),
        },
        Migration {
            version: 6,
            name: "media_tracks",
            sql: include_str!("../migrations/0006_tracks.sql"),
        },
        Migration {
            version: 7,
            name: "media_metadata",
            sql: include_str!("../migrations/0007_media_metadata.sql"),
        },
        Migration {
            version: 8,
            name: "media_share",
            sql: include_str!("../migrations/0008_media_share.sql"),
        },
        Migration {
            version: 9,
            name: "admin_audit",
            sql: include_str!("../migrations/0009_admin_audit.sql"),
        },
        Migration {
            version: 10,
            name: "devices",
            sql: include_str!("../migrations/0010_devices.sql"),
        },
        Migration {
            version: 11,
            name: "watch_events",
            sql: include_str!("../migrations/0011_watch_events.sql"),
        },
        Migration {
            version: 12,
            name: "watch_deletions",
            sql: include_str!("../migrations/0012_watch_deletions.sql"),
        },
    ]
}

/// Scope/version pairs this stream creates; used by ownership evidence.
pub fn scope_versions() -> Vec<(&'static str, i64)> {
    list()
        .iter()
        .map(|migration| (SCOPE, migration.version))
        .collect()
}
