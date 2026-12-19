//! `localreel.workspace/v1`: a strict, public-only host workspace document.
//!
//! A workspace carries what a host needs to restore a person's experience
//! selection on another device (or after a reinstall): public package
//! references (id/version/digest/selected component), which one is the main
//! experience, the allowed layout choices and a small whitelist of preferences.
//!
//! It never carries credentials, grants, permissions, device/server/account
//! identities, file paths or URLs. The schema rejects unknown fields
//! everywhere, and a pre-scan rejects forbidden field names at any depth so a
//! future exporter can never smuggle a private field through an older reader.
//!
//! The module is pure: parsing, validation, canonical JSON export and import
//! preview never install, grant, write or execute anything. Applying a
//! workspace (installing explicitly and selecting it) stays a host decision
//! and is outside this crate.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::model::{is_hex64, valid_id, Role};

/// The only supported workspace schema identifier.
pub const WORKSPACE_SCHEMA: &str = "localreel.workspace/v1";
/// Maximum accepted workspace document size in bytes.
pub const MAX_WORKSPACE_BYTES: usize = 256 * 1024;
/// Maximum number of package references in one workspace.
pub const MAX_WORKSPACE_EXPERIENCES: usize = 128;
/// Maximum number of layout tab entries in one workspace.
pub const MAX_WORKSPACE_TABS: usize = 64;
/// Maximum number of preference entries in one workspace.
pub const MAX_WORKSPACE_PREFERENCES: usize = 32;

/// Host platforms accepted in a workspace `host.platform`.
pub const WORKSPACE_PLATFORMS: &[&str] = &["windows", "linux", "macos", "android", "ios"];
/// Host architectures accepted in a workspace `host.arch`.
pub const WORKSPACE_ARCHES: &[&str] = &["x64", "arm64", "x86"];
/// Startup modes accepted in `layout.startup` (same set as experience documents).
pub const WORKSPACE_STARTUP_MODES: &[&str] = &["discover", "library", "continue", "last", "page"];
/// End policies accepted in `layout.end_policy` (same set as experience documents).
pub const WORKSPACE_END_POLICIES: &[&str] = &["nextEpisode", "nextWork", "loop", "pause"];
/// Preference keys a workspace may carry, and their value kinds.
pub const WORKSPACE_PREFERENCES: &[&str] = &[
    "autoNext",
    "compatible",
    "feedMuted",
    "keepAwake",
    "language",
    "theme",
    "watchMuted",
    "watchVolume",
];

/// Field names that are forbidden anywhere in a workspace document.
///
/// Matching is case-insensitive on the key spelling, so `deviceId`, `device_id`
/// and `DeviceID` are all refused. `host` is a valid root field only; `key` is
/// valid only as a layout tab key. Unknown-but-harmless names are still
/// rejected by the typed `deny_unknown_fields` schema; this list makes the
/// sensitive ones a distinct, stable error code.
pub const WORKSPACE_FORBIDDEN_KEYS: &[&str] = &[
    "access_token",
    "account",
    "account_id",
    "accountid",
    "authorization",
    "cookie",
    "cookies",
    "credential",
    "credentials",
    "cwd",
    "device",
    "device_id",
    "deviceid",
    "dir",
    "directory",
    "file",
    "filename",
    "files",
    "grant",
    "grants",
    "href",
    "path",
    "paths",
    "password",
    "passwords",
    "permission",
    "permissions",
    "private_key",
    "public_key",
    "refresh_token",
    "scope",
    "scopes",
    "scope_digest",
    "secret",
    "secrets",
    "server",
    "server_id",
    "serverid",
    "signature",
    "source",
    "sources",
    "token",
    "tokens",
    "uri",
    "url",
    "urls",
    "user_id",
    "userid",
    "username",
];

