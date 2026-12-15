//! Cross-process maintenance lock.
//!
//! On Windows the lock is an open handle with no sharing allowed: the kernel
//! releases it when the process exits, including after a power loss or a
//! forced termination, so there is never a stale PID file to guess about.

#[cfg(windows)]
use std::fs::{self, File};
#[cfg(not(windows))]
use std::fs::{self, OpenOptions};
use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;

use crate::error::{io_error, LifecycleError};

pub struct MaintenanceLock {
    #[cfg(windows)]
    _file: File,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl MaintenanceLock {
    /// Take the single maintenance lock for an install root.
    pub fn acquire(state_dir: &Path) -> Result<Self, LifecycleError> {
        fs::create_dir_all(state_dir).map_err(|error| {
            io_error(
                format!("creating state directory {}", state_dir.display()),
                error,
            )
        })?;
        let path = state_dir.join("maintenance.lock");

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::Foundation::{
                GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_ALWAYS,
            };

            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that lives for
            // the duration of the call; no other pointers are passed.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                let error = std::io::Error::last_os_error();
                return if error.raw_os_error() == Some(32) {
                    Err(LifecycleError::Locked(
                        "another LocalReel maintenance transaction holds the install lock".into(),
                    ))
                } else if error.raw_os_error() == Some(5) {
                    Err(LifecycleError::Locked(
                        "the install lock could not be opened (access denied); another account or process may own this installation".into(),
                    ))
                } else {
                    Err(io_error(format!("opening lock {}", path.display()), error))
                };
            }
            // SAFETY: the handle came from CreateFileW and ownership moves
            // into the File, which closes it on drop.
            let file = unsafe { File::from_raw_handle(handle as _) };
            Ok(Self { _file: file })
        }

        #[cfg(not(windows))]
        {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(LifecycleError::Locked(
                        "another LocalReel maintenance transaction holds the install lock".into(),
                    ))
                }
                Err(error) => Err(io_error(format!("opening lock {}", path.display()), error)),
            }
        }
    }
}

#[cfg(not(windows))]
impl Drop for MaintenanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
