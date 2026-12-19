//! Stable JSON description for `inspect --json` on unified packages.
//!
//! The text `inspect` output stays a short human summary; this module adds the
//! canonical machine description required by contract §3/B01/G05. It is built
//! from an already validated [`ParsedPackage`] and never re-validates or
//! re-selects anything, so the CLI cannot drift from the library.
//!
//! Ordering is stable for deterministic output:
//! - `components` ascending by component id, with each component's `roles`,
//!   `provides`, `requires`, `permissions` and `conflicts` sorted;
//! - `files` ascending by path;
//! - `conflicts` ascending by `(id, range)`.
//!
//! Legacy packages keep their old `inspect` output; [`inspect_report`] returns
//! `format_unsupported` for them rather than inventing a second legacy view.

use serde::{Deserialize, Serialize};

use crate::error::{PackageError, Result};
use crate::model::{Component, Conflict, FileEntry, LocalizedText};
use crate::{PackageFormat, ParsedPackage};

/// Canonical description of a unified package for `inspect --json`.
///
/// Field order is fixed: identity (`format`, `format_version`, `origin`, `id`,
/// `name`, `version`, `publisher`, `license`, `description`), `digest`, then
/// `components`, `files` and `conflicts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectReport {
    /// Root format value (`localreel.package`).
    pub format: String,
    /// Root `format_version` (1).
    pub format_version: u32,
    /// Classification marker (`localreel.package/v1`).
    pub origin: String,
    /// Package id.
    pub id: String,
    /// Localized package name (same object as the manifest, `en` required).
    pub name: LocalizedText,
    /// Package version.
    pub version: String,
    /// Publisher identity (required in unified packages).
    pub publisher: Option<String>,
    /// Optional license identifier.
    pub license: Option<String>,
    /// Optional localized description.
    pub description: Option<LocalizedText>,
    /// Whole-package SHA-256, lowercase hex.
    pub digest: String,
    /// Components, full objects, ascending by component id.
    pub components: Vec<Component>,
    /// File list from the manifest (verified against the archive), ascending by
    /// path.
    pub files: Vec<FileEntry>,
    /// Package-level conflicts, ascending by `(id, range)`.
    pub conflicts: Vec<Conflict>,
}

/// Build the canonical inspect description from a validated unified package.
///
/// Returns `format_unsupported` for legacy packages (their old `inspect`
/// output is unchanged and lives on the legacy code path).
pub fn inspect_report(package: &ParsedPackage) -> Result<InspectReport> {
    if package.format != PackageFormat::Unified {
        return Err(PackageError::new(
            "format_unsupported",
            "inspect JSON is only defined for unified packages; legacy packages keep their old inspect output",
        ));
    }
    let manifest = package.manifest.as_ref().ok_or_else(|| {
        PackageError::new(
            "invalid_field",
            "unified package has no validated manifest to describe",
        )
    })?;

    let mut components = manifest.components.clone();
    for component in &mut components {
        component.roles.sort();
        component.roles.dedup();
        component.provides.sort_by(|left, right| {
            left.capability
                .cmp(&right.capability)
                .then_with(|| left.version.cmp(&right.version))
        });
        component.requires.sort_by(|left, right| {
            left.capability
                .cmp(&right.capability)
                .then_with(|| left.range.cmp(&right.range))
        });
        component
            .permissions
            .sort_by(|left, right| left.name.cmp(&right.name));
        component.conflicts.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.range.cmp(&right.range))
        });
    }
    components.sort_by(|left, right| left.id.cmp(&right.id));

    let mut files = manifest.files.clone();
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let mut conflicts = manifest.conflicts.clone();
    conflicts.sort_by(|left, right| {
        left.id
            .cmp(&right.id)
            .then_with(|| left.range.cmp(&right.range))
    });

    Ok(InspectReport {
        format: manifest.format.clone(),
        format_version: manifest.format_version,
        origin: package.origin().to_string(),
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        publisher: Some(manifest.publisher.clone()),
        license: manifest.license.clone(),
        description: manifest.description.clone(),
        digest: package.digest.clone(),
        components,
        files,
        conflicts,
    })
}

/// Serialize [`inspect_report`] as compact canonical JSON (one object, no
/// trailing newline; the CLI prints it with `println!`).
pub fn inspect_json(package: &ParsedPackage) -> Result<String> {
    let report = inspect_report(package)?;
    serde_json::to_string(&report).map_err(|error| {
        PackageError::new("json", format!("cannot serialize inspect report: {error}"))
    })
}