/// A workspace error with a stable machine-readable code.
///
/// Codes are part of the contract shared with host implementations:
/// `schema_unsupported`, `json_invalid`, `limit_exceeded`, `unknown_field`,
/// `forbidden_field`, `missing_field`, `invalid_field`, `invalid_id`,
/// `invalid_version`, `invalid_digest`, `invalid_host_api`,
/// `invalid_preference`, `duplicate_experience` and `multiple_main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceError {
    /// Stable code such as `forbidden_field` or `invalid_digest`.
    pub code: &'static str,
    /// Dotted path of the offending field, when the error is about a field.
    pub field: Option<String>,
    /// Human-readable detail (includes the field path when there is one).
    pub message: String,
}

impl WorkspaceError {
    /// Create an error with a code and a detail message.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            field: None,
            message: message.into(),
        }
    }

    fn at(code: &'static str, field: impl Into<String>, message: impl Into<String>) -> Self {
        let field = field.into();
        let message = format!("{field}: {}", message.into());
        Self {
            code,
            field: Some(field),
            message,
        }
    }

    /// One-line text form, `code: message`, used by host error messages.
    pub fn wire(&self) -> String {
        format!("{}: {}", self.code, self.message)
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WorkspaceError {}

/// Result alias for workspace parsing and validation.
pub type WorkspaceResult<T> = std::result::Result<T, WorkspaceError>;

/// A preference value: only booleans, integers and short text are allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferenceValue {
    /// Boolean preference (`autoNext`, `keepAwake`, ...).
    Bool(bool),
    /// Integer preference (`watchVolume`, 0..=100).
    Integer(i64),
    /// Short text preference (`language`, `theme`).
    Text(String),
}

impl Serialize for PreferenceValue {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Integer(value) => serializer.serialize_i64(*value),
            Self::Text(value) => serializer.serialize_str(value),
        }
    }
}

struct PreferenceVisitor;

impl<'de> Visitor<'de> for PreferenceVisitor {
    type Value = PreferenceValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a boolean, integer or string preference value")
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E> {
        Ok(PreferenceValue::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E> {
        Ok(PreferenceValue::Integer(value))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E>
    where
        E: de::Error,
    {
        i64::try_from(value)
            .map(PreferenceValue::Integer)
            .map_err(|_| E::custom("preference integer is out of range"))
    }

    fn visit_f64<E>(self, _value: f64) -> std::result::Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom("preference numbers must be integers"))
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
        Ok(PreferenceValue::Text(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
        Ok(PreferenceValue::Text(value))
    }
}

impl<'de> Deserialize<'de> for PreferenceValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(PreferenceVisitor)
    }
}

/// The host a workspace was exported from or is intended for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceHost {
    /// Host role (`android`, `desktop`, ...).
    pub role: Role,
    /// Host interface version, for example `1.0.0`.
    pub host_api: String,
    /// Optional host platform (`windows`, `linux`, `macos`, `android`, `ios`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Optional host architecture (`x64`, `arm64`, `x86`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

/// One public package reference in a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExperience {
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Whole-package SHA-256 (64 lowercase hexadecimal characters).
    pub digest: String,
    /// Selected component id, when the package has more than one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Whether this reference is the main experience. At most one may be true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main: bool,
}

/// One layout tab entry: a tab key and whether it is visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceTab {
    /// Tab key (`[a-z0-9][a-z0-9_-]{0,31}`).
    pub key: String,
    /// Whether the tab is visible; defaults to true.
    #[serde(default = "default_true")]
    pub visible: bool,
}

fn default_true() -> bool {
    true
}

/// Allowed layout choices carried by a workspace. Every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLayout {
    /// Startup mode (`discover`, `library`, `continue`, `last`, `page`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<String>,
    /// Last active tab key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tab: Option<String>,
    /// End policy (`nextEpisode`, `nextWork`, `loop`, `pause`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_policy: Option<String>,
    /// Optional tab visibility list (at most 64 unique keys).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<WorkspaceTab>,
}

fn deserialize_preferences<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, PreferenceValue>, D::Error>
where
    D: Deserializer<'de>,
{
    // `preferences: null` behaves like an omitted object so a host that has no
    // preferences can send either without a special case.
    Ok(Option::<BTreeMap<String, PreferenceValue>>::deserialize(deserializer)?.unwrap_or_default())
}

