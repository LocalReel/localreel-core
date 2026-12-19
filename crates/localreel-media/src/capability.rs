//! Storage providers as `storage.provider@1.0.0` catalog entries.
//!
//! This module is the media-layer registration entry for the LocalReel service
//! capability catalog (T07/07a). It maps the existing [`Storage`] contract onto
//! the catalog's provider abstraction side by side with the legacy
//! [`crate::StorageRegistry`]: nothing here changes `StorageRegistry`,
//! `LocalStorage`, `Source` or [`Storage::open_range`]'s old callers.
//!
//! # Protocol `storage.provider@1.0.0`
//!
//! A provider registered through this module offers the capability
//! [`STORAGE_CAPABILITY`] at version [`STORAGE_CAPABILITY_VERSION`] and
//! implements four JSON operations. Payloads and replies are strongly typed;
//! unknown fields are rejected with provider error `invalid_request`.
//!
//! | Operation | Payload | Reply |
//! |---|---|---|
//! | [`STORAGE_OPERATION_STAT`] | `{"uri": "<MediaUri>"}` | [`FileStatJson`]: `{"size": u64, "modified": i64\|null, "is_dir": bool}` |
//! | [`STORAGE_OPERATION_LIST`] | `{"uri": "<MediaUri>"}` | [`ListReply`]: `{"entries": [<StorageEntryJson>...]}` |
//! | [`STORAGE_OPERATION_OPEN_RANGE`] | `{"uri": "<MediaUri>", "start": u64, "len": u64}` | [`OpenRangeReply`]: `{"bytes": [u8...]}` |
//! | [`STORAGE_OPERATION_WALK`] | `{"uri": "<MediaUri>"}` | [`WalkReply`]: `{"entries": [...], "errors": ["..."]}` |
//!
//! [`StorageEntryJson`] is the JSON mirror of the kernel's `StorageEntry`
//! (`uri`, `name`, `is_dir`, `size`, `modified`), and [`FileStatJson`] mirrors
//! `FileStat`. The kernel types only derive `Serialize`; they are left
//! untouched and converted at this boundary.
//!
//! Limits:
//!
//! * `open_range` accepts `len <= [`MAX_OPEN_RANGE_BYTES`]` (8 MiB). A larger
//!   `len` fails before the underlying [`Storage`] is called. The reply
//!   contains the bytes actually readable (EOF may be short), never more than
//!   `len`; `start` at or past EOF yields an empty `bytes` array.
//! * `walk` accepts at most [`MAX_WALK_ITEMS`] items (entries plus per-item
//!   errors). Exceeding the limit fails with provider error `too_large`;
//!   per-item errors are never swallowed and are reported in `errors`, in
//!   order, without aborting the walk. `list` is not separately capped.
//!
//! # Error mapping
//!
//! [`storage_binding`] converts a [`KernelError`] from the underlying
//! [`Storage`] into a [`ProviderError`]:
//!
//! | `KernelError` | Provider error code |
//! |---|---|
//! | `NotFound` | `not_found` |
//! | `InvalidInput` | `invalid_input` |
//! | `PermissionDenied` | `permission_denied` |
//! | `StorageUnavailable` | `storage_unavailable` |
//! | `Conflict` | `conflict` |
//! | `Storage`, `Io`, and every other kernel error | `storage_error` |
//!
//! Malformed payloads, unknown fields, unparsable URIs, an over-limit
//! `open_range` length or an unexpected capability are `invalid_request`; an
//! unknown operation is `unsupported_operation`; an over-limit `walk` is
//! `too_large`. The binding itself never panics: every failure is returned as
//! a [`ProviderError`]. A panic inside an underlying [`Storage`] is caught by
//! the catalog and surfaced as `CatalogError::ProviderPanicked`.
//!
//! [`CatalogStorage`] maps catalog results back to [`KernelError`] for legacy
//! `Storage` consumers:
//!
//! | Catalog outcome | `KernelError` |
//! |---|---|
//! | `CatalogError::Unauthorized` | `PermissionDenied` |
//! | `ProviderDisabled`, `ProviderFailed`, `ProviderNotBound`, `DependencyUnsatisfied`, `ProviderRemoved`, `StaleHandle`, `NoCallableProvider`, `AmbiguousSelection`, `NoProvider`, `ProviderNotRegistered`, `CapabilityNotFound`, `CapabilityNotOffered`, `VersionMismatch`, `SelectionRejected`, `ExternalCapabilityNotCallable` | `StorageUnavailable` |
//! | `ProviderError { error }` | by code: `not_found` → `NotFound`; `invalid_request` / `invalid_input` / `unsupported_operation` → `InvalidInput`; `permission_denied` → `PermissionDenied`; `storage_unavailable` → `StorageUnavailable`; `conflict` → `Conflict`; `too_large` / `storage_error` / unknown → `Storage` |
//! | `ProviderPanicked`, `AuthorizerPanicked`, malformed selection/declaration, and any other catalog error | `Storage` |
//! | malformed provider reply | `Storage` |
//!
//! # Selection, authorization, generations
//!
//! [`CatalogStorage`] is a thin [`Storage`] adapter over
//! `CapabilityCatalog::call`: every `stat`/`list`/`open_range`/`walk` goes
//! through the catalog's selection, per-call authorization, generation checks,
//! dependency checks and fault isolation. A pinned [`Selection::for_provider`]
//! never falls back; [`Selection::preferred`] is a strict order; an empty
//! selection is ambiguous while two providers are eligible (it never picks
//! one silently). Callers are granted with [`localreel_capabilities::Grant`]
//! on `storage.provider`; revoking a grant fails the next call.
//!
//! The legacy path is untouched: a host that keeps using `StorageRegistry`
//! never reaches this module, and this module never writes to that registry.
//! A host that registers the same `Storage` here must route requests through
//! only one of the two paths (no double dispatch); T07/07b does not wire either
//! path into the server.
//!
//! `walk` is a JSON round trip, so [`CatalogStorage::walk`] materializes the
//! walked entries (bounded by [`MAX_WALK_ITEMS`]) before yielding them.
//! Iteration order is fixed: all `entries` first (in provider order), then each
//! `errors` item as `Err(KernelError::Storage(message))`.

