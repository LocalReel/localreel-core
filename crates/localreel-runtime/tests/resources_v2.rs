//! Public contract tests for the T03 incremental resource-v2 API.
//!
//! Uses only the public API and injected test doubles; no files, sockets,
//! threads, tool processes or databases are created.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use localreel_runtime::{
    AuthorizationPolicy, CancelToken, CoreHost, EventSink, HostEnvironment, HostError, HostEvent,
    ReadChunk, ResourceAccess, ResourceHandle, ResourceInfo, ResourceProvider, ResourceSize,
    SystemClock,
};

const CALLER: &str = "alice";
const OTHER: &str = "bob";
const CAP: &str = "sim.resource.read";
const OTHER_CAP: &str = "sim.resource.other";

struct OpenPolicy {
    grants: Mutex<HashSet<(String, String)>>,
    checks: AtomicU32,
}

impl OpenPolicy {
    fn new() -> Self {
        Self {
            grants: Mutex::new(HashSet::new()),
            checks: AtomicU32::new(0),
        }
    }

    fn allow(&self, caller: &str, capability: &str) {
        self.grants
            .lock()
            .unwrap()
            .insert((caller.to_string(), capability.to_string()));
    }

    fn deny(&self, caller: &str, capability: &str) {
        self.grants
            .lock()
            .unwrap()
            .remove(&(caller.to_string(), capability.to_string()));
    }
}

impl AuthorizationPolicy for OpenPolicy {
    fn check(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if self
            .grants
            .lock()
            .unwrap()
            .contains(&(caller.to_string(), capability.to_string()))
        {
            Ok(())
        } else {
            Err(HostError::PermissionDenied {
                caller: caller.to_string(),
                capability: capability.to_string(),
            })
        }
    }

    fn grant(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.allow(caller, capability);
        Ok(())
    }

    fn revoke(&self, caller: &str, capability: &str) -> Result<(), HostError> {
        self.deny(caller, capability);
        Ok(())
    }
}

struct NoEvents;

impl EventSink for NoEvents {
    fn emit(&self, _event: HostEvent) {}
}

/// Configurable in-memory provider for one named resource.
struct TestProvider {
    data: Vec<u8>,
    known: bool,
    access: ResourceAccess,
    next_handle: AtomicU32,
    handles: Mutex<HashSet<u64>>,
    opened: AtomicU32,
    closed: AtomicU32,
    reads: AtomicU32,
    overwrite_next_bytes: Mutex<Option<usize>>,
    cancel_after_open: Option<CancelToken>,
    cancel_on_read: Option<CancelToken>,
    open_error: Mutex<Option<HostError>>,
}

impl TestProvider {
    fn new(data: &[u8]) -> Self {
        Self {
            data: data.to_vec(),
            known: true,
            access: ResourceAccess::Random,
            next_handle: AtomicU32::new(1),
            handles: Mutex::new(HashSet::new()),
            opened: AtomicU32::new(0),
            closed: AtomicU32::new(0),
            reads: AtomicU32::new(0),
            overwrite_next_bytes: Mutex::new(None),
            cancel_after_open: None,
            cancel_on_read: None,
            open_error: Mutex::new(None),
        }
    }

    fn unknown(mut self) -> Self {
        self.known = false;
        self
    }

    fn sequential(mut self) -> Self {
        self.access = ResourceAccess::Sequential;
        self
    }

    fn cancel_after_open(mut self, token: CancelToken) -> Self {
        self.cancel_after_open = Some(token);
        self
    }

    fn cancel_on_read(mut self, token: CancelToken) -> Self {
        self.cancel_on_read = Some(token);
        self
    }

    fn overwrite_next_bytes(mut self, amount: usize) -> Self {
        self.overwrite_next_bytes = Mutex::new(Some(amount));
        self
    }

    fn with_open_error(mut self, error: HostError) -> Self {
        self.open_error = Mutex::new(Some(error));
        self
    }

    fn opened(&self) -> u32 {
        self.opened.load(Ordering::SeqCst)
    }

    fn closed(&self) -> u32 {
        self.closed.load(Ordering::SeqCst)
    }

