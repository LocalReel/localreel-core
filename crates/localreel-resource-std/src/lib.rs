//! Standard-library resource providers for the LocalReel runtime contract.
//!
//! These providers implement byte access only: memory, local files, a
//! read-only sequential stream and a range window. They never check
//! authorization (the host does that for every operation), never read default
//! paths and never spawn processes or open sockets. Directory enumeration is
//! intentionally absent.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use localreel_runtime::{
    CancelToken, HostError, ReadChunk, ResourceAccess, ResourceHandle, ResourceInfo,
    ResourceProvider, ResourceSize,
};

fn check_handle(handles: &HashMap<u64, u32>, handle: ResourceHandle) -> Result<u32, HostError> {
    match handles.get(&handle.id) {
        Some(generation) if *generation == handle.generation => Ok(*generation),
        _ => Err(HostError::StaleResourceHandle),
    }
}

fn checked_bounds(size: u64, offset: u64, len: u64) -> Result<(u64, usize), HostError> {
    if len > 0 && offset.checked_add(len).is_none() {
        return Err(HostError::RangeOverflow { offset, len });
    }
    if offset > size {
        return Err(HostError::RangeOutOfBounds { offset, len, size });
    }
    let available = size - offset;
    let wanted = len.min(available);
    let length = usize::try_from(wanted).unwrap_or(usize::MAX);
    Ok((offset, length))
}

struct MemoryHandle {
    generation: u32,
    bytes: Arc<Vec<u8>>,
}

#[derive(Default)]
struct MemoryState {
    named: HashMap<String, Arc<Vec<u8>>>,
    handles: HashMap<u64, MemoryHandle>,
}

/// In-memory named resources with known length and random access.
///
/// Handles are unique ids with generation 1. Closing a handle removes it; later
/// reads report `StaleResourceHandle`.
#[derive(Default)]
pub struct MemoryResourceProvider {
    state: Mutex<MemoryState>,
    next_id: AtomicU64,
}

impl MemoryResourceProvider {
    /// Create an empty provider.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace a named resource.
    pub fn insert(&self, name: &str, bytes: impl Into<Vec<u8>>) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .named
            .insert(name.to_string(), Arc::new(bytes.into()));
    }

    /// Number of currently open handles (for tests and diagnostics).
    pub fn open_handles(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handles
            .len()
    }
}