use std::io::{Cursor, Read};
use std::sync::Arc;

use localreel_capabilities::{
    CallOutcome, CallRequest, CapabilityCatalog, CatalogError, PackageIdentity, ProviderBinding,
    ProviderDeclaration, ProviderError, ProviderHandle, ProviderRequest, ProviderSource, Selection,
};
use localreel_kernel::error::{KernelError, Result as KernelResult};
use localreel_kernel::storage::{FileStat, MediaUri, Storage, StorageEntry};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Capability name offered by every storage provider (`storage.provider`).
pub const STORAGE_CAPABILITY: &str = "storage.provider";

/// Version of the `storage.provider` capability protocol implemented here.
pub const STORAGE_CAPABILITY_VERSION: &str = "1.0.0";

/// Operation name for [`Storage::stat`].
pub const STORAGE_OPERATION_STAT: &str = "stat";
/// Operation name for [`Storage::list`].
pub const STORAGE_OPERATION_LIST: &str = "list";
/// Operation name for [`Storage::open_range`].
pub const STORAGE_OPERATION_OPEN_RANGE: &str = "open_range";
/// Operation name for [`Storage::walk`].
pub const STORAGE_OPERATION_WALK: &str = "walk";

/// Largest `len` an `open_range` request may ask for (8 MiB).
pub const MAX_OPEN_RANGE_BYTES: u64 = 8 * 1024 * 1024;

/// Largest number of items (entries plus per-item errors) a single `walk`
/// reply may contain.
pub const MAX_WALK_ITEMS: usize = 100_000;

/// Default T15 roles for a storage provider that does not declare its own.
/// Old sidecar manifests carry no role metadata and the built-in local storage
/// serves both native LocalReel hosts.
pub const DEFAULT_STORAGE_ROLES: &[&str] = &["server", "desktop"];

