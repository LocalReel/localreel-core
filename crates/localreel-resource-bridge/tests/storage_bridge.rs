//! Integration tests for the legacy `Storage` -> runtime resource adapter.
//!
//! Every test uses an in-memory fake `Storage` implementing the real kernel
//! trait; no file, database, socket, process or real media library is touched.
//! The fake mimics `LocalStorage::open_range` semantics (`start >= size` is an
//! empty reader, cross-tail ranges are clamped) and records every backend call
//! so the tests can assert on the exact `open_range(uri, start, len)` requests.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use localreel_kernel::error::{KernelError, Result as KernelResult};
use localreel_kernel::storage::{FileStat, LocalStorage, MediaUri, Storage, StorageEntry};
use localreel_resource_bridge::StorageResourceProvider;
use localreel_runtime::{
    AuthorizationPolicy, CancelToken, CoreHost, EventSink, HostEnvironment, HostError, HostEvent,
    ReadChunk, ResourceAccess, ResourceHandle, ResourceInfo, ResourceProvider, ResourceSize,
    SystemClock,
};

// ---------------------------------------------------------------------------
// Deterministic sample data and fake legacy storage
// ---------------------------------------------------------------------------

/// Deterministic bytes: `bytes[i] = (i * 73 + 19) % 251`.
fn sample(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| ((index * 73 + 19) % 251) as u8)
        .collect()
}

fn local_uri(name: &str) -> MediaUri {
    MediaUri::Local(PathBuf::from(name))
}

/// The fake's resource key for a `MediaUri` (mirrors `MediaUri::to_uri` for the
/// variants the tests use, without touching the filesystem or environment).
fn uri_key(uri: &MediaUri) -> String {
    match uri {
        MediaUri::Local(path) => path.to_string_lossy().into_owned(),
        MediaUri::Http(url) => url.clone(),
        MediaUri::S3 { bucket, key } => format!("s3://{bucket}/{key}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Stat(String),
    OpenRange { key: String, start: u64, len: u64 },
    List(String),
    Walk(String),
}

fn stat_call(key: &str) -> Call {
    Call::Stat(key.to_string())
}

fn range_call(key: &str, start: u64, len: u64) -> Call {
    Call::OpenRange {
        key: key.to_string(),
        start,
        len,
    }
}

#[derive(Debug, Clone, Copy)]
enum FakeFailure {
    NotFound,
    StorageUnavailable,
    PermissionDenied,
    Storage,
    Io,
}

impl FakeFailure {
    fn kernel_error(self, key: &str) -> KernelError {
        match self {
            FakeFailure::NotFound => KernelError::NotFound(format!("missing {key}")),
            FakeFailure::StorageUnavailable => {
                KernelError::StorageUnavailable(format!("plugin is disabled for {key}"))
            }
            FakeFailure::PermissionDenied => {
                KernelError::PermissionDenied(format!("{key} is outside configured roots"))
            }
            FakeFailure::Storage => KernelError::Storage(format!("bad block reading {key}")),
            FakeFailure::Io => KernelError::Io(std::io::Error::other(format!(
                "disk exploded reading {key}"
            ))),
        }
    }
}

/// Tunable reader/range limits, used to simulate a shrinking file, chunked
/// delivery and a reader that fails part-way through a range.
#[derive(Default, Clone)]
struct FakeLimits {
    max_open_bytes: Option<usize>,
    max_read_bytes: Option<usize>,
    fail_after_bytes: Option<usize>,
}

#[derive(Clone)]
struct CancelPlan {
    token: CancelToken,
    after_reads: usize,
}

#[derive(Default)]
struct FakeInner {
    resources: Mutex<HashMap<String, Vec<u8>>>,
    directories: Mutex<HashSet<String>>,
    calls: Mutex<Vec<Call>>,
    stat_failure: Mutex<HashMap<String, FakeFailure>>,
    open_failure: Mutex<HashMap<String, FakeFailure>>,
    cancel_plan: Mutex<Option<CancelPlan>>,
    limits: Mutex<FakeLimits>,
    reader_reads: AtomicUsize,
    bytes_read: AtomicUsize,
}

/// In-memory fake of the kernel `Storage` trait.
///
/// Cloning shares the same state, so a test can keep one handle for assertions
/// and pass another into the bridge as `Arc<dyn Storage>`.
#[derive(Clone)]
struct FakeStorage {
    inner: Arc<FakeInner>,
}

impl FakeStorage {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeInner::default()),
        }
    }

    fn add(&self, name: &str, bytes: &[u8]) {
        self.add_uri(&local_uri(name), bytes);
    }

    fn add_uri(&self, uri: &MediaUri, bytes: &[u8]) {
        self.inner
            .resources
            .lock()
            .unwrap()
            .insert(uri_key(uri), bytes.to_vec());
    }

    fn add_dir(&self, name: &str) {
        self.inner
            .directories
            .lock()
            .unwrap()
            .insert(uri_key(&local_uri(name)));
    }

    fn fail_stat(&self, key: &str, failure: FakeFailure) {
        self.inner
            .stat_failure
            .lock()
            .unwrap()
            .insert(key.to_string(), failure);
    }

    fn fail_open_range(&self, key: &str, failure: FakeFailure) {
        self.inner
            .open_failure
            .lock()
            .unwrap()
            .insert(key.to_string(), failure);
    }

    fn clear_failures(&self) {
        self.inner.stat_failure.lock().unwrap().clear();
        self.inner.open_failure.lock().unwrap().clear();
    }

    /// Cancel `token` once the fake reader has completed `reads` read calls.
    fn cancel_after_reads(&self, token: CancelToken, reads: usize) {
        *self.inner.cancel_plan.lock().unwrap() = Some(CancelPlan {
            token,
            after_reads: reads,
        });
    }

    fn clear_cancel_plan(&self) {
        *self.inner.cancel_plan.lock().unwrap() = None;
    }

    fn limit_open_bytes(&self, limit: usize) {
        self.inner.limits.lock().unwrap().max_open_bytes = Some(limit);
    }

    fn limit_read_bytes_per_call(&self, limit: usize) {
        self.inner.limits.lock().unwrap().max_read_bytes = Some(limit);
    }

    fn fail_after_bytes(&self, limit: usize) {
        self.inner.limits.lock().unwrap().fail_after_bytes = Some(limit);
    }

    fn clear_reader_limits(&self) {
        *self.inner.limits.lock().unwrap() = FakeLimits::default();
    }

    fn reset_io_counters(&self) {
        self.inner.reader_reads.store(0, Ordering::SeqCst);
        self.inner.bytes_read.store(0, Ordering::SeqCst);
    }

    fn calls(&self) -> Vec<Call> {
        self.inner.calls.lock().unwrap().clone()
    }

    fn open_range_calls(&self) -> Vec<(String, u64, u64)> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::OpenRange { key, start, len } => Some((key, start, len)),
                _ => None,
            })
            .collect()
    }

    fn reader_reads(&self) -> usize {
        self.inner.reader_reads.load(Ordering::SeqCst)
    }

    fn bytes_read(&self) -> usize {
        self.inner.bytes_read.load(Ordering::SeqCst)
    }
}

