//! Deep, read-only validation and materialization of host-brokered capability
//! scopes.
//!
//! This is a faithful port of the scope schemas and limits in
//! `localreel-plugin::capability` (the host's authoritative validator), kept
//! here so `localreel-package` can validate unified permissions and legacy
//! `.lrplug` capability requests without depending on `localreel-plugin`.
//!
//! The rules and defaults match the sidecar validator exactly:
//!
//! | capability | scope fields (all `#[serde(default)]`) | limits |
//! |---|---|---|
//! | `fs.read` | `roots: [String]`, `read_only: bool` (default `true`) | `read_only` must be `true`; `roots` ≤ 32; each root 1..=1024 chars |
//! | `net.fetch` | `hosts: [String]`, `methods: [String]` (default `["GET"]`), `max_bytes: u64` (16 MiB), `timeout_secs: u64` (30), `redirects: u8` (0), `rate_per_min: u32` (60) | `hosts` 1..=32 (bare host or `*.domain`); `methods` non-empty, only `GET`/`HEAD`; `max_bytes` 1..=64 MiB; `timeout_secs` 1..=120; `redirects` ≤ 3; `rate_per_min` 1..=600 |
//! | `secret.use` | `handles: [String]`, `hosts: [String]`, `inject: String` (`"header"`), `name: String` (`"Authorization"`), `prefix: String` (`"Bearer "`) | `handles` 1..=16, each 1..=64 chars of `[A-Za-z0-9_-]`; `hosts` 1..=32; `inject` `header`/`query`; `name` 1..=64 chars of `[A-Za-z0-9_-]`; `prefix` ≤ 64 bytes, no CR/LF/NUL |
//! | `schedule.request` | `min_interval_secs: u64` (3600), `max_interval_secs: u64` (86400) | 60 ≤ min ≤ max ≤ 30 days |
//! | `catalog.write` | `mode: "draft"|"publish"` (`draft`), `max_items_per_run: u64` (2000) | `max_items_per_run` 1..=100000 |
//! | `blob.read` / `blob.write` | `quota_bytes: u64` (100 MiB) | 1 MiB..=10 GiB |
//!
//! Scope objects reject unknown fields (`deny_unknown_fields`), wrong types and
//! out-of-range values. A missing or `null` scope is rejected for registered
//! capabilities, matching the old `validate_request` (which deserialized a
//! typed struct from `null` and failed). Baseline permissions (`network`,
//! `storage:read`) and consent permissions (`history.record`, ...) do not have
//! a scope schema and are handled by the permission catalog instead.
//!
//! T15/15e adds **defaults materialization** and the old ledger digest. The old
//! `validate_request` deserialized the raw scope into a typed struct (serde
//! `default`), validated it, serialized the typed struct back to JSON and
//! hashed the compact canonical JSON. [`materialize_capability_scope`] and
//! [`capability_scope_digest`] reproduce that exactly, so a permission identity
//! computed here for a scope (whether a new unified permission, an adapted old
//! `.lrplug` capability, or a grant request) has the same SHA-256 as the one
//! the old `GrantStore` persisted.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PackageError, Result};
use crate::model::Permission;

/// The sidecar capability names that carry a typed scope.
pub const SCOPED_CAPABILITIES: &[&str] = &[
    "fs.read",
    "net.fetch",
    "secret.use",
    "schedule.request",
    "catalog.write",
    "blob.read",
    "blob.write",
];

/// Whether `name` is a registered broker capability with a scope schema.
pub fn is_scoped_capability(name: &str) -> bool {
    SCOPED_CAPABILITIES.contains(&name)
}

/// Validate one registered capability scope.
///
/// `context` names the declaration (for example
/// `component "server" permission "net.fetch"` or
/// `legacy plugin capability "net.fetch"`) and is included in error messages.
///
/// Error codes: `unknown_field` when the scope object has an unknown field
/// (serde `deny_unknown_fields`), `invalid_scope` for every other schema or
/// value failure (including a missing/`null` scope and an unregistered name).
pub fn validate_capability_scope(name: &str, scope: Option<&Value>, context: &str) -> Result<()> {
    materialize_capability_scope_in(name, scope, context).map(|_| ())
}

