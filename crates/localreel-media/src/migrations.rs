//! Legacy `localreel_media::migrations::list()` path.
//!
//! 18b moved the frozen `media` scope (versions 1..12, SQL files and names
//! unchanged) into `localreel-media-library::legacy_media_scope`. The server,
//! host-manage plan and all existing tests keep calling
//! `localreel_media::migrations::list()`; they receive the same 12 migrations.
//!
//! 18b adds no DDL and does not append to this scope. New owner streams
//! (`media.scanner`, `media.library`, T19 `account.state`, ...) must start their
//! own scope at version 1.

pub use localreel_media_library::legacy_media_scope::{
    list, scope_versions, LATEST_VERSION, SCOPE,
};