/// The complete workspace document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    /// Must equal [`WORKSPACE_SCHEMA`].
    pub schema: String,
    /// Host identity the workspace applies to.
    pub host: WorkspaceHost,
    /// Public package references. May be empty (a pure client workspace).
    pub experiences: Vec<WorkspaceExperience>,
    /// Optional layout choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<WorkspaceLayout>,
    /// Optional whitelisted preferences (`language`, `theme`, `autoNext`, ...).
    #[serde(
        default,
        deserialize_with = "deserialize_preferences",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub preferences: BTreeMap<String, PreferenceValue>,
}

impl Workspace {
    /// Validate and canonicalize a workspace built in memory.
    ///
    /// Canonical order: experiences ascending by `(id, version)`, layout tabs
    /// ascending by `key`, preferences ascending by key. Empty optional fields
    /// are serialized as absent.
    pub fn validate(mut self) -> WorkspaceResult<Self> {
        if self.schema != WORKSPACE_SCHEMA {
            return Err(WorkspaceError::at(
                "schema_unsupported",
                "schema",
                format!("expected {WORKSPACE_SCHEMA:?}, found {:?}", self.schema),
            ));
        }
        validate_host(&self.host)?;

        if self.experiences.len() > MAX_WORKSPACE_EXPERIENCES {
            return Err(WorkspaceError::at(
                "limit_exceeded",
                "experiences",
                format!(
                    "workspace lists {} experiences; the limit is {MAX_WORKSPACE_EXPERIENCES}",
                    self.experiences.len()
                ),
            ));
        }
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut mains = 0usize;
        for (index, experience) in self.experiences.iter().enumerate() {
            let prefix = format!("experiences[{index}]");
            let id_field = format!("{prefix}.id");
            valid_id("package", &experience.id).map_err(|_| {
                WorkspaceError::at("invalid_id", &id_field, "not a valid package id")
            })?;
            if localreel_experience::semver::Version::parse(&experience.version).is_none() {
                return Err(WorkspaceError::at(
                    "invalid_version",
                    format!("{prefix}.version"),
                    format!("{:?} is not a valid version", experience.version),
                ));
            }
            if !is_hex64(&experience.digest) {
                return Err(WorkspaceError::at(
                    "invalid_digest",
                    format!("{prefix}.digest"),
                    "digest must be 64 lowercase hexadecimal characters",
                ));
            }
            if let Some(component) = &experience.component {
                valid_id("component", component).map_err(|_| {
                    WorkspaceError::at(
                        "invalid_id",
                        format!("{prefix}.component"),
                        "not a valid component id",
                    )
                })?;
            }
            if !seen.insert((experience.id.clone(), experience.version.clone())) {
                return Err(WorkspaceError::at(
                    "duplicate_experience",
                    prefix,
                    format!(
                        "{} {} is listed more than once",
                        experience.id, experience.version
                    ),
                ));
            }
            if experience.main {
                mains += 1;
            }
        }
        if mains > 1 {
            return Err(WorkspaceError::at(
                "multiple_main",
                "experiences",
                "at most one experience may be marked main",
            ));
        }

        if let Some(layout) = self.layout.as_mut() {
            validate_layout(layout)?;
            layout.tabs.sort_by(|left, right| left.key.cmp(&right.key));
        }

        if self.preferences.len() > MAX_WORKSPACE_PREFERENCES {
            return Err(WorkspaceError::at(
                "limit_exceeded",
                "preferences",
                format!(
                    "workspace lists {} preferences; the limit is {MAX_WORKSPACE_PREFERENCES}",
                    self.preferences.len()
                ),
            ));
        }
        for (key, value) in &self.preferences {
            validate_preference(key, value)?;
        }

        self.experiences.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.version.cmp(&right.version))
        });
        Ok(self)
    }

    /// Build and validate a workspace from its parts (the export direction).
    pub fn from_parts(
        host: WorkspaceHost,
        experiences: Vec<WorkspaceExperience>,
        layout: Option<WorkspaceLayout>,
        preferences: BTreeMap<String, PreferenceValue>,
    ) -> WorkspaceResult<Self> {
        Self {
            schema: WORKSPACE_SCHEMA.to_string(),
            host,
            experiences,
            layout,
            preferences,
        }
        .validate()
    }

    /// Serialize the validated workspace as canonical compact JSON.
    ///
    /// The workspace is validated again, so a struct built by hand cannot emit
    /// a document that a strict reader would refuse.
    pub fn to_json(&self) -> WorkspaceResult<String> {
        let canonical = self.clone().validate()?;
        serde_json::to_string(&canonical)
            .map_err(|error| WorkspaceError::new("json_invalid", error.to_string()))
    }

    /// Serialize the validated workspace as canonical pretty JSON.
    pub fn to_json_pretty(&self) -> WorkspaceResult<String> {
        let canonical = self.clone().validate()?;
        serde_json::to_string_pretty(&canonical)
            .map_err(|error| WorkspaceError::new("json_invalid", error.to_string()))
    }

    /// Whether a package reference is marked as the main experience.
    pub fn main_experience(&self) -> Option<&WorkspaceExperience> {
        self.experiences.iter().find(|experience| experience.main)
    }
}

