//! Legacy `localreel_media::model` path.
//!
//! The DTOs moved verbatim to `localreel-media-contract::v1` in 18b (same
//! field names and JSON shapes). This module re-exports them so every old path
//! (`localreel_media::model::*` and the root `localreel_media::*` re-exports)
//! keeps compiling and the API/server JSON stays byte-shape compatible.

pub use localreel_media_contract::v1::*;
