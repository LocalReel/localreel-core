//! Read-only bridge from the legacy `Storage` contract to the embeddable
//! resource contract in `localreel-runtime`.
//!
//! [`StorageResourceProvider`] wraps an `Arc<dyn Storage>` and exposes single
//! resources through [`ResourceProvider`]. The mapping from a resource name to
//! a [`MediaUri`] is injected by the caller (a fallible resolver closure, an
//! infallible `MediaUri` builder, or a `MediaUri` constructor such as
//! `MediaUri::parse`). This crate never invents a default path, never reads
//! environment variables and never makes authorization decisions: the host
//! checks the injected policy on every operation.
//!
//! # Mapping
//!
//! - **`open`**: the resolver turns `name` into a `MediaUri`; `Storage::stat`
//!   is called once and must succeed. The stat size becomes
//!   [`ResourceSize::Known`] — a legacy `size == 0` is a real empty resource
//!   and is never guessed as `Unknown`. Directory entries (`is_dir == true`)
//!   are rejected with [`HostError::Unsupported`].
//! - **`info`**: `Known(size)` plus `Random`, taken from the snapshot recorded
//!   at `open`; the backend is not contacted again.
//! - **`read_at` / `read_chunk`**: half-open `[offset, offset + len)` reads
//!   against the recorded size. `offset + len` overflowing `u64` (with
//!   `len > 0`) is [`HostError::RangeOverflow`]; an offset past the end is
//!   [`HostError::RangeOutOfBounds`]; `offset == size` is an empty read with
//!   `eof == true` and does not touch the backend (the legacy "`start >= size`
//!   is empty" behavior at the boundary). A range crossing the end is clamped
//!   to `[offset, size)` and returned as a short read with `eof == true`.
//!   Otherwise the adapter reopens the range with
//!   `Storage::open_range(uri, offset, effective_len)` — where `effective_len`
//!   is `min(len, size - offset)` — and reads at most `effective_len` bytes,
//!   retrying `Interrupted` reads. A reader that ends early (for example a
//!   file that shrank after `stat`) yields a short chunk with `eof == true`.
//! - **`read_chunk` cancellation**: the [`CancelToken`] is checked before the
//!   backend is touched, between internal 64 KiB reads and after the read. A
//!   cancellation discards the bytes read so far and returns
//!   [`HostError::Cancelled`]; the handle is left to the host, which closes it
//!   and drops its lease (the provider itself never makes authorization or
//!   lease decisions).
//! - **`close`**: drops the in-memory handle record and returns whether it was
//!   open. No reader is kept between calls, so each read opens a fresh range
//!   reader. Later `read_at`/`read_chunk`/`info` calls for the closed handle
//!   report [`HostError::StaleResourceHandle`]; a second `close` returns
//!   `false`, and a forged generation cannot close or read the real handle.
//!
//! # Legacy behavior that is intentionally left untouched
//!
//! The legacy `Storage` trait, `LocalStorage`, `StorageRouter`, `MediaUri` and
//! the server routes/protocol are not modified. `LocalStorage::open_range`
//! still returns an empty reader for `start >= size` and clamps cross-tail
//! ranges. The new contract classifies `offset > size` as `RangeOutOfBounds`
//! (the host does the same before calling a provider); `offset == size` stays
//! an empty EOF read. Because the legacy trait has no out-of-bounds error
//! variant, the adapter performs that classification itself.
//!
//! Legacy `KernelError` values are mapped onto the [`HostError`] variants that
//! exist today: `NotFound` during `open` becomes [`HostError::UnknownResource`]
//! with the requested name; `StorageUnavailable`, `PermissionDenied`,
//! `NotFound` during a read, `Storage` and `Io` become
//! [`HostError::Unavailable`] with a context prefix. The `PermissionDenied`
//! case is a *storage backend* refusal (for example a path outside the
//! configured roots); it is reported as `Unavailable` rather than inventing a
//! host caller/capability pair, and host authorization remains the host's job.
//!
//! # Limits
//!
//! - A single blocking `Storage` call cannot be interrupted; cancellation is
//!   cooperative and observed at call boundaries and between internal 64 KiB
//!   reads.
//! - The size snapshot is taken at `open`: later growth is not observed and a
//!   shrink results in a short read with `eof == true`.
//! - Enumeration is not part of the runtime resource contract; `list`/`walk`
//!   stay on the legacy `Storage` trait.
//! - `PluginStorage` (`localreel-plugin`) implements `Storage`, so an
//!   `Arc<PluginStorage>` can be passed in as `Arc<dyn Storage>` without this
//!   crate depending on `localreel-plugin`. Legacy plugin protocol limits (no
//!   `Unknown` size, no cancellation, HTTP/stdio read semantics) are unchanged
//!   and are not exercised here.
//!
//! # Example
//!
//! ```no_run
//! use std::path::PathBuf;
//! use std::sync::Arc;
//!
//! use localreel_kernel::storage::{LocalStorage, MediaUri};
//! use localreel_resource_bridge::StorageResourceProvider;
//!
//! // The caller supplies both the storage root and the name -> MediaUri
//! // mapping; the bridge has no default path and reads no environment.
//! let storage = LocalStorage::new([PathBuf::from("/srv/media")]).unwrap();
//! let provider = StorageResourceProvider::new(
//!     Arc::new(storage),
//!     |name| Ok(MediaUri::Local(PathBuf::from("/srv/media").join(name))),
//! );
//! # let _ = provider;
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use localreel_kernel::error::{KernelError, Result as KernelResult};
use localreel_kernel::storage::{MediaUri, Storage};
use localreel_runtime::{
    CancelToken, HostError, ReadChunk, ResourceAccess, ResourceHandle, ResourceInfo,
    ResourceProvider, ResourceSize,
};