fn validate_host(host: &WorkspaceHost) -> WorkspaceResult<()> {
    if localreel_experience::semver::Version::parse(&host.host_api).is_none() {
        return Err(WorkspaceError::at(
            "invalid_host_api",
            "host.host_api",
            format!("{:?} is not a valid version", host.host_api),
        ));
    }
    if let Some(platform) = &host.platform {
        if !WORKSPACE_PLATFORMS.contains(&platform.as_str()) {
            return Err(WorkspaceError::at(
                "invalid_field",
                "host.platform",
                format!(
                    "{platform:?} is not one of {}",
                    WORKSPACE_PLATFORMS.join(", ")
                ),
            ));
        }
    }
    if let Some(arch) = &host.arch {
        if !WORKSPACE_ARCHES.contains(&arch.as_str()) {
            return Err(WorkspaceError::at(
                "invalid_field",
                "host.arch",
                format!("{arch:?} is not one of {}", WORKSPACE_ARCHES.join(", ")),
            ));
        }
    }
    Ok(())
}

/// A layout key: lowercase letters/digits, `-` and `_`, starting with a letter
/// or digit, at most 32 characters. It cannot look like a path or a URL.
fn valid_layout_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 32
        && key
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && key
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
}

/// A short preference text value: letters, digits, `-` and `_`, at most 32
/// characters. No `/`, `\`, `:`, `.` or whitespace can reach the document.
fn valid_preference_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

fn validate_layout(layout: &WorkspaceLayout) -> WorkspaceResult<()> {
    if let Some(startup) = &layout.startup {
        if !WORKSPACE_STARTUP_MODES.contains(&startup.as_str()) {
            return Err(WorkspaceError::at(
                "invalid_field",
                "layout.startup",
                format!(
                    "{startup:?} is not one of {}",
                    WORKSPACE_STARTUP_MODES.join(", ")
                ),
            ));
        }
    }
    if let Some(last_tab) = &layout.last_tab {
        if !valid_layout_key(last_tab) {
            return Err(WorkspaceError::at(
                "invalid_field",
                "layout.last_tab",
                format!("{last_tab:?} is not a valid tab key"),
            ));
        }
    }
    if let Some(end_policy) = &layout.end_policy {
        if !WORKSPACE_END_POLICIES.contains(&end_policy.as_str()) {
            return Err(WorkspaceError::at(
                "invalid_field",
                "layout.end_policy",
                format!(
                    "{end_policy:?} is not one of {}",
                    WORKSPACE_END_POLICIES.join(", ")
                ),
            ));
        }
    }
    if layout.tabs.len() > MAX_WORKSPACE_TABS {
        return Err(WorkspaceError::at(
            "limit_exceeded",
            "layout.tabs",
            format!(
                "workspace lists {} tabs; the limit is {MAX_WORKSPACE_TABS}",
                layout.tabs.len()
            ),
        ));
    }
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for (index, tab) in layout.tabs.iter().enumerate() {
        if !valid_layout_key(&tab.key) {
            return Err(WorkspaceError::at(
                "invalid_field",
                format!("layout.tabs[{index}].key"),
                format!("{:?} is not a valid tab key", tab.key),
            ));
        }
        if !keys.insert(tab.key.as_str()) {
            return Err(WorkspaceError::at(
                "invalid_field",
                format!("layout.tabs[{index}].key"),
                format!("duplicate tab key {:?}", tab.key),
            ));
        }
    }
    Ok(())
}