/// Provider error code for a missing object.
pub const ERROR_CODE_NOT_FOUND: &str = "not_found";
/// Provider error code for a kernel `InvalidInput` failure.
pub const ERROR_CODE_INVALID_INPUT: &str = "invalid_input";
/// Provider error code for a malformed request payload, URI or over-limit
/// `open_range` length.
pub const ERROR_CODE_INVALID_REQUEST: &str = "invalid_request";
/// Provider error code for an unknown operation.
pub const ERROR_CODE_UNSUPPORTED_OPERATION: &str = "unsupported_operation";
/// Provider error code for a kernel `PermissionDenied` failure.
pub const ERROR_CODE_PERMISSION_DENIED: &str = "permission_denied";
/// Provider error code for a kernel `StorageUnavailable` failure.
pub const ERROR_CODE_STORAGE_UNAVAILABLE: &str = "storage_unavailable";
/// Provider error code for a kernel `Conflict` failure.
pub const ERROR_CODE_CONFLICT: &str = "conflict";
/// Provider error code for a kernel `Storage`, `Io` or other backend failure.
pub const ERROR_CODE_STORAGE_ERROR: &str = "storage_error";
/// Provider error code for a result that exceeds a protocol limit.
pub const ERROR_CODE_TOO_LARGE: &str = "too_large";

/// Strongly typed `stat` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatRequest {
    /// Serialized [`MediaUri`] (`file:///...`, `https://...`, `s3://...`).
    pub uri: String,
}

/// Strongly typed `list` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Serialized [`MediaUri`].
    pub uri: String,
}

/// Strongly typed `open_range` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRangeRequest {
    /// Serialized [`MediaUri`].
    pub uri: String,
    /// Byte offset to start reading from.
    pub start: u64,
    /// Maximum number of bytes to read (`<= MAX_OPEN_RANGE_BYTES`).
    pub len: u64,
}

/// Strongly typed `walk` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkRequest {
    /// Serialized [`MediaUri`] of the root to walk.
    pub uri: String,
}

/// JSON mirror of the kernel's `FileStat` and the `stat` reply payload.
///
/// `modified` is always serialized (as `null` when unknown) and accepted as
/// missing on deserialization for compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileStatJson {
    /// Object size in bytes.
    pub size: u64,
    /// Modification time in seconds since the Unix epoch, when known.
    pub modified: Option<i64>,
    /// Whether the object is a directory.
    pub is_dir: bool,
}

impl From<FileStat> for FileStatJson {
    fn from(stat: FileStat) -> Self {
        Self {
            size: stat.size,
            modified: stat.modified,
            is_dir: stat.is_dir,
        }
    }
}

impl From<FileStatJson> for FileStat {
    fn from(stat: FileStatJson) -> Self {
        Self {
            size: stat.size,
            modified: stat.modified,
            is_dir: stat.is_dir,
        }
    }
}

/// JSON mirror of the kernel's `StorageEntry` and the entry shape used in
/// `list`/`walk` replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageEntryJson {
    /// Serialized [`MediaUri`] of the entry.
    pub uri: String,
    /// File or directory name.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Object size in bytes.
    pub size: u64,
    /// Modification time in seconds since the Unix epoch, when known.
    pub modified: Option<i64>,
}

impl From<StorageEntry> for StorageEntryJson {
    fn from(entry: StorageEntry) -> Self {
        Self {
            uri: entry.uri,
            name: entry.name,
            is_dir: entry.is_dir,
            size: entry.size,
            modified: entry.modified,
        }
    }
}

impl From<StorageEntryJson> for StorageEntry {
    fn from(entry: StorageEntryJson) -> Self {
        Self {
            uri: entry.uri,
            name: entry.name,
            is_dir: entry.is_dir,
            size: entry.size,
            modified: entry.modified,
        }
    }
}

/// `list` reply payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListReply {
    /// Entries returned by the provider.
    pub entries: Vec<StorageEntryJson>,
}

/// `open_range` reply payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRangeReply {
    /// Bytes actually read (at most the requested `len`).
    pub bytes: Vec<u8>,
}

