//! Tests for the `storage.provider@1.0.0` binding and `CatalogStorage`.
//!
//! These tests run against an in-memory fake `Storage`, the real
//! `LocalStorage` on a temporary directory, and a real `CapabilityCatalog`.
//! They cover the JSON protocol, its limits and error mapping, provider
//! selection/ambiguity, revocation, disabled/failed/removed/unbound providers
//! and the untouched legacy `StorageRegistry` path.

use std::collections::BTreeMap;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use localreel_capabilities::{
    AuthorizationDecision, AuthorizationRequest, Authorizer, CallRequest, CapabilityCatalog,
    CatalogError, Grant, ProviderBinding, ProviderError, ProviderRequest, ProviderSource,
    ResolveRequest, Selection, Viewer,
};
use localreel_kernel::error::{KernelError, Result as KernelResult};
use localreel_kernel::storage::{FileStat, LocalStorage, MediaUri, Storage, StorageEntry};
use localreel_media::capability::{
    register_builtin_storage, register_storage_provider, replace_storage_provider, storage_binding,
    storage_provider_declaration, CatalogStorage, StorageProviderSpec, MAX_OPEN_RANGE_BYTES,
    MAX_WALK_ITEMS, STORAGE_CAPABILITY, STORAGE_CAPABILITY_VERSION, STORAGE_OPERATION_LIST,
    STORAGE_OPERATION_OPEN_RANGE, STORAGE_OPERATION_STAT, STORAGE_OPERATION_WALK,
};
use localreel_media::model::Source;
use localreel_media::StorageRegistry;
use serde_json::{json, Value};
use tempfile::TempDir;

const CALLER: &str = "user:alice";
const LOCAL_PROVIDER: &str = "storage.local";
const MEMORY_PROVIDER: &str = "storage.memory";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn uri_string(path: &Path) -> String {
    MediaUri::Local(path.to_path_buf()).to_uri()
}

fn read_all(mut reader: Box<dyn Read + Send>) -> Vec<u8> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    bytes
}

fn read_range(storage: &dyn Storage, uri: &MediaUri, start: u64, len: u64) -> Vec<u8> {
    read_all(storage.open_range(uri, start, len).unwrap())
}

fn expect_kernel_error<T>(result: KernelResult<T>, what: &str) -> KernelError {
    match result {
        Ok(_) => panic!("{what} should have failed"),
        Err(error) => error,
    }
}

fn expect_provider_error(result: Result<Value, ProviderError>) -> ProviderError {
    match result {
        Ok(value) => panic!("expected a provider error, got {value}"),
        Err(error) => error,
    }
}

fn grant_provider(catalog: &CapabilityCatalog, provider_id: &str) {
    catalog
        .grant(Grant::new(CALLER, STORAGE_CAPABILITY).for_provider(provider_id))
        .unwrap();
}

fn invoke(
    binding: &dyn ProviderBinding,
    capability: &str,
    operation: &str,
    payload: Value,
) -> Result<Value, ProviderError> {
    binding.invoke(&ProviderRequest::new(capability, operation, payload))
}

// ---------------------------------------------------------------------------
// In-memory fake storage
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum FakeFailure {
    NotFound,
    InvalidInput,
    PermissionDenied,
    StorageUnavailable,
    Conflict,
    Storage,
    Io,
    Config,
    Media,
}

impl FakeFailure {
    fn error(self) -> KernelError {
        match self {
            Self::NotFound => KernelError::NotFound("memory item is missing".into()),
            Self::InvalidInput => KernelError::InvalidInput("bad memory input".into()),
            Self::PermissionDenied => KernelError::PermissionDenied("memory denied".into()),
            Self::StorageUnavailable => KernelError::StorageUnavailable("memory offline".into()),
            Self::Conflict => KernelError::Conflict("memory conflict".into()),
            Self::Storage => KernelError::Storage("memory backend broke".into()),
            Self::Io => KernelError::Io(io::Error::other("memory disk failed")),
            Self::Config => KernelError::Config("memory config".into()),
            Self::Media => KernelError::Media("memory media".into()),
        }
    }
}

struct MemFile {
    path: PathBuf,
    bytes: Vec<u8>,
    modified: Option<i64>,
}

struct MemoryStorage {
    dirs: Vec<PathBuf>,
    files: Vec<MemFile>,
    calls: AtomicUsize,
    op_calls: Mutex<BTreeMap<&'static str, usize>>,
    failures: Mutex<BTreeMap<&'static str, FakeFailure>>,
    panic_on: Mutex<Option<&'static str>>,
    walk_errors: Mutex<Vec<String>>,
}

impl MemoryStorage {
    fn new(root: &Path) -> Self {
        Self {
            dirs: vec![root.to_path_buf()],
            files: Vec::new(),
            calls: AtomicUsize::new(0),
            op_calls: Mutex::new(BTreeMap::new()),
            failures: Mutex::new(BTreeMap::new()),
            panic_on: Mutex::new(None),
            walk_errors: Mutex::new(Vec::new()),
        }
    }

    fn dir(mut self, path: &Path) -> Self {
        self.dirs.push(path.to_path_buf());
        self
    }

    fn file(mut self, path: &Path, bytes: &[u8], modified: Option<i64>) -> Self {
        self.files.push(MemFile {
            path: path.to_path_buf(),
            bytes: bytes.to_vec(),
            modified,
        });
        self
    }

    fn fail_on(self, operation: &'static str, failure: FakeFailure) -> Self {
        self.failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(operation, failure);
        self
    }

    fn panic_on(self, operation: &'static str) -> Self {
        *self
            .panic_on
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
        self
    }

    fn walk_error(self, message: &str) -> Self {
        self.walk_errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(message.to_string());
        self
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn op_count(&self, operation: &str) -> usize {
        self.op_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(operation)
            .copied()
            .unwrap_or(0)
    }

    fn enter(&self, operation: &'static str) -> KernelResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self
            .op_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(operation)
            .or_insert(0) += 1;
        if self
            .panic_on
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            == Some(operation)
        {
            panic!("injected memory storage panic in {operation}");
        }
        if let Some(failure) = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(operation)
            .copied()
        {
            return Err(failure.error());
        }
        Ok(())
    }

    fn local_path(uri: &MediaUri) -> KernelResult<&Path> {
        uri.local_path().ok_or_else(|| {
            KernelError::InvalidInput(format!(
                "memory storage only serves local uris, got {}",
                uri.kind()
            ))
        })
    }

    fn entry(path: &Path, is_dir: bool, size: u64, modified: Option<i64>) -> StorageEntry {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        StorageEntry {
            uri: MediaUri::Local(path.to_path_buf()).to_uri(),
            name,
            is_dir,
            size,
            modified,
        }
    }
}

impl Storage for MemoryStorage {
    fn kind(&self) -> &'static str {
        "memory"
    }

    fn stat(&self, uri: &MediaUri) -> KernelResult<FileStat> {
        self.enter(STORAGE_OPERATION_STAT)?;
        let path = Self::local_path(uri)?;
        if self.dirs.iter().any(|dir| dir == path) {
            return Ok(FileStat {
                size: 0,
                modified: None,
                is_dir: true,
            });
        }
        let Some(file) = self.files.iter().find(|file| file.path == path) else {
            return Err(KernelError::NotFound(format!(
                "memory item is missing: {}",
                path.display()
            )));
        };
        Ok(FileStat {
            size: file.bytes.len() as u64,
            modified: file.modified,
            is_dir: false,
        })
    }