fn validate_preference(key: &str, value: &PreferenceValue) -> WorkspaceResult<()> {
    let field = format!("preferences.{key}");
    if !WORKSPACE_PREFERENCES.contains(&key) {
        return Err(WorkspaceError::at(
            "invalid_preference",
            &field,
            format!(
                "unknown preference; allowed keys are {}",
                WORKSPACE_PREFERENCES.join(", ")
            ),
        ));
    }
    match key {
        "language" | "theme" => match value {
            PreferenceValue::Text(text) if valid_preference_text(text) => Ok(()),
            PreferenceValue::Text(text) => Err(WorkspaceError::at(
                "invalid_preference",
                &field,
                format!("{text:?} must be 1..=32 letters, digits, '-' or '_'"),
            )),
            _ => Err(WorkspaceError::at(
                "invalid_preference",
                &field,
                "must be a short text value",
            )),
        },
        "autoNext" | "keepAwake" | "compatible" | "feedMuted" | "watchMuted" => match value {
            PreferenceValue::Bool(_) => Ok(()),
            _ => Err(WorkspaceError::at(
                "invalid_preference",
                &field,
                "must be a boolean",
            )),
        },
        "watchVolume" => match value {
            PreferenceValue::Integer(0..=100) => Ok(()),
            PreferenceValue::Integer(_) => Err(WorkspaceError::at(
                "invalid_preference",
                &field,
                "must be an integer between 0 and 100",
            )),
            _ => Err(WorkspaceError::at(
                "invalid_preference",
                &field,
                "must be an integer between 0 and 100",
            )),
        },
        _ => unreachable!("the whitelist above covers every allowed key"),
    }
}

fn is_forbidden_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    WORKSPACE_FORBIDDEN_KEYS
        .iter()
        .any(|forbidden| *forbidden == lower)
}