impl ResourceProvider for MemoryResourceProvider {
    fn open(&self, name: &str) -> Result<ResourceHandle, HostError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bytes = state
            .named
            .get(name)
            .cloned()
            .ok_or_else(|| HostError::UnknownResource(name.to_string()))?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        state.handles.insert(
            id,
            MemoryHandle {
                generation: 1,
                bytes,
            },
        );
        Ok(ResourceHandle { id, generation: 1 })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = state.handles.get(&handle.id) else {
            return Err(HostError::StaleResourceHandle);
        };
        if entry.generation != handle.generation {
            return Err(HostError::StaleResourceHandle);
        }
        let size = entry.bytes.len() as u64;
        let (offset, length) = checked_bounds(size, offset, len)?;
        let start = offset as usize;
        Ok(entry.bytes[start..start + length].to_vec())
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.handles.get(&handle.id) {
            Some(entry) if entry.generation == handle.generation => {
                state.handles.remove(&handle.id);
                true
            }
            _ => false,
        }
    }

    fn info(&self, handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = state.handles.get(&handle.id) else {
            return Err(HostError::StaleResourceHandle);
        };
        if entry.generation != handle.generation {
            return Err(HostError::StaleResourceHandle);
        }
        Ok(ResourceInfo {
            size: ResourceSize::Known(entry.bytes.len() as u64),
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
        let bytes = self.read_at(handle, offset, len)?;
        let eof = (bytes.len() as u64) < len;
        cancel.check()?;
        Ok(ReadChunk { bytes, eof })
    }
}

struct FileHandle {
    generation: u32,
    file: File,
    size: u64,
}

/// Local files opened by explicit path, known length, random access.
///
/// The caller passes the path as the resource name; this provider never reads a
/// default directory or environment variable and performs no root confinement
/// (an upper provider decides which paths may be opened).
#[derive(Default)]
pub struct LocalFileResourceProvider {
    handles: Mutex<HashMap<u64, FileHandle>>,
    next_id: AtomicU64,
}

impl LocalFileResourceProvider {
    /// Create an empty provider.
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a handle to `path` without going through the provider trait.
    pub fn open_file(&self, path: &Path) -> Result<ResourceHandle, HostError> {
        self.open(&path.to_string_lossy())
    }

    /// Number of currently open handles (for tests and diagnostics).
    pub fn open_handles(&self) -> usize {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl ResourceProvider for LocalFileResourceProvider {
    fn open(&self, name: &str) -> Result<ResourceHandle, HostError> {
        let file = File::open(name)
            .map_err(|error| HostError::Unavailable(format!("cannot open file: {error}")))?;
        let size = file
            .metadata()
            .map_err(|error| HostError::Unavailable(format!("cannot stat file: {error}")))?
            .len();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                id,
                FileHandle {
                    generation: 1,
                    file,
                    size,
                },
            );
        Ok(ResourceHandle { id, generation: 1 })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = handles.get_mut(&handle.id) else {
            return Err(HostError::StaleResourceHandle);
        };
        if entry.generation != handle.generation {
            return Err(HostError::StaleResourceHandle);
        }
        let (offset, length) = checked_bounds(entry.size, offset, len)?;
        let mut bytes = vec![0u8; length];
        entry
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|error| HostError::Unavailable(format!("cannot seek file: {error}")))?;
        let mut filled = 0;
        while filled < length {
            match entry.file.read(&mut bytes[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(HostError::Unavailable(format!("cannot read file: {error}")))
                }
            }
        }
        bytes.truncate(filled);
        Ok(bytes)
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match handles.get(&handle.id) {
            Some(entry) if entry.generation == handle.generation => {
                handles.remove(&handle.id);
                true
            }
            _ => false,
        }
    }

    fn info(&self, handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        let handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = handles.get(&handle.id) else {
            return Err(HostError::StaleResourceHandle);
        };
        if entry.generation != handle.generation {
            return Err(HostError::StaleResourceHandle);
        }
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
        let bytes = self.read_at(handle, offset, len)?;
        let eof = (bytes.len() as u64) < len;
        cancel.check()?;
        Ok(ReadChunk { bytes, eof })
    }
}

const STREAM_CHUNK: usize = 64 * 1024;
const STREAM_MAX_SINGLE_READ: u64 = 8 * 1024 * 1024;

struct SequentialState {
    reader: Box<dyn Read + Send>,
    cursor: u64,
    open: Option<ResourceHandle>,
    generation: u32,
}

/// A single read-only sequential stream (known length is unavailable).
///
/// Only the current cursor may be read. Reads are chunked and check the
/// cancellation token between chunks; a first-byte read never consumes the
/// rest of the stream. One stream has one open handle at a time.
pub struct SequentialReaderProvider {
    state: Mutex<SequentialState>,
    next_id: AtomicU64,
}

impl SequentialReaderProvider {
    /// Wrap a reader. Ownership of the stream is transferred to the provider.
    pub fn new(reader: Box<dyn Read + Send>) -> Self {
        let id = 1;
        Self {
            state: Mutex::new(SequentialState {
                reader,
                cursor: 0,
                open: None,
                generation: 1,
            }),
            next_id: AtomicU64::new(id),
        }
    }

    fn read_some(
        state: &mut SequentialState,
        cancel: &CancelToken,
        offset: u64,
        len: u64,
    ) -> Result<ReadChunk, HostError> {
        cancel.check()?;
        if offset != state.cursor {
            return Err(HostError::Unsupported(
                "random access on sequential resource".to_string(),
            ));
        }
        if len == 0 {
            return Ok(ReadChunk {
                bytes: Vec::new(),
                eof: false,
            });
        }
        let wanted = usize::try_from(len.min(STREAM_MAX_SINGLE_READ)).unwrap_or(usize::MAX);
        let mut bytes = Vec::with_capacity(wanted.min(STREAM_CHUNK));
        let mut eof = false;
        while bytes.len() < wanted {
            cancel.check()?;
            let remaining = wanted - bytes.len();
            let mut buffer = vec![0u8; remaining.min(STREAM_CHUNK)];
            match state.reader.read(&mut buffer) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(read) => bytes.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(HostError::Unavailable(format!(
                        "cannot read stream: {error}"
                    )))
                }
            }
        }
        state.cursor += bytes.len() as u64;
        Ok(ReadChunk { bytes, eof })
    }
}

impl ResourceProvider for SequentialReaderProvider {
    fn open(&self, _name: &str) -> Result<ResourceHandle, HostError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = ResourceHandle {
            id,
            generation: state.generation,
        };
        state.open = Some(handle);
        state.cursor = 0;
        Ok(handle)
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.open != Some(handle) {
            return Err(HostError::StaleResourceHandle);
        }
        let cancel = CancelToken::new();
        Ok(Self::read_some(&mut state, &cancel, offset, len)?.bytes)
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.open == Some(handle) {
            state.open = None;
            state.generation = state.generation.wrapping_add(1).max(1);
            true
        } else {
            false
        }
    }

    fn info(&self, handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.open != Some(handle) {
            return Err(HostError::StaleResourceHandle);
        }
        Ok(ResourceInfo {
            size: ResourceSize::Unknown,
            access: ResourceAccess::Sequential,
        })
    }

    fn read_chunk(
        &self,
        handle: ResourceHandle,
        offset: u64,
        len: u64,
        cancel: &CancelToken,
    ) -> Result<ReadChunk, HostError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.open != Some(handle) {
            return Err(HostError::StaleResourceHandle);
        }
        Self::read_some(&mut state, cancel, offset, len)
    }
}