/// Reader returned by [`FakeStorage::open_range`]: counts reads, optionally
/// limits each read, fails after a byte threshold, and can set a cancel token.
struct FakeReader {
    inner: Cursor<Vec<u8>>,
    storage: Arc<FakeInner>,
    cancel: Option<CancelPlan>,
    reads: usize,
}

impl Read for FakeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let limits = self.storage.limits.lock().unwrap().clone();
        if let Some(limit) = limits.fail_after_bytes {
            if self.storage.bytes_read.load(Ordering::SeqCst) >= limit {
                return Err(std::io::Error::other("backing read failed"));
            }
        }
        let max = limits
            .max_read_bytes
            .map_or(buf.len(), |limit| limit.min(buf.len()));
        let read = self.inner.read(&mut buf[..max])?;
        self.storage.bytes_read.fetch_add(read, Ordering::SeqCst);
        self.storage.reader_reads.fetch_add(1, Ordering::SeqCst);
        if let Some(plan) = &mut self.cancel {
            self.reads += 1;
            if self.reads >= plan.after_reads {
                plan.token.cancel();
            }
        }
        Ok(read)
    }
}

impl Storage for FakeStorage {
    fn kind(&self) -> &'static str {
        "fake"
    }

    fn stat(&self, uri: &MediaUri) -> KernelResult<FileStat> {
        let key = uri_key(uri);
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(Call::Stat(key.clone()));
        let failure = self.inner.stat_failure.lock().unwrap().get(&key).copied();
        if let Some(failure) = failure {
            return Err(failure.kernel_error(&key));
        }
        if self.inner.directories.lock().unwrap().contains(&key) {
            return Ok(FileStat {
                size: 0,
                modified: None,
                is_dir: true,
            });
        }
        match self.inner.resources.lock().unwrap().get(&key) {
            Some(bytes) => Ok(FileStat {
                size: bytes.len() as u64,
                modified: None,
                is_dir: false,
            }),
            None => Err(KernelError::NotFound(format!("missing {key}"))),
        }
    }

    fn list(&self, uri: &MediaUri) -> KernelResult<Vec<StorageEntry>> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(Call::List(uri_key(uri)));
        Ok(Vec::new())
    }

    fn open_range(
        &self,
        uri: &MediaUri,
        start: u64,
        len: u64,
    ) -> KernelResult<Box<dyn Read + Send>> {
        let key = uri_key(uri);
        self.inner.calls.lock().unwrap().push(Call::OpenRange {
            key: key.clone(),
            start,
            len,
        });
        let failure = self.inner.open_failure.lock().unwrap().get(&key).copied();
        if let Some(failure) = failure {
            return Err(failure.kernel_error(&key));
        }
        let Some(bytes) = self.inner.resources.lock().unwrap().get(&key).cloned() else {
            return Err(KernelError::NotFound(format!("missing {key}")));
        };
        // Same shape as LocalStorage::open_range: start >= size is empty,
        // cross-tail ranges are clamped.
        let size = bytes.len() as u64;
        let mut slice = if start >= size {
            Vec::new()
        } else {
            let available = size - start;
            let end = start + len.min(available);
            bytes[start as usize..end as usize].to_vec()
        };
        if let Some(limit) = self.inner.limits.lock().unwrap().max_open_bytes {
            slice.truncate(limit);
        }
        let cancel = self.inner.cancel_plan.lock().unwrap().clone();
        Ok(Box::new(FakeReader {
            inner: Cursor::new(slice),
            storage: Arc::clone(&self.inner),
            cancel,
            reads: 0,
        }))
    }

    fn walk(
        &self,
        root: &MediaUri,
    ) -> KernelResult<Box<dyn Iterator<Item = KernelResult<StorageEntry>> + Send>> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(Call::Walk(uri_key(root)));
        Ok(Box::new(std::iter::empty()))
    }
}