    fn list(&self, uri: &MediaUri) -> KernelResult<Vec<StorageEntry>> {
        self.enter(STORAGE_OPERATION_LIST)?;
        let path = Self::local_path(uri)?;
        if !self.dirs.iter().any(|dir| dir == path) {
            return Err(KernelError::NotFound(format!(
                "memory directory is missing: {}",
                path.display()
            )));
        }
        let mut entries = Vec::new();
        for dir in &self.dirs {
            if dir != path && dir.parent() == Some(path) {
                entries.push(Self::entry(dir, true, 0, None));
            }
        }
        for file in &self.files {
            if file.path.parent() == Some(path) {
                entries.push(Self::entry(
                    &file.path,
                    false,
                    file.bytes.len() as u64,
                    file.modified,
                ));
            }
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(entries)
    }

    fn open_range(
        &self,
        uri: &MediaUri,
        start: u64,
        len: u64,
    ) -> KernelResult<Box<dyn Read + Send>> {
        self.enter(STORAGE_OPERATION_OPEN_RANGE)?;
        let path = Self::local_path(uri)?;
        let Some(file) = self.files.iter().find(|file| file.path == path) else {
            return Err(KernelError::NotFound(format!(
                "memory item is missing: {}",
                path.display()
            )));
        };
        let size = file.bytes.len();
        let start = usize::try_from(start).unwrap_or(usize::MAX);
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        let bytes = if start >= size {
            Vec::new()
        } else {
            let end = start.saturating_add(len).min(size);
            file.bytes[start..end].to_vec()
        };
        Ok(Box::new(Cursor::new(bytes)))
    }

    fn walk(
        &self,
        root: &MediaUri,
    ) -> KernelResult<Box<dyn Iterator<Item = KernelResult<StorageEntry>> + Send>> {
        self.enter(STORAGE_OPERATION_WALK)?;
        let path = Self::local_path(root)?;
        if !self.dirs.iter().any(|dir| dir == path) {
            return Err(KernelError::NotFound(format!(
                "memory directory is missing: {}",
                path.display()
            )));
        }
        let mut entries = Vec::new();
        for dir in &self.dirs {
            if dir != path && dir.starts_with(path) {
                entries.push(Self::entry(dir, true, 0, None));
            }
        }
        for file in &self.files {
            if file.path.starts_with(path) {
                entries.push(Self::entry(
                    &file.path,
                    false,
                    file.bytes.len() as u64,
                    file.modified,
                ));
            }
        }
        entries.sort_by(|left, right| left.uri.cmp(&right.uri));
        let mut items: Vec<KernelResult<StorageEntry>> = entries.into_iter().map(Ok).collect();
        let errors = self
            .walk_errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for message in errors {
            items.push(Err(KernelError::Storage(message)));
        }
        Ok(Box::new(items.into_iter()))
    }
}

/// A storage that deliberately ignores `len` and returns more bytes than asked.
struct OverReaderStorage {
    bytes: Vec<u8>,
}

impl Storage for OverReaderStorage {
    fn stat(&self, _uri: &MediaUri) -> KernelResult<FileStat> {
        Err(KernelError::Storage(
            "over-reader storage is read-only".into(),
        ))
    }

    fn list(&self, _uri: &MediaUri) -> KernelResult<Vec<StorageEntry>> {
        Err(KernelError::Storage(
            "over-reader storage is read-only".into(),
        ))
    }

    fn open_range(
        &self,
        _uri: &MediaUri,
        _start: u64,
        _len: u64,
    ) -> KernelResult<Box<dyn Read + Send>> {
        Ok(Box::new(Cursor::new(self.bytes.clone())))
    }

    fn walk(
        &self,
        _root: &MediaUri,
    ) -> KernelResult<Box<dyn Iterator<Item = KernelResult<StorageEntry>> + Send>> {
        Err(KernelError::Storage(
            "over-reader storage is read-only".into(),
        ))
    }
}

struct BrokenReader {
    emitted: usize,
}

impl Read for BrokenReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.emitted < 2 {
            let count = (2 - self.emitted).min(buffer.len());
            buffer[..count].fill(b'x');
            self.emitted += count;
            return Ok(count);
        }
        Err(io::Error::other("memory read failed"))
    }
}

struct BrokenReadStorage;

impl Storage for BrokenReadStorage {
    fn stat(&self, _uri: &MediaUri) -> KernelResult<FileStat> {
        Err(KernelError::Storage("broken-reader storage".into()))
    }

    fn list(&self, _uri: &MediaUri) -> KernelResult<Vec<StorageEntry>> {
        Err(KernelError::Storage("broken-reader storage".into()))
    }

    fn open_range(
        &self,
        _uri: &MediaUri,
        _start: u64,
        _len: u64,
    ) -> KernelResult<Box<dyn Read + Send>> {
        Ok(Box::new(BrokenReader { emitted: 0 }))
    }

    fn walk(
        &self,
        _root: &MediaUri,
    ) -> KernelResult<Box<dyn Iterator<Item = KernelResult<StorageEntry>> + Send>> {
        Err(KernelError::Storage("broken-reader storage".into()))
    }
}

/// A walk-only storage that yields a fixed number of entries and errors.
struct WalkStorage {
    entries: usize,
    errors: Vec<String>,
}

impl Storage for WalkStorage {
    fn stat(&self, _uri: &MediaUri) -> KernelResult<FileStat> {
        Err(KernelError::Storage("walk-only storage".into()))
    }

    fn list(&self, _uri: &MediaUri) -> KernelResult<Vec<StorageEntry>> {
        Err(KernelError::Storage("walk-only storage".into()))
    }

    fn open_range(
        &self,
        _uri: &MediaUri,
        _start: u64,
        _len: u64,
    ) -> KernelResult<Box<dyn Read + Send>> {
        Err(KernelError::Storage("walk-only storage".into()))
    }

    fn walk(
        &self,
        _root: &MediaUri,
    ) -> KernelResult<Box<dyn Iterator<Item = KernelResult<StorageEntry>> + Send>> {
        let mut items: Vec<KernelResult<StorageEntry>> =
            Vec::with_capacity(self.entries + self.errors.len());
        for index in 0..self.entries {
            items.push(Ok(StorageEntry {
                uri: format!("memory://walk/{index}"),
                name: format!("entry-{index}"),
                is_dir: false,
                size: 0,
                modified: None,
            }));
        }
        for message in &self.errors {
            items.push(Err(KernelError::Storage(message.clone())));
        }
        Ok(Box::new(items.into_iter()))
    }
}

fn walk_binding(entries: usize, errors: &[&str]) -> Arc<dyn ProviderBinding> {
    storage_binding(Arc::new(WalkStorage {
        entries,
        errors: errors
            .iter()
            .map(|message| (*message).to_string())
            .collect(),
    }))
}

// ---------------------------------------------------------------------------
// Shared catalog fixture: LocalStorage + in-memory fake on the same directory
// ---------------------------------------------------------------------------