    fn reads(&self) -> u32 {
        self.reads.load(Ordering::SeqCst)
    }

    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn slice(&self, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        if self.known {
            let size = self.size();
            if len > 0 && offset.checked_add(len).is_none() {
                return Err(HostError::RangeOverflow { offset, len });
            }
            if offset > size {
                return Err(HostError::RangeOutOfBounds { offset, len, size });
            }
            let start = offset as usize;
            let end = start
                .saturating_add(len.min(usize::MAX as u64) as usize)
                .min(self.data.len());
            return Ok(self.data[start..end].to_vec());
        }
        let start = offset as usize;
        if start >= self.data.len() {
            return Ok(Vec::new());
        }
        let want = usize::try_from(len).unwrap_or(usize::MAX);
        let end = start.saturating_add(want).min(self.data.len());
        Ok(self.data[start..end].to_vec())
    }
}

impl ResourceProvider for TestProvider {
    fn open(&self, _name: &str) -> Result<ResourceHandle, HostError> {
        if let Some(error) = self.open_error.lock().unwrap().clone() {
            return Err(error);
        }
        self.opened.fetch_add(1, Ordering::SeqCst);
        let id = self.next_handle.fetch_add(1, Ordering::SeqCst) as u64;
        self.handles.lock().unwrap().insert(id);
        if let Some(token) = &self.cancel_after_open {
            token.cancel();
        }
        Ok(ResourceHandle { id, generation: 1 })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if !self.handles.lock().unwrap().contains(&handle.id) {
            return Err(HostError::StaleResourceHandle);
        }
        self.slice(offset, len)
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        if self.handles.lock().unwrap().remove(&handle.id) {
            self.closed.fetch_add(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    fn info(&self, handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        if !self.handles.lock().unwrap().contains(&handle.id) {
            return Err(HostError::StaleResourceHandle);
        }
        Ok(ResourceInfo {
            size: if self.known {
                ResourceSize::Known(self.size())
            } else {
                ResourceSize::Unknown
            },
            access: self.access,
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
        self.reads.fetch_add(1, Ordering::SeqCst);
        if !self.handles.lock().unwrap().contains(&handle.id) {
            return Err(HostError::StaleResourceHandle);
        }
        if let Some(token) = &self.cancel_on_read {
            token.cancel();
        }
        let mut bytes = self.slice(offset, len)?;
        let mut requested = len;
        if let Some(amount) = self.overwrite_next_bytes.lock().unwrap().take() {
            bytes = vec![7u8; amount];
            requested = 0;
        }
        let eof = if self.known {
            offset + (bytes.len() as u64) >= self.size()
        } else {
            bytes.is_empty()
        };
        let _ = requested;
        Ok(ReadChunk { bytes, eof })
    }
}

struct Fixture {
    host: CoreHost,
    policy: Arc<OpenPolicy>,
    provider: Arc<TestProvider>,
}

fn fixture(provider: TestProvider) -> Fixture {
    let policy = Arc::new(OpenPolicy::new());
    policy.allow(CALLER, CAP);
    let provider = Arc::new(provider);
    let host = CoreHost::new(HostEnvironment::new(
        Arc::new(SystemClock),
        policy.clone(),
        Arc::new(NoEvents),
        provider.clone(),
    ));
    Fixture {
        host,
        policy,
        provider,
    }
}

/// 00 01 02 ... ff repeating, 32 bytes.
fn pattern() -> Vec<u8> {
    (0..32u8).collect()
}

fn open(host: &CoreHost, token: &CancelToken) -> localreel_runtime::OpenedResource {
    host.open_resource_v2(CALLER, CAP, "res", token).unwrap()
}

#[test]
fn known_random_ranges_short_reads_and_errors() {
    let f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let opened = open(&f.host, &token);
    assert_eq!(
        opened.info,
        ResourceInfo {
            size: ResourceSize::Known(32),
            access: ResourceAccess::Random
        }
    );
    let h = opened.handle;

    // First byte.
    let first = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 1, &token)
        .unwrap();
    assert_eq!(first.bytes, vec![0]);
    assert!(!first.eof);
    // Empty range at the start.
    let empty = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 0, &token)
        .unwrap();
    assert!(empty.bytes.is_empty());
    assert!(!empty.eof);
    // A range crossing the end is short, not an error.
    let tail = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 28, 100, &token)
        .unwrap();
    assert_eq!(tail.bytes, vec![28, 29, 30, 31]);
    assert!(tail.eof);
    // Empty read at the end reports EOF without touching the provider.
    let reads_before = f.provider.reads();
    let at_end = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 32, 4, &token)
        .unwrap();
    assert!(at_end.bytes.is_empty());
    assert!(at_end.eof);
    assert_eq!(f.provider.reads(), reads_before);
    // Start past the end is out of bounds.
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 33, 1, &token)
            .unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 33,
            len: 1,
            size: 32
        }
    );
    // offset + len overflow is rejected before the provider.
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, u64::MAX - 1, 4, &token)
            .unwrap_err(),
        HostError::RangeOverflow {
            offset: u64::MAX - 1,
            len: 4
        }
    );
    // Last byte.
    let last = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 31, 1, &token)
        .unwrap();
    assert_eq!(last.bytes, vec![31]);
    assert!(last.eof);
    assert!(f.host.release_resource(CALLER, h));
    assert_eq!(f.provider.opened(), 1);
    assert_eq!(f.provider.closed(), 1);
}

