use localreel_kernel::migrations::Migration;

/// Media-domain migrations. The server applies these after the kernel stream.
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