struct World {
    _dir: TempDir,
    root: PathBuf,
    sub: PathBuf,
    a: PathBuf,
    b: PathBuf,
    catalog: CapabilityCatalog,
    local: Arc<LocalStorage>,
    memory: Arc<MemoryStorage>,
    local_handle: localreel_capabilities::ProviderHandle,
    memory_handle: localreel_capabilities::ProviderHandle,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let a = root.join("a.mp4");
    let b = sub.join("b.mkv");
    std::fs::write(&a, b"0123456789").unwrap();
    std::fs::write(&b, b"abcde").unwrap();

    let local = Arc::new(LocalStorage::new([root.clone()]).unwrap());
    let memory = Arc::new(
        MemoryStorage::new(&root)
            .dir(&sub)
            .file(&a, b"0123456789", Some(1_700_000_000))
            .file(&b, b"abcde", Some(1_700_000_001)),
    );

    let catalog = CapabilityCatalog::new();
    let local_handle = register_builtin_storage(&catalog, LOCAL_PROVIDER, "1.0.0", local.clone())
        .expect("the builtin local provider registers");
    let memory_handle =
        register_builtin_storage(&catalog, MEMORY_PROVIDER, "1.0.0", memory.clone())
            .expect("the fake memory provider registers");
    grant_provider(&catalog, LOCAL_PROVIDER);
    grant_provider(&catalog, MEMORY_PROVIDER);

    World {
        _dir: dir,
        root,
        sub,
        a,
        b,
        catalog,
        local,
        memory,
        local_handle,
        memory_handle,
    }
}

impl World {
    fn local_storage(&self) -> CatalogStorage {
        CatalogStorage::new(
            self.catalog.clone(),
            CALLER,
            "local",
            Selection::for_provider(LOCAL_PROVIDER),
        )
    }

    fn memory_storage(&self) -> CatalogStorage {
        CatalogStorage::new(
            self.catalog.clone(),
            CALLER,
            "memory",
            Selection::for_provider(MEMORY_PROVIDER),
        )
    }

    fn storage_with(&self, kind: &'static str, selection: Selection) -> CatalogStorage {
        CatalogStorage::new(self.catalog.clone(), CALLER, kind, selection)
    }
}

struct PanickingAuthorizer;

impl Authorizer for PanickingAuthorizer {
    fn decide(&self, _request: &AuthorizationRequest<'_>) -> AuthorizationDecision {
        panic!("authorizer exploded");
    }
}

fn assert_kernel_kind(error: KernelError, expected: &str) {
    let actual = match &error {
        KernelError::NotFound(_) => "not_found",
        KernelError::InvalidInput(_) => "invalid_input",
        KernelError::PermissionDenied(_) => "permission_denied",
        KernelError::StorageUnavailable(_) => "storage_unavailable",
        KernelError::Conflict(_) => "conflict",
        KernelError::Storage(_) => "storage",
        other => panic!("unexpected kernel error: {other:?}"),
    };
    assert_eq!(actual, expected, "{error:?}");
    assert!(
        error.to_string().contains("err.provider"),
        "the provider id must be preserved: {error}"
    );
    assert!(
        error.to_string().contains("injected failure"),
        "the provider message must be preserved: {error}"
    );
}

// ---------------------------------------------------------------------------
// Binding tests
// ---------------------------------------------------------------------------

#[test]
fn binding_serves_all_four_operations_with_the_fixed_json_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let a = root.join("a.mp4");
    let b = sub.join("b.mkv");
    let memory = Arc::new(
        MemoryStorage::new(&root)
            .dir(&sub)
            .file(&a, b"0123456789", Some(1_700_000_000))
            .file(&b, b"abcde", None),
    );
    let binding = storage_binding(memory.clone());
    let root_uri = uri_string(&root);
    let a_uri = uri_string(&a);
    let sub_uri = uri_string(&sub);
    let b_uri = uri_string(&b);

    let stat = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_STAT,
        json!({ "uri": a_uri.as_str() }),
    )
    .unwrap();
    assert_eq!(
        stat,
        json!({"size": 10u64, "modified": 1_700_000_000i64, "is_dir": false})
    );

    let dir_stat = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_STAT,
        json!({ "uri": root_uri.as_str() }),
    )
    .unwrap();
    assert_eq!(
        dir_stat,
        json!({"size": 0u64, "modified": null, "is_dir": true})
    );

    let list = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_LIST,
        json!({ "uri": root_uri.as_str() }),
    )
    .unwrap();
    assert_eq!(
        list,
        json!({"entries": [
            {"uri": a_uri, "name": "a.mp4", "is_dir": false, "size": 10u64, "modified": 1_700_000_000i64},
            {"uri": sub_uri, "name": "sub", "is_dir": true, "size": 0u64, "modified": null},
        ]})
    );

    let range = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_OPEN_RANGE,
        json!({ "uri": a_uri.as_str(), "start": 2u64, "len": 3u64 }),
    )
    .unwrap();
    assert_eq!(range, json!({"bytes": [50u8, 51u8, 52u8]}));

    let walked = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_WALK,
        json!({ "uri": root_uri.as_str() }),
    )
    .unwrap();
    assert_eq!(
        walked,
        json!({"entries": [
            {"uri": a_uri, "name": "a.mp4", "is_dir": false, "size": 10u64, "modified": 1_700_000_000i64},
            {"uri": sub_uri, "name": "sub", "is_dir": true, "size": 0u64, "modified": null},
            {"uri": b_uri, "name": "b.mkv", "is_dir": false, "size": 5u64, "modified": null},
        ], "errors": []})
    );

    assert_eq!(memory.op_count(STORAGE_OPERATION_STAT), 2);
    assert_eq!(memory.op_count(STORAGE_OPERATION_LIST), 1);
    assert_eq!(memory.op_count(STORAGE_OPERATION_OPEN_RANGE), 1);
    assert_eq!(memory.op_count(STORAGE_OPERATION_WALK), 1);

    // Per-item walk errors are preserved in order and do not abort the walk.
    let noisy = Arc::new(
        MemoryStorage::new(&root)
            .file(&a, b"0123456789", Some(1))
            .walk_error("failed to walk locked directory"),
    );
    let noisy_binding = storage_binding(noisy);
    let reply = invoke(
        noisy_binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_WALK,
        json!({ "uri": root_uri.as_str() }),
    )
    .unwrap();
    assert_eq!(reply["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        reply["errors"],
        json!(["storage error: failed to walk locked directory"])
    );
}