#[test]
fn zero_length_reads_are_bounded_and_never_move_the_cursor() {
    let f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let h = open(&f.host, &token).handle;
    let before = f.provider.reads();
    let empty = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 10, 0, &token)
        .unwrap();
    assert!(empty.bytes.is_empty());
    assert!(!empty.eof);
    assert_eq!(
        f.provider.reads(),
        before,
        "zero-length reads never call the provider"
    );
    // The cursor is still zero: reading "next" starts at the first byte.
    let next = f
        .host
        .read_resource_next(CALLER, CAP, h, 2, &token)
        .unwrap();
    assert_eq!(next.bytes, vec![0, 1]);
    // Zero-length read past the end of a known resource is out of bounds.
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 33, 0, &token)
            .unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 33,
            len: 0,
            size: 32
        }
    );
    // Zero-length at exactly the end reports EOF and does not move the cursor.
    let at_end = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 32, 0, &token)
        .unwrap();
    assert!(at_end.bytes.is_empty());
    assert!(at_end.eof);
    let next = f
        .host
        .read_resource_next(CALLER, CAP, h, 2, &token)
        .unwrap();
    assert_eq!(next.bytes, vec![2, 3]);
}

#[test]
fn explicit_random_read_moves_the_cursor_for_next() {
    let f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let h = open(&f.host, &token).handle;
    let chunk = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 8, 4, &token)
        .unwrap();
    assert_eq!(chunk.bytes, vec![8, 9, 10, 11]);
    let next = f
        .host
        .read_resource_next(CALLER, CAP, h, 3, &token)
        .unwrap();
    assert_eq!(next.bytes, vec![12, 13, 14]);
    // Errors do not move the cursor.
    let _ = f
        .host
        .read_resource_chunk(CALLER, CAP, h, u64::MAX - 1, 2, &token)
        .unwrap_err();
    let next = f
        .host
        .read_resource_next(CALLER, CAP, h, 2, &token)
        .unwrap();
    assert_eq!(next.bytes, vec![15, 16]);
}