fn provider(fake: &FakeStorage) -> StorageResourceProvider {
    StorageResourceProvider::new(Arc::new(fake.clone()), |name| Ok(local_uri(name)))
}

// ---------------------------------------------------------------------------
// Minimal host doubles for the end-to-end case
// ---------------------------------------------------------------------------

struct AllowAllPolicy;

impl AuthorizationPolicy for AllowAllPolicy {
    fn check(&self, _caller: &str, _capability: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn grant(&self, _caller: &str, _capability: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn revoke(&self, _caller: &str, _capability: &str) -> Result<(), HostError> {
        Ok(())
    }
}

struct NoEvents;

impl EventSink for NoEvents {
    fn emit(&self, _event: HostEvent) {}
}

fn host_with(provider: &Arc<StorageResourceProvider>) -> CoreHost {
    let resources: Arc<dyn ResourceProvider> = provider.clone();
    CoreHost::new(HostEnvironment::new(
        Arc::new(SystemClock),
        Arc::new(AllowAllPolicy),
        Arc::new(NoEvents),
        resources,
    ))
}

// ---------------------------------------------------------------------------
// open / info
// ---------------------------------------------------------------------------

#[test]
fn open_and_info_report_known_size_and_random_access() {
    let fake = FakeStorage::new();
    fake.add("clip", &sample(10));
    let provider = provider(&fake);
    assert_eq!(provider.open_handles(), 0);

    let handle = provider.open("clip").unwrap();
    assert_eq!(provider.open_handles(), 1);
    assert_eq!(fake.calls(), vec![stat_call("clip")]);

    assert_eq!(
        provider.info(handle).unwrap(),
        ResourceInfo {
            size: ResourceSize::Known(10),
            access: ResourceAccess::Random,
        }
    );
    // info comes from the snapshot recorded at open; the backend is not
    // re-stat'ed and no range is opened.
    assert_eq!(fake.calls(), vec![stat_call("clip")]);
    assert_eq!(fake.open_range_calls(), Vec::<(String, u64, u64)>::new());

    assert!(provider.close(handle));
    assert_eq!(provider.open_handles(), 0);
}

#[test]
fn empty_resource_is_known_zero_not_unknown() {
    let fake = FakeStorage::new();
    fake.add("empty", &[]);
    let provider = provider(&fake);
    let handle = provider.open("empty").unwrap();
    let token = CancelToken::new();

    // Legacy size == 0 is a real empty resource, never "unknown".
    assert_eq!(
        provider.info(handle).unwrap(),
        ResourceInfo {
            size: ResourceSize::Known(0),
            access: ResourceAccess::Random,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 0, 0, &token).unwrap(),
        ReadChunk {
            bytes: Vec::new(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 0, 5, &token).unwrap(),
        ReadChunk {
            bytes: Vec::new(),
            eof: true,
        }
    );
    assert_eq!(provider.read_at(handle, 0, 5).unwrap(), Vec::<u8>::new());
    assert_eq!(
        provider.read_chunk(handle, 1, 1, &token).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 1,
            len: 1,
            size: 0,
        }
    );

    // Empty/at-end reads never call the backend; no enumeration either.
    assert_eq!(fake.calls(), vec![stat_call("empty")]);
    assert_eq!(provider.open_handles(), 1);
}

// ---------------------------------------------------------------------------
// range mapping
// ---------------------------------------------------------------------------

#[test]
fn first_byte_and_exact_range_reads() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    assert_eq!(
        provider.read_chunk(handle, 0, 1, &token).unwrap(),
        ReadChunk {
            bytes: vec![data[0]],
            eof: false,
        }
    );
    assert_eq!(provider.read_at(handle, 0, 1).unwrap(), vec![data[0]]);
    assert_eq!(
        provider.read_chunk(handle, 2, 3, &token).unwrap(),
        ReadChunk {
            bytes: data[2..5].to_vec(),
            eof: false,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 0, 10, &token).unwrap(),
        ReadChunk {
            bytes: data.clone(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 7, 3, &token).unwrap(),
        ReadChunk {
            bytes: data[7..10].to_vec(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 9, 1, &token).unwrap(),
        ReadChunk {
            bytes: vec![data[9]],
            eof: true,
        }
    );

    assert_eq!(
        fake.calls()[1..].to_vec(),
        vec![
            range_call("clip", 0, 1),
            range_call("clip", 0, 1),
            range_call("clip", 2, 3),
            range_call("clip", 0, 10),
            range_call("clip", 7, 3),
            range_call("clip", 9, 1),
        ]
    );
}

#[test]
fn cross_tail_range_returns_short_read_and_clamps_open_range() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    // Requested [7, 15) on a 10-byte resource: short read [7, 10) + eof.
    assert_eq!(
        provider.read_chunk(handle, 7, 8, &token).unwrap(),
        ReadChunk {
            bytes: data[7..10].to_vec(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_at(handle, 7, 8).unwrap(),
        data[7..10].to_vec()
    );

    // The legacy range is reopened with the clamped effective length (3),
    // not with the requested 8.
    assert_eq!(
        fake.calls(),
        vec![
            stat_call("clip"),
            range_call("clip", 7, 3),
            range_call("clip", 7, 3),
        ]
    );
}

#[test]
fn short_reader_maps_to_eof() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    // A reader that ends before the recorded size (for example a file that
    // shrank after stat) yields a short chunk with eof = true.
    fake.limit_open_bytes(4);
    assert_eq!(
        provider.read_chunk(handle, 0, 10, &token).unwrap(),
        ReadChunk {
            bytes: data[..4].to_vec(),
            eof: true,
        }
    );
    assert_eq!(provider.read_at(handle, 0, 10).unwrap(), data[..4].to_vec());

    assert_eq!(
        fake.open_range_calls(),
        vec![("clip".to_string(), 0, 10), ("clip".to_string(), 0, 10),]
    );
}

#[test]
fn start_at_size_is_empty_and_past_size_is_out_of_bounds() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    // offset == size keeps the legacy "start >= size is empty" boundary.
    assert_eq!(
        provider.read_chunk(handle, 10, 5, &token).unwrap(),
        ReadChunk {
            bytes: Vec::new(),
            eof: true,
        }
    );
    assert_eq!(provider.read_at(handle, 10, 5).unwrap(), Vec::<u8>::new());
    assert_eq!(
        provider.read_chunk(handle, 10, 0, &token).unwrap(),
        ReadChunk {
            bytes: Vec::new(),
            eof: true,
        }
    );

    // offset > size is classified as RangeOutOfBounds by the new contract.
    assert_eq!(
        provider.read_chunk(handle, 11, 1, &token).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 11,
            len: 1,
            size: 10,
        }
    );
    assert_eq!(
        provider.read_at(handle, 11, 1).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 11,
            len: 1,
            size: 10,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 11, 0, &token).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 11,
            len: 0,
            size: 10,
        }
    );
    assert_eq!(
        provider.read_at(handle, 18, 3).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 18,
            len: 3,
            size: 10,
        }
    );

    // None of the empty/at-end/out-of-bounds cases calls open_range.
    assert_eq!(fake.calls(), vec![stat_call("clip")]);
}

