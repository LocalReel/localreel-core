//! Legacy `localreel_media::series` path.
//!
//! The parser moved to `localreel-media-library::series` in 18b; the old
//! public functions and `SeriesInfo` are re-exported unchanged. The library's
//! discovery apply is the only caller of `derive` in production; the old
//! `series` tests now live in `crates/localreel-media-library/tests/series.rs`.

pub use localreel_media_library::series::{
    clean_title, derive, parse_episode, series_id, SeriesInfo,
};
