//! Input validation shared by the catalog and the built-in grant table.
//!
//! The capability-name rule mirrors T15 (`localreel-package`'s
//! `valid_capability_name`), the package/component id rule mirrors T15's
//! `valid_id`, and roles/platforms/architectures use the T15 vocabulary so a
//! T15 component maps onto a catalog provider without re-spelling values.
//! This crate does not depend on `localreel-package`, so the rules are
//! restated here and pinned by unit tests.

use crate::error::CatalogError;

/// T15 service capability name: `[a-z][a-z0-9-]*(\.[a-z0-9-]+)+`, at most 128
/// characters.
pub(crate) fn valid_capability_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut segments = name.split('.');
    let Some(first) = segments.next() else {
        return false;
    };
    let first_ok = first
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase())
        && first
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if !first_ok {
        return false;
    }
    let mut count = 0;
    for segment in segments {
        count += 1;
        if segment.is_empty()
            || !segment
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            return false;
        }
    }
    count >= 1
}

/// Stable provider id: `[a-z0-9][a-z0-9._-]*`, 1..=128 characters.
pub(crate) fn valid_provider_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 {
        return false;
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '-' | '_'))
}

/// T15 package/component id: dot-separated segments of `[a-z0-9][a-z0-9-]*`,
/// 1..=64 characters.
pub(crate) fn valid_package_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
                && segment
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        })
}

/// Caller identity: 1..=128 bytes, no control characters, no surrounding
/// whitespace. Callers are opaque host-chosen labels (`"user:alice"`,
/// `"plugin:webdav"`, `"source:nas"`, ...); the catalog only compares them.
pub(crate) fn valid_caller(caller: &str) -> bool {
    !caller.is_empty()
        && caller.len() <= 128
        && caller.trim() == caller
        && !caller.chars().any(|ch| ch.is_control())
}

/// Operation/action name: 1..=128 bytes, `[A-Za-z0-9][A-Za-z0-9._:-]*`.
pub(crate) fn valid_operation(operation: &str) -> bool {
    if operation.is_empty() || operation.len() > 128 {
        return false;
    }
    let mut chars = operation.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-'))
}

/// T15 host role vocabulary.
pub(crate) fn valid_role(role: &str) -> bool {
    matches!(role, "server" | "desktop" | "web" | "android" | "ios")
}

/// T15 platform vocabulary.
pub(crate) fn valid_platform(platform: &str) -> bool {
    matches!(platform, "windows" | "linux" | "macos" | "android" | "ios")
}

/// T15 architecture vocabulary.
pub(crate) fn valid_arch(arch: &str) -> bool {
    matches!(arch, "x64" | "arm64" | "x86")
}

/// External source label (for example `host`, `paired`, `core.media`):
/// 1..=64 bytes, `[a-z0-9][a-z0-9._-]*`.
pub(crate) fn valid_source_label(source: &str) -> bool {
    if source.is_empty() || source.len() > 64 {
        return false;
    }
    let mut chars = source.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '-' | '_'))
}

/// Failure reason reported by the host for a provider: non-empty after trim,
/// at most 512 bytes, no control characters.
pub(crate) fn valid_failure_reason(reason: &str) -> bool {
    let trimmed = reason.trim();
    !trimmed.is_empty() && reason.len() <= 512 && !reason.chars().any(|ch| ch.is_control())
}

/// Validate a capability name or return [`CatalogError::InvalidCapabilityName`].
pub(crate) fn check_capability_name(capability: &str) -> Result<(), CatalogError> {
    if valid_capability_name(capability) {
        Ok(())
    } else {
        Err(CatalogError::InvalidCapabilityName {
            capability: capability.to_string(),
        })
    }
}

/// Validate a provider id or return [`CatalogError::InvalidProviderId`].
pub(crate) fn check_provider_id(provider_id: &str) -> Result<(), CatalogError> {
    if valid_provider_id(provider_id) {
        Ok(())
    } else {
        Err(CatalogError::InvalidProviderId {
            provider_id: provider_id.to_string(),
        })
    }
}

