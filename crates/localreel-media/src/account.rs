//! Compatibility path for the T19 account owner (`localreel-account`).
//!
//! All account/session/device SQL and password logic lives in the independent
//! `localreel-account` crate; this module preserves the old
//! `localreel_media::account::*` public paths.

pub use localreel_account::*;