fn scan_forbidden(value: &Value, path: &str, depth: usize) -> WorkspaceResult<()> {
    if depth > 16 {
        return Err(WorkspaceError::at(
            "limit_exceeded",
            path,
            "workspace nesting is deeper than the limit",
        ));
    }
    match value {
        Value::Object(map) => {
            if map.len() > 4096 {
                return Err(WorkspaceError::at(
                    "limit_exceeded",
                    path,
                    "workspace object has too many entries",
                ));
            }
            for (key, child) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if is_forbidden_key(key) {
                    return Err(WorkspaceError::at(
                        "forbidden_field",
                        &child_path,
                        "credentials, grants, permissions, device/server/account identities, paths and URLs are not allowed in a workspace",
                    ));
                }
                scan_forbidden(child, &child_path, depth + 1)?;
            }
        }
        Value::Array(items) => {
            if items.len() > 4096 {
                return Err(WorkspaceError::at(
                    "limit_exceeded",
                    path,
                    "workspace array has too many entries",
                ));
            }
            for (index, child) in items.iter().enumerate() {
                scan_forbidden(child, &format!("{path}[{index}]"), depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn map_serde_error(error: serde_json::Error) -> WorkspaceError {
    let text = error.to_string();
    let code = if text.contains("unknown field") {
        "unknown_field"
    } else if text.contains("missing field") {
        "missing_field"
    } else if text.contains("duplicate field") {
        "unknown_field"
    } else {
        "invalid_field"
    };
    WorkspaceError::new(code, text)
}

/// Parse and strictly validate a `localreel.workspace/v1` document.
///
/// On success the returned workspace is canonical (see [`Workspace::validate`]).
/// Importing or validating a workspace never installs, grants or writes
/// anything; use [`workspace_import_preview`] to learn what a host would need.
pub fn validate_workspace(bytes: &[u8]) -> WorkspaceResult<Workspace> {
    if bytes.len() > MAX_WORKSPACE_BYTES {
        return Err(WorkspaceError::at(
            "limit_exceeded",
            "workspace",
            format!(
                "workspace is {} bytes; the limit is {MAX_WORKSPACE_BYTES}",
                bytes.len()
            ),
        ));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| WorkspaceError::new("json_invalid", error.to_string()))?;
    if !value.is_object() {
        return Err(WorkspaceError::new(
            "json_invalid",
            "a workspace document must be a JSON object",
        ));
    }
    scan_forbidden(&value, "", 0)?;
    let workspace: Workspace = serde_json::from_value(value).map_err(map_serde_error)?;
    workspace.validate()
}

/// One package a host can offer for workspace import.
///
/// `components` lists the component ids of that package that are compatible
/// with this host (for T11 Android: the declarative component the host would
/// select). A package entry with an empty list is treated as incompatible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceAvailable {
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Whole-package SHA-256 (64 hexadecimal characters).
    pub digest: String,
    /// Component ids compatible with this host.
    #[serde(default)]
    pub components: Vec<String>,
}

/// A workspace reference that cannot be offered as-is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRefView {
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Whole-package SHA-256 the workspace pinned.
    pub digest: String,
    /// Selected component id, when the workspace named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Whether the reference is the main experience.
    pub main: bool,
}

/// A workspace reference that resolved against an installed or offered package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceResolvedRef {
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Whole-package SHA-256 that matched.
    pub digest: String,
    /// Selected component id, when the workspace named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Whether the reference is the main experience.
    pub main: bool,
    /// Whether the package is already installed locally (otherwise the host
    /// must install it explicitly before applying the reference).
    pub installed: bool,
}

/// A workspace reference whose package exists but is not compatible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIncompatibleRef {
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Whole-package SHA-256 that matched.
    pub digest: String,
    /// Selected component id, when the workspace named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Whether the reference is the main experience.
    pub main: bool,
    /// Stable reason: `component_unavailable` or `no_compatible_component`.
    pub reason: String,
}

/// A workspace reference whose id/version exists with a different digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDigestMismatch {
    /// Package id.
    pub id: String,
    /// Package version.
    pub version: String,
    /// Selected component id, when the workspace named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Whether the reference is the main experience.
    pub main: bool,
    /// Digest the workspace pinned.
    pub expected_digest: String,
    /// Digest of the installed or offered package.
    pub actual_digest: String,
}

/// What importing a workspace would need, without installing or granting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceImportPreview {
    /// Schema of the workspace that was previewed.
    pub schema: String,
    /// Host identity of the workspace.
    pub host: WorkspaceHost,
    /// References matched by an installed or offered package with the same
    /// digest. `installed` says whether an explicit install is still needed.
    pub resolved: Vec<WorkspaceResolvedRef>,
    /// References no installed or offered package matches.
    pub missing: Vec<WorkspaceRefView>,
    /// References matched by id/version/digest but not compatible with this host.
    pub incompatible: Vec<WorkspaceIncompatibleRef>,
    /// References whose id/version exists with another digest.
    pub digest_mismatch: Vec<WorkspaceDigestMismatch>,
    /// True when a reference marked `main` did not resolve. A workspace that
    /// never marks a main experience reports false and must not change the
    /// current main experience.
    pub main_missing: bool,
}

fn matches_digest(candidate: &WorkspaceAvailable, digest: &str) -> bool {
    candidate.digest.eq_ignore_ascii_case(digest)
}

fn matching_digest<'a>(
    packages: &'a [WorkspaceAvailable],
    experience: &WorkspaceExperience,
) -> Option<&'a WorkspaceAvailable> {
    packages.iter().find(|candidate| {
        candidate.id == experience.id
            && candidate.version == experience.version
            && matches_digest(candidate, &experience.digest)
    })
}

