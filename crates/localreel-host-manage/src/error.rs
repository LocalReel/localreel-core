//! Error type for host management and the T18/18a harness.

use thiserror::Error;

use localreel_kernel::error::KernelError;
use localreel_plugin::PluginError;

pub type Result<T> = std::result::Result<T, HostError>;

#[derive(Debug, Error)]
pub enum HostError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("config unavailable: {0}")]
    ConfigUnavailable(String),
    #[error("database unavailable: {0}")]
    DatabaseUnavailable(String),
    #[error("unsigned package: {0}")]
    UnsignedPackage(String),
    #[error("digest mismatch: {0}")]
    DigestMismatch(String),
    #[error("unknown publisher: {0}")]
    UnknownPublisher(String),
    #[error("publisher inactive: {0}")]
    PublisherInactive(String),
    #[error("invalid signature: {0}")]
    InvalidSignature(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid TOML: {0}")]
    Toml(String),
    #[error("kernel error: {0}")]
    Kernel(#[from] KernelError),
    #[error("plugin error: {0}")]
    Plugin(#[from] PluginError),
}

impl HostError {
    /// Stable machine-readable error code for CLI JSON and evidence.
    pub fn code(&self) -> &'static str {
        match self {
            HostError::InvalidInput(_) => "invalid_input",
            HostError::NotFound(_) => "not_found",
            HostError::Conflict(_) => "conflict",
            HostError::ConfigUnavailable(_) => "config_unavailable",
            HostError::DatabaseUnavailable(_) => "database_unavailable",
            HostError::UnsignedPackage(_) => "unsigned_package",
            HostError::DigestMismatch(_) => "digest_mismatch",
            HostError::UnknownPublisher(_) => "unknown_publisher",
            HostError::PublisherInactive(_) => "publisher_inactive",
            HostError::InvalidSignature(_) => "invalid_signature",
            HostError::Io(_) => "io_error",
            HostError::Json(_) => "json_error",
            HostError::Toml(_) => "invalid_toml",
            HostError::Kernel(_) => "kernel_error",
            HostError::Plugin(_) => "plugin_error",
        }
    }
}

impl From<toml::de::Error> for HostError {
    fn from(error: toml::de::Error) -> Self {
        HostError::Toml(error.to_string())
    }
}

impl From<toml::ser::Error> for HostError {
    fn from(error: toml::ser::Error) -> Self {
        HostError::Toml(error.to_string())
    }
}
