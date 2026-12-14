//! `manifest.json`: what a package says about itself before anything is read.
//!
//! The manifest is the *only* file read before the package is trusted enough to
//! be listed, downloaded or installed. It therefore carries the identity, the
//! host range, the capability and permission lists, the dependency graph and a
//! digest for every resource — but never a program to execute. A phone renderer
//! interprets the entry document; it never runs code from a package.

use serde::{Deserialize, Serialize};

use crate::error::{Code, ExperienceError, Result};
use crate::semver::{Range, Version};

/// The one schema string this build understands. A different value is refused,
/// not best-effort interpreted.
pub const SCHEMA: &str = "localreel.experience/v1";
pub const MANIFEST_FILE: &str = "manifest.json";

pub const MAX_MANIFEST_BYTES: usize = 96 * 1024;
pub const MAX_PACKAGE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_EXTRACTED_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_PACKAGE_ENTRIES: usize = 2048;
pub const MAX_RESOURCES: usize = 512;
pub const MAX_RESOURCE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_DOCUMENT_BYTES: u64 = 512 * 1024;

/// Host capabilities a package may ask for. The list is closed: a package that
/// names anything else is refused at install time rather than silently ignored.
pub const CAPABILITIES: &[&str] = &[
    "media.read",
    "library.browse",
    "playback.prepare",
    "state.read",
    "state.write",
    "series.read",
    "discovery.read",
    "history.read",
    "history.write",
    "account.read",
    "preferences.read",
    "preferences.write",
];

