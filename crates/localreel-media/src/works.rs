//! Legacy `localreel_media::works` path.
//!
//! `WorksService` moved to `localreel-media-library::works` in 18b; the old
//! path, `Work` and `DiscoveryQuery` keep their names and signatures. The old
//! `works` tests now live in `crates/localreel-media-library/tests/works.rs`.

pub use localreel_media_library::works::{seeded_key, DiscoveryQuery, Work, WorksService};
