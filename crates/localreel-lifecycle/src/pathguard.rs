//! Shared path safety for manifests, staging and cleanup.
//!
//! Release manifests, install roots and uninstall targets all pass through
//! these checks. A name such as `cache` or `localreel.db` is never proof of
//! ownership; ownership comes from the signed/verified manifest.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::LifecycleError;

const MAX_RELATIVE_LEN: usize = 512;
const MAX_COMPONENT_LEN: usize = 255;

/// Validate a manifest-relative path: forward slashes, no traversal, no
/// device names, no alternate data streams, no trailing dot/space.
pub fn validate_relative_path(text: &str) -> Result<(), LifecycleError> {
    let reject =
        |reason: &str| LifecycleError::UnsafePath(format!("manifest path {text:?}: {reason}"));
    if text.is_empty() {
        return Err(reject("empty path"));
    }
    if text.len() > MAX_RELATIVE_LEN {
        return Err(reject("path is too long"));
    }
    if text.contains('\\') {
        return Err(reject("backslash separator is not allowed"));
    }
    if text.starts_with('/') {
        return Err(reject("path is absolute"));
    }
    if text.contains(':') {
        return Err(reject("drive prefix or alternate stream is not allowed"));
    }
    if text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(reject("control character is not allowed"));
    }
    if text
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(reject("reserved character is not allowed"));
    }
    for component in text.split('/') {
        if component.is_empty() {
            return Err(reject("empty component"));
        }
        if component.len() > MAX_COMPONENT_LEN {
            return Err(reject("component is too long"));
        }
        if component == "." || component == ".." {
            return Err(reject("dot component is not allowed"));
        }
        if component.starts_with(' ') || component.ends_with(' ') || component.ends_with('.') {
            return Err(reject(
                "component has leading/trailing space or trailing dot",
            ));
        }
        let base = component.split('.').next().unwrap_or(component);
        let upper = base.to_ascii_uppercase();
        let reserved = matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && (upper.as_bytes()[3] == b'1'
                || upper.as_bytes()[3] == b'2'
                || upper.as_bytes()[3] == b'3'
                || upper.as_bytes()[3] == b'4'
                || upper.as_bytes()[3] == b'5'
                || upper.as_bytes()[3] == b'6'
                || upper.as_bytes()[3] == b'7'
                || upper.as_bytes()[3] == b'8'
                || upper.as_bytes()[3] == b'9'));
        if reserved {
            return Err(reject("reserved device name"));
        }
    }
    Ok(())
}

/// Whether a metadata entry is a symbolic link, junction or any other
/// reparse point that could escape the install root.
pub fn is_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

/// Walk from the root down to `relative`, refusing any existing reparse point
/// in the chain. The final component is included when it exists.
pub fn reject_reparse_chain(root: &Path, relative: &Path) -> Result<(), LifecycleError> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(name) => current.push(name),
            _ => {
                return Err(LifecycleError::UnsafePath(format!(
                    "relative path {} contains a non-normal component",
                    relative.display()
                )))
            }
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if is_reparse(&metadata) {
                    return Err(LifecycleError::UnsafePath(format!(
                        "{} is a symlink/junction/reparse point",
                        current.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(LifecycleError::Io {
                    context: format!("checking {}", current.display()),
                    source: error,
                })
            }
        }
    }
    Ok(())
}

/// Join a validated manifest path under a root and confirm containment. Does
/// not require the target to exist.
pub fn join_under(root: &Path, relative: &str) -> Result<PathBuf, LifecycleError> {
    validate_relative_path(relative)?;
    let mut path = root.to_path_buf();
    for component in relative.split('/') {
        path.push(component);
    }
    let lexical: PathBuf = path.components().collect();
    if !lexical.starts_with(root) {
        return Err(LifecycleError::UnsafePath(format!(
            "{relative:?} escapes {}",
            root.display()
        )));
    }
    Ok(path)
}

/// Canonicalise an install root and refuse roots that must never be owned by
/// a per-user install (drive root, Windows directory, user profile root).
pub fn normalize_install_root(root: &Path) -> Result<PathBuf, LifecycleError> {
    let canonical = fs::canonicalize(root).map_err(|error| LifecycleError::Io {
        context: format!("canonicalizing install root {}", root.display()),
        source: error,
    })?;
    if !canonical.is_dir() {
        return Err(LifecycleError::UnsafePath(format!(
            "install root {} is not a directory",
            canonical.display()
        )));
    }
    let components: Vec<String> = canonical
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    if canonical.parent().is_none() || components.is_empty() {
        return Err(LifecycleError::UnsafePath(
            "a drive or filesystem root cannot be an install root".into(),
        ));
    }
    if components.last().map(String::as_str) == Some("windows")
        || components.windows(2).any(|pair| pair[0] == "windows")
    {
        return Err(LifecycleError::UnsafePath(
            "the Windows directory cannot be an install root".into(),
        ));
    }
    if components.first().map(String::as_str) == Some("users") && components.len() <= 2 {
        return Err(LifecycleError::UnsafePath(
            "a user profile root cannot be an install root".into(),
        ));
    }
    Ok(canonical)
}

/// True when `candidate` is `root` itself or inside it, lexically.
pub fn is_inside(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}