#[test]
fn binding_rejects_malformed_requests_unknown_fields_and_unknown_operations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let a = root.join("a.mp4");
    let memory = Arc::new(MemoryStorage::new(&root).file(&a, b"0123456789", None));
    let binding = storage_binding(memory.clone());
    let uri = uri_string(&a);

    let cases: Vec<(&str, &str, Value, &str)> = vec![
        (
            STORAGE_CAPABILITY,
            "delete",
            json!({ "uri": uri.as_str() }),
            "unsupported_operation",
        ),
        (
            "media.play",
            STORAGE_OPERATION_STAT,
            json!({ "uri": uri.as_str() }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            Value::Null,
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            json!({}),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            json!({ "uri": uri.as_str(), "extra": 1 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            json!({ "uri": 7 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            json!({ "uri": "" }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            json!({ "uri": "   " }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_STAT,
            json!({ "uri": "s3://" }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_LIST,
            json!({ "uri": uri.as_str(), "extra": true }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_LIST,
            json!({}),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.as_str(), "start": 0u64 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.as_str(), "start": 0u64, "len": 1u64, "extra": 0 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.as_str(), "start": -1, "len": 1u64 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.as_str(), "start": 0u64, "len": "1" }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": "", "start": 0u64, "len": 1u64 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.as_str(), "start": 0u64, "len": MAX_OPEN_RANGE_BYTES + 1 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_WALK,
            json!({ "uri": uri.as_str(), "extra": 1 }),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_WALK,
            json!({}),
            "invalid_request",
        ),
        (
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_WALK,
            Value::Null,
            "invalid_request",
        ),
    ];

    for (capability, operation, payload, expected_code) in cases {
        let error = expect_provider_error(invoke(binding.as_ref(), capability, operation, payload));
        assert_eq!(
            error.code, expected_code,
            "{capability} {operation}: {error}"
        );
        assert!(
            !error.message.is_empty(),
            "{operation} error needs a message"
        );
    }
    assert_eq!(
        memory.count(),
        0,
        "rejected requests must not reach the storage provider"
    );

    // The same binding still accepts a valid request afterwards.
    let reply = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_STAT,
        json!({ "uri": uri }),
    )
    .unwrap();
    assert_eq!(reply["size"], 10);
    assert_eq!(memory.count(), 1);
}

#[test]
fn binding_bounds_open_range_and_never_returns_more_than_requested() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let a = root.join("a.mp4");
    let memory = Arc::new(MemoryStorage::new(&root).file(&a, b"0123456789", None));
    let binding = storage_binding(memory.clone());
    let uri = uri_string(&a);

    let open = |start: u64, len: u64| {
        invoke(
            binding.as_ref(),
            STORAGE_CAPABILITY,
            STORAGE_OPERATION_OPEN_RANGE,
            json!({ "uri": uri.as_str(), "start": start, "len": len }),
        )
    };

    assert_eq!(open(0, 0).unwrap(), json!({"bytes": []}));
    assert_eq!(open(2, 3).unwrap(), json!({"bytes": [50u8, 51u8, 52u8]}));
    // EOF may return fewer bytes than requested, and a start at/past EOF is empty.
    assert_eq!(open(8, 100).unwrap(), json!({"bytes": [56u8, 57u8]}));
    assert_eq!(open(10, 5).unwrap(), json!({"bytes": []}));
    assert_eq!(open(100, 5).unwrap(), json!({"bytes": []}));
    // The exact protocol cap is accepted; one byte more is rejected before
    // reaching the storage.
    assert_eq!(
        open(0, MAX_OPEN_RANGE_BYTES).unwrap(),
        json!({"bytes": [48u8, 49, 50, 51, 52, 53, 54, 55, 56, 57]})
    );
    let calls = memory.count();
    let error = expect_provider_error(open(0, MAX_OPEN_RANGE_BYTES + 1));
    assert_eq!(error.code, "invalid_request");
    assert_eq!(
        memory.count(),
        calls,
        "over-limit range must not hit the storage"
    );

    // A misbehaving storage that returns more than `len` is truncated.
    let over = storage_binding(Arc::new(OverReaderStorage {
        bytes: vec![7u8; 100],
    }));
    let reply = invoke(
        over.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_OPEN_RANGE,
        json!({ "uri": uri.as_str(), "start": 0u64, "len": 3u64 }),
    )
    .unwrap();
    assert_eq!(reply, json!({"bytes": [7u8, 7, 7]}));

    // A reader error mid-stream becomes storage_error (not a truncated reply).
    let broken = storage_binding(Arc::new(BrokenReadStorage));
    let error = expect_provider_error(invoke(
        broken.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_OPEN_RANGE,
        json!({ "uri": uri.as_str(), "start": 0u64, "len": 5u64 }),
    ));
    assert_eq!(error.code, "storage_error");
    assert!(
        error.message.contains("memory read failed"),
        "the reader error must be preserved: {error}"
    );
}

#[test]
fn binding_enforces_walk_limits_and_preserves_per_item_errors() {
    let root = "https://example.test/walk-root";

    // Small walk: entries first, then errors, in order.
    let binding = walk_binding(3, &["boom one", "boom two"]);
    let reply = invoke(
        binding.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_WALK,
        json!({ "uri": root }),
    )
    .unwrap();
    let entries = reply["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(entry["name"], format!("entry-{index}"));
        assert_eq!(entry["uri"], format!("memory://walk/{index}"));
        assert_eq!(entry["is_dir"], false);
        assert_eq!(entry["size"], 0);
        assert_eq!(entry["modified"], Value::Null);
    }
    assert_eq!(
        reply["errors"],
        json!(["storage error: boom one", "storage error: boom two"])
    );

    // Exactly MAX_WALK_ITEMS entries is accepted.
    let at_limit = walk_binding(MAX_WALK_ITEMS, &[]);
    let reply = invoke(
        at_limit.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_WALK,
        json!({ "uri": root }),
    )
    .unwrap();
    assert_eq!(reply["entries"].as_array().unwrap().len(), MAX_WALK_ITEMS);
    assert_eq!(reply["errors"], json!([]));

    // One entry more is rejected with `too_large`.
    let over_entries = walk_binding(MAX_WALK_ITEMS + 1, &[]);
    let error = expect_provider_error(invoke(
        over_entries.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_WALK,
        json!({ "uri": root }),
    ));
    assert_eq!(error.code, "too_large");
    assert!(
        error.message.contains(&MAX_WALK_ITEMS.to_string()),
        "{error}"
    );

    // Per-item errors count towards the combined item limit too.
    let many_errors = vec!["item failed"; MAX_WALK_ITEMS];
    let over_errors = walk_binding(1, &many_errors);
    let error = expect_provider_error(invoke(
        over_errors.as_ref(),
        STORAGE_CAPABILITY,
        STORAGE_OPERATION_WALK,
        json!({ "uri": root }),
    ));
    assert_eq!(error.code, "too_large");
}

#[test]
fn kernel_errors_map_to_provider_codes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let a = root.join("a.mp4");
    let uri = uri_string(&a);

    let cases: &[(FakeFailure, &str, &str)] = &[
        (FakeFailure::NotFound, STORAGE_OPERATION_STAT, "not_found"),
        (
            FakeFailure::InvalidInput,
            STORAGE_OPERATION_LIST,
            "invalid_input",
        ),
        (
            FakeFailure::PermissionDenied,
            STORAGE_OPERATION_OPEN_RANGE,
            "permission_denied",
        ),
        (
            FakeFailure::StorageUnavailable,
            STORAGE_OPERATION_WALK,
            "storage_unavailable",
        ),
        (FakeFailure::Conflict, STORAGE_OPERATION_STAT, "conflict"),
        (
            FakeFailure::Storage,
            STORAGE_OPERATION_LIST,
            "storage_error",
        ),
        (
            FakeFailure::Io,
            STORAGE_OPERATION_OPEN_RANGE,
            "storage_error",
        ),
        (FakeFailure::Config, STORAGE_OPERATION_STAT, "storage_error"),
        (FakeFailure::Media, STORAGE_OPERATION_STAT, "storage_error"),
    ];
    for (failure, operation, expected_code) in cases {
        let memory = Arc::new(
            MemoryStorage::new(&root)
                .file(&a, b"0123456789", None)
                .fail_on(operation, *failure),
        );
        let binding = storage_binding(memory);
        let payload = match *operation {
            STORAGE_OPERATION_OPEN_RANGE => {
                json!({ "uri": uri.as_str(), "start": 0u64, "len": 4u64 })
            }
            _ => json!({ "uri": uri.as_str() }),
        };
        let error = expect_provider_error(invoke(
            binding.as_ref(),
            STORAGE_CAPABILITY,
            operation,
            payload,
        ));
        assert_eq!(
            error.code, *expected_code,
            "{failure:?} on {operation} produced {error}"
        );
    }
}

#[test]
fn provider_error_codes_map_to_kernel_errors() {
    let catalog = CapabilityCatalog::new();
    let binding: Arc<dyn ProviderBinding> = Arc::new(
        |request: &ProviderRequest| -> Result<Value, ProviderError> {
            let code = request
                .payload
                .get("uri")
                .and_then(Value::as_str)
                .and_then(|uri| uri.strip_prefix("https://example.test/"))
                .unwrap_or("missing_code");
            Err(ProviderError::new(code.to_string(), "injected failure"))
        },
    );
    catalog
        .register_bound(
            StorageProviderSpec::new("err.provider", "1.0.0").declaration(),
            binding,
        )
        .unwrap();
    grant_provider(&catalog, "err.provider");
    let storage = CatalogStorage::new(
        catalog,
        CALLER,
        "error",
        Selection::for_provider("err.provider"),
    );

    let cases = [
        ("not_found", "not_found"),
        ("invalid_request", "invalid_input"),
        ("invalid_input", "invalid_input"),
        ("unsupported_operation", "invalid_input"),
        ("permission_denied", "permission_denied"),
        ("storage_unavailable", "storage_unavailable"),
        ("conflict", "conflict"),
        ("storage_error", "storage"),
        ("too_large", "storage"),
        ("something_unknown", "storage"),
    ];
    for (code, expected_kernel) in cases {
        let uri = MediaUri::Http(format!("https://example.test/{code}"));
        let error = expect_kernel_error(storage.stat(&uri), code);
        assert_kernel_kind(error, expected_kernel);
    }
}

#[test]
fn malformed_provider_replies_are_storage_errors() {
    let replies: Arc<Mutex<BTreeMap<&'static str, Value>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let replies_for_binding = replies.clone();
    let binding: Arc<dyn ProviderBinding> = Arc::new(
        move |request: &ProviderRequest| -> Result<Value, ProviderError> {
            let reply = replies_for_binding
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(request.operation.as_str())
                .cloned()
                .unwrap_or(Value::Null);
            Ok(reply)
        },
    );
    let catalog = CapabilityCatalog::new();
    catalog
        .register_bound(
            StorageProviderSpec::new("malformed.provider", "1.0.0").declaration(),
            binding,
        )
        .unwrap();
    grant_provider(&catalog, "malformed.provider");
    let storage = CatalogStorage::new(
        catalog,
        CALLER,
        "malformed",
        Selection::for_provider("malformed.provider"),
    );
    let uri = MediaUri::Local(PathBuf::from("ignored"));

    let cases: Vec<(&'static str, Value)> = vec![
        (
            STORAGE_OPERATION_STAT,
            json!({"size": "ten", "modified": null, "is_dir": false}),
        ),
        (
            STORAGE_OPERATION_STAT,
            json!({"size": 1u64, "modified": null, "is_dir": false, "extra": true}),
        ),
        (STORAGE_OPERATION_STAT, json!([])),
        (
            STORAGE_OPERATION_LIST,
            json!({"entries": [{"uri": "u", "name": "n", "is_dir": false, "size": 1u64, "modified": null, "extra": true}]}),
        ),
        (STORAGE_OPERATION_LIST, json!({"entries": "not-an-array"})),
        (STORAGE_OPERATION_OPEN_RANGE, json!({"bytes": [256]})),
        (STORAGE_OPERATION_OPEN_RANGE, json!({"bytes": "not-bytes"})),
        (
            STORAGE_OPERATION_WALK,
            json!({"entries": [], "errors": [], "extra": 1}),
        ),
        (STORAGE_OPERATION_WALK, json!({"entries": []})),
        (
            STORAGE_OPERATION_WALK,
            json!({"entries": [{"uri": "u"}], "errors": ["e"]}),
        ),
    ];
    for (operation, reply) in cases {
        {
            let mut map = replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.clear();
            map.insert(operation, reply);
        }
        let error = match operation {
            STORAGE_OPERATION_STAT => expect_kernel_error(storage.stat(&uri), "stat"),
            STORAGE_OPERATION_LIST => expect_kernel_error(storage.list(&uri), "list"),
            STORAGE_OPERATION_OPEN_RANGE => {
                expect_kernel_error(storage.open_range(&uri, 0, 4), "open_range")
            }
            STORAGE_OPERATION_WALK => expect_kernel_error(storage.walk(&uri), "walk"),
            other => panic!("unexpected operation {other}"),
        };
        assert!(
            matches!(error, KernelError::Storage(_)),
            "{operation} with malformed reply must be a storage error: {error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("malformed.provider"), "{text}");
        assert!(
            text.contains(&format!("invalid `{operation}` reply")),
            "{text}"
        );
    }
}

// ---------------------------------------------------------------------------
// CatalogStorage tests
// ---------------------------------------------------------------------------

#[test]
fn storage_provider_spec_builds_declarations_for_each_source() {
    let spec = StorageProviderSpec::new("storage.local", "0.5.33")
        .with_source(ProviderSource::InProcess)
        .with_roles(["server"])
        .with_platforms(["windows"])
        .with_arch(["x64"])
        .with_package("localreel.core", Some("storage"));
    let declaration = spec.declaration();
    assert_eq!(declaration.provider_id, "storage.local");
    assert_eq!(declaration.version, "0.5.33");
    assert_eq!(declaration.source, ProviderSource::InProcess);
    assert_eq!(
        declaration.offered_version(STORAGE_CAPABILITY),
        Some(STORAGE_CAPABILITY_VERSION)
    );
    assert!(declaration.requires.is_empty());
    assert_eq!(declaration.roles, vec!["server".to_string()]);
    assert_eq!(declaration.platforms, vec!["windows".to_string()]);
    assert_eq!(declaration.arch, vec!["x64".to_string()]);
    let package = declaration.package.as_ref().unwrap();
    assert_eq!(package.package, "localreel.core");
    assert_eq!(package.component.as_deref(), Some("storage"));

    let default = StorageProviderSpec::new("memory.local", "1.0.0").declaration();
    assert_eq!(default.source, ProviderSource::Builtin);
    assert!(default.roles.contains(&"server".to_string()));
    assert!(default.roles.contains(&"desktop".to_string()));
    assert!(default.platforms.is_empty());
    assert!(default.arch.is_empty());
    assert_eq!(default.package, None);

    let helper = storage_provider_declaration(
        "sidecar.storage",
        "1.2.3",
        ProviderSource::Sidecar {
            plugin_id: "strm".into(),
        },
    );
    assert_eq!(
        helper.offered_version(STORAGE_CAPABILITY),
        Some(STORAGE_CAPABILITY_VERSION)
    );
    assert_eq!(
        helper.source,
        ProviderSource::Sidecar {
            plugin_id: "strm".into()
        }
    );
}

#[test]
fn catalog_storage_switches_between_local_and_memory_providers() {
    let world = world();
    let a = MediaUri::Local(world.a.clone());
    let root = MediaUri::Local(world.root.clone());
    let local = world.local_storage();
    let memory = world.memory_storage();

    assert_eq!(local.kind(), "local");
    assert_eq!(memory.kind(), "memory");
    assert_eq!(world.local.kind(), "local");
    assert_eq!(world.memory.kind(), "memory");
    assert_eq!(Storage::kind(&memory), "memory");
    assert_eq!(world.local_handle.provider_id, LOCAL_PROVIDER);
    assert!(world.local_handle.generation >= 1);

    // stat: same file through both providers.
    let local_stat = local.stat(&a).unwrap();
    let memory_stat = memory.stat(&a).unwrap();
    assert_eq!(local_stat.size, 10);
    assert_eq!(memory_stat.size, 10);
    assert!(!local_stat.is_dir);
    assert!(!memory_stat.is_dir);
    assert!(local_stat.modified.is_some());
    assert_eq!(memory_stat.modified, Some(1_700_000_000));

    // list: same names, directories and file sizes.
    let local_entries = local.list(&root).unwrap();
    let memory_entries = memory.list(&root).unwrap();
    let names = |entries: &[StorageEntry]| {
        let mut names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
        names.sort();
        names
    };
    assert_eq!(names(&local_entries), vec!["a.mp4", "sub"]);
    assert_eq!(names(&memory_entries), vec!["a.mp4", "sub"]);
    for entries in [&local_entries, &memory_entries] {
        let file = entries
            .iter()
            .find(|entry| entry.name == "a.mp4")
            .expect("a.mp4 must be listed");
        assert_eq!(file.size, 10);
        assert!(!file.is_dir);
    }

    // open_range: identical bytes, including short reads and EOF.
    assert_eq!(read_range(&local, &a, 2, 3), b"234");
    assert_eq!(read_range(&memory, &a, 2, 3), b"234");
    assert_eq!(read_range(&local, &a, 8, 100), b"89");
    assert_eq!(read_range(&memory, &a, 8, 100), b"89");
    assert_eq!(read_range(&local, &a, 10, 5), b"");
    assert_eq!(read_range(&memory, &a, 10, 5), b"");

    // walk: both yield the files under the root without errors.
    let walked_files = |storage: &dyn Storage| {
        let mut files: Vec<String> = storage
            .walk(&root)
            .unwrap()
            .map(|item| item.expect("walk must not fail"))
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.name)
            .collect();
        files.sort();
        files
    };
    assert_eq!(walked_files(&local), vec!["a.mp4", "b.mkv"]);
    assert_eq!(walked_files(&memory), vec!["a.mp4", "b.mkv"]);

    // Determinism: the same request produces the same answer on repetition.
    assert_eq!(memory.stat(&a).unwrap().size, memory.stat(&a).unwrap().size);
    assert_eq!(read_range(&memory, &a, 2, 3), read_range(&memory, &a, 2, 3));
    assert_eq!(
        names(&memory.list(&root).unwrap()),
        names(&memory.list(&root).unwrap())
    );
    assert_eq!(walked_files(&memory), walked_files(&memory));

    // Strict preference lists choose the first eligible listed provider.
    let memory_first = Selection::preferred([MEMORY_PROVIDER, LOCAL_PROVIDER]);
    let resolved = world
        .catalog
        .resolve(
            ResolveRequest::new(CALLER, STORAGE_CAPABILITY).with_selection(memory_first.clone()),
        )
        .unwrap();
    assert_eq!(resolved.handle.provider_id, MEMORY_PROVIDER);
    assert_eq!(
        read_range(&world.storage_with("preferred", memory_first), &a, 2, 3),
        b"234"
    );
    let local_first = Selection::preferred([LOCAL_PROVIDER, MEMORY_PROVIDER]);
    let resolved = world
        .catalog
        .resolve(
            ResolveRequest::new(CALLER, STORAGE_CAPABILITY).with_selection(local_first.clone()),
        )
        .unwrap();
    assert_eq!(resolved.handle.provider_id, LOCAL_PROVIDER);
    assert_eq!(
        read_range(&world.storage_with("preferred", local_first), &a, 2, 3),
        b"234"
    );

    // A preference list never falls back to providers outside the list.
    let missing_only = Selection::preferred(["missing.provider"]);
    let error = expect_kernel_error(
        world.storage_with("preferred", missing_only).stat(&a),
        "preferred stat",
    );
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("missing.provider"), "{error}");

    // Unpinned selection with two eligible providers is ambiguous, never a
    // silent pick, and must not reach either provider.
    let calls_before = world.memory.count();
    let unpinned = CatalogStorage::new(world.catalog.clone(), CALLER, "any", Selection::new());
    let error = expect_kernel_error(unpinned.stat(&a), "unpinned stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("equally eligible"), "{error}");
    assert_eq!(
        world.memory.count(),
        calls_before,
        "an ambiguous selection must not call a provider"
    );
    match world
        .catalog
        .resolve(ResolveRequest::new(CALLER, STORAGE_CAPABILITY))
    {
        Err(CatalogError::AmbiguousSelection {
            capability,
            candidates,
        }) => {
            assert_eq!(capability, STORAGE_CAPABILITY);
            assert_eq!(
                candidates,
                vec![LOCAL_PROVIDER.to_string(), MEMORY_PROVIDER.to_string()]
            );
        }
        other => panic!("expected an ambiguous selection, got {other:?}"),
    }
    // Pinning still works while the unpinned call is ambiguous.
    assert_eq!(read_range(&local, &a, 0, 2), b"01");

    // Structural vs caller-aware views: bob has no grant.
    let status = world
        .catalog
        .provider_status(MEMORY_PROVIDER, Some(&Viewer::new(CALLER)))
        .unwrap();
    assert_eq!(status.declaration.source, ProviderSource::Builtin);
    assert_eq!(status.capabilities.len(), 1);
    assert_eq!(status.capabilities[0].capability, STORAGE_CAPABILITY);
    assert_eq!(status.capabilities[0].version, STORAGE_CAPABILITY_VERSION);
    assert!(status.capabilities[0].callable);
    let bob = world
        .catalog
        .provider_status(MEMORY_PROVIDER, Some(&Viewer::new("user:bob")))
        .unwrap();
    assert!(!bob.capabilities[0].callable);
    assert_eq!(
        bob.capabilities[0].authorization,
        Some(AuthorizationDecision::Unknown)
    );
}

#[test]
fn revoking_a_grant_fails_the_next_call_without_reaching_the_provider() {
    let world = world();
    let a = MediaUri::Local(world.a.clone());
    let memory = world.memory_storage();

    assert_eq!(read_range(&memory, &a, 2, 3), b"234");
    let calls = world.memory.count();

    assert!(world
        .catalog
        .revoke_provider(CALLER, STORAGE_CAPABILITY, MEMORY_PROVIDER)
        .unwrap());
    assert_eq!(
        world
            .catalog
            .authorization_status(CALLER, STORAGE_CAPABILITY, Some(MEMORY_PROVIDER), None)
            .unwrap(),
        AuthorizationDecision::Unknown
    );

    let error = expect_kernel_error(memory.stat(&a), "stat after revoke");
    assert!(
        matches!(error, KernelError::PermissionDenied(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("unauthorized"), "{error}");
    let error = expect_kernel_error(memory.open_range(&a, 0, 3), "open_range after revoke");
    assert!(
        matches!(error, KernelError::PermissionDenied(_)),
        "{error:?}"
    );
    assert_eq!(
        world.memory.count(),
        calls,
        "an unauthorized call must not reach the provider"
    );

    // The other provider is unaffected.
    assert_eq!(read_range(&world.local_storage(), &a, 2, 3), b"234");

    // Re-granting provider-scoped access restores the sidecar-equivalent path.
    grant_provider(&world.catalog, MEMORY_PROVIDER);
    assert_eq!(read_range(&memory, &a, 2, 3), b"234");
    assert_eq!(world.memory.count(), calls + 1);

    // A caller that was never granted is denied.
    let bob = CatalogStorage::new(
        world.catalog.clone(),
        "user:bob",
        "memory",
        Selection::for_provider(MEMORY_PROVIDER),
    );
    let error = expect_kernel_error(bob.stat(&a), "bob stat");
    assert!(
        matches!(error, KernelError::PermissionDenied(_)),
        "{error:?}"
    );
    assert_eq!(world.memory.count(), calls + 1);

    // A capability-wide revoke blocks both providers.
    assert!(world.catalog.revoke(CALLER, STORAGE_CAPABILITY).unwrap());
    assert!(matches!(
        expect_kernel_error(world.local_storage().stat(&a), "local stat"),
        KernelError::PermissionDenied(_)
    ));
    assert!(matches!(
        expect_kernel_error(memory.stat(&a), "memory stat"),
        KernelError::PermissionDenied(_)
    ));
    assert_eq!(world.memory.count(), calls + 1);

    grant_provider(&world.catalog, LOCAL_PROVIDER);
    grant_provider(&world.catalog, MEMORY_PROVIDER);
    assert_eq!(read_range(&world.local_storage(), &a, 0, 2), b"01");
    assert_eq!(read_range(&memory, &a, 0, 2), b"01");
}

#[test]
fn disabled_failed_removed_unbound_and_dependent_providers_fail_while_local_stays_readable() {
    let world = world();
    let a = MediaUri::Local(world.a.clone());
    let root = MediaUri::Local(world.root.clone());
    let local = world.local_storage();
    let memory = world.memory_storage();

    // Disabled provider: fails without reaching the provider; local still works.
    world.catalog.disable(&world.memory_handle).unwrap();
    let calls = world.memory.count();
    let error = expect_kernel_error(memory.stat(&a), "disabled stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("disabled"), "{error}");
    assert_eq!(world.memory.count(), calls);
    assert_eq!(read_range(&local, &a, 0, 2), b"01");
    world.catalog.enable(&world.memory_handle).unwrap();
    assert_eq!(read_range(&memory, &a, 0, 2), b"01");

    // Failed provider: reported above; local remains readable.
    world
        .catalog
        .report_failure(&world.memory_handle, "memory backend down")
        .unwrap();
    let error = expect_kernel_error(memory.list(&root), "failed list");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("memory backend down"), "{error}");
    assert_eq!(read_range(&local, &a, 0, 2), b"01");
    world.catalog.enable(&world.memory_handle).unwrap();
    assert_eq!(memory.stat(&a).unwrap().size, 10);

    // Declaration-only provider (no binding).
    let declared_handle = world
        .catalog
        .declare(StorageProviderSpec::new("declared.storage", "1.0.0").declaration())
        .unwrap();
    grant_provider(&world.catalog, "declared.storage");
    let declared = CatalogStorage::new(
        world.catalog.clone(),
        CALLER,
        "declared",
        Selection::for_provider("declared.storage"),
    );
    let error = expect_kernel_error(declared.stat(&a), "declared stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("no callable binding"), "{error}");
    assert_eq!(read_range(&local, &a, 0, 2), b"01");
    let status = world
        .catalog
        .provider_status("declared.storage", None)
        .unwrap();
    assert_eq!(status.handle, declared_handle);
    assert_eq!(
        status.availability,
        localreel_capabilities::Availability::NotBound
    );
    assert!(!status.has_binding);

    // Replacement creates a new generation; the old handle is stale and the
    // selection route moves to the new provider without touching the old one.
    let replacement = Arc::new(
        MemoryStorage::new(&world.root)
            .dir(&world.sub)
            .file(&world.a, b"0123456789", Some(1))
            .file(&world.b, b"abcde", Some(2)),
    );
    let old_calls = world.memory.count();
    let new_handle = replace_storage_provider(
        &world.catalog,
        &world.memory_handle,
        StorageProviderSpec::new(MEMORY_PROVIDER, "1.0.1"),
        replacement.clone(),
    )
    .unwrap();
    assert!(new_handle.generation > world.memory_handle.generation);
    let stale = world
        .catalog
        .call(
            CallRequest::new(CALLER, STORAGE_CAPABILITY, STORAGE_OPERATION_STAT)
                .with_payload(json!({ "uri": uri_string(&world.a) }))
                .with_handle(world.memory_handle.clone()),
        )
        .unwrap_err();
    assert!(
        matches!(stale, CatalogError::StaleHandle { .. }),
        "{stale:?}"
    );
    assert_eq!(read_range(&memory, &a, 0, 2), b"01");
    assert_eq!(replacement.op_count(STORAGE_OPERATION_OPEN_RANGE), 1);
    assert_eq!(world.memory.count(), old_calls);
    let status = world
        .catalog
        .provider_status(MEMORY_PROVIDER, None)
        .unwrap();
    assert_eq!(status.handle, new_handle);
    assert_eq!(status.declaration.version, "1.0.1");

    // Removed provider: calls fail, diagnostics say removed, local still reads.
    world.catalog.remove(&new_handle).unwrap();
    let error = expect_kernel_error(memory.stat(&a), "removed stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("removed"), "{error}");
    assert!(matches!(
        world.catalog.provider_status(MEMORY_PROVIDER, None),
        Err(CatalogError::ProviderRemoved { .. })
    ));
    assert_eq!(read_range(&local, &a, 0, 2), b"01");

    // A provider whose required dependency is missing.
    let dependent_declaration = StorageProviderSpec::new("dependent.storage", "1.0.0")
        .declaration()
        .require("media.decode.h264", "^1.0.0");
    let dependent_storage: Arc<dyn Storage> =
        Arc::new(MemoryStorage::new(&world.root).file(&world.a, b"0123456789", None));
    world
        .catalog
        .register_bound(dependent_declaration, storage_binding(dependent_storage))
        .unwrap();
    grant_provider(&world.catalog, "dependent.storage");
    let dependent = CatalogStorage::new(
        world.catalog.clone(),
        CALLER,
        "dependent",
        Selection::for_provider("dependent.storage"),
    );
    let error = expect_kernel_error(dependent.stat(&a), "dependent stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("unsatisfied"), "{error}");
    assert_eq!(read_range(&local, &a, 0, 2), b"01");

    // A duplicate provider id is rejected, never silently overwritten.
    let duplicate = register_builtin_storage(
        &world.catalog,
        LOCAL_PROVIDER,
        "9.9.9",
        Arc::new(MemoryStorage::new(&world.root).file(&world.a, b"other", None)),
    )
    .unwrap_err();
    assert!(
        matches!(duplicate, CatalogError::ProviderExists { .. }),
        "{duplicate:?}"
    );
    assert_eq!(read_range(&local, &a, 0, 2), b"01");
}

#[test]
fn catalog_storage_maps_selection_configuration_and_panics() {
    // No provider at all: no candidate -> StorageUnavailable.
    let empty = CapabilityCatalog::new();
    let missing = CatalogStorage::new(
        empty,
        CALLER,
        "local",
        Selection::for_provider("missing.provider"),
    );
    let placeholder = MediaUri::Http("https://example.test/missing".into());
    let error = expect_kernel_error(missing.stat(&placeholder), "missing stat");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("not registered"), "{error}");

    let world = world();
    let a = MediaUri::Local(world.a.clone());

    // Version mismatch.
    let wrong_version = world.storage_with(
        "memory",
        Selection::for_provider(MEMORY_PROVIDER).with_version_range("^2.0.0"),
    );
    let error = expect_kernel_error(wrong_version.stat(&a), "version mismatch");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("version"), "{error}");

    // Role filter rejection.
    let wrong_role = world.storage_with(
        "memory",
        Selection::for_provider(MEMORY_PROVIDER).with_roles(["web"]),
    );
    let error = expect_kernel_error(wrong_role.stat(&a), "role rejection");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("role"), "{error}");

    // Platform filter rejection on a provider that declares platforms.
    let restricted = Arc::new(MemoryStorage::new(&world.root).file(&world.a, b"x", None));
    register_storage_provider(
        &world.catalog,
        StorageProviderSpec::new("restricted.storage", "1.0.0").with_platforms(["windows"]),
        restricted,
    )
    .unwrap();
    grant_provider(&world.catalog, "restricted.storage");
    let wrong_platform = world.storage_with(
        "restricted",
        Selection::for_provider("restricted.storage").with_platform("linux"),
    );
    let error = expect_kernel_error(wrong_platform.stat(&a), "platform rejection");
    assert!(
        matches!(error, KernelError::StorageUnavailable(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("platform"), "{error}");

    // Malformed selection (provider_id plus preferred) is a configuration error.
    let mut invalid_selection = Selection::for_provider(LOCAL_PROVIDER);
    invalid_selection.preferred = vec![MEMORY_PROVIDER.to_string()];
    let error = expect_kernel_error(
        world.storage_with("local", invalid_selection).stat(&a),
        "invalid selection",
    );
    assert!(matches!(error, KernelError::Storage(_)), "{error:?}");
    assert!(error.to_string().contains("invalid selection"), "{error}");

    // Invalid caller identity is a configuration error too.
    let bad_caller = CatalogStorage::new(
        world.catalog.clone(),
        " user:alice ",
        "memory",
        Selection::for_provider(MEMORY_PROVIDER),
    );
    let error = expect_kernel_error(bad_caller.stat(&a), "invalid caller");
    assert!(matches!(error, KernelError::Storage(_)), "{error:?}");
    assert!(error.to_string().contains("invalid caller"), "{error}");

    // A panicking provider is isolated by the catalog and reported as Storage.
    let panicking_storage = Arc::new(
        MemoryStorage::new(&world.root)
            .file(&world.a, b"0123456789", None)
            .panic_on(STORAGE_OPERATION_STAT),
    );
    world
        .catalog
        .register_bound(
            StorageProviderSpec::new("panic.provider", "1.0.0").declaration(),
            storage_binding(panicking_storage),
        )
        .unwrap();
    grant_provider(&world.catalog, "panic.provider");
    let panicking = CatalogStorage::new(
        world.catalog.clone(),
        CALLER,
        "panic",
        Selection::for_provider("panic.provider"),
    );
    let error = expect_kernel_error(panicking.stat(&a), "panicking provider");
    assert!(matches!(error, KernelError::Storage(_)), "{error:?}");
    assert!(error.to_string().contains("panicked"), "{error}");
    // The local provider is unaffected by the panicking provider.
    assert_eq!(read_range(&world.local_storage(), &a, 0, 2), b"01");

    // A panicking authorizer is isolated by the catalog too.
    let catalog = CapabilityCatalog::with_authorizer(Arc::new(PanickingAuthorizer));
    register_builtin_storage(
        &catalog,
        LOCAL_PROVIDER,
        "1.0.0",
        Arc::new(MemoryStorage::new(&world.root).file(&world.a, b"0123456789", None)),
    )
    .unwrap();
    let authorized = CatalogStorage::new(
        catalog,
        CALLER,
        "local",
        Selection::for_provider(LOCAL_PROVIDER),
    );
    let error = expect_kernel_error(authorized.stat(&a), "panicking authorizer");
    assert!(matches!(error, KernelError::Storage(_)), "{error:?}");
    assert!(error.to_string().contains("authorizer panicked"), "{error}");
}

#[test]
fn catalog_storage_does_not_touch_the_legacy_storage_registry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(&root).unwrap();
    let a = root.join("a.mp4");
    std::fs::write(&a, b"legacy").unwrap();

    let registry = StorageRegistry::new();
    let source = |kind: &str, uri: &str| Source {
        id: 1,
        uri: uri.to_string(),
        kind: kind.to_string(),
        enabled: true,
        created_at: 0,
        updated_at: 0,
        archived_at: None,
    };

    // The built-in local source resolves through the old registry exactly as before.
    let local = registry
        .for_source(&source("local", &root.to_string_lossy()))
        .unwrap();
    assert_eq!(local.stat(&MediaUri::Local(a.clone())).unwrap().size, 6);
    assert_eq!(
        read_range(local.as_ref(), &MediaUri::Local(a.clone()), 0, 6),
        b"legacy"
    );

    // A registered plugin kind resolves through the old registry by kind.
    let memory: Arc<dyn Storage> = Arc::new(MemoryStorage::new(&root).file(&a, b"legacy", Some(7)));
    registry.register("memory", memory.clone());
    let provider = registry
        .for_source(&source("memory", "memory://library"))
        .unwrap();
    assert_eq!(provider.stat(&MediaUri::Local(a.clone())).unwrap().size, 6);
    assert!(registry.unregister("memory"));
    assert!(registry
        .for_source(&source("memory", "memory://library"))
        .is_err());

    // Catalog registrations are invisible to the old registry.
    let catalog = CapabilityCatalog::new();
    register_builtin_storage(&catalog, MEMORY_PROVIDER, "1.0.0", memory).unwrap();
    assert!(!registry.has(MEMORY_PROVIDER));
    assert!(registry
        .for_source(&source(MEMORY_PROVIDER, "memory://library"))
        .is_err());

    // Old registry entries are invisible to a catalog that was not told about them.
    registry.register(
        "legacy.only",
        Arc::new(MemoryStorage::new(&root).file(&a, b"legacy", Some(7))),
    );
    assert!(registry.has("legacy.only"));
    let other = CapabilityCatalog::new();
    match other
        .resolve(ResolveRequest::new(CALLER, STORAGE_CAPABILITY).with_provider("legacy.only"))
    {
        Err(CatalogError::ProviderNotRegistered { provider_id }) => {
            assert_eq!(provider_id, "legacy.only");
        }
        result => panic!("expected ProviderNotRegistered, got {result:?}"),
    }
}