#[test]
fn overflow_is_rejected_before_bounds() {
    let fake = FakeStorage::new();
    fake.add("clip", &sample(10));
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    // Overflow wins even when the offset is also past the end (host order).
    assert_eq!(
        provider
            .read_chunk(handle, u64::MAX, 2, &token)
            .unwrap_err(),
        HostError::RangeOverflow {
            offset: u64::MAX,
            len: 2,
        }
    );
    assert_eq!(
        provider.read_at(handle, u64::MAX - 1, 8).unwrap_err(),
        HostError::RangeOverflow {
            offset: u64::MAX - 1,
            len: 8,
        }
    );
    // In-bounds offset with an overflowing length.
    assert_eq!(
        provider
            .read_chunk(handle, 5, u64::MAX, &token)
            .unwrap_err(),
        HostError::RangeOverflow {
            offset: 5,
            len: u64::MAX,
        }
    );
    // len == 0 does not overflow; it is judged as a plain out-of-bounds read.
    assert_eq!(
        provider
            .read_chunk(handle, u64::MAX, 0, &token)
            .unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: u64::MAX,
            len: 0,
            size: 10,
        }
    );

    assert_eq!(fake.calls(), vec![stat_call("clip")]);
}

// ---------------------------------------------------------------------------
// handle lifetime
// ---------------------------------------------------------------------------

#[test]
fn close_releases_handle_and_stale_handles_stay_stable() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    assert_eq!(provider.open_handles(), 1);
    assert!(provider.close(handle));
    assert_eq!(provider.open_handles(), 0);
    assert!(!provider.close(handle), "second close must return false");

    // Every operation on the released handle reports the same stale error.
    assert_eq!(
        provider.read_at(handle, 0, 1).unwrap_err(),
        HostError::StaleResourceHandle
    );
    assert_eq!(
        provider.read_chunk(handle, 0, 1, &token).unwrap_err(),
        HostError::StaleResourceHandle
    );
    assert_eq!(
        provider.info(handle).unwrap_err(),
        HostError::StaleResourceHandle
    );
    assert!(!provider.close(handle));

    // Reopening issues a fresh identity; the old handle does not alias it.
    let reopened = provider.open("clip").unwrap();
    assert_ne!(reopened.id, handle.id);
    assert_eq!(
        provider.read_chunk(reopened, 0, 2, &token).unwrap(),
        ReadChunk {
            bytes: data[..2].to_vec(),
            eof: false,
        }
    );
    assert_eq!(
        provider.read_at(handle, 0, 1).unwrap_err(),
        HostError::StaleResourceHandle
    );
    assert_eq!(fake.open_range_calls().len(), 1);
    assert!(provider.close(reopened));
    assert_eq!(provider.open_handles(), 0);
}

