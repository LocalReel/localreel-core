//! Compatibility path for the T19 watch-history owner (`localreel-history`).
//!
//! `watch_events` and `watch_deletions` SQL lives in the independent
//! `localreel-history` crate; the old `localreel_media::history::*` paths stay.

pub use localreel_history::*;