/// `walk` reply payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkReply {
    /// Entries yielded by the walk, in provider order.
    pub entries: Vec<StorageEntryJson>,
    /// Per-item failures, in provider order; never aborts the walk.
    pub errors: Vec<String>,
}

/// Description of a storage provider to register in the capability catalog.
///
/// Use [`StorageProviderSpec::declaration`] to obtain the
/// [`ProviderDeclaration`]. The declaration always offers
/// `storage.provider@1.0.0` and requires nothing; the host chooses the
/// [`ProviderSource`] (`Builtin`, `InProcess`, or `Sidecar`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageProviderSpec {
    /// Stable provider id (for example `storage.local` or a sidecar plugin id).
    pub provider_id: String,
    /// Provider version (semver subset; informational, used for diagnostics).
    pub version: String,
    /// Optional T15 package/component identity.
    pub package: Option<PackageIdentity>,
    /// Where the provider runs.
    pub source: ProviderSource,
    /// T15 host roles the provider supports (defaults to
    /// [`DEFAULT_STORAGE_ROLES`]).
    pub roles: Vec<String>,
    /// Allowed platforms; empty means any.
    pub platforms: Vec<String>,
    /// Allowed architectures; empty means any.
    pub arch: Vec<String>,
}

impl StorageProviderSpec {
    /// Start a spec with the default source (`Builtin`), default roles and no
    /// platform/architecture restrictions.
    pub fn new(provider_id: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            version: version.into(),
            package: None,
            source: ProviderSource::Builtin,
            roles: DEFAULT_STORAGE_ROLES
                .iter()
                .map(|role| (*role).to_string())
                .collect(),
            platforms: Vec::new(),
            arch: Vec::new(),
        }
    }

    /// Set the optional T15 package/component identity.
    pub fn with_package(
        mut self,
        package: impl Into<String>,
        component: Option<impl Into<String>>,
    ) -> Self {
        self.package = Some(PackageIdentity::new(package, component));
        self
    }

    /// Set the runtime source reported in discovery and diagnostics.
    pub fn with_source(mut self, source: ProviderSource) -> Self {
        self.source = source;
        self
    }

    /// Replace the supported T15 roles.
    pub fn with_roles(mut self, roles: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.roles = roles.into_iter().map(Into::into).collect();
        self
    }

    /// Restrict the provider to the given platforms (empty means any).
    pub fn with_platforms(
        mut self,
        platforms: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.platforms = platforms.into_iter().map(Into::into).collect();
        self
    }

    /// Restrict the provider to the given architectures (empty means any).
    pub fn with_arch(mut self, arch: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.arch = arch.into_iter().map(Into::into).collect();
        self
    }

    /// Build the catalog declaration: offers `storage.provider@1.0.0`, no
    /// required dependencies, and keeps the optional package identity.
    pub fn declaration(&self) -> ProviderDeclaration {
        let mut declaration = ProviderDeclaration::new(&self.provider_id, &self.version)
            .with_source(self.source.clone())
            .with_roles(self.roles.iter().cloned())
            .provide(STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION);
        if let Some(package) = &self.package {
            declaration =
                declaration.with_package(package.package.clone(), package.component.clone());
        }
        if !self.platforms.is_empty() {
            declaration = declaration.with_platforms(self.platforms.iter().cloned());
        }
        if !self.arch.is_empty() {
            declaration = declaration.with_arch(self.arch.iter().cloned());
        }
        declaration
    }
}

/// Convenience constructor for a storage provider declaration with default
/// roles and no restrictions.
pub fn storage_provider_declaration(
    provider_id: impl Into<String>,
    version: impl Into<String>,
    source: ProviderSource,
) -> ProviderDeclaration {
    StorageProviderSpec::new(provider_id, version)
        .with_source(source)
        .declaration()
}