#[test]
fn sequential_streams_reject_skips_and_allow_empty_reads_anywhere() {
    let f = fixture(TestProvider::new(&pattern()).unknown().sequential());
    let token = CancelToken::new();
    let opened = open(&f.host, &token);
    assert_eq!(opened.info.access, ResourceAccess::Sequential);
    let h = opened.handle;
    let first = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 4, &token)
        .unwrap();
    assert_eq!(first.bytes, vec![0, 1, 2, 3]);
    // Skipping ahead or re-reading an earlier offset is unsupported.
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 8, 2, &token)
            .unwrap_err(),
        HostError::Unsupported("random access on sequential resource".to_string())
    );
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 0, 2, &token)
            .unwrap_err(),
        HostError::Unsupported("random access on sequential resource".to_string())
    );
    // An empty read at an arbitrary offset is allowed and moves nothing.
    let empty = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 100, 0, &token)
        .unwrap();
    assert!(empty.bytes.is_empty());
    // The cursor is still 4, so next continues sequence.
    let next = f
        .host
        .read_resource_next(CALLER, CAP, h, 4, &token)
        .unwrap();
    assert_eq!(next.bytes, vec![4, 5, 6, 7]);
    // At the cursor an explicit read is fine.
    let explicit = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 8, 2, &token)
        .unwrap();
    assert_eq!(explicit.bytes, vec![8, 9]);
    // Known-size sequential streams still reject zero-length reads past the end.
    let known = fixture(TestProvider::new(&pattern()).sequential());
    let known_token = CancelToken::new();
    let known_handle = open(&known.host, &known_token).handle;
    assert_eq!(
        known
            .host
            .read_resource_chunk(CALLER, CAP, known_handle, 100, 0, &known_token)
            .unwrap_err(),
        HostError::RangeOutOfBounds {
            offset: 100,
            len: 0,
            size: 32
        }
    );
}

#[test]
fn unknown_length_reads_until_eof_and_treats_empty_chunk_as_eof() {
    let f = fixture(TestProvider::new(&pattern()).unknown());
    let token = CancelToken::new();
    let opened = open(&f.host, &token);
    assert_eq!(opened.info.size, ResourceSize::Unknown);
    let h = opened.handle;
    let first = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 8, &token)
        .unwrap();
    assert_eq!(first.bytes, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    assert!(!first.eof);
    let tail = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 30, 8, &token)
        .unwrap();
    assert_eq!(tail.bytes, vec![30, 31]);
    // Beyond the end the provider returns an empty chunk, reported as EOF.
    let end = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 40, 8, &token)
        .unwrap();
    assert!(end.bytes.is_empty());
    assert!(end.eof);
    // Zero-length read on an unknown-size resource is empty and not EOF.
    let empty = f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 0, &token)
        .unwrap();
    assert!(empty.bytes.is_empty());
    assert!(!empty.eof);
}

#[test]
fn pre_cancelled_reads_return_cancelled_without_touching_the_provider() {
    let f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let h = open(&f.host, &token).handle;
    let reads = f.provider.reads();
    token.cancel();
    assert!(token.is_cancelled());
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 0, 4, &token)
            .unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(
        f.host
            .read_resource_next(CALLER, CAP, h, 4, &token)
            .unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(f.provider.reads(), reads);
    // The lease is still open and can be released without a capability.
    assert!(f.host.release_resource(CALLER, h));
    assert_eq!(f.provider.closed(), 1);
}

#[test]
fn cancellation_observed_after_a_read_releases_the_handle() {
    let token = CancelToken::new();
    let provider = TestProvider::new(&pattern()).cancel_on_read(token.clone());
    let f = fixture(provider);
    let h = open(&f.host, &token).handle;
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 0, 4, &token)
            .unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(
        f.provider.closed(),
        1,
        "the lease handle must be closed once"
    );
    // The session is gone; a new (uncancelled) token sees a stale handle.
    let fresh = CancelToken::new();
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 0, 1, &fresh)
            .unwrap_err(),
        HostError::StaleResourceHandle
    );
    assert!(!f.host.release_resource(CALLER, h));
}

#[test]
fn cancellation_after_provider_open_closes_the_handle() {
    let token = CancelToken::new();
    let provider = TestProvider::new(&pattern()).cancel_after_open(token.clone());
    let f = fixture(provider);
    assert_eq!(
        f.host
            .open_resource_v2(CALLER, CAP, "res", &token)
            .unwrap_err(),
        HostError::Cancelled
    );
    assert_eq!(f.provider.opened(), 1);
    assert_eq!(f.provider.closed(), 1);
}