/// Validate one registered capability scope and return it with all defaults
/// materialized.
///
/// `context` names the declaration and is included in error messages, exactly
/// like [`validate_capability_scope`]. The returned value is the same canonical
/// scope object the old `localreel_plugin::capability::validate_request`
/// produced: known fields only, omitted fields filled with their old defaults,
/// fixed JSON types and limits.
pub fn materialize_capability_scope_in(
    name: &str,
    scope: Option<&Value>,
    context: &str,
) -> Result<Value> {
    let Some(scope) = scope else {
        return Err(scope_error(format!(
            "{context}: capability {name:?} requires a scope object; a missing or null scope is rejected"
        )));
    };
    if scope.is_null() {
        return Err(scope_error(format!(
            "{context}: capability {name:?} requires a scope object; a null scope is rejected"
        )));
    }
    match name {
        "fs.read" => {
            let scope: FsReadScope = parse_scope(scope, name, context)?;
            if !scope.read_only {
                return Err(scope_error(format!(
                    "{context}: fs.read.scope.read_only must be true; writing is a separate capability"
                )));
            }
            if scope.roots.len() > 32 {
                return Err(scope_error(format!(
                    "{context}: fs.read.scope.roots may list at most 32 roots"
                )));
            }
            for root in &scope.roots {
                require_text(root, "fs.read.scope.roots[]", 1024, context)?;
            }
            to_scope_value(&scope, name, context)
        }
        "net.fetch" => {
            let scope: NetFetchScope = parse_scope(scope, name, context)?;
            if scope.hosts.is_empty() || scope.hosts.len() > 32 {
                return Err(scope_error(format!(
                    "{context}: net.fetch.scope.hosts must contain 1..=32 hosts"
                )));
            }
            for host in &scope.hosts {
                validate_host(host, context)?;
            }
            if scope.methods.is_empty() {
                return Err(scope_error(format!(
                    "{context}: net.fetch.scope.methods must not be empty"
                )));
            }
            for method in &scope.methods {
                if !matches!(method.as_str(), "GET" | "HEAD") {
                    return Err(scope_error(format!(
                        "{context}: net.fetch.scope.methods contains unsupported method {method:?}; the broker currently supports GET and HEAD"
                    )));
                }
            }
            if !(1..=64 * 1024 * 1024).contains(&scope.max_bytes) {
                return Err(scope_error(format!(
                    "{context}: net.fetch.scope.max_bytes must be 1..=64 MiB"
                )));
            }
            if !(1..=120).contains(&scope.timeout_secs) {
                return Err(scope_error(format!(
                    "{context}: net.fetch.scope.timeout_secs must be 1..=120"
                )));
            }
            if scope.redirects > 3 {
                return Err(scope_error(format!(
                    "{context}: net.fetch.scope.redirects must be 0..=3"
                )));
            }
            if !(1..=600).contains(&scope.rate_per_min) {
                return Err(scope_error(format!(
                    "{context}: net.fetch.scope.rate_per_min must be 1..=600"
                )));
            }
            to_scope_value(&scope, name, context)
        }
        "secret.use" => {
            let scope: SecretUseScope = parse_scope(scope, name, context)?;
            if scope.handles.is_empty() || scope.handles.len() > 16 {
                return Err(scope_error(format!(
                    "{context}: secret.use.scope.handles must contain 1..=16 handles"
                )));
            }
            for handle in &scope.handles {
                require_text(handle, "secret.use.scope.handles[]", 64, context)?;
                if !handle
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
                {
                    return Err(scope_error(format!(
                        "{context}: secret.use handle {handle:?} must be alphanumeric, '-' or '_'"
                    )));
                }
            }
            if scope.hosts.is_empty() || scope.hosts.len() > 32 {
                return Err(scope_error(format!(
                    "{context}: secret.use.scope.hosts must contain 1..=32 hosts"
                )));
            }
            for host in &scope.hosts {
                validate_host(host, context)?;
            }
            if !matches!(scope.inject.as_str(), "header" | "query") {
                return Err(scope_error(format!(
                    "{context}: secret.use.scope.inject must be 'header' or 'query'"
                )));
            }
            require_text(&scope.name, "secret.use.scope.name", 64, context)?;
            if !scope
                .name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            {
                return Err(scope_error(format!(
                    "{context}: secret.use.scope.name must be alphanumeric, '-' or '_'"
                )));
            }
            if scope.prefix.len() > 64 || scope.prefix.contains(['\r', '\n', '\0']) {
                return Err(scope_error(format!(
                    "{context}: secret.use.scope.prefix must be at most 64 bytes and contain no controls"
                )));
            }
            to_scope_value(&scope, name, context)
        }
        "schedule.request" => {
            let scope: ScheduleScope = parse_scope(scope, name, context)?;
            if scope.min_interval_secs < 60
                || scope.max_interval_secs < scope.min_interval_secs
                || scope.max_interval_secs > 30 * 24 * 60 * 60
            {
                return Err(scope_error(format!(
                    "{context}: schedule.request.scope intervals must satisfy 60 <= min <= max <= 30d"
                )));
            }
            to_scope_value(&scope, name, context)
        }
        "catalog.write" => {
            let scope: CatalogWriteScope = parse_scope(scope, name, context)?;
            if !(1..=100_000).contains(&scope.max_items_per_run) {
                return Err(scope_error(format!(
                    "{context}: catalog.write.scope.max_items_per_run must be 1..=100000"
                )));
            }
            to_scope_value(&scope, name, context)
        }
        "blob.read" | "blob.write" => {
            let scope: BlobScope = parse_scope(scope, name, context)?;
            if !(1024 * 1024..=10 * 1024 * 1024 * 1024).contains(&scope.quota_bytes) {
                return Err(scope_error(format!(
                    "{context}: blob scope.quota_bytes must be 1 MiB..=10 GiB"
                )));
            }
            to_scope_value(&scope, name, context)
        }
        other => Err(scope_error(format!(
            "{context}: capability {other:?} has no registered scope schema"
        ))),
    }
}

