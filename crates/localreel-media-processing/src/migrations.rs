//! The 18c owner migration scope for `media.processing`.
//!
//! This is a new stream, not an extension of the frozen legacy `media` scope
//! 1..12. It only adds provenance metadata for generated variants; existing
//! `media_variants`/`media_tracks` rows and user data are untouched.

use localreel_db::migrations::Migration;

pub const SCOPE: &str = "media.processing";
pub const LATEST_VERSION: i64 = 1;

pub fn list() -> &'static [Migration] {
    &[Migration {
        version: 1,
        name: "media_variant_provenance",
        sql: include_str!("../migrations/0001_variant_provenance.sql"),
    }]
}