#[test]
fn policy_is_checked_each_time_and_release_needs_only_the_caller() {
    let f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let h = open(&f.host, &token).handle;
    assert!(f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 2, &token)
        .is_ok());
    let checks = f.policy.checks.load(Ordering::SeqCst);
    assert!(f
        .host
        .read_resource_chunk(CALLER, CAP, h, 2, 2, &token)
        .is_ok());
    assert!(f.policy.checks.load(Ordering::SeqCst) > checks);
    let reads = f.provider.reads();
    assert!(f.host.resource_info(CALLER, CAP, h).is_ok());

    // Revoke: next read and info are denied before touching the provider.
    f.policy.deny(CALLER, CAP);
    assert!(matches!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 4, 2, &token)
            .unwrap_err(),
        HostError::PermissionDenied { .. }
    ));
    assert!(matches!(
        f.host.resource_info(CALLER, CAP, h).unwrap_err(),
        HostError::PermissionDenied { .. }
    ));
    assert_eq!(f.provider.reads(), reads);
    // Cleanup still works without the capability, exactly once.
    assert!(f.host.release_resource(CALLER, h));
    assert!(!f.host.release_resource(CALLER, h));
    assert_eq!(f.provider.closed(), 1);
    // Re-granted but released handle is stale.
    f.policy.allow(CALLER, CAP);
    assert_eq!(
        f.host
            .read_resource_chunk(CALLER, CAP, h, 0, 1, &token)
            .unwrap_err(),
        HostError::StaleResourceHandle
    );
}

#[test]
fn another_caller_or_capability_cannot_use_the_handle() {
    let f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let h = open(&f.host, &token).handle;
    f.policy.allow(OTHER, CAP);
    f.policy.allow(CALLER, OTHER_CAP);
    assert!(matches!(
        f.host
            .read_resource_chunk(OTHER, CAP, h, 0, 1, &token)
            .unwrap_err(),
        HostError::PermissionDenied { .. }
    ));
    assert!(matches!(
        f.host
            .read_resource_chunk(CALLER, OTHER_CAP, h, 0, 1, &token)
            .unwrap_err(),
        HostError::PermissionDenied { .. }
    ));
    assert!(!f.host.release_resource(OTHER, h));
    assert_eq!(f.provider.reads(), 0);
    assert!(f
        .host
        .read_resource_chunk(CALLER, CAP, h, 0, 1, &token)
        .is_ok());
}

#[test]
fn shutdown_releases_every_open_lease_once() {
    let mut f = fixture(TestProvider::new(&pattern()));
    let token = CancelToken::new();
    let h1 = open(&f.host, &token).handle;
    let h2 = open(&f.host, &token).handle;
    assert_ne!(h1, h2);
    f.host.shutdown();
    assert_eq!(
        f.provider.closed(),
        2,
        "every open lease is closed exactly once"
    );
    assert!(!f.host.release_resource(CALLER, h1));
    assert!(!f.host.release_resource(CALLER, h2));
    assert_eq!(
        f.provider.closed(),
        2,
        "shutdown and later release close nothing twice"
    );
    assert!(matches!(
        f.host
            .read_resource_chunk(CALLER, CAP, h1, 0, 1, &token)
            .unwrap_err(),
        HostError::Closed
    ));
}

#[test]
fn provider_errors_pass_through_and_over_reads_are_truncated() {
    let f = fixture(
        TestProvider::new(&pattern())
            .with_open_error(HostError::Unavailable("disk offline".to_string())),
    );
    let token = CancelToken::new();
    assert_eq!(
        f.host
            .open_resource_v2(CALLER, CAP, "res", &token)
            .unwrap_err(),
        HostError::Unavailable("disk offline".to_string())
    );

    // A provider that returns more bytes than requested is truncated.
    let provider = Arc::new(TestProvider::new(&pattern()).overwrite_next_bytes(10));
    let policy = Arc::new(OpenPolicy::new());
    policy.allow(CALLER, CAP);
    let host = CoreHost::new(HostEnvironment::new(
        Arc::new(SystemClock),
        policy,
        Arc::new(NoEvents),
        provider.clone(),
    ));
    let opened = host.open_resource_v2(CALLER, CAP, "res", &token).unwrap();
    let chunk = host
        .read_resource_chunk(CALLER, CAP, opened.handle, 0, 4, &token)
        .unwrap();
    assert_eq!(chunk.bytes.len(), 4);
    assert_eq!(chunk.bytes, vec![7, 7, 7, 7]);
}