/// Wrap a [`Storage`] as a catalog [`ProviderBinding`] for
/// `storage.provider@1.0.0`.
///
/// The binding implements `stat`, `list`, `open_range` and `walk` with the
/// payload/reply schemas above and maps errors as documented at the module
/// level. It never panics; a panic raised by the wrapped storage is caught by
/// the catalog and reported as `CatalogError::ProviderPanicked`.
pub fn storage_binding(storage: Arc<dyn Storage>) -> Arc<dyn ProviderBinding> {
    Arc::new(StorageBinding { storage })
}

struct StorageBinding {
    storage: Arc<dyn Storage>,
}

impl ProviderBinding for StorageBinding {
    fn invoke(&self, request: &ProviderRequest) -> Result<Value, ProviderError> {
        if request.capability != STORAGE_CAPABILITY {
            return Err(ProviderError::new(
                ERROR_CODE_INVALID_REQUEST,
                format!(
                    "the storage binding only serves capability `{STORAGE_CAPABILITY}`, not `{}`",
                    request.capability
                ),
            ));
        }
        match request.operation.as_str() {
            STORAGE_OPERATION_STAT => self.stat(&request.payload),
            STORAGE_OPERATION_LIST => self.list(&request.payload),
            STORAGE_OPERATION_OPEN_RANGE => self.open_range(&request.payload),
            STORAGE_OPERATION_WALK => self.walk(&request.payload),
            other => Err(ProviderError::new(
                ERROR_CODE_UNSUPPORTED_OPERATION,
                format!(
                    "unknown storage.provider operation {other:?}; expected one of stat, list, open_range, walk"
                ),
            )),
        }
    }
}

impl StorageBinding {
    fn stat(&self, payload: &Value) -> Result<Value, ProviderError> {
        let request: StatRequest = parse_payload(STORAGE_OPERATION_STAT, payload)?;
        let uri = parse_uri(STORAGE_OPERATION_STAT, &request.uri)?;
        let stat = self.storage.stat(&uri).map_err(kernel_error_to_provider)?;
        reply_value(STORAGE_OPERATION_STAT, &FileStatJson::from(stat))
    }

    fn list(&self, payload: &Value) -> Result<Value, ProviderError> {
        let request: ListRequest = parse_payload(STORAGE_OPERATION_LIST, payload)?;
        let uri = parse_uri(STORAGE_OPERATION_LIST, &request.uri)?;
        let entries = self
            .storage
            .list(&uri)
            .map_err(kernel_error_to_provider)?
            .into_iter()
            .map(StorageEntryJson::from)
            .collect();
        reply_value(STORAGE_OPERATION_LIST, &ListReply { entries })
    }

    fn open_range(&self, payload: &Value) -> Result<Value, ProviderError> {
        let request: OpenRangeRequest = parse_payload(STORAGE_OPERATION_OPEN_RANGE, payload)?;
        if request.len > MAX_OPEN_RANGE_BYTES {
            return Err(ProviderError::new(
                ERROR_CODE_INVALID_REQUEST,
                format!(
                    "open_range len {} exceeds the {MAX_OPEN_RANGE_BYTES} byte limit",
                    request.len
                ),
            ));
        }
        let uri = parse_uri(STORAGE_OPERATION_OPEN_RANGE, &request.uri)?;
        let reader = self
            .storage
            .open_range(&uri, request.start, request.len)
            .map_err(kernel_error_to_provider)?;
        // Bound the reply both by the requested length (a misbehaving provider
        // must not return more than it was asked for) and by the protocol cap.
        let mut bytes = Vec::new();
        reader
            .take(request.len)
            .read_to_end(&mut bytes)
            .map_err(|error| kernel_error_to_provider(KernelError::Io(error)))?;
        reply_value(STORAGE_OPERATION_OPEN_RANGE, &OpenRangeReply { bytes })
    }