/// Handle generation issued by this provider.
const GENERATION: u32 = 1;

/// Internal read buffer; cancellation is checked between reads of this size.
const READ_BUFFER: usize = 64 * 1024;

/// Injected name resolver: maps a runtime resource name to a legacy URI.
type Resolver = Arc<dyn Fn(&str) -> KernelResult<MediaUri> + Send + Sync>;

/// One open resource: its identity, size snapshot and handle generation.
struct HandleEntry {
    generation: u32,
    uri: MediaUri,
    size: u64,
}

/// Read-only [`ResourceProvider`] over the legacy `Storage` trait.
///
/// The provider owns no readers and no files: `open` resolves the name and
/// snapshots `stat`, and every read reopens a bounded range through
/// `Storage::open_range`. See the crate documentation for the exact mapping,
/// error classification and limits.
///
/// Construction is explicit: the storage and the name resolution are supplied
/// by the caller. There is no default storage root, no default path and no
/// environment lookup.
pub struct StorageResourceProvider {
    storage: Arc<dyn Storage>,
    resolve: Resolver,
    handles: Mutex<HashMap<u64, Arc<HandleEntry>>>,
    next_id: AtomicU64,
}

impl StorageResourceProvider {
    /// Create a provider whose resource names are resolved to [`MediaUri`]s by
    /// a caller-supplied fallible closure.
    ///
    /// The closure receives the exact `name` passed to `open`. Its
    /// `KernelError` is mapped: `NotFound` becomes
    /// [`HostError::UnknownResource`] with the requested name, any other error
    /// becomes [`HostError::Unavailable`]. For the legacy URI syntax, pass
    /// [`MediaUri::parse`] directly.
    pub fn new(
        storage: Arc<dyn Storage>,
        resolve: impl Fn(&str) -> KernelResult<MediaUri> + Send + Sync + 'static,
    ) -> Self {
        Self {
            storage,
            resolve: Arc::new(resolve),
            handles: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
        }
    }

    /// Create a provider from an infallible `MediaUri` builder (for example a
    /// closure that joins a caller-chosen root with the resource name).
    pub fn with_uri_builder(
        storage: Arc<dyn Storage>,
        build: impl Fn(&str) -> MediaUri + Send + Sync + 'static,
    ) -> Self {
        Self::new(storage, move |name| Ok(build(name)))
    }

    /// Create a provider that resolves names with [`MediaUri::parse`].
    ///
    /// This is equivalent to `StorageResourceProvider::new(storage,
    /// MediaUri::parse)`: plain names become `MediaUri::Local` paths, `http(s)`
    /// and `s3` prefixes keep their legacy meaning, and names that
    /// `MediaUri::parse` rejects (empty, or an `s3://` URI without a bucket)
    /// are reported as [`HostError::Unavailable`] because resolution failed.
    pub fn with_uri_parser(storage: Arc<dyn Storage>) -> Self {
        Self::new(storage, MediaUri::parse)
    }

    /// Number of currently open handles (diagnostics and tests).
    pub fn open_handles(&self) -> usize {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Look up an open handle and clone its record, releasing the lock before
    /// any backend call. A forged generation is stale.
    fn entry(&self, handle: ResourceHandle) -> Result<Arc<HandleEntry>, HostError> {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&handle.id)
            .filter(|entry| entry.generation == handle.generation)
            .cloned()
            .ok_or(HostError::StaleResourceHandle)
    }

    /// Read `[offset, offset + len)` from an open entry, optionally observing
    /// a cooperative cancellation token. Returns the bytes and whether the
    /// resource end was reached.
    fn read_entry(
        &self,
        entry: &HandleEntry,
        offset: u64,
        len: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<(Vec<u8>, bool), HostError> {
        let effective = effective_length(entry.size, offset, len)?;
        if effective == 0 {
            // Empty read or read at exactly the recorded end: never touch the
            // backend. `eof` is true only when the offset is at the end.
            return Ok((Vec::new(), offset >= entry.size));
        }
        if let Some(token) = cancel {
            token.check()?;
        }
        let mut reader = self
            .storage
            .open_range(&entry.uri, offset, effective)
            .map_err(map_storage_error)?;
        let initial_capacity = usize::try_from(effective)
            .unwrap_or(usize::MAX)
            .min(READ_BUFFER);
        let mut bytes = Vec::with_capacity(initial_capacity);
        let mut buffer = vec![0u8; READ_BUFFER];
        loop {
            if let Some(token) = cancel {
                token.check()?;
            }
            let remaining = effective - bytes.len() as u64;
            if remaining == 0 {
                break;
            }
            let want = usize::try_from(remaining.min(READ_BUFFER as u64)).unwrap_or(READ_BUFFER);
            match reader.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(read) => bytes.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(HostError::Unavailable(format!(
                        "storage read failed: {error}"
                    )))
                }
            }
        }
        if let Some(token) = cancel {
            token.check()?;
        }
        let read = bytes.len() as u64;
        // `read <= effective <= size - offset`, so `offset + read` cannot
        // overflow and never passes the recorded end.
        let eof = read < effective || offset + read >= entry.size;
        Ok((bytes, eof))
    }
}

