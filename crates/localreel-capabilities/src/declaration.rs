//! Provider declarations: what a provider is, what it offers and requires,
//! and how a caller selects one.

use std::fmt;

use localreel_experience::semver::{Range, Version};
use serde::{Deserialize, Serialize};

use crate::error::CatalogError;
use crate::validate::{
    check_provider_id, valid_arch, valid_caller, valid_package_id, valid_platform, valid_role,
    valid_source_label,
};

/// Optional package/component identity a provider instance belongs to
/// (`<package>` or `<package>/<component>` in T15 terms).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageIdentity {
    /// T15 package id (`localreel.webdav`).
    pub package: String,
    /// Optional T15 component id inside the package (`sidecar`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
}

impl PackageIdentity {
    /// Build a package identity with an optional component id.
    pub fn new(package: impl Into<String>, component: Option<impl Into<String>>) -> Self {
        Self {
            package: package.into(),
            component: component.map(Into::into),
        }
    }
}

/// A capability a provider offers at one version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvidedCapability {
    /// Service capability name (for example `storage.provider`).
    pub capability: String,
    /// Version offered for this capability (semver subset, as in T15).
    pub version: String,
}

impl ProvidedCapability {
    /// Build a provided-capability entry.
    pub fn new(capability: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            capability: capability.into(),
            version: version.into(),
        }
    }
}

/// A capability a provider requires, with a version range.
///
/// `optional: false` (the default) makes the requirement part of the required
/// dependency graph: an unsatisfied required requirement makes the provider
/// unavailable. `optional: true` never blocks; an unsatisfied optional
/// requirement is reported as degraded diagnostics only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    /// Required capability name.
    pub capability: String,
    /// Version range (`*`, `^1.2.0`, `~1.2`, `>=1.0.0 <2.0.0`, exact, ...).
    pub range: String,
    /// Optional requirements only degrade; they are excluded from the required
    /// dependency graph (and therefore from cycle detection).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

impl Requirement {
    /// Build a required dependency.
    pub fn required(capability: impl Into<String>, range: impl Into<String>) -> Self {
        Self {
            capability: capability.into(),
            range: range.into(),
            optional: false,
        }
    }

    /// Build an optional (degrading) dependency.
    pub fn optional(capability: impl Into<String>, range: impl Into<String>) -> Self {
        Self {
            capability: capability.into(),
            range: range.into(),
            optional: true,
        }
    }
}

/// Where a registered provider instance comes from (its runtime/source).
///
/// This is descriptive metadata for discovery and diagnostics. Lifecycle
/// ownership stays with the host: the catalog only routes calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderSource {
    /// First-party code built into the host.
    #[default]
    Builtin,
    /// Host in-process component (for example a T14 `CoreHost`/Kernway
    /// instance).
    InProcess,
    /// Sidecar plugin process supervised by the legacy `PluginHost`.
    Sidecar {
        /// Legacy plugin id (T15 id grammar).
        plugin_id: String,
    },
    /// Any other host-owned runtime, labelled by the host.
    Other {
        /// Host-chosen label, 1..=128 printable characters.
        name: String,
    },
}

/// A provider declaration: identity, compatibility constraints, offered
/// capabilities, and required/optional dependencies.
///
/// The declaration is plain data (serializable) and is validated when
/// registered. A provider may be registered once per id; registering a new
/// generation of an existing id is an explicit
/// [`CapabilityCatalog::replace`](crate::CapabilityCatalog::replace).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDeclaration {
    /// Stable provider id. Unique among registered providers; also the
    /// instance id reported in [`ProviderHandle`].
    pub provider_id: String,
    /// Optional package/component identity from T15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageIdentity>,
    /// Provider version (semver subset). Informational; capability matching
    /// uses the versions in [`ProviderDeclaration::provides`].
    pub version: String,
    /// T15 host roles this provider can serve. Non-empty, unique.
    pub roles: Vec<String>,
    /// Allowed platforms (T15 vocabulary). Empty means any platform.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    /// Allowed architectures (T15 vocabulary). Empty means any architecture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arch: Vec<String>,
    /// Runtime/source metadata.
    pub source: ProviderSource,
    /// Capabilities offered by this provider. Non-empty; each capability is
    /// listed once (two versions of one capability are two providers or two
    /// generations).
    pub provides: Vec<ProvidedCapability>,
    /// Required/optional capabilities. Each capability is listed once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,
}