    fn walk(&self, payload: &Value) -> Result<Value, ProviderError> {
        let request: WalkRequest = parse_payload(STORAGE_OPERATION_WALK, payload)?;
        let uri = parse_uri(STORAGE_OPERATION_WALK, &request.uri)?;
        let iterator = self.storage.walk(&uri).map_err(kernel_error_to_provider)?;
        let mut entries = Vec::new();
        let mut errors = Vec::new();
        for item in iterator {
            if entries.len() + errors.len() >= MAX_WALK_ITEMS {
                return Err(ProviderError::new(
                    ERROR_CODE_TOO_LARGE,
                    format!(
                        "walk from `{}` exceeds the {MAX_WALK_ITEMS} item limit",
                        request.uri
                    ),
                ));
            }
            match item {
                Ok(entry) => entries.push(StorageEntryJson::from(entry)),
                Err(error) => errors.push(error.to_string()),
            }
        }
        reply_value(STORAGE_OPERATION_WALK, &WalkReply { entries, errors })
    }
}

fn parse_payload<T: DeserializeOwned>(
    operation: &str,
    payload: &Value,
) -> Result<T, ProviderError> {
    serde_json::from_value(payload.clone()).map_err(|error| {
        ProviderError::new(
            ERROR_CODE_INVALID_REQUEST,
            format!("invalid `{operation}` payload: {error}"),
        )
    })
}

fn parse_uri(operation: &str, uri: &str) -> Result<MediaUri, ProviderError> {
    MediaUri::parse(uri).map_err(|error| {
        ProviderError::new(
            ERROR_CODE_INVALID_REQUEST,
            format!("invalid `{operation}` uri: {error}"),
        )
    })
}

fn reply_value<T: Serialize>(operation: &str, reply: &T) -> Result<Value, ProviderError> {
    serde_json::to_value(reply).map_err(|error| {
        ProviderError::new(
            ERROR_CODE_STORAGE_ERROR,
            format!("cannot encode `{operation}` reply: {error}"),
        )
    })
}

fn kernel_error_to_provider(error: KernelError) -> ProviderError {
    let (code, message) = match error {
        KernelError::NotFound(message) => (ERROR_CODE_NOT_FOUND, message),
        KernelError::InvalidInput(message) => (ERROR_CODE_INVALID_INPUT, message),
        KernelError::PermissionDenied(message) => (ERROR_CODE_PERMISSION_DENIED, message),
        KernelError::StorageUnavailable(message) => (ERROR_CODE_STORAGE_UNAVAILABLE, message),
        KernelError::Conflict(message) => (ERROR_CODE_CONFLICT, message),
        KernelError::Storage(message) => (ERROR_CODE_STORAGE_ERROR, message),
        other => (ERROR_CODE_STORAGE_ERROR, other.to_string()),
    };
    ProviderError::new(code, message)
}

/// Register any [`Storage`] as a catalog provider using the given spec.
///
/// `spec.declaration()` is registered bound to [`storage_binding`]. A duplicate
/// provider id is not overwritten: `CapabilityCatalog` returns
/// [`CatalogError::ProviderExists`]. Use [`replace_storage_provider`] to create
/// a new generation explicitly.
pub fn register_storage_provider(
    catalog: &CapabilityCatalog,
    spec: StorageProviderSpec,
    storage: Arc<dyn Storage>,
) -> Result<ProviderHandle, CatalogError> {
    let declaration = spec.declaration();
    let binding = storage_binding(storage);
    catalog.register_bound(declaration, binding)
}

/// Register a built-in [`Storage`] (for example `LocalStorage`) as a catalog
/// provider with `ProviderSource::Builtin`.
///
/// The provider id must be stable across restarts (for example
/// `"storage.local"`). The capability is offered at version `1.0.0`; `version`
/// is the provider's own version string. A duplicate id is rejected by the
/// catalog, never silently replaced.
pub fn register_builtin_storage(
    catalog: &CapabilityCatalog,
    provider_id: impl Into<String>,
    version: impl Into<String>,
    storage: Arc<dyn Storage>,
) -> Result<ProviderHandle, CatalogError> {
    register_storage_provider(
        catalog,
        StorageProviderSpec::new(provider_id, version).with_source(ProviderSource::Builtin),
        storage,
    )
}