#[test]
fn forged_generations_are_stale_and_do_not_disturb_real_handles() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    for forged in [
        ResourceHandle {
            id: handle.id,
            generation: handle.generation + 1,
        },
        ResourceHandle {
            id: handle.id,
            generation: 0,
        },
        ResourceHandle {
            id: handle.id.wrapping_add(999),
            generation: handle.generation,
        },
    ] {
        assert_eq!(
            provider.info(forged).unwrap_err(),
            HostError::StaleResourceHandle
        );
        assert_eq!(
            provider.read_at(forged, 0, 1).unwrap_err(),
            HostError::StaleResourceHandle
        );
        assert_eq!(
            provider.read_chunk(forged, 0, 1, &token).unwrap_err(),
            HostError::StaleResourceHandle
        );
        assert!(!provider.close(forged));
    }

    // The forged close attempts left the real handle untouched.
    assert_eq!(provider.open_handles(), 1);
    assert_eq!(
        provider.info(handle).unwrap(),
        ResourceInfo {
            size: ResourceSize::Known(10),
            access: ResourceAccess::Random,
        }
    );
    assert_eq!(provider.read_at(handle, 0, 1).unwrap(), vec![data[0]]);
    assert_eq!(fake.open_range_calls(), vec![("clip".to_string(), 0, 1)]);
    assert!(provider.close(handle));
}