/// Consent items the person sees before installing. Distinct from capabilities:
/// these are the personal-data consequences, and the phone asks for them.
pub const PERMISSIONS: &[&str] = &[
    "history.record",
    "likes.write",
    "favorites.write",
    "progress.write",
    "notifications",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalizedText {
    pub en: String,
    /// Optional second language; the phone falls back to `en` when absent.
    #[serde(default)]
    pub zh: Option<String>,
}

impl LocalizedText {
    pub fn for_locale(&self, locale: &str) -> &str {
        if locale.starts_with("zh") {
            self.zh.as_deref().unwrap_or(&self.en)
        } else {
            &self.en
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// One experience: pages, navigation, gestures and policies.
    Experience,
    /// A locked list of member versions, installed as a set or one by one.
    Bundle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRange {
    pub min: String,
    pub max: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub id: String,
    pub range: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub members: Vec<Member>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    /// Path inside the package, `/`-separated.
    pub path: String,
    pub bytes: u64,
    /// Lowercase hex SHA-256 of the file's bytes.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: String,
    pub id: String,
    pub version: String,
    pub kind: Kind,
    pub platforms: Vec<String>,
    pub host: HostRange,
    pub name: LocalizedText,
    #[serde(default)]
    pub description: Option<LocalizedText>,
    #[serde(default)]
    pub publisher: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub requires: Vec<Dependency>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// The declarative document inside the package.
    pub entry: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub bundle: Option<Bundle>,
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ExperienceError::new(
                Code::ManifestTooLarge,
                format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
            ));
        }
        let manifest: Manifest = serde_json::from_slice(bytes)
            .map_err(|error| ExperienceError::new(Code::ManifestJson, error.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Structural rules that do not depend on the host asking.
    pub fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA {
            return Err(ExperienceError::new(
                Code::SchemaUnsupported,
                format!("expected {SCHEMA}, found {:?}", self.schema),
            ));
        }
        validate_id(&self.id)?;
        if Version::parse(&self.version).is_none() {
            return Err(ExperienceError::new(
                Code::VersionInvalid,
                format!("version {:?} is not major.minor.patch", self.version),
            ));
        }
        validate_name(&self.name)?;
        if let Some(description) = &self.description {
            for text in [Some(&description.en), description.zh.as_ref()]
                .into_iter()
                .flatten()
            {
                if text.chars().count() > 600 {
                    return Err(ExperienceError::new(
                        Code::DescriptionInvalid,
                        "description must be at most 600 characters",
                    ));
                }
            }
        }
        let min = Version::parse(&self.host.min).ok_or_else(|| {
            ExperienceError::new(
                Code::HostRangeInvalid,
                format!("host.min {:?} is not a version", self.host.min),
            )
        })?;
        let max = Version::parse(&self.host.max).ok_or_else(|| {
            ExperienceError::new(
                Code::HostRangeInvalid,
                format!("host.max {:?} is not a version", self.host.max),
            )
        })?;
        if min > max {
            return Err(ExperienceError::new(
                Code::HostRangeInvalid,
                "host.min must not be greater than host.max",
            ));
        }
        if self.platforms.is_empty() {
            return Err(ExperienceError::new(
                Code::PlatformUnsupported,
                "platforms must name at least one platform",
            ));
        }
        let mut seen_platforms = Vec::new();
        for platform in &self.platforms {
            if !matches!(platform.as_str(), "android" | "ios") {
                return Err(ExperienceError::new(
                    Code::PlatformUnsupported,
                    format!("unknown platform {platform:?}"),
                ));
            }
            if seen_platforms.contains(platform) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate platform {platform:?}"),
                ));
            }
            seen_platforms.push(platform.clone());
        }

        let mut seen_capabilities = Vec::new();
        for capability in &self.capabilities {
            if !CAPABILITIES.contains(&capability.as_str()) {
                return Err(ExperienceError::new(
                    Code::CapabilityUnknown,
                    format!("unknown capability {capability:?}"),
                ));
            }
            if seen_capabilities.contains(capability) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate capability {capability:?}"),
                ));
            }
            seen_capabilities.push(capability.clone());
        }
        let mut seen_permissions = Vec::new();
        for permission in &self.permissions {
            if !PERMISSIONS.contains(&permission.as_str()) {
                return Err(ExperienceError::new(
                    Code::PermissionUnknown,
                    format!("unknown permission {permission:?}"),
                ));
            }
            if seen_permissions.contains(permission) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate permission {permission:?}"),
                ));
            }
            seen_permissions.push(permission.clone());
        }

        let mut seen_requires = Vec::new();
        for dependency in &self.requires {
            validate_id(&dependency.id)?;
            if dependency.id == self.id {
                return Err(ExperienceError::new(
                    Code::DependencyInvalid,
                    "a package cannot require itself",
                ));
            }
            if Range::parse(&dependency.range).is_none() {
                return Err(ExperienceError::new(
                    Code::DependencyInvalid,
                    format!("range {:?} is not a version range", dependency.range),
                ));
            }
            if seen_requires.contains(&dependency.id) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate dependency {:?}", dependency.id),
                ));
            }
            seen_requires.push(dependency.id.clone());
        }
        let mut seen_conflicts = Vec::new();
        for conflict in &self.conflicts {
            validate_id(conflict)?;
            if conflict == &self.id {
                return Err(ExperienceError::new(
                    Code::ConflictSelf,
                    "a package cannot conflict with itself",
                ));
            }
            if seen_conflicts.contains(conflict) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate conflict {conflict:?}"),
                ));
            }
            seen_conflicts.push(conflict.clone());
        }

        if !self.entry.ends_with(".json") || !valid_relative_path(&self.entry) {
            return Err(ExperienceError::new(
                Code::EntryInvalid,
                format!("entry {:?} must be a relative .json path", self.entry),
            ));
        }
        if let Some(icon) = &self.icon {
            if !valid_relative_path(icon) {
                return Err(ExperienceError::new(
                    Code::EntryInvalid,
                    format!("icon {icon:?} must be a relative path"),
                ));
            }
        }
        if self.resources.len() > MAX_RESOURCES {
            return Err(ExperienceError::new(
                Code::TreeTooBig,
                format!("more than {MAX_RESOURCES} resources"),
            ));
        }
        let mut seen_paths = Vec::new();
        let mut entry_declared = false;
        for resource in &self.resources {
            if !valid_relative_path(&resource.path) {
                return Err(ExperienceError::new(
                    Code::ResourceUnsafe,
                    format!(
                        "resource path {:?} is not a clean relative path",
                        resource.path
                    ),
                ));
            }
            if seen_paths.contains(&resource.path) {
                return Err(ExperienceError::new(
                    Code::DuplicateKey,
                    format!("duplicate resource {:?}", resource.path),
                ));
            }
            if !clean_digest(&resource.sha256) {
                return Err(ExperienceError::new(
                    Code::ResourceDigestMismatch,
                    format!("resource {:?} has no valid sha256", resource.path),
                ));
            }
            if resource.bytes > MAX_RESOURCE_BYTES {
                return Err(ExperienceError::new(
                    Code::ResourceMissing,
                    format!(
                        "resource {:?} exceeds {MAX_RESOURCE_BYTES} bytes",
                        resource.path
                    ),
                ));
            }
            if resource.path == self.entry {
                entry_declared = true;
            }
            seen_paths.push(resource.path.clone());
        }
        if let Some(icon) = &self.icon {
            if !seen_paths.iter().any(|path| path == icon) {
                return Err(ExperienceError::new(
                    Code::ResourceMissing,
                    format!("icon {icon:?} is not in the resource list"),
                ));
            }
        }
        if !self.resources.is_empty() && !entry_declared {
            return Err(ExperienceError::new(
                Code::ResourceMissing,
                format!("entry {:?} is not in the resource list", self.entry),
            ));
        }

        match (&self.kind, &self.bundle) {
            (Kind::Experience, Some(_)) => {
                return Err(ExperienceError::new(
                    Code::KindInvalid,
                    "an experience must not declare a bundle",
                ))
            }
            (Kind::Bundle, None) => {
                return Err(ExperienceError::new(
                    Code::KindInvalid,
                    "a bundle must declare its members",
                ))
            }
            (Kind::Bundle, Some(bundle)) => {
                if bundle.members.is_empty() {
                    return Err(ExperienceError::new(
                        Code::DependencyInvalid,
                        "a bundle must contain at least one member",
                    ));
                }
                let mut seen_members = Vec::new();
                for member in &bundle.members {
                    validate_id(&member.id)?;
                    if member.id == self.id {
                        return Err(ExperienceError::new(
                            Code::DependencyInvalid,
                            "a bundle cannot contain itself",
                        ));
                    }
                    if Version::parse(&member.version).is_none() {
                        return Err(ExperienceError::new(
                            Code::VersionInvalid,
                            format!("member {:?} has version {:?}", member.id, member.version),
                        ));
                    }
                    if seen_members.contains(&member.id) {
                        return Err(ExperienceError::new(
                            Code::DuplicateKey,
                            format!("duplicate bundle member {:?}", member.id),
                        ));
                    }
                    seen_members.push(member.id.clone());
                }
            }
            (Kind::Experience, None) => {}
        }
        Ok(())
    }

    /// The host-dependent half: is this build able to run the package at all?
    pub fn validate_for(&self, host_version: &str, platform: &str) -> Result<()> {
        let host = Version::parse(host_version).ok_or_else(|| {
            ExperienceError::new(
                Code::HostRangeInvalid,
                format!("host version {host_version:?} is not a version"),
            )
        })?;
        if !self.platforms.iter().any(|value| value == platform) {
            return Err(ExperienceError::new(
                Code::PlatformUnsupported,
                format!(
                    "this build is {platform}, the package lists {:?}",
                    self.platforms
                ),
            ));
        }
        let min = Version::parse(&self.host.min).expect("validated in validate()");
        let max = Version::parse(&self.host.max).expect("validated in validate()");
        if host < min || host > max {
            return Err(ExperienceError::new(
                Code::HostIncompatible,
                format!(
                    "host {host_version} is outside {}..={}",
                    self.host.min, self.host.max
                ),
            ));
        }
        Ok(())
    }

    /// Every path the package promises, manifest aside.
    pub fn declared_paths(&self) -> Vec<&str> {
        let mut paths = vec![self.entry.as_str()];
        for resource in &self.resources {
            paths.push(resource.path.as_str());
        }
        if let Some(icon) = &self.icon {
            paths.push(icon.as_str());
        }
        paths
    }

    pub fn display_name(&self, locale: &str) -> &str {
        self.name.for_locale(locale)
    }
}