impl ProviderDeclaration {
    /// Start a declaration with an id and provider version. `roles`,
    /// `provides` and `requires` are empty until added; `roles` must be set
    /// before registration.
    pub fn new(provider_id: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            package: None,
            version: version.into(),
            roles: Vec::new(),
            platforms: Vec::new(),
            arch: Vec::new(),
            source: ProviderSource::Builtin,
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    /// Set the optional package/component identity.
    pub fn with_package(
        mut self,
        package: impl Into<String>,
        component: Option<impl Into<String>>,
    ) -> Self {
        self.package = Some(PackageIdentity::new(package, component));
        self
    }

    /// Set the runtime/source metadata.
    pub fn with_source(mut self, source: ProviderSource) -> Self {
        self.source = source;
        self
    }

    /// Set the supported T15 roles.
    pub fn with_roles(mut self, roles: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.roles = roles.into_iter().map(Into::into).collect();
        self
    }

    /// Set the allowed platforms (empty means any).
    pub fn with_platforms(
        mut self,
        platforms: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.platforms = platforms.into_iter().map(Into::into).collect();
        self
    }

    /// Set the allowed architectures (empty means any).
    pub fn with_arch(mut self, arch: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.arch = arch.into_iter().map(Into::into).collect();
        self
    }

    /// Add an offered capability.
    pub fn provide(mut self, capability: impl Into<String>, version: impl Into<String>) -> Self {
        self.provides
            .push(ProvidedCapability::new(capability, version));
        self
    }

    /// Add a required dependency.
    pub fn require(mut self, capability: impl Into<String>, range: impl Into<String>) -> Self {
        self.requires.push(Requirement::required(capability, range));
        self
    }

    /// Add an optional (degrading) dependency.
    pub fn require_optional(
        mut self,
        capability: impl Into<String>,
        range: impl Into<String>,
    ) -> Self {
        self.requires.push(Requirement::optional(capability, range));
        self
    }

    /// The version this declaration offers for `capability`, if any.
    pub fn offered_version(&self, capability: &str) -> Option<&str> {
        self.provides
            .iter()
            .find(|offer| offer.capability == capability)
            .map(|offer| offer.version.as_str())
    }
}

/// Identifies one registered generation of a provider.
///
/// Handles are returned by `register`/`replace` and are required by host
/// lifecycle operations (`bind`, `disable`, `enable`, `report_failure`,
/// `remove`, `replace`) and by handle-pinned calls. A handle from an older
/// generation fails with [`CatalogError::StaleHandle`] after `replace`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProviderHandle {
    /// Provider id (the instance id).
    pub provider_id: String,
    /// Generation assigned by the catalog when this instance was registered.
    pub generation: u64,
}

impl ProviderHandle {
    /// Build a handle from a provider id and generation. Handles minted by the
    /// catalog come from `register`/`replace`; constructing one by hand is
    /// only useful to round-trip an id/generation pair.
    pub fn new(provider_id: impl Into<String>, generation: u64) -> Self {
        Self {
            provider_id: provider_id.into(),
            generation,
        }
    }
}

impl fmt::Display for ProviderHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}@{}", self.provider_id, self.generation)
    }
}

/// A capability provided by an external/host source instead of a registered
/// provider (for example a host file seam or a paired-device capability).
///
/// External sources satisfy dependency requirements and appear in discovery,
/// but they are not callable through the catalog: the host already owns the
/// call path to them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExternalCapability {
    /// Capability name.
    pub capability: String,
    /// Version provided by the external source.
    pub version: String,
    /// Source label (for example `host`, `paired`, `core.media`).
    pub source: String,
}

impl ExternalCapability {
    /// Build an external capability registration.
    pub fn new(
        capability: impl Into<String>,
        version: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            capability: capability.into(),
            version: version.into(),
            source: source.into(),
        }
    }
}

/// How a capability call/resolve should pick a provider.
///
/// All fields are optional filters/constraints. Resolution order:
///
/// * [`Selection::provider_id`] pins one provider and never falls back.
/// * [`Selection::preferred`] is a strict priority list: only listed
///   providers are considered, and the first eligible one wins; nothing
///   outside the list is silently used. `provider_id` and `preferred` are
///   mutually exclusive.
/// * With neither set, every provider that passes the static filters is
///   considered; exactly one eligible provider is selected and two or more
///   eligible providers are reported as
///   [`CatalogError::AmbiguousSelection`] (they share the same priority).
///
/// Static filters are applied in every mode: `version_range` against the
/// offered capability version, `roles` (the provider must support every
/// listed role), `platform` and `arch` (empty provider lists mean "any").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    /// Pin a concrete provider id. Mutually exclusive with `preferred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Strict provider preference order (first eligible wins).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferred: Vec<String>,
    /// Version range the offered capability version must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_range: Option<String>,
    /// Roles the provider must support (all of them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    /// Platform target, checked only when the provider declares platforms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Architecture target, checked only when the provider declares archs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

