//! Host-injected resource access seam.
//!
//! The runtime does not implement disk, media or network resources; callers
//! inject a provider. This module defines the embeddable single-resource
//! contract: opaque handles, optional known size, random or sequential access,
//! cooperative cancellation and explicit release. Directory enumeration,
//! media URIs and legacy storage belong to outer adapters (T03 bridge).
//!
//! The original T14 shape (`ResourceHandle`, `ResourceProvider::{open,
//! read_at, close}` and the `CoreHost::{open_resource, read_resource,
//! close_resource}` methods) is kept unchanged. T03 adds `ResourceSize`,
//! `ResourceAccess`, `ResourceInfo`, `ReadChunk`, `OpenedResource`,
//! `CancelToken`, the default `ResourceProvider::{info, read_chunk}` methods
//! and the `CoreHost` v2 methods.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::host::HostError;

/// Opaque handle to one open resource.
///
/// Handles are issued by the injected [`ResourceProvider`]; the host never
/// invents or inspects provider handles. The generation may be used by a
/// provider to reject stale handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResourceHandle {
    /// Provider-assigned resource identifier.
    pub id: u64,
    /// Provider generation; may be used to reject stale handles.
    pub generation: u32,
}

/// Total length of a resource: known, or unknown until reads reach EOF.
///
/// Unknown length must never be represented as zero; zero is a real length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceSize {
    /// The resource has exactly this many bytes.
    Known(u64),
    /// The length is not known before reading; callers read until EOF.
    Unknown,
}

/// Access model of a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceAccess {
    /// Any valid byte offset may be requested.
    Random,
    /// Only the current cursor position may be read; skipping and
    /// re-reading earlier offsets are rejected with `Unsupported`.
    Sequential,
}

/// Read-only metadata for one open resource handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceInfo {
    /// Total length or explicit unknown.
    pub size: ResourceSize,
    /// Random or sequential access.
    pub access: ResourceAccess,
}

/// Result of one read: a chunk that may be shorter than requested.
///
/// `eof` is authoritative; callers loop until `eof` or their requested range is
/// satisfied. A short chunk with `eof == false` is legal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadChunk {
    /// Bytes actually read (never longer than requested).
    pub bytes: Vec<u8>,
    /// Whether the resource end was reached.
    pub eof: bool,
}

/// Handle plus metadata returned by an authorized open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenedResource {
    /// Provider handle for this open session.
    pub handle: ResourceHandle,
    /// Size and access model of the opened resource.
    pub info: ResourceInfo,
}

/// Cooperative, std-only cancellation flag shared by clones.
///
/// Cancellation is checked at operation boundaries and between provider
/// chunks. It cannot interrupt a single blocking system call.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// Create a token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark this token (and all clones) as cancelled. Idempotent.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Return `Err(HostError::Cancelled)` when cancelled.
    pub fn check(&self) -> Result<(), HostError> {
        if self.is_cancelled() {
            Err(HostError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Host-injected resource provider for single resources.
///
/// `open`, `read_at` and `close` are the original required methods. `info` and
/// `read_chunk` have default implementations so existing providers compile
/// unchanged; providers with sequential access, unknown length, chunking or
/// cooperative cancellation must override them. The provider owns range
/// validation, handle lifetime and error classification; errors it returns are
/// passed through by the host.
pub trait ResourceProvider: Send + Sync {
    /// Open the named resource and return a handle.
    fn open(&self, name: &str) -> Result<ResourceHandle, HostError>;

    /// Read `len` bytes starting at `offset` from an open resource.
    ///
    /// This is the original T14 method. It returns the bytes available; the
    /// default `read_chunk` infers `eof` from a short result. New providers
    /// should override `read_chunk` instead of relying on that inference.
    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError>;

    /// Close an open resource handle; returns whether it was open.
    fn close(&self, handle: ResourceHandle) -> bool;

    /// Metadata for an open handle.
    ///
    /// The default keeps legacy behavior: unknown size and random access.
    fn info(&self, _handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        Ok(ResourceInfo {
            size: ResourceSize::Unknown,
            access: ResourceAccess::Random,
        })
    }

    /// Cooperative, cancellable read of at most `len` bytes at `offset`.
    ///
    /// The default implementation adapts `read_at` and checks `cancel` before
    /// and after the call; `eof` is inferred from a short result. Providers
    /// should override it to check cancellation between chunks, to report EOF
    /// accurately for streams and never to return more than `len` bytes.
    fn read_chunk(
        &self,
        handle: ResourceHandle,
        offset: u64,
        len: u64,
        cancel: &CancelToken,
    ) -> Result<ReadChunk, HostError> {
        cancel.check()?;
        let bytes = self.read_at(handle, offset, len)?;
        cancel.check()?;
        let eof = (bytes.len() as u64) < len;
        Ok(ReadChunk { bytes, eof })
    }
}
