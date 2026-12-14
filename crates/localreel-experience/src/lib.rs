//! Declarative Android experience packages.
//!
//! One contract, three readers: this crate (server), the CLI (packaging) and the
//! phone (rendering). The schema and its fixtures live in
//! `docs/contracts/android-experience-v1.md`; every rejection carries a code
//! from [`error::Code`] so the three ends can be compared mechanically.
//!
//! A package is a zip. It never contains code: the phone interprets a closed set
//! of generic nodes, bindings and actions.

pub mod document;
pub mod error;
pub mod manifest;
pub mod package;
pub mod semver;

pub use document::{Document, Node};
pub use error::{Code, ExperienceError, Result};
pub use manifest::{Kind, Manifest};
pub use package::{digest, inspect, load, read_resource, Package};

/// The host API this build implements, reported to packages.
pub const HOST_API: &str = "1.0.0";
/// The platform string these packages target.
pub const PLATFORM: &str = "android";
