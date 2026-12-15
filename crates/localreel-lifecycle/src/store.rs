//! Durable little-file writes and the install directory layout.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::{io_error, LifecycleError};

pub const IDENTITY_FILE: &str = "state/identity.json";
pub const ACTIVE_FILE: &str = "state/active.json";
pub const PREVIOUS_ACTIVE_FILE: &str = "state/previous-active.json";
pub const JOURNAL_FILE: &str = "state/journal.json";
pub const LAST_RECOVERY_FILE: &str = "state/last-recovery.json";
pub const RELEASES_DIR: &str = "releases";
pub const STAGING_DIR: &str = "releases/.staging";
pub const RELEASE_MANIFEST_FILE: &str = "release.json";

pub fn install_dir(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
    }
    path
}

pub fn ensure_layout(root: &Path) -> Result<(), LifecycleError> {
    for relative in ["maintenance", "releases", STAGING_DIR, "state"] {
        fs::create_dir_all(install_dir(root, relative)).map_err(|error| {
            io_error(
                format!(
                    "creating layout directory {}",
                    install_dir(root, relative).display()
                ),
                error,
            )
        })?;
    }
    Ok(())
}

/// Read a JSON document, returning `Ok(None)` for a missing file.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, LifecycleError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io_error(format!("reading {}", path.display()), error));
        }
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map(Some)
        .map_err(|error| LifecycleError::Json {
            path: path.display().to_string(),
            message: error.to_string(),
        })
}

/// Write JSON through a temporary file in the same directory, fsync, then
/// replace the target in one rename. A reader sees the old or the new bytes,
/// never a torn document.
pub fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    context: &str,
) -> Result<(), LifecycleError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| LifecycleError::Json {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    bytes.push(b'\n');
    write_bytes_atomic(path, &bytes, context)
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8], context: &str) -> Result<(), LifecycleError> {
    let parent = path.parent().ok_or_else(|| {
        LifecycleError::UnsafePath(format!("{} has no parent directory", path.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|error| io_error(format!("creating {}", parent.display()), error))?;
    let temp = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(io_error(
            format!("writing temporary file for {}", path.display()),
            error,
        ));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(io_error(
            format!("{context}: replacing {}", path.display()),
            error,
        ));
    }
    Ok(())
}

/// Copy a file to a fresh destination, flushing it to disk. Destination must
/// not exist; the caller has already validated the path.
pub fn copy_file_durable(source: &Path, destination: &Path) -> Result<(), LifecycleError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| io_error(format!("creating {}", parent.display()), error))?;
    }
    let mut input = File::open(source)
        .map_err(|error| io_error(format!("opening {}", source.display()), error))?;
    let mut output = File::create_new(destination)
        .map_err(|error| io_error(format!("creating {}", destination.display()), error))?;
    std::io::copy(&mut input, &mut output)
        .map_err(|error| io_error(format!("copying {}", source.display()), error))?;
    output
        .sync_all()
        .map_err(|error| io_error(format!("flushing {}", destination.display()), error))?;
    Ok(())
}

/// Remove a file if it exists, ignoring "not found".
pub fn remove_file_if_exists(path: &Path) -> Result<bool, LifecycleError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(format!("removing {}", path.display()), error)),
    }
}