/// Validate a capability scope and materialize its defaults, using a generic
/// declaration context.
///
/// Mirrors the old `validate_request` / `ValidatedCapability.scope`: omitted
/// fields are filled with their defaults and unknown fields are rejected.
pub fn materialize_capability_scope(name: &str, scope: Option<&Value>) -> Result<Value> {
    let context = format!("capability {name:?}");
    materialize_capability_scope_in(name, scope, &context)
}

/// SHA-256 of the compact canonical JSON of an already-materialized scope
/// value (lowercase hex).
///
/// This is the old `localreel_plugin::capability::scope_digest` algorithm:
/// `serde_json::to_vec(&Value)` (object keys sorted by `serde_json::Map`'s
/// default `BTreeMap`) followed by SHA-256.
pub fn canonical_scope_digest(materialized_scope: &Value) -> String {
    let bytes = serde_json::to_vec(materialized_scope).unwrap_or_default();
    crate::digest_bytes(&bytes)
}

/// Legacy ledger digest of a capability request (`scope` may omit defaults).
///
/// Validates and materializes `scope` for `name`, then returns the digest the
/// old `validate_request` produced. `context` is included in error messages.
pub fn capability_scope_digest_in(
    name: &str,
    scope: Option<&Value>,
    context: &str,
) -> Result<String> {
    let materialized = materialize_capability_scope_in(name, scope, context)?;
    Ok(canonical_scope_digest(&materialized))
}

/// Legacy ledger digest of a capability request (`scope` may omit defaults),
/// using a generic declaration context.
pub fn capability_scope_digest(name: &str, scope: Option<&Value>) -> Result<String> {
    let context = format!("capability {name:?}");
    capability_scope_digest_in(name, scope, &context)
}