/// A dependency graph cycle across a set of manifests, used when a bundle is
/// checked as a whole. Returns the ids that form the cycle.
pub fn find_dependency_cycle(manifests: &[Manifest]) -> Option<Vec<String>> {
    fn visit(
        id: &str,
        manifests: &[Manifest],
        stack: &mut Vec<String>,
        done: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        if let Some(position) = stack.iter().position(|entry| entry == id) {
            return Some(stack[position..].to_vec());
        }
        if done.iter().any(|entry| entry == id) {
            return None;
        }
        stack.push(id.to_string());
        if let Some(manifest) = manifests.iter().find(|item| item.id == id) {
            for dependency in &manifest.requires {
                if let Some(cycle) = visit(&dependency.id, manifests, stack, done) {
                    return Some(cycle);
                }
            }
        }
        stack.pop();
        done.push(id.to_string());
        None
    }

    let mut done = Vec::new();
    for manifest in manifests {
        let mut stack = Vec::new();
        if let Some(cycle) = visit(&manifest.id, manifests, &mut stack, &mut done) {
            return Some(cycle);
        }
    }
    None
}

fn validate_name(name: &LocalizedText) -> Result<()> {
    if name.en.trim().is_empty() || name.en.chars().count() > 80 {
        return Err(ExperienceError::new(
            Code::NameInvalid,
            "name.en must be 1..=80 characters",
        ));
    }
    if let Some(zh) = &name.zh {
        if zh.trim().is_empty() || zh.chars().count() > 80 {
            return Err(ExperienceError::new(
                Code::NameInvalid,
                "name.zh must be 1..=80 characters when present",
            ));
        }
    }
    Ok(())
}