impl Selection {
    /// An empty selection: unpinned, no preference, no filters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Selection pinned to one provider id.
    pub fn for_provider(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: Some(provider_id.into()),
            ..Self::default()
        }
    }

    /// Selection with a strict preference order.
    pub fn preferred(provider_ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            preferred: provider_ids.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Constrain the offered capability version.
    pub fn with_version_range(mut self, range: impl Into<String>) -> Self {
        self.version_range = Some(range.into());
        self
    }

    /// Require the provider to support these roles.
    pub fn with_roles(mut self, roles: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.roles = roles.into_iter().map(Into::into).collect();
        self
    }

    /// Set the platform target.
    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = Some(platform.into());
        self
    }

    /// Set the architecture target.
    pub fn with_arch(mut self, arch: impl Into<String>) -> Self {
        self.arch = Some(arch.into());
        self
    }

    /// Whether this selection carries no constraint at all.
    pub fn is_empty(&self) -> bool {
        self.provider_id.is_none()
            && self.preferred.is_empty()
            && self.version_range.is_none()
            && self.roles.is_empty()
            && self.platform.is_none()
            && self.arch.is_none()
    }
}

/// Validate a provider declaration before it can be registered.
pub(crate) fn validate_declaration(declaration: &ProviderDeclaration) -> Result<(), CatalogError> {
    check_provider_id(&declaration.provider_id)?;
    if let Some(package) = &declaration.package {
        if !valid_package_id(&package.package) {
            return Err(CatalogError::InvalidDeclaration {
                reason: format!(
                    "package identity {:?} is not a valid T15 package id",
                    package.package
                ),
            });
        }
        if let Some(component) = &package.component {
            if !valid_package_id(component) {
                return Err(CatalogError::InvalidDeclaration {
                    reason: format!(
                        "component identity {component:?} is not a valid T15 component id"
                    ),
                });
            }
        }
    }
    if Version::parse(&declaration.version).is_none() {
        return Err(CatalogError::InvalidVersion {
            field: "provider.version".to_string(),
            value: declaration.version.clone(),
        });
    }
    validate_token_list(
        "roles",
        &declaration.roles,
        valid_role,
        "server, desktop, web, android, ios",
    )?;
    if declaration.roles.is_empty() {
        return Err(CatalogError::InvalidDeclaration {
            reason: "roles must not be empty (a provider must declare at least one T15 role)"
                .to_string(),
        });
    }
    validate_token_list(
        "platforms",
        &declaration.platforms,
        valid_platform,
        "windows, linux, macos, android, ios",
    )?;
    validate_token_list("arch", &declaration.arch, valid_arch, "x64, arm64, x86")?;
    match &declaration.source {
        ProviderSource::Builtin | ProviderSource::InProcess => {}
        ProviderSource::Sidecar { plugin_id } => {
            if !valid_package_id(plugin_id) {
                return Err(CatalogError::InvalidDeclaration {
                    reason: format!("sidecar plugin_id {plugin_id:?} is not a valid T15 plugin id"),
                });
            }
        }
        ProviderSource::Other { name } => {
            if name.trim().is_empty() || name.len() > 128 || name.chars().any(|ch| ch.is_control())
            {
                return Err(CatalogError::InvalidDeclaration {
                    reason: "source `other` name must be 1..=128 printable characters".to_string(),
                });
            }
        }
    }

    if declaration.provides.is_empty() {
        return Err(CatalogError::InvalidDeclaration {
            reason: "provides must not be empty".to_string(),
        });
    }
    let mut seen = std::collections::BTreeSet::new();
    for offer in &declaration.provides {
        if !crate::validate::valid_capability_name(&offer.capability) {
            return Err(CatalogError::InvalidCapabilityName {
                capability: offer.capability.clone(),
            });
        }
        if !seen.insert(offer.capability.as_str()) {
            return Err(CatalogError::InvalidDeclaration {
                reason: format!("provides repeats capability {:?}", offer.capability),
            });
        }
        if Version::parse(&offer.version).is_none() {
            return Err(CatalogError::InvalidVersion {
                field: format!("provides[{}].version", offer.capability),
                value: offer.version.clone(),
            });
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for requirement in &declaration.requires {
        if !crate::validate::valid_capability_name(&requirement.capability) {
            return Err(CatalogError::InvalidCapabilityName {
                capability: requirement.capability.clone(),
            });
        }
        if !seen.insert(requirement.capability.as_str()) {
            return Err(CatalogError::InvalidDeclaration {
                reason: format!("requires repeats capability {:?}", requirement.capability),
            });
        }
        if Range::parse(&requirement.range).is_none() {
            return Err(CatalogError::InvalidRange {
                field: format!("requires[{}].range", requirement.capability),
                value: requirement.range.clone(),
            });
        }
    }
    Ok(())
}

fn validate_token_list(
    field: &str,
    values: &[String],
    valid: fn(&str) -> bool,
    expected: &str,
) -> Result<(), CatalogError> {
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        if !valid(value) {
            return Err(CatalogError::InvalidDeclaration {
                reason: format!("unknown {field} entry {value:?}; expected one of {expected}"),
            });
        }
        if !seen.insert(value.as_str()) {
            return Err(CatalogError::InvalidDeclaration {
                reason: format!("{field} repeats {value:?}"),
            });
        }
    }
    Ok(())
}

/// Validate a selection before it is used to resolve a call.
pub(crate) fn validate_selection(selection: &Selection) -> Result<(), CatalogError> {
    if let Some(provider_id) = &selection.provider_id {
        check_provider_id(provider_id)?;
        if !selection.preferred.is_empty() {
            return Err(CatalogError::InvalidSelection {
                reason: "`provider_id` and `preferred` cannot both be set".to_string(),
            });
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for provider_id in &selection.preferred {
        check_provider_id(provider_id)?;
        if !seen.insert(provider_id.as_str()) {
            return Err(CatalogError::InvalidSelection {
                reason: format!("`preferred` repeats provider id {provider_id:?}"),
            });
        }
    }
    if let Some(range) = &selection.version_range {
        if Range::parse(range).is_none() {
            return Err(CatalogError::InvalidRange {
                field: "selection.version_range".to_string(),
                value: range.clone(),
            });
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for role in &selection.roles {
        if !valid_role(role) {
            return Err(CatalogError::InvalidSelection {
                reason: format!(
                    "unknown role {role:?}; expected one of server, desktop, web, android, ios"
                ),
            });
        }
        if !seen.insert(role.as_str()) {
            return Err(CatalogError::InvalidSelection {
                reason: format!("`roles` repeats {role:?}"),
            });
        }
    }
    if let Some(platform) = &selection.platform {
        if !valid_platform(platform) {
            return Err(CatalogError::InvalidSelection {
                reason: format!(
                    "unknown platform {platform:?}; expected one of windows, linux, macos, android, ios"
                ),
            });
        }
    }
    if let Some(arch) = &selection.arch {
        if !valid_arch(arch) {
            return Err(CatalogError::InvalidSelection {
                reason: format!("unknown arch {arch:?}; expected one of x64, arm64, x86"),
            });
        }
    }
    Ok(())
}

/// Validate an external capability registration.
pub(crate) fn validate_external(external: &ExternalCapability) -> Result<(), CatalogError> {
    if !crate::validate::valid_capability_name(&external.capability) {
        return Err(CatalogError::InvalidCapabilityName {
            capability: external.capability.clone(),
        });
    }
    if Version::parse(&external.version).is_none() {
        return Err(CatalogError::InvalidVersion {
            field: format!("external[{}].version", external.capability),
            value: external.version.clone(),
        });
    }
    if !valid_source_label(&external.source) {
        return Err(CatalogError::InvalidExternal {
            reason: format!(
                "source label {:?} must match [a-z0-9][a-z0-9._-]* (<=64 chars)",
                external.source
            ),
        });
    }
    Ok(())
}

/// Validate a viewer's caller before evaluating a caller-aware query.
pub(crate) fn validate_viewer_caller(caller: &str) -> Result<(), CatalogError> {
    valid_caller(caller)
        .then_some(())
        .ok_or_else(|| CatalogError::InvalidCaller {
            caller: caller.to_string(),
        })
}