impl ResourceProvider for StorageResourceProvider {
    fn open(&self, name: &str) -> Result<ResourceHandle, HostError> {
        let uri = (self.resolve)(name).map_err(|error| map_resolve_error(name, error))?;
        let stat = self
            .storage
            .stat(&uri)
            .map_err(|error| map_open_error(name, error))?;
        if stat.is_dir {
            return Err(HostError::Unsupported(format!(
                "cannot open directory as a resource: {name}"
            )));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let entry = Arc::new(HandleEntry {
            generation: GENERATION,
            uri,
            size: stat.size,
        });
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, entry);
        Ok(ResourceHandle {
            id,
            generation: GENERATION,
        })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        let entry = self.entry(handle)?;
        let (bytes, _eof) = self.read_entry(&entry, offset, len, None)?;
        Ok(bytes)
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = handles
            .get(&handle.id)
            .is_some_and(|entry| entry.generation == handle.generation);
        if matches {
            handles.remove(&handle.id);
        }
        matches
    }

    fn info(&self, handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        let entry = self.entry(handle)?;
        Ok(ResourceInfo {
            size: ResourceSize::Known(entry.size),
            access: ResourceAccess::Random,
        })
    }

    fn read_chunk(
        &self,
        handle: ResourceHandle,
        offset: u64,
        len: u64,
        cancel: &CancelToken,
    ) -> Result<ReadChunk, HostError> {
        cancel.check()?;
        let entry = self.entry(handle)?;
        let (bytes, eof) = self.read_entry(&entry, offset, len, Some(cancel))?;
        Ok(ReadChunk { bytes, eof })
    }
}

/// Validate a half-open range against a known size and return the number of
/// bytes that may actually be read (`len` clamped to the remaining resource).
///
/// Overflow is rejected before the bounds check so that
/// `(offset, len) = (u64::MAX, 2)` is reported as an overflow rather than an
/// out-of-bounds read, matching the host's order. `offset == size` yields an
/// effective length of zero.
fn effective_length(size: u64, offset: u64, len: u64) -> Result<u64, HostError> {
    if len > 0 && offset.checked_add(len).is_none() {
        return Err(HostError::RangeOverflow { offset, len });
    }
    if offset > size {
        return Err(HostError::RangeOutOfBounds { offset, len, size });
    }
    Ok(len.min(size - offset))
}

/// Map a name-resolution failure. `NotFound` means the name does not identify
/// any resource; every other resolver failure means resolution itself could
/// not run.
fn map_resolve_error(name: &str, error: KernelError) -> HostError {
    match error {
        KernelError::NotFound(_) => HostError::UnknownResource(name.to_string()),
        other => HostError::Unavailable(format!("cannot resolve resource {name:?}: {other}")),
    }
}

/// Map a `Storage::stat` failure during `open`. A missing entry is an unknown
/// resource; everything else is an unavailable backend.
fn map_open_error(name: &str, error: KernelError) -> HostError {
    match error {
        KernelError::NotFound(_) => HostError::UnknownResource(name.to_string()),
        other => map_storage_error(other),
    }
}

/// Map a legacy `KernelError` from `stat`/`open_range`/reader I/O onto the
/// `HostError` variants available to a provider.
///
/// `HostError` intentionally has no storage-specific not-found variant; a
/// resource that vanished after `open` is reported as `Unavailable`. A
/// storage-level permission refusal is a backend failure, not host
/// authorization, so it is also `Unavailable` and the host policy is never
/// consulted here.
fn map_storage_error(error: KernelError) -> HostError {
    match error {
        KernelError::NotFound(message) => {
            HostError::Unavailable(format!("storage resource not found: {message}"))
        }
        KernelError::StorageUnavailable(message) => {
            HostError::Unavailable(format!("storage unavailable: {message}"))
        }
        KernelError::PermissionDenied(message) => {
            HostError::Unavailable(format!("storage access denied: {message}"))
        }
        KernelError::Storage(message) => {
            HostError::Unavailable(format!("storage error: {message}"))
        }
        KernelError::Io(error) => HostError::Unavailable(format!("storage I/O error: {error}")),
        other => HostError::Unavailable(format!("storage error: {other}")),
    }
}