/// A single in-memory byte window with known or unknown declared length and
/// random access. Useful for first-byte, empty-range and cross-tail samples.
pub struct RangeResourceProvider {
    data: Arc<Vec<u8>>,
    known: bool,
    handles: Mutex<HashMap<u64, u32>>,
    next_id: AtomicU64,
}

impl RangeResourceProvider {
    /// Known length, random access.
    pub fn new(data: impl Into<Vec<u8>>) -> Self {
        Self {
            data: Arc::new(data.into()),
            known: true,
            handles: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Unknown length, random access (reads stop at an empty chunk).
    pub fn unknown(data: impl Into<Vec<u8>>) -> Self {
        Self {
            data: Arc::new(data.into()),
            known: false,
            handles: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }
}

impl ResourceProvider for RangeResourceProvider {
    fn open(&self, _name: &str) -> Result<ResourceHandle, HostError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, 1);
        Ok(ResourceHandle { id, generation: 1 })
    }

    fn read_at(&self, handle: ResourceHandle, offset: u64, len: u64) -> Result<Vec<u8>, HostError> {
        {
            let handles = self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            check_handle(&handles, handle)?;
        }
        let size = self.data.len() as u64;
        if self.known {
            let (offset, length) = checked_bounds(size, offset, len)?;
            let start = offset as usize;
            return Ok(self.data[start..start + length].to_vec());
        }
        if offset >= size {
            return Ok(Vec::new());
        }
        let start = offset as usize;
        let want = usize::try_from(len).unwrap_or(usize::MAX);
        let end = start.saturating_add(want).min(self.data.len());
        Ok(self.data[start..end].to_vec())
    }

    fn close(&self, handle: ResourceHandle) -> bool {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match handles.get(&handle.id) {
            Some(generation) if *generation == handle.generation => {
                handles.remove(&handle.id);
                true
            }
            _ => false,
        }
    }

    fn info(&self, handle: ResourceHandle) -> Result<ResourceInfo, HostError> {
        {
            let handles = self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            check_handle(&handles, handle)?;
        }
        Ok(ResourceInfo {
            size: if self.known {
                ResourceSize::Known(self.data.len() as u64)
            } else {
                ResourceSize::Unknown
            },
            access: ResourceAccess::Random,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_provider_reads_ranges_and_rejects_stale_handles() {
        let provider = MemoryResourceProvider::new();
        let mut data = Vec::new();
        for byte in 0..32u8 {
            data.push(byte);
        }
        provider.insert("res", data);
        let handle = provider.open("res").unwrap();
        assert_eq!(
            provider.info(handle).unwrap(),
            ResourceInfo {
                size: ResourceSize::Known(32),
                access: ResourceAccess::Random
            }
        );
        let chunk = provider
            .read_chunk(handle, 28, 100, &CancelToken::new())
            .unwrap();
        assert_eq!(chunk.bytes, vec![28, 29, 30, 31]);
        assert!(chunk.eof);
        assert_eq!(
            provider.read_at(handle, 33, 1).unwrap_err(),
            HostError::RangeOutOfBounds {
                offset: 33,
                len: 1,
                size: 32
            }
        );
        assert_eq!(
            provider.read_at(handle, u64::MAX - 1, 4).unwrap_err(),
            HostError::RangeOverflow {
                offset: u64::MAX - 1,
                len: 4
            }
        );
        assert!(provider.close(handle));
        assert!(!provider.close(handle));
        assert_eq!(
            provider.read_at(handle, 0, 1).unwrap_err(),
            HostError::StaleResourceHandle
        );
        assert_eq!(
            provider.open("missing").unwrap_err(),
            HostError::UnknownResource("missing".to_string())
        );
        assert_eq!(provider.open_handles(), 0);
    }

    #[test]
    fn memory_handle_generations_are_distinct() {
        let provider = MemoryResourceProvider::new();
        provider.insert("res", vec![1u8, 2, 3]);
        let first = provider.open("res").unwrap();
        let second = provider.open("res").unwrap();
        assert_ne!(first, second);
        assert!(provider.close(first));
        assert!(provider.read_at(second, 0, 3).is_ok());
    }

    #[test]
    fn file_provider_reads_explicit_paths_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        std::fs::write(&path, (0..40u8).collect::<Vec<u8>>()).unwrap();
        let provider = LocalFileResourceProvider::new();
        let handle = provider.open(&path.to_string_lossy()).unwrap();
        assert_eq!(provider.info(handle).unwrap().size, ResourceSize::Known(40));
        assert_eq!(provider.read_at(handle, 0, 1).unwrap(), vec![0]);
        assert_eq!(
            provider.read_at(handle, 36, 100).unwrap(),
            vec![36, 37, 38, 39]
        );
        assert_eq!(
            provider.read_at(handle, 41, 1).unwrap_err(),
            HostError::RangeOutOfBounds {
                offset: 41,
                len: 1,
                size: 40
            }
        );
        assert_eq!(provider.open_handles(), 1);
        assert!(provider.close(handle));
        assert_eq!(provider.open_handles(), 0);
        assert!(matches!(
            provider.open(&dir.path().join("missing").to_string_lossy()),
            Err(HostError::Unavailable(_))
        ));
    }

    #[test]
    fn sequential_stream_reads_chunks_and_rejects_hops() {
        let data: Vec<u8> = (0..100u8).collect();
        let reader: Box<dyn Read + Send> = Box::new(std::io::Cursor::new(data));
        let provider = SequentialReaderProvider::new(reader);
        let handle = provider.open("stream").unwrap();
        assert_eq!(
            provider.info(handle).unwrap(),
            ResourceInfo {
                size: ResourceSize::Unknown,
                access: ResourceAccess::Sequential
            }
        );
        let first = provider
            .read_chunk(handle, 0, 4, &CancelToken::new())
            .unwrap();
        assert_eq!(first.bytes, vec![0, 1, 2, 3]);
        assert!(!first.eof);
        assert_eq!(
            provider
                .read_chunk(handle, 8, 2, &CancelToken::new())
                .unwrap_err(),
            HostError::Unsupported("random access on sequential resource".to_string())
        );
        let next = provider
            .read_chunk(handle, 4, 10, &CancelToken::new())
            .unwrap();
        assert_eq!(next.bytes, (4..14u8).collect::<Vec<u8>>());
        // Reading to the end reports EOF and no further bytes.
        let tail = provider
            .read_chunk(handle, 14, 1000, &CancelToken::new())
            .unwrap();
        assert_eq!(tail.bytes, (14..100u8).collect::<Vec<u8>>());
        assert!(tail.eof);
        let after = provider
            .read_chunk(handle, 100, 10, &CancelToken::new())
            .unwrap();
        assert!(after.bytes.is_empty());
        assert!(after.eof);
        assert!(provider.close(handle));
        assert!(!provider.close(handle));
    }

    #[test]
    fn sequential_read_checks_cancellation_between_chunks() {
        let data: Vec<u8> = vec![9; 4096];
        let reader: Box<dyn Read + Send> = Box::new(std::io::Cursor::new(data));
        let provider = SequentialReaderProvider::new(reader);
        let handle = provider.open("stream").unwrap();
        let token = CancelToken::new();
        token.cancel();
        assert_eq!(
            provider.read_chunk(handle, 0, 4, &token).unwrap_err(),
            HostError::Cancelled
        );
        let fresh = CancelToken::new();
        let chunk = provider.read_chunk(handle, 0, 4, &fresh).unwrap();
        assert_eq!(chunk.bytes.len(), 4);
    }

    #[test]
    fn range_provider_supports_known_and_unknown_lengths() {
        let known = RangeResourceProvider::new(vec![1u8, 2, 3, 2, 1]);
        let handle = known.open("window").unwrap();
        assert_eq!(known.info(handle).unwrap().size, ResourceSize::Known(5));
        assert_eq!(known.read_at(handle, 4, 1).unwrap(), vec![1]);
        assert_eq!(
            known.read_at(handle, 6, 1).unwrap_err(),
            HostError::RangeOutOfBounds {
                offset: 6,
                len: 1,
                size: 5
            }
        );
        assert!(known.close(handle));
        assert_eq!(
            known.read_at(handle, 0, 1).unwrap_err(),
            HostError::StaleResourceHandle
        );

        let unknown = RangeResourceProvider::unknown(vec![1u8, 2, 3, 4]);
        let handle = unknown.open("window").unwrap();
        assert_eq!(unknown.info(handle).unwrap().size, ResourceSize::Unknown);
        assert_eq!(unknown.read_at(handle, 2, 10).unwrap(), vec![3, 4]);
        assert!(unknown.read_at(handle, 4, 1).unwrap().is_empty());
    }
}
