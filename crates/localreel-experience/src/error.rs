//! Stable error codes shared by the server, the CLI and the phone.
//!
//! Every rejection names one code from this list. The three implementations
//! agree on the code even when their prose differs; the fixtures in
//! `docs/contracts/` assert codes, not sentences, so a wording change cannot
//! silently turn a refusal into an acceptance.

use std::fmt;

/// Every code the contract defines, in one place so a new variant cannot be
/// added without deciding what the other two ends should print.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    ManifestTooLarge,
    ManifestJson,
    SchemaUnsupported,
    IdInvalid,
    VersionInvalid,
    KindInvalid,
    NameInvalid,
    DescriptionInvalid,
    PlatformUnsupported,
    HostRangeInvalid,
    HostIncompatible,
    CapabilityUnknown,
    PermissionUnknown,
    DependencyInvalid,
    DependencyCycle,
    ConflictSelf,
    EntryInvalid,
    EntryMissing,
    ResourceMissing,
    ResourceUnsafe,
    ResourceDigestMismatch,
    DocumentJson,
    PageUnknown,
    NodeUnknown,
    ActionInvalid,
    BindingUnknown,
    TreeTooDeep,
    TreeTooBig,
    DuplicateKey,
    PackageTooLarge,
    UnsafeEntry,
    ArchiveInvalid,
    TooManyEntries,
    ExtractedTooLarge,
    BytesMismatch,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManifestTooLarge => "manifest_too_large",
            Self::ManifestJson => "manifest_json",
            Self::SchemaUnsupported => "schema_unsupported",
            Self::IdInvalid => "id_invalid",
            Self::VersionInvalid => "version_invalid",
            Self::KindInvalid => "kind_invalid",
            Self::NameInvalid => "name_invalid",
            Self::DescriptionInvalid => "description_invalid",
            Self::PlatformUnsupported => "platform_unsupported",
            Self::HostRangeInvalid => "host_range_invalid",
            Self::HostIncompatible => "host_incompatible",
            Self::CapabilityUnknown => "capability_unknown",
            Self::PermissionUnknown => "permission_unknown",
            Self::DependencyInvalid => "dependency_invalid",
            Self::DependencyCycle => "dependency_cycle",
            Self::ConflictSelf => "conflict_self",
            Self::EntryInvalid => "entry_invalid",
            Self::EntryMissing => "entry_missing",
            Self::ResourceMissing => "resource_missing",
            Self::ResourceUnsafe => "resource_unsafe",
            Self::ResourceDigestMismatch => "resource_digest_mismatch",
            Self::DocumentJson => "document_json",
            Self::PageUnknown => "page_unknown",
            Self::NodeUnknown => "node_unknown",
            Self::ActionInvalid => "action_invalid",
            Self::BindingUnknown => "binding_unknown",
            Self::TreeTooDeep => "tree_too_deep",
            Self::TreeTooBig => "tree_too_big",
            Self::DuplicateKey => "duplicate_key",
            Self::PackageTooLarge => "package_too_large",
            Self::UnsafeEntry => "unsafe_entry",
            Self::ArchiveInvalid => "archive_invalid",
            Self::TooManyEntries => "too_many_entries",
            Self::ExtractedTooLarge => "extracted_too_large",
            Self::BytesMismatch => "bytes_mismatch",
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A rejection with a stable code and a human sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExperienceError {
    code: Code,
    message: String,
}

impl ExperienceError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> Code {
        self.code
    }

    /// The wire form: `id_invalid: id must be ...`.
    pub fn wire(&self) -> String {
        format!("{}: {}", self.code.as_str(), self.message)
    }
}

impl fmt::Display for ExperienceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.wire())
    }
}

impl std::error::Error for ExperienceError {}

pub type Result<T> = std::result::Result<T, ExperienceError>;