#[test]
fn multiple_handles_are_isolated() {
    let alpha = sample(5);
    let beta = b"HELLO-WORLD".to_vec();
    let fake = FakeStorage::new();
    fake.add("alpha", &alpha);
    fake.add("beta", &beta);
    let provider = provider(&fake);
    let token = CancelToken::new();

    let first = provider.open("alpha").unwrap();
    let second = provider.open("alpha").unwrap();
    let other = provider.open("beta").unwrap();
    assert_ne!(first.id, second.id);
    assert_ne!(first.id, other.id);
    assert_eq!(
        fake.calls(),
        vec![stat_call("alpha"), stat_call("alpha"), stat_call("beta")]
    );
    assert_eq!(provider.open_handles(), 3);

    // Each handle reads its own resolved URI and range.
    assert_eq!(
        provider.read_chunk(first, 0, 5, &token).unwrap(),
        ReadChunk {
            bytes: alpha.clone(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_chunk(second, 1, 2, &token).unwrap(),
        ReadChunk {
            bytes: alpha[1..3].to_vec(),
            eof: false,
        }
    );
    assert_eq!(
        provider.read_chunk(other, 0, 11, &token).unwrap(),
        ReadChunk {
            bytes: beta.clone(),
            eof: true,
        }
    );

    // Closing one handle does not affect the others.
    assert!(provider.close(first));
    assert_eq!(provider.open_handles(), 2);
    assert_eq!(
        provider.read_at(first, 0, 1).unwrap_err(),
        HostError::StaleResourceHandle
    );
    assert_eq!(
        provider.read_chunk(second, 0, 5, &token).unwrap().bytes,
        alpha
    );
    assert_eq!(
        provider.read_chunk(other, 6, 5, &token).unwrap().bytes,
        beta[6..11]
    );
    assert_eq!(provider.info(other).unwrap().size, ResourceSize::Known(11));

    assert_eq!(
        fake.calls(),
        vec![
            stat_call("alpha"),
            stat_call("alpha"),
            stat_call("beta"),
            range_call("alpha", 0, 5),
            range_call("alpha", 1, 2),
            range_call("beta", 0, 11),
            range_call("alpha", 0, 5),
            range_call("beta", 6, 5),
        ]
    );

    assert!(provider.close(other));
    assert!(provider.close(second));
    assert_eq!(provider.open_handles(), 0);
}

// ---------------------------------------------------------------------------
// name resolution
// ---------------------------------------------------------------------------

#[test]
fn name_resolution_errors_are_mapped() {
    let fake = FakeStorage::new();
    fake.add("valid", b"ok");
    let seen_names = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorder = Arc::clone(&seen_names);
    let provider = StorageResourceProvider::new(Arc::new(fake.clone()), move |name: &str| {
        recorder.lock().unwrap().push(name.to_string());
        match name {
            "missing" => Err(KernelError::NotFound("no media row".into())),
            "offline" => Err(KernelError::StorageUnavailable("index is down".into())),
            "broken" => Err(KernelError::InvalidInput("empty uri".into())),
            other => Ok(local_uri(other)),
        }
    });

    // NotFound from the resolver means the name is unknown.
    assert_eq!(
        provider.open("missing").unwrap_err(),
        HostError::UnknownResource("missing".to_string())
    );
    match provider.open("offline").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(detail.contains("index is down"), "{detail}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    match provider.open("broken").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(detail.contains("empty uri"), "{detail}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }

    // The resolver sees the exact requested names; failed resolution never
    // reaches the storage backend or creates a handle.
    assert_eq!(
        *seen_names.lock().unwrap(),
        vec!["missing", "offline", "broken"]
    );
    assert_eq!(fake.calls(), Vec::<Call>::new());
    assert_eq!(provider.open_handles(), 0);

    // A later valid name still resolves normally.
    let handle = provider.open("valid").unwrap();
    assert_eq!(provider.read_at(handle, 0, 2).unwrap(), b"ok");
    assert_eq!(
        fake.calls(),
        vec![stat_call("valid"), range_call("valid", 0, 2)]
    );
    assert_eq!(
        *seen_names.lock().unwrap(),
        vec!["missing", "offline", "broken", "valid"]
    );
}

#[test]
fn uri_constructors_inject_name_resolution() {
    // Infallible builder: the caller decides the name -> URI mapping.
    let fake = FakeStorage::new();
    fake.add_uri(&MediaUri::Http("https://cdn.test/a.bin".into()), b"http");
    let built = StorageResourceProvider::with_uri_builder(Arc::new(fake.clone()), |name| {
        MediaUri::Http(format!("https://cdn.test/{name}"))
    });
    let handle = built.open("a.bin").unwrap();
    assert_eq!(built.read_at(handle, 0, 4).unwrap(), b"http");
    assert_eq!(
        fake.calls(),
        vec![
            stat_call("https://cdn.test/a.bin"),
            range_call("https://cdn.test/a.bin", 0, 4),
        ]
    );

    // The legacy MediaUri::parse constructor can be injected directly.
    let fake = FakeStorage::new();
    fake.add("plain-name", b"local");
    fake.add_uri(&MediaUri::Http("http://example.test/x".into()), b"remote");
    let parsed = StorageResourceProvider::new(Arc::new(fake.clone()), MediaUri::parse);
    let local_handle = parsed.open("plain-name").unwrap();
    assert_eq!(parsed.read_at(local_handle, 0, 5).unwrap(), b"local");
    let remote_handle = parsed.open("http://example.test/x").unwrap();
    assert_eq!(
        parsed
            .read_chunk(remote_handle, 0, 6, &CancelToken::new())
            .unwrap(),
        ReadChunk {
            bytes: b"remote".to_vec(),
            eof: true,
        }
    );
    // Names that MediaUri::parse rejects fail resolution before stat.
    match parsed.open("").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(detail.contains("cannot resolve resource"), "{detail}");
            assert!(detail.contains("must not be empty"), "{detail}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    match parsed.open("s3://").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(detail.contains("s3 uri requires a bucket"), "{detail}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }

    // with_uri_parser is the same parser-based constructor.
    let fake = FakeStorage::new();
    fake.add("clip", b"parsed");
    let via_parser = StorageResourceProvider::with_uri_parser(Arc::new(fake.clone()));
    let handle = via_parser.open("clip").unwrap();
    assert_eq!(via_parser.read_at(handle, 0, 6).unwrap(), b"parsed");
}

// ---------------------------------------------------------------------------
// backend error mapping
// ---------------------------------------------------------------------------

#[test]
fn stat_errors_during_open_are_mapped() {
    let fake = FakeStorage::new();
    fake.add("ok", b"abc");
    fake.fail_stat("gone", FakeFailure::NotFound);
    fake.fail_stat("offline", FakeFailure::StorageUnavailable);
    fake.fail_stat("denied", FakeFailure::PermissionDenied);
    fake.fail_stat("broken", FakeFailure::Storage);
    fake.fail_stat("io", FakeFailure::Io);
    let provider = provider(&fake);

    // A missing resource is an unknown name.
    assert_eq!(
        provider.open("gone").unwrap_err(),
        HostError::UnknownResource("gone".to_string())
    );
    // Everything else is an unavailable backend; a storage-level refusal is
    // not host authorization and is not reported as PermissionDenied.
    match provider.open("offline").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage unavailable") && detail.contains("plugin is disabled"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    match provider.open("denied").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage access denied")
                    && detail.contains("outside configured roots"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    match provider.open("broken").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage error") && detail.contains("bad block"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    match provider.open("io").unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage I/O error") && detail.contains("disk exploded"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }

    assert_eq!(provider.open_handles(), 0);
    assert_eq!(
        fake.calls(),
        vec![
            stat_call("gone"),
            stat_call("offline"),
            stat_call("denied"),
            stat_call("broken"),
            stat_call("io"),
        ]
    );

    // Failed opens leave no handle behind; a later open of a valid name works.
    let handle = provider.open("ok").unwrap();
    assert_eq!(provider.read_at(handle, 0, 3).unwrap(), b"abc");
}

#[test]
fn open_range_and_reader_errors_are_mapped() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();
    let token = CancelToken::new();

    fake.fail_open_range("clip", FakeFailure::StorageUnavailable);
    match provider.read_chunk(handle, 0, 4, &token).unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage unavailable") && detail.contains("plugin is disabled"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    // A backend read failure does not invalidate the open handle.
    fake.clear_failures();
    assert_eq!(
        provider.read_chunk(handle, 0, 4, &token).unwrap().bytes,
        data[..4]
    );
    assert_eq!(provider.info(handle).unwrap().size, ResourceSize::Known(10));

    fake.fail_open_range("clip", FakeFailure::NotFound);
    match provider.read_at(handle, 0, 4).unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(detail.contains("storage resource not found"), "{detail}");
            assert!(detail.contains("missing clip"), "{detail}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    fake.fail_open_range("clip", FakeFailure::PermissionDenied);
    match provider.read_at(handle, 0, 4).unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(detail.contains("storage access denied"), "{detail}");
            assert!(detail.contains("outside configured roots"), "{detail}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    fake.fail_open_range("clip", FakeFailure::Storage);
    match provider.read_at(handle, 0, 4).unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage error") && detail.contains("bad block"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    fake.fail_open_range("clip", FakeFailure::Io);
    match provider.read_at(handle, 0, 4).unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage I/O error") && detail.contains("disk exploded"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }

    // A reader failing mid-range is reported as Unavailable, not as a short
    // EOF chunk: 2 bytes per read, error after 4 bytes consumed.
    fake.clear_failures();
    fake.limit_read_bytes_per_call(2);
    fake.fail_after_bytes(4);
    match provider.read_chunk(handle, 0, 10, &token).unwrap_err() {
        HostError::Unavailable(detail) => {
            assert!(
                detail.contains("storage read failed") && detail.contains("backing read failed"),
                "{detail}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    fake.clear_reader_limits();
    assert_eq!(
        provider.read_chunk(handle, 0, 10, &token).unwrap(),
        ReadChunk {
            bytes: data,
            eof: true,
        }
    );
    assert_eq!(provider.open_handles(), 1);
    assert!(provider.close(handle));
}

#[test]
fn real_local_storage_round_trip_keeps_legacy_layer_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("clip.bin");
    let data = sample(10);
    std::fs::write(&file, &data).unwrap();
    let root = dir.path().to_path_buf();

    // Real legacy LocalStorage behind the bridge; the caller supplies the
    // root through the resolver (the bridge has no default path).
    let storage = LocalStorage::new([root.clone()]).unwrap();
    let resolver_root = root.clone();
    let provider = StorageResourceProvider::new(Arc::new(storage), move |name| {
        Ok(MediaUri::Local(resolver_root.join(name)))
    });
    let handle = provider.open("clip.bin").unwrap();
    let token = CancelToken::new();
    assert_eq!(
        provider.info(handle).unwrap(),
        ResourceInfo {
            size: ResourceSize::Known(10),
            access: ResourceAccess::Random,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 0, 1, &token).unwrap(),
        ReadChunk {
            bytes: vec![data[0]],
            eof: false,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 7, 8, &token).unwrap(),
        ReadChunk {
            bytes: data[7..10].to_vec(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_chunk(handle, 10, 4, &token).unwrap(),
        ReadChunk {
            bytes: Vec::new(),
            eof: true,
        }
    );
    assert_eq!(
        provider.read_at(handle, 11, 1).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 11,
            len: 1,
            size: 10,
        }
    );
    assert!(provider.close(handle));

    // The legacy layer itself is unchanged: LocalStorage::open_range still
    // returns an empty reader for start >= size (including start > size) and
    // a clamped short reader for a cross-tail range.
    let uri = MediaUri::Local(file);
    let legacy = LocalStorage::new([root]).unwrap();
    for (start, len) in [(10u64, 5u64), (11, 1), (u64::MAX, 2)] {
        let mut reader = legacy.open_range(&uri, start, len).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert!(
            bytes.is_empty(),
            "start={start} must stay empty at the old layer"
        );
    }
    let mut reader = legacy.open_range(&uri, 7, 8).unwrap();
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(
        bytes,
        data[7..10],
        "cross-tail stays a short read at the old layer"
    );
}

#[test]
fn directory_entries_are_rejected_as_resources() {
    let fake = FakeStorage::new();
    fake.add_dir("folder");
    let provider = provider(&fake);
    match provider.open("folder").unwrap_err() {
        HostError::Unsupported(detail) => {
            assert!(detail.contains("directory"), "{detail}");
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert_eq!(provider.open_handles(), 0);
    assert_eq!(fake.calls(), vec![stat_call("folder")]);
    assert_eq!(fake.open_range_calls(), Vec::<(String, u64, u64)>::new());
}

// ---------------------------------------------------------------------------
// cancellation
// ---------------------------------------------------------------------------

#[test]
fn read_chunk_observes_cancellation_before_during_and_after_reads() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = provider(&fake);
    let handle = provider.open("clip").unwrap();

    // Pre-cancelled: rejected before the backend is touched.
    let pre = CancelToken::new();
    pre.cancel();
    assert_eq!(
        provider.read_chunk(handle, 0, 4, &pre).unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(fake.calls(), vec![stat_call("clip")]);

    // Cancel observed between internal reads: the fake delivers 1 byte per
    // read and cancels the token on the first read; the bridge stops before
    // reading the remaining 9 bytes and discards the byte it did read.
    fake.reset_io_counters();
    let between = CancelToken::new();
    fake.limit_read_bytes_per_call(1);
    fake.cancel_after_reads(between.clone(), 1);
    assert_eq!(
        provider.read_chunk(handle, 0, 10, &between).unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(fake.reader_reads(), 1);
    assert_eq!(fake.bytes_read(), 1);
    assert_eq!(fake.open_range_calls(), vec![("clip".to_string(), 0, 10)]);
    // The provider leaves cleanup to the host, which owns the lease: the
    // handle is still open until the host closes it.
    assert_eq!(provider.open_handles(), 1);

    // Cancel observed after the whole range was read: bytes are discarded and
    // the call still reports Cancelled.
    fake.clear_cancel_plan();
    fake.clear_reader_limits();
    fake.reset_io_counters();
    let after = CancelToken::new();
    fake.cancel_after_reads(after.clone(), 1);
    assert_eq!(
        provider.read_chunk(handle, 0, 10, &after).unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(fake.bytes_read(), 10);
    assert_eq!(provider.open_handles(), 1);

    // Cancellation is not sticky: a fresh token reads the full range.
    fake.clear_cancel_plan();
    fake.reset_io_counters();
    assert_eq!(
        provider
            .read_chunk(handle, 0, 10, &CancelToken::new())
            .unwrap(),
        ReadChunk {
            bytes: data,
            eof: true,
        }
    );
    assert_eq!(fake.bytes_read(), 10);
    assert!(provider.close(handle));
}

// ---------------------------------------------------------------------------
// CoreHost v2 + legacy path end-to-end
// ---------------------------------------------------------------------------

#[test]
fn core_host_v2_and_legacy_methods_work_through_the_bridge() {
    let data = sample(10);
    let fake = FakeStorage::new();
    fake.add("clip", &data);
    let provider = Arc::new(provider(&fake));
    let mut host = host_with(&provider);
    let token = CancelToken::new();
    let caller = "alice";
    let cap = "media.read";

    // v2 open: info comes from the bridge's stat snapshot.
    let opened = host.open_resource_v2(caller, cap, "clip", &token).unwrap();
    assert_eq!(
        opened.info,
        ResourceInfo {
            size: ResourceSize::Known(10),
            access: ResourceAccess::Random,
        }
    );
    let handle = opened.handle;

    // v2 cursor: next(4) reads [0,4), random chunk(2,3) moves the cursor to 5,
    // next(5) reads [5,10) and reports eof.
    assert_eq!(
        host.read_resource_next(caller, cap, handle, 4, &token)
            .unwrap(),
        ReadChunk {
            bytes: data[0..4].to_vec(),
            eof: false,
        }
    );
    assert_eq!(
        host.read_resource_chunk(caller, cap, handle, 2, 3, &token)
            .unwrap(),
        ReadChunk {
            bytes: data[2..5].to_vec(),
            eof: false,
        }
    );
    assert_eq!(
        host.read_resource_next(caller, cap, handle, 5, &token)
            .unwrap(),
        ReadChunk {
            bytes: data[5..10].to_vec(),
            eof: true,
        }
    );

    // Known-size host rules: cross-tail is clamped by the host, at-end and
    // out-of-bounds never reach the provider.
    assert_eq!(
        host.read_resource_chunk(caller, cap, handle, 7, 8, &token)
            .unwrap(),
        ReadChunk {
            bytes: data[7..10].to_vec(),
            eof: true,
        }
    );
    assert_eq!(
        host.read_resource_chunk(caller, cap, handle, 10, 4, &token)
            .unwrap(),
        ReadChunk {
            bytes: Vec::new(),
            eof: true,
        }
    );
    assert_eq!(
        host.read_resource_chunk(caller, cap, handle, 11, 1, &token)
            .unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 11,
            len: 1,
            size: 10,
        }
    );
    assert_eq!(
        host.read_resource_chunk(caller, cap, handle, u64::MAX, 2, &token)
            .unwrap_err(),
        HostError::RangeOverflow {
            offset: u64::MAX,
            len: 2,
        }
    );
    assert_eq!(
        host.resource_info(caller, cap, handle).unwrap(),
        opened.info
    );
    assert_eq!(
        fake.open_range_calls(),
        vec![
            ("clip".to_string(), 0, 4),
            ("clip".to_string(), 2, 3),
            ("clip".to_string(), 5, 5),
            ("clip".to_string(), 7, 3),
        ]
    );
    assert_eq!(provider.open_handles(), 1);

    // release_resource closes the provider handle exactly once.
    assert!(host.release_resource(caller, handle));
    assert_eq!(provider.open_handles(), 0);
    assert!(!host.release_resource(caller, handle));
    assert_eq!(
        host.read_resource_chunk(caller, cap, handle, 0, 1, &token)
            .unwrap_err(),
        HostError::StaleResourceHandle
    );

    // Unknown names surface the bridge's UnknownResource through open_v2.
    assert_eq!(
        host.open_resource_v2(caller, cap, "nope", &token)
            .unwrap_err(),
        HostError::UnknownResource("nope".to_string())
    );

    // Legacy T14 methods talk to the bridge's read_at/close directly.
    let legacy = host.open_resource(caller, cap, "clip").unwrap();
    assert_eq!(
        host.read_resource(caller, cap, legacy, 0, 3).unwrap(),
        data[0..3].to_vec()
    );
    // Legacy cross-tail read keeps the short-read mapping.
    assert_eq!(
        host.read_resource(caller, cap, legacy, 7, 8).unwrap(),
        data[7..10].to_vec()
    );
    // Legacy offset == size empty read.
    assert_eq!(
        host.read_resource(caller, cap, legacy, 10, 4).unwrap(),
        Vec::<u8>::new()
    );
    // Legacy offset > size now classifies as RangeOutOfBounds (the bridge
    // mapping; legacy LocalStorage itself is unchanged and returns empty).
    assert_eq!(
        host.read_resource(caller, cap, legacy, 11, 1).unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 11,
            len: 1,
            size: 10,
        }
    );
    assert!(host.close_resource(caller, cap, legacy).unwrap());
    assert_eq!(provider.open_handles(), 0);
    assert_eq!(
        fake.open_range_calls(),
        vec![
            ("clip".to_string(), 0, 4),
            ("clip".to_string(), 2, 3),
            ("clip".to_string(), 5, 5),
            ("clip".to_string(), 7, 3),
            ("clip".to_string(), 0, 3),
            ("clip".to_string(), 7, 3),
        ]
    );

    // Shutdown releases managed leases through the bridge's close.
    let reopened = host.open_resource_v2(caller, cap, "clip", &token).unwrap();
    assert_eq!(provider.open_handles(), 1);
    host.shutdown();
    assert_eq!(provider.open_handles(), 0);
    assert!(!host.release_resource(caller, reopened.handle));
    assert_eq!(
        host.read_resource_chunk(caller, cap, reopened.handle, 0, 1, &token)
            .unwrap_err(),
        HostError::Closed
    );
}