/// Namespaced ids: `lr.official.immersive`, `studio.reelshelf`, `a.b`.
pub fn validate_id(id: &str) -> Result<()> {
    if id.len() < 3 || id.len() > 64 {
        return Err(ExperienceError::new(
            Code::IdInvalid,
            "id must be 3..=64 characters",
        ));
    }
    if !id.contains('.') {
        return Err(ExperienceError::new(
            Code::IdInvalid,
            "id must be namespaced (for example lr.official.immersive)",
        ));
    }
    let valid = id.split('.').all(|segment| {
        !segment.is_empty()
            && segment
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
            && segment
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    });
    if !valid {
        return Err(ExperienceError::new(
            Code::IdInvalid,
            "id segments are lowercase letters, digits and '-'",
        ));
    }
    Ok(())
}

/// A relative path with no empty, `.` or `..` segment and no drive prefix.
pub fn valid_relative_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 255 || path.contains('\\') || path.contains('\0') {
        return false;
    }
    if path.starts_with('/') {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    path.split('/').all(|segment| {
        !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(':')
    })
}

fn clean_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> serde_json::Value {
        serde_json::json!({
            "schema": SCHEMA,
            "id": "lr.example.demo",
            "version": "1.0.0",
            "kind": "experience",
            "platforms": ["android"],
            "host": { "min": "1.0.0", "max": "2.0.0" },
            "name": { "en": "Demo", "zh": "示例" },
            "capabilities": ["media.read"],
            "permissions": ["likes.write"],
            "entry": "experience.json"
        })
    }

    fn parse(value: &serde_json::Value) -> Result<Manifest> {
        Manifest::parse(&serde_json::to_vec(value).unwrap())
    }

    fn code(value: &serde_json::Value) -> Code {
        parse(value).unwrap_err().code()
    }

    #[test]
    fn accepts_a_minimal_experience() {
        let manifest = parse(&base()).unwrap();
        assert_eq!(manifest.id, "lr.example.demo");
        assert_eq!(manifest.kind, Kind::Experience);
        manifest.validate_for("1.4.0", "android").unwrap();
    }

    #[test]
    fn refuses_an_unknown_schema_and_bad_ids() {
        let mut value = base();
        value["schema"] = serde_json::json!("localreel.experience/v2");
        assert_eq!(code(&value), Code::SchemaUnsupported);

        for id in ["", "nodot", "Upper.Case", "a..b", "-x.y", "a.b!"] {
            let mut value = base();
            value["id"] = serde_json::json!(id);
            assert_eq!(code(&value), Code::IdInvalid, "{id}");
        }
    }

    #[test]
    fn refuses_a_host_range_that_is_backwards() {
        let mut value = base();
        value["host"] = serde_json::json!({ "min": "2.0.0", "max": "1.0.0" });
        assert_eq!(code(&value), Code::HostRangeInvalid);
    }

    #[test]
    fn reports_incompatibility_at_install_time_not_parse_time() {
        let manifest = parse(&base()).unwrap();
        assert_eq!(
            manifest
                .validate_for("3.0.0", "android")
                .unwrap_err()
                .code(),
            Code::HostIncompatible
        );
        assert_eq!(
            manifest.validate_for("1.0.0", "ios").unwrap_err().code(),
            Code::PlatformUnsupported
        );
    }

    #[test]
    fn refuses_unknown_capabilities_and_permissions() {
        let mut value = base();
        value["capabilities"] = serde_json::json!(["media.read", "camera.snoop"]);
        assert_eq!(code(&value), Code::CapabilityUnknown);

        let mut value = base();
        value["permissions"] = serde_json::json!(["read_everything"]);
        assert_eq!(code(&value), Code::PermissionUnknown);
    }

    #[test]
    fn refuses_dependencies_that_point_at_itself_or_use_a_bad_range() {
        let mut value = base();
        value["requires"] = serde_json::json!([{ "id": "lr.example.demo", "range": "^1.0.0" }]);
        assert_eq!(code(&value), Code::DependencyInvalid);

        let mut value = base();
        value["requires"] = serde_json::json!([{ "id": "lr.other.thing", "range": "banana" }]);
        assert_eq!(code(&value), Code::DependencyInvalid);
    }

    #[test]
    fn refuses_an_entry_that_could_escape_the_package() {
        for entry in [
            "../x.json",
            "/x.json",
            "C:/x.json",
            "x\\y.json",
            "x.txt",
            "",
        ] {
            let mut value = base();
            value["entry"] = serde_json::json!(entry);
            assert_eq!(code(&value), Code::EntryInvalid, "{entry}");
        }
    }

    #[test]
    fn refuses_a_resource_list_that_omits_its_entry() {
        let mut value = base();
        value["resources"] = serde_json::json!([
            { "path": "other.json", "bytes": 10, "sha256": "0".repeat(64) }
        ]);
        assert_eq!(code(&value), Code::ResourceMissing);
    }

    #[test]
    fn refuses_a_digest_that_is_not_lowercase_hex() {
        let mut value = base();
        value["resources"] = serde_json::json!([
            { "path": "experience.json", "bytes": 10, "sha256": "A".repeat(64) }
        ]);
        assert_eq!(code(&value), Code::ResourceDigestMismatch);
    }

    #[test]
    fn a_bundle_needs_members_and_must_not_contain_itself() {
        let mut value = base();
        value["kind"] = serde_json::json!("bundle");
        assert_eq!(code(&value), Code::KindInvalid);

        value["bundle"] = serde_json::json!({ "members": [] });
        assert_eq!(code(&value), Code::DependencyInvalid);

        value["bundle"] =
            serde_json::json!({ "members": [{ "id": "lr.example.demo", "version": "1.0.0" }] });
        assert_eq!(code(&value), Code::DependencyInvalid);

        value["bundle"] =
            serde_json::json!({ "members": [{ "id": "lr.other.one", "version": "1.0.0" }] });
        assert!(parse(&value).is_ok());
    }

    #[test]
    fn finds_a_dependency_cycle() {
        let mut a = serde_json::from_value::<Manifest>(base()).unwrap();
        let mut b = serde_json::from_value::<Manifest>(base()).unwrap();
        b.id = "lr.example.other".into();
        a.requires = vec![Dependency {
            id: b.id.clone(),
            range: "^1.0.0".into(),
        }];
        b.requires = vec![Dependency {
            id: a.id.clone(),
            range: "^1.0.0".into(),
        }];
        let cycle = find_dependency_cycle(&[a, b]).expect("a cycle");
        assert_eq!(cycle.len(), 2);
    }
}