/// Replace an existing storage provider generation with a new declaration and
/// binding.
///
/// The handle must be current; the catalog makes it stale and returns a new
/// handle on success. A removed or unknown provider, a mismatched provider id
/// or an invalid declaration leaves the old generation intact and returns the
/// catalog's error.
pub fn replace_storage_provider(
    catalog: &CapabilityCatalog,
    handle: &ProviderHandle,
    spec: StorageProviderSpec,
    storage: Arc<dyn Storage>,
) -> Result<ProviderHandle, CatalogError> {
    let declaration = spec.declaration();
    let binding = storage_binding(storage);
    catalog.replace_bound(handle, declaration, binding)
}

/// A [`Storage`] implementation that routes every call through the capability
/// catalog as `storage.provider@1.0.0`.
///
/// Legacy consumers can keep holding `Arc<dyn Storage>`; every operation goes
/// through `CapabilityCatalog::call` with this adapter's `caller`, `kind` and
/// [`Selection`]. The adapter opens no files, starts no tasks and keeps no
/// cache: all selection, authorization, generation, dependency and fault
/// isolation logic lives in the catalog. `kind()` is the source kind passed to
/// [`CatalogStorage::new`] (for example `"local"` or a plugin id).
///
/// See the module documentation for the catalog-to-[`KernelError`] mapping.
#[derive(Clone)]
pub struct CatalogStorage {
    catalog: CapabilityCatalog,
    caller: String,
    kind: &'static str,
    selection: Selection,
    now_unix_ms: Option<u64>,
}

impl CatalogStorage {
    /// Build a catalog-backed `Storage`.
    ///
    /// * `caller` is the identity checked for authorization on every call
    ///   (for example `user:alice`, `source:library`, `host`).
    /// * `kind` is returned by [`CatalogStorage::kind`] and keeps the legacy
    ///   per-source kind identity.
    /// * `selection` chooses the provider: [`Selection::for_provider`] pins one
    ///   provider id, [`Selection::preferred`] gives a strict order, and an
    ///   empty selection is ambiguous while more than one provider is eligible.
    pub fn new(
        catalog: CapabilityCatalog,
        caller: impl Into<String>,
        kind: &'static str,
        selection: Selection,
    ) -> Self {
        Self {
            catalog,
            caller: caller.into(),
            kind,
            selection,
            now_unix_ms: None,
        }
    }

    /// Supply host time (Unix milliseconds) for evaluating expiring grants.
    /// Without it, expiring grants are treated as expired (fail-closed).
    pub fn with_now(mut self, unix_ms: u64) -> Self {
        self.now_unix_ms = Some(unix_ms);
        self
    }

    /// The legacy source kind reported to consumers.
    pub fn kind(&self) -> &'static str {
        self.kind
    }

    /// The selection used for every call.
    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// The caller identity checked for authorization.
    pub fn caller(&self) -> &str {
        &self.caller
    }

    fn call(&self, operation: &'static str, payload: Value) -> KernelResult<CallOutcome> {
        let mut request = CallRequest::new(self.caller.clone(), STORAGE_CAPABILITY, operation)
            .with_payload(payload)
            .with_selection(self.selection.clone());
        if let Some(now) = self.now_unix_ms {
            request = request.with_now(now);
        }
        self.catalog
            .call(request)
            .map_err(|error| map_catalog_error(operation, error))
    }

    fn decode_reply<T: DeserializeOwned>(
        &self,
        operation: &str,
        outcome: CallOutcome,
    ) -> KernelResult<T> {
        serde_json::from_value(outcome.value).map_err(|error| {
            KernelError::Storage(format!(
                "storage provider `{}` (generation {}) returned an invalid `{operation}` reply: {error}",
                outcome.provider_id, outcome.generation
            ))
        })
    }
}

impl Storage for CatalogStorage {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn stat(&self, uri: &MediaUri) -> KernelResult<FileStat> {
        let outcome = self.call(STORAGE_OPERATION_STAT, json!({ "uri": uri.to_uri() }))?;
        let reply: FileStatJson = self.decode_reply(STORAGE_OPERATION_STAT, outcome)?;
        Ok(FileStat::from(reply))
    }