/// Validate a caller identity or return [`CatalogError::InvalidCaller`].
pub(crate) fn check_caller(caller: &str) -> Result<(), CatalogError> {
    if valid_caller(caller) {
        Ok(())
    } else {
        Err(CatalogError::InvalidCaller {
            caller: caller.to_string(),
        })
    }
}

/// Validate an operation name or return [`CatalogError::InvalidOperation`].
pub(crate) fn check_operation(operation: &str) -> Result<(), CatalogError> {
    if valid_operation(operation) {
        Ok(())
    } else {
        Err(CatalogError::InvalidOperation {
            operation: operation.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_names_follow_t15_grammar() {
        for good in [
            "storage.provider",
            "media.decode.h264",
            "library.browse",
            "ui.theme.pack",
            "a.b",
            "a-b.c-d.9",
            "x.0",
        ] {
            assert!(valid_capability_name(good), "{good} should be valid");
        }
        for bad in [
            "",
            "storage",
            ".storage",
            "storage.",
            "storage..provider",
            "Storage.provider",
            "storage.Provider",
            "storage_provider.x",
            "1storage.provider",
            "storage.provider ",
            "storage.provide r",
            "storage.provider/extra",
        ] {
            assert!(!valid_capability_name(bad), "{bad:?} must be refused");
        }
        let long = format!("a.{}", "b".repeat(126));
        assert_eq!(long.len(), 128);
        assert!(valid_capability_name(&long));
        let too_long = format!("a.{}", "b".repeat(127));
        assert_eq!(too_long.len(), 129);
        assert!(!valid_capability_name(&too_long));
    }

    #[test]
    fn provider_ids_reject_uppercase_and_slashes() {
        for good in [
            "local",
            "webdav",
            "media.local",
            "plugin-webdav",
            "a_b",
            "p1",
        ] {
            assert!(valid_provider_id(good), "{good} should be valid");
        }
        for bad in [
            "",
            "Local",
            "media/local",
            "media local",
            "-leading",
            ".dot",
            "a:b",
        ] {
            assert!(!valid_provider_id(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn package_ids_follow_t15_id_rule() {
        assert!(valid_package_id("localreel.webdav"));
        assert!(valid_package_id("demo"));
        assert!(!valid_package_id(""));
        assert!(!valid_package_id("Demo"));
        assert!(!valid_package_id("a..b"));
        assert!(!valid_package_id(&"a".repeat(65)));
    }

    #[test]
    fn callers_operations_roles_platforms_and_archs_are_checked() {
        assert!(valid_caller("alice"));
        assert!(valid_caller("user:alice"));
        assert!(valid_caller("plugin:webdav"));
        assert!(!valid_caller(""));
        assert!(!valid_caller(" alice"));
        assert!(!valid_caller("alice\n"));
        assert!(!valid_caller(&"a".repeat(129)));

        assert!(valid_operation("read"));
        assert!(valid_operation("read-range"));
        assert!(valid_operation("media:probe"));
        assert!(!valid_operation(""));
        assert!(!valid_operation("-read"));
        assert!(!valid_operation("read range"));

        for role in ["server", "desktop", "web", "android", "ios"] {
            assert!(valid_role(role));
        }
        assert!(!valid_role("Server"));
        assert!(!valid_role("storage"));
        for platform in ["windows", "linux", "macos", "android", "ios"] {
            assert!(valid_platform(platform));
        }
        assert!(!valid_platform("win32"));
        for arch in ["x64", "arm64", "x86"] {
            assert!(valid_arch(arch));
        }
        assert!(!valid_arch("x86_64"));
    }

    #[test]
    fn source_labels_and_failure_reasons_are_bounded() {
        for good in ["host", "paired", "core.media", "local-1"] {
            assert!(valid_source_label(good));
        }
        for bad in ["", "Host", "host/paired", " host", &"a".repeat(65)] {
            assert!(!valid_source_label(bad));
        }
        assert!(valid_failure_reason("plugin process exited"));
        assert!(!valid_failure_reason(""));
        assert!(!valid_failure_reason("   "));
        assert!(!valid_failure_reason("bad\nreason"));
        assert!(!valid_failure_reason(&"a".repeat(513)));
    }
}
