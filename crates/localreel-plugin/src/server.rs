//! Compatibility path for the plugin-author server surface.
//!
//! The server protocol implementation now lives in the standalone
//! `localreel-plugin-sdk` crate. Everything that was public here is re-exported
//! unchanged, so existing plugins keep using `localreel_plugin::server::{...}`
//! without any source change.

pub use localreel_plugin_sdk::*;
