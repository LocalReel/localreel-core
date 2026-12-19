//! Error type for unified package inspection and preview.

use std::fmt;

/// A package error with a stable machine-readable code.
///
/// Codes are part of the CLI `--json` contract and of the J11 comparisons; the
/// message is free text for humans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageError {
    /// Stable code such as `format_unsupported`, `files_mismatch` or
    /// `unsafe_path`.
    pub code: &'static str,
    /// Human-readable detail.
    pub message: String,
}

impl PackageError {
    /// Create an error with a stable code and a detail message.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for PackageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PackageError {}

/// Result alias used throughout this crate.
pub type Result<T> = std::result::Result<T, PackageError>;
