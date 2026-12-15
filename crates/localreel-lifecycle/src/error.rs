//! Stable error codes for the lifecycle contract.
//!
//! User-facing text is localized by the caller; the codes below never change
//! meaning and are safe to log without exposing private paths or credentials.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("I/O error while {context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid JSON in {path}: {message}")]
    Json { path: String, message: String },
    #[error("database error while {context}: {message}")]
    Database { context: String, message: String },
    #[error("the installation identity is missing or invalid: {0}")]
    InvalidIdentity(String),
    #[error("LocalReel is not installed at {0}")]
    NotInstalled(PathBuf),
    #[error("LocalReel is already installed at {0}")]
    AlreadyInstalled(PathBuf),
    #[error("another maintenance operation is running: {0}")]
    Locked(String),
    #[error("unsafe path: {0}")]
    UnsafePath(String),
    #[error("invalid release manifest: {0}")]
    InvalidManifest(String),
    #[error(
        "release payload does not match its manifest at {path}: expected {expected}, got {actual}"
    )]
    PayloadMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("version regression refused: installed {installed}, package {incoming}")]
    VersionRegression { installed: String, incoming: String },
    #[error("same version {version} with a different digest is refused")]
    SameVersionDifferentDigest { version: String },
    #[error("package version {version} is already installed; use repair instead")]
    AlreadyCurrent { version: String },
    #[error("an unfinished transaction exists: {0}")]
    PendingTransaction(String),
    #[error("recovery failed: {0}")]
    RecoveryFailed(String),
    #[error("health check failed: {0}")]
    HealthFailed(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("fault injected for testing at {0}")]
    FaultInjected(String),
    #[error("uninstall refused: {0}")]
    UninstallRefused(String),
    #[error("update manifest or setup rejected: {0}")]
    UpdateManifest(#[from] localreel_update::DesktopManifestError),
}

impl LifecycleError {
    /// Stable machine-readable code. Kept separate from the English message
    /// so the UI can translate without matching on prose.
    pub fn code(&self) -> &'static str {
        match self {
            LifecycleError::Io { .. } => "lifecycle.io",
            LifecycleError::Json { .. } => "lifecycle.json",
            LifecycleError::Database { .. } => "database.error",
            LifecycleError::InvalidIdentity(_) => "identity.invalid",
            LifecycleError::NotInstalled(_) => "install.not_found",
            LifecycleError::AlreadyInstalled(_) => "install.already_exists",
            LifecycleError::Locked(_) => "maintenance.locked",
            LifecycleError::UnsafePath(_) => "path.unsafe",
            LifecycleError::InvalidManifest(_) => "manifest.invalid",
            LifecycleError::PayloadMismatch { .. } => "payload.mismatch",
            LifecycleError::VersionRegression { .. } => "version.regression",
            LifecycleError::SameVersionDifferentDigest { .. } => "version.same_different_digest",
            LifecycleError::AlreadyCurrent { .. } => "version.already_current",
            LifecycleError::PendingTransaction(_) => "transaction.pending",
            LifecycleError::RecoveryFailed(_) => "recovery.failed",
            LifecycleError::HealthFailed(_) => "health.failed",
            LifecycleError::Unsupported(_) => "operation.unsupported",
            LifecycleError::FaultInjected(_) => "test.fault_injected",
            LifecycleError::UninstallRefused(_) => "uninstall.refused",
            LifecycleError::UpdateManifest(_) => "update.manifest_rejected",
        }
    }
}

pub fn io_error(context: impl Into<String>, source: io::Error) -> LifecycleError {
    LifecycleError::Io {
        context: context.into(),
        source,
    }
}