fn same_version<'a>(
    packages: &'a [WorkspaceAvailable],
    experience: &WorkspaceExperience,
) -> Option<&'a WorkspaceAvailable> {
    packages
        .iter()
        .find(|candidate| candidate.id == experience.id && candidate.version == experience.version)
}

fn ref_view(experience: &WorkspaceExperience) -> WorkspaceRefView {
    WorkspaceRefView {
        id: experience.id.clone(),
        version: experience.version.clone(),
        digest: experience.digest.clone(),
        component: experience.component.clone(),
        main: experience.main,
    }
}

/// Preview what importing `workspace` would mean on this host.
///
/// Pure function: it reads the workspace and the host's snapshots of offered
/// (`catalog`) and locally `installed` packages and reports what resolves,
/// what is missing, what is incompatible and what has a different digest.
/// It never installs, grants, selects or writes anything, and it cannot emit
/// grants or credentials. Matching rules:
///
/// 1. a package with the same `(id, version)` and the pinned digest is
///    `resolved` (installed first, then offered) — `installed` says whether an
///    explicit install is still required;
/// 2. a package with the same `(id, version)` and another digest is
///    `digest_mismatch`;
/// 3. a compatible package whose declared component is not in the host's
///    `components` list is `incompatible` (`component_unavailable`); a package
///    with no compatible component at all is `incompatible`
///    (`no_compatible_component`);
/// 4. anything else is `missing`.
pub fn workspace_import_preview(
    workspace: &Workspace,
    catalog: &[WorkspaceAvailable],
    installed: &[WorkspaceAvailable],
) -> WorkspaceImportPreview {
    let mut resolved = Vec::new();
    let mut missing = Vec::new();
    let mut incompatible = Vec::new();
    let mut digest_mismatch = Vec::new();

    for experience in &workspace.experiences {
        let installed_match = matching_digest(installed, experience);
        let catalog_match = matching_digest(catalog, experience);
        let (candidate, is_installed) = match (installed_match, catalog_match) {
            (Some(candidate), _) => (Some(candidate), true),
            (None, Some(candidate)) => (Some(candidate), false),
            (None, None) => (None, false),
        };
        let Some(candidate) = candidate else {
            if let Some(other) =
                same_version(installed, experience).or_else(|| same_version(catalog, experience))
            {
                digest_mismatch.push(WorkspaceDigestMismatch {
                    id: experience.id.clone(),
                    version: experience.version.clone(),
                    component: experience.component.clone(),
                    main: experience.main,
                    expected_digest: experience.digest.clone(),
                    actual_digest: other.digest.clone(),
                });
            } else {
                missing.push(ref_view(experience));
            }
            continue;
        };
        match &experience.component {
            Some(component) => {
                if !candidate.components.iter().any(|known| known == component) {
                    incompatible.push(WorkspaceIncompatibleRef {
                        id: experience.id.clone(),
                        version: experience.version.clone(),
                        digest: experience.digest.clone(),
                        component: experience.component.clone(),
                        main: experience.main,
                        reason: "component_unavailable".to_string(),
                    });
                    continue;
                }
            }
            None => {
                if candidate.components.is_empty() {
                    incompatible.push(WorkspaceIncompatibleRef {
                        id: experience.id.clone(),
                        version: experience.version.clone(),
                        digest: experience.digest.clone(),
                        component: None,
                        main: experience.main,
                        reason: "no_compatible_component".to_string(),
                    });
                    continue;
                }
            }
        }
        resolved.push(WorkspaceResolvedRef {
            id: experience.id.clone(),
            version: experience.version.clone(),
            digest: experience.digest.clone(),
            component: experience.component.clone(),
            main: experience.main,
            installed: is_installed,
        });
    }

    let main_missing = workspace
        .experiences
        .iter()
        .any(|experience| experience.main)
        && !resolved.iter().any(|entry| entry.main);
    WorkspaceImportPreview {
        schema: workspace.schema.clone(),
        host: workspace.host.clone(),
        resolved,
        missing,
        incompatible,
        digest_mismatch,
        main_missing,
    }
}