    fn list(&self, uri: &MediaUri) -> KernelResult<Vec<StorageEntry>> {
        let outcome = self.call(STORAGE_OPERATION_LIST, json!({ "uri": uri.to_uri() }))?;
        let reply: ListReply = self.decode_reply(STORAGE_OPERATION_LIST, outcome)?;
        Ok(reply.entries.into_iter().map(StorageEntry::from).collect())
    }

    fn open_range(
        &self,
        uri: &MediaUri,
        start: u64,
        len: u64,
    ) -> KernelResult<Box<dyn Read + Send>> {
        let outcome = self.call(
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.to_uri(), "start": start, "len": len }),
        )?;
        let reply: OpenRangeReply = self.decode_reply(STORAGE_OPERATION_OPEN_RANGE, outcome)?;
        Ok(Box::new(Cursor::new(reply.bytes)))
    }

    fn walk(
        &self,
        root: &MediaUri,
    ) -> KernelResult<Box<dyn Iterator<Item = KernelResult<StorageEntry>> + Send>> {
        let outcome = self.call(STORAGE_OPERATION_WALK, json!({ "uri": root.to_uri() }))?;
        let reply: WalkReply = self.decode_reply(STORAGE_OPERATION_WALK, outcome)?;
        let mut items: Vec<KernelResult<StorageEntry>> =
            Vec::with_capacity(reply.entries.len() + reply.errors.len());
        // Fixed order: every entry first, then each per-item error.
        items.extend(
            reply
                .entries
                .into_iter()
                .map(|entry| Ok(StorageEntry::from(entry))),
        );
        items.extend(
            reply
                .errors
                .into_iter()
                .map(|message| Err(KernelError::Storage(message))),
        );
        Ok(Box::new(items.into_iter()))
    }
}

fn map_catalog_error(operation: &str, error: CatalogError) -> KernelError {
    match error {
        CatalogError::Unauthorized { .. } => KernelError::PermissionDenied(format!(
            "storage provider `{operation}` unauthorized: {error}"
        )),
        CatalogError::ProviderError {
            provider_id,
            error: provider_error,
            ..
        } => map_provider_error(operation, &provider_id, &provider_error),
        CatalogError::ProviderDisabled { .. }
        | CatalogError::ProviderFailed { .. }
        | CatalogError::ProviderNotBound { .. }
        | CatalogError::DependencyUnsatisfied { .. }
        | CatalogError::ProviderRemoved { .. }
        | CatalogError::StaleHandle { .. }
        | CatalogError::NoCallableProvider { .. }
        | CatalogError::AmbiguousSelection { .. }
        | CatalogError::NoProvider { .. }
        | CatalogError::ProviderNotRegistered { .. }
        | CatalogError::CapabilityNotFound { .. }
        | CatalogError::CapabilityNotOffered { .. }
        | CatalogError::VersionMismatch { .. }
        | CatalogError::SelectionRejected { .. }
        | CatalogError::ExternalCapabilityNotCallable { .. } => KernelError::StorageUnavailable(
            format!("storage provider `{operation}` unavailable: {error}"),
        ),
        other => KernelError::Storage(format!("storage provider `{operation}` failed: {other}")),
    }
}

fn map_provider_error(operation: &str, provider_id: &str, error: &ProviderError) -> KernelError {
    let message = format!(
        "storage provider {provider_id} (`{operation}`) [{}]: {}",
        error.code, error.message
    );
    match error.code.as_str() {
        ERROR_CODE_NOT_FOUND => KernelError::NotFound(message),
        ERROR_CODE_INVALID_REQUEST
        | ERROR_CODE_INVALID_INPUT
        | ERROR_CODE_UNSUPPORTED_OPERATION => KernelError::InvalidInput(message),
        ERROR_CODE_PERMISSION_DENIED => KernelError::PermissionDenied(message),
        ERROR_CODE_STORAGE_UNAVAILABLE => KernelError::StorageUnavailable(message),
        ERROR_CODE_CONFLICT => KernelError::Conflict(message),
        ERROR_CODE_TOO_LARGE | ERROR_CODE_STORAGE_ERROR => KernelError::Storage(message),
        _ => KernelError::Storage(message),
    }
}