/// Permission identity digest for preview/grant matching.
///
/// Controlled tool capabilities are validated and materialized before hashing,
/// so their digest equals the old ledger digest for the same scope (the old
/// `GrantStore` persisted `validate_request(...).scope_digest`). Baseline and
/// consent permissions carry no scope and keep the empty digest; a manually
/// constructed permission that carries a scope for a non-controlled name keeps
/// the previous raw-scope digest behavior.
pub fn permission_scope_digest_in(permission: &Permission, context: &str) -> Result<String> {
    if is_scoped_capability(&permission.name) {
        capability_scope_digest_in(&permission.name, permission.scope.as_ref(), context)
    } else {
        Ok(match &permission.scope {
            None => String::new(),
            Some(scope) => canonical_scope_digest(scope),
        })
    }
}

/// Permission identity digest for preview/grant matching, using a generic
/// declaration context.
pub fn permission_scope_digest(permission: &Permission) -> Result<String> {
    let context = format!("permission {:?}", permission.name);
    permission_scope_digest_in(permission, &context)
}

fn scope_error(message: impl Into<String>) -> PackageError {
    PackageError::new("invalid_scope", message)
}

fn parse_scope<T: DeserializeOwned>(scope: &Value, name: &str, context: &str) -> Result<T> {
    serde_json::from_value(scope.clone()).map_err(|error| {
        let message = error.to_string();
        let code = if message.contains("unknown field") {
            "unknown_field"
        } else {
            "invalid_scope"
        };
        PackageError::new(
            code,
            format!("{context}: invalid capability scope for {name:?}: {message}"),
        )
    })
}

fn to_scope_value<T: Serialize>(scope: &T, name: &str, context: &str) -> Result<Value> {
    serde_json::to_value(scope).map_err(|error| {
        PackageError::new(
            "invalid_scope",
            format!("{context}: invalid capability scope for {name:?}: {error}"),
        )
    })
}

fn require_text(value: &str, field: &str, max: usize, context: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > max {
        return Err(scope_error(format!(
            "{context}: {field} must be 1..={max} characters"
        )));
    }
    Ok(())
}

/// Bare hostname or `*.domain`: no scheme/port/path/userinfo/space, not `*`,
/// not starting with `.`. Matches the sidecar validator (which also does not
/// reject a trailing dot).
fn validate_host(host: &str, context: &str) -> Result<()> {
    require_text(host, "host", 255, context)?;
    if host.contains(['/', ':', '@', ' '])
        || host.starts_with('.')
        || host == "*"
        || !host
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '*'))
    {
        return Err(scope_error(format!(
            "{context}: host {host:?} must be a bare hostname or *.domain (no scheme, port or path)"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct FsReadScope {
    roots: Vec<String>,
    read_only: bool,
}

impl Default for FsReadScope {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            read_only: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct NetFetchScope {
    hosts: Vec<String>,
    methods: Vec<String>,
    max_bytes: u64,
    timeout_secs: u64,
    redirects: u8,
    rate_per_min: u32,
}

impl Default for NetFetchScope {
    fn default() -> Self {
        Self {
            hosts: Vec::new(),
            methods: vec!["GET".to_string()],
            max_bytes: 16 * 1024 * 1024,
            timeout_secs: 30,
            redirects: 0,
            rate_per_min: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct SecretUseScope {
    handles: Vec<String>,
    hosts: Vec<String>,
    inject: String,
    name: String,
    prefix: String,
}

impl Default for SecretUseScope {
    fn default() -> Self {
        Self {
            handles: Vec::new(),
            hosts: Vec::new(),
            inject: "header".to_string(),
            name: "Authorization".to_string(),
            prefix: "Bearer ".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct ScheduleScope {
    min_interval_secs: u64,
    max_interval_secs: u64,
}

impl Default for ScheduleScope {
    fn default() -> Self {
        Self {
            min_interval_secs: 3600,
            max_interval_secs: 24 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CatalogWriteMode {
    #[default]
    Draft,
    Publish,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct CatalogWriteScope {
    mode: CatalogWriteMode,
    max_items_per_run: u64,
}

impl Default for CatalogWriteScope {
    fn default() -> Self {
        Self {
            mode: CatalogWriteMode::Draft,
            max_items_per_run: 2000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct BlobScope {
    quota_bytes: u64,
}

impl Default for BlobScope {
    fn default() -> Self {
        Self {
            quota_bytes: 100 * 1024 * 1024,
        }
    }
}
