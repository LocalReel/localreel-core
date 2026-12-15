//! Versioned desktop update manifests (`desktop-update-v2.json`).
//!
//! This is a separate format from the historical `update.json`: the old
//! clients only know the MSI/setup-era asset shape and must reject this one
//! instead of trying to install an EXE through an MSI field. The signature is
//! detached and covers the exact manifest bytes (no self-referential signature
//! field). Trusted keys are passed in by the caller so test roots and a
//! rotation window are explicit.

use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::manifest::{to_hex, verify_signature};
use crate::version;

pub const DESKTOP_SCHEMA: &str = "desktop-update-v2";
pub const PRODUCT: &str = "localreel";
pub const TARGET_INSTALL: &str = "desktop-windows-user";
const MAX_NOTES_BYTES: usize = 64 * 1024;
pub const MAX_SETUP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedKey {
    pub id: String,
    pub public_key_hex: String,
}

#[derive(Debug, Clone)]
pub struct DesktopUpdateContext {
    pub current_version: String,
    pub current_channel: String,
    pub current_platform: String,
    pub maintenance_protocol: u32,
    /// Highest rollback compatibility level this maintenance component understands.
    pub rollback_capability: u32,
    /// Unix seconds; zero disables expiry checking (only for tests that do not test expiry).
    pub now_unix: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopAssetKind {
    Setup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopAsset {
    pub name: String,
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
    pub kind: DesktopAssetKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopUpdateManifest {
    pub schema: String,
    pub product: String,
    pub channel: String,
    pub version: String,
    pub published_at: String,
    /// Oldest installed desktop version allowed to jump straight to this one.
    pub min_from_version: String,
    pub min_maintenance_protocol: u32,
    pub platforms: Vec<String>,
    pub target_install: String,
    pub assets: Vec<DesktopAsset>,
    pub signing_key_id: String,
    /// Minimum rollback capability required of the maintenance component.
    pub rollback_compat_level: u32,
    pub notes: String,
    /// Optional Unix-second expiry; a package offered after this is refused.
    #[serde(default)]
    pub expires_at: Option<u64>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DesktopManifestError {
    #[error("the manifest is not valid JSON: {0}")]
    Json(String),
    #[error("the manifest schema is {0:?}, not {DESKTOP_SCHEMA:?}")]
    BadSchema(String),
    #[error("the manifest is not for the LocalReel product")]
    WrongProduct,
    #[error("the manifest is for another channel ({0:?})")]
    WrongChannel(String),
    #[error("this release has no asset for platform {0:?}")]
    WrongPlatform(String),
    #[error("the manifest targets another install type ({0:?})")]
    WrongTarget(String),
    #[error("the manifest signing key id is not trusted ({0:?})")]
    UnknownKey(String),
    #[error("the signature does not match the manifest")]
    SignatureMismatch,
    #[error("version {latest} is not newer than the installed {current}")]
    NotNewer { latest: String, current: String },
    #[error("installed version {current} is older than the supported minimum {required}")]
    TooOld { current: String, required: String },
    #[error("installed maintenance protocol {current} is older than required {required}")]
    MaintenanceTooOld { current: u32, required: u32 },
    #[error("rollback capability {current} is below the required level {required}")]
    RollbackTooLow { current: u32, required: u32 },
    #[error("the release expired at {expired_at}")]
    Expired { expired_at: u64 },
    #[error("the manifest has no single setup asset: {0}")]
    BadAssets(String),
    #[error("the manifest notes are too large")]
    NotesTooLarge,
    #[error("setup file {path} is {got} bytes, the signed manifest says {expected}")]
    SetupSizeMismatch {
        path: String,
        got: u64,
        expected: u64,
    },
    #[error("setup file {path} has sha256 {got}, the signed manifest says {expected}")]
    SetupDigestMismatch {
        path: String,
        got: String,
        expected: String,
    },
    #[error("cannot read setup file {path}: {message}")]
    SetupIo { path: String, message: String },
}

fn hex_ok(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn asset_name_ok(name: &str) -> bool {
    if name.is_empty() || name.len() > 180 {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    if name.starts_with('.') || name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    !name
        .bytes()
        .any(|byte| byte < 0x20 || matches!(byte, b'<' | b'>' | b'"' | b'|' | b'?' | b'*'))
        && name.to_ascii_lowercase().ends_with(".exe")
        && !name.to_ascii_lowercase().contains(".msi")
}

fn https_url_ok(url: &str) -> bool {
    if !url.starts_with("https://") || url.len() > 2048 {
        return false;
    }
    if url.bytes().any(|byte| byte <= 0x20 || byte == 0x7f) {
        return false;
    }
    let rest = &url["https://".len()..];
    !rest.is_empty() && !rest.starts_with('/') && !rest.contains('@')
}

/// Defense-in-depth checks for an asset that is about to be downloaded
/// directly (a caller could construct a `DesktopAsset` without a manifest).
pub fn validate_asset_for_download(asset: &DesktopAsset) -> Result<(), String> {
    if !asset_name_ok(&asset.name) {
        return Err(format!("unsafe setup asset name {:?}", asset.name));
    }
    if !https_url_ok(&asset.url) {
        return Err(format!("setup asset {:?} needs an https URL", asset.name));
    }
    if !hex_ok(&asset.sha256) {
        return Err(format!(
            "setup asset {:?} has a malformed sha256",
            asset.name
        ));
    }
    if asset.bytes == 0 || asset.bytes > MAX_SETUP_BYTES {
        return Err(format!(
            "setup asset {:?} has an implausible size",
            asset.name
        ));
    }
    Ok(())
}

/// Hash a file without loading it into memory.
pub fn sha256_file(path: &Path) -> Result<String, DesktopManifestError> {
    let mut file = File::open(path).map_err(|error| DesktopManifestError::SetupIo {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| DesktopManifestError::SetupIo {
                path: path.display().to_string(),
                message: error.to_string(),
            })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(to_hex(&hasher.finalize()))
}

/// Offline package check: the selected local Setup must match the size and
/// SHA-256 of the asset named by the signed manifest. Online downloads use
/// the same size/digest fields and finish with this same identity.
pub fn verify_local_setup(path: &Path, asset: &DesktopAsset) -> Result<(), DesktopManifestError> {
    if asset.kind != DesktopAssetKind::Setup {
        return Err(DesktopManifestError::BadAssets("not a setup asset".into()));
    }
    validate_asset_for_download(asset).map_err(DesktopManifestError::BadAssets)?;
    let metadata = std::fs::metadata(path).map_err(|error| DesktopManifestError::SetupIo {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    if metadata.len() != asset.bytes {
        return Err(DesktopManifestError::SetupSizeMismatch {
            path: path.display().to_string(),
            got: metadata.len(),
            expected: asset.bytes,
        });
    }
    let got = sha256_file(path)?;
    if got != asset.sha256 {
        return Err(DesktopManifestError::SetupDigestMismatch {
            path: path.display().to_string(),
            got,
            expected: asset.sha256.clone(),
        });
    }
    Ok(())
}

impl DesktopUpdateManifest {
    /// Parse an already-signature-checked manifest body.
    pub fn parse(bytes: &[u8]) -> Result<Self, DesktopManifestError> {
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let manifest: DesktopUpdateManifest = serde_json::from_slice(bytes)
            .map_err(|error| DesktopManifestError::Json(error.to_string()))?;
        Ok(manifest)
    }

    pub fn validate_shape(&self) -> Result<(), DesktopManifestError> {
        if self.schema != DESKTOP_SCHEMA {
            return Err(DesktopManifestError::BadSchema(self.schema.clone()));
        }
        if self.product != PRODUCT {
            return Err(DesktopManifestError::WrongProduct);
        }
        if self.notes.len() > MAX_NOTES_BYTES {
            return Err(DesktopManifestError::NotesTooLarge);
        }
        if self.signing_key_id.trim().is_empty() {
            return Err(DesktopManifestError::UnknownKey(
                self.signing_key_id.clone(),
            ));
        }
        if !version::is_newer(&self.version, "") {
            return Err(DesktopManifestError::BadAssets("bad version".into()));
        }
        if !version::is_newer(&self.min_from_version, "") {
            return Err(DesktopManifestError::BadAssets(
                "bad minimum version".into(),
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        let mut hashes = std::collections::BTreeSet::new();
        let mut setup_count = 0usize;
        for asset in &self.assets {
            if !asset_name_ok(&asset.name) {
                return Err(DesktopManifestError::BadAssets(format!(
                    "unsafe asset name {:?}",
                    asset.name
                )));
            }
            if !https_url_ok(&asset.url) {
                return Err(DesktopManifestError::BadAssets(format!(
                    "asset {:?} needs an https URL",
                    asset.name
                )));
            }
            if !hex_ok(&asset.sha256) {
                return Err(DesktopManifestError::BadAssets(format!(
                    "asset {:?} has a malformed sha256",
                    asset.name
                )));
            }
            if asset.bytes == 0 || asset.bytes > MAX_SETUP_BYTES {
                return Err(DesktopManifestError::BadAssets(format!(
                    "asset {:?} has an implausible size",
                    asset.name
                )));
            }
            if !names.insert(asset.name.to_ascii_lowercase()) {
                return Err(DesktopManifestError::BadAssets(format!(
                    "duplicate asset name {:?}",
                    asset.name
                )));
            }
            if !hashes.insert(asset.sha256.clone()) {
                return Err(DesktopManifestError::BadAssets(
                    "two assets carry the same digest".into(),
                ));
            }
            if asset.kind == DesktopAssetKind::Setup {
                setup_count += 1;
            }
        }
        if setup_count != 1 || self.assets.len() != 1 {
            return Err(DesktopManifestError::BadAssets(format!(
                "expected exactly one setup asset, found {} assets / {} setup",
                self.assets.len(),
                setup_count
            )));
        }
        Ok(())
    }

    pub fn setup_asset(&self) -> Result<&DesktopAsset, DesktopManifestError> {
        self.assets
            .iter()
            .find(|asset| asset.kind == DesktopAssetKind::Setup)
            .ok_or_else(|| DesktopManifestError::BadAssets("no setup asset".into()))
    }

    /// Verify signature + shape + applicability to this installation.
    pub fn load_verified(
        bytes: &[u8],
        signature_hex: &str,
        trusted_keys: &[TrustedKey],
        context: &DesktopUpdateContext,
    ) -> Result<Self, DesktopManifestError> {
        // Parse the untrusted body only to learn which key id was named; the
        // signature is still checked over the exact original bytes below.
        let parse_bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let preview: serde_json::Value = serde_json::from_slice(parse_bytes)
            .map_err(|error| DesktopManifestError::Json(error.to_string()))?;
        let key_id = preview
            .get("signing_key_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| DesktopManifestError::UnknownKey(String::new()))?;
        let key = trusted_keys
            .iter()
            .find(|key| key.id == key_id)
            .ok_or_else(|| DesktopManifestError::UnknownKey(key_id.to_string()))?;
        verify_signature(bytes, signature_hex, &key.public_key_hex).map_err(
            |error| match error {
                crate::manifest::ManifestError::SignatureMismatch => {
                    DesktopManifestError::SignatureMismatch
                }
                _ => DesktopManifestError::SignatureMismatch,
            },
        )?;
        let manifest = Self::parse(bytes)?;
        manifest.validate_shape()?;
        if manifest.channel != context.current_channel {
            return Err(DesktopManifestError::WrongChannel(manifest.channel.clone()));
        }
        if !manifest
            .platforms
            .iter()
            .any(|platform| platform == &context.current_platform)
        {
            return Err(DesktopManifestError::WrongPlatform(
                context.current_platform.clone(),
            ));
        }
        if manifest.target_install != TARGET_INSTALL {
            return Err(DesktopManifestError::WrongTarget(
                manifest.target_install.clone(),
            ));
        }
        if manifest.min_maintenance_protocol > context.maintenance_protocol {
            return Err(DesktopManifestError::MaintenanceTooOld {
                current: context.maintenance_protocol,
                required: manifest.min_maintenance_protocol,
            });
        }
        if manifest.rollback_compat_level > context.rollback_capability {
            return Err(DesktopManifestError::RollbackTooLow {
                current: context.rollback_capability,
                required: manifest.rollback_compat_level,
            });
        }
        if !version::is_newer(&manifest.version, &context.current_version) {
            return Err(DesktopManifestError::NotNewer {
                latest: manifest.version.clone(),
                current: context.current_version.clone(),
            });
        }
        if version::is_newer(&manifest.min_from_version, &context.current_version) {
            return Err(DesktopManifestError::TooOld {
                current: context.current_version.clone(),
                required: manifest.min_from_version.clone(),
            });
        }
        if let Some(expires_at) = manifest.expires_at {
            if context.now_unix > 0 && context.now_unix > expires_at {
                return Err(DesktopManifestError::Expired {
                    expired_at: expires_at,
                });
            }
        }
        Ok(manifest)
    }
}

/// Hex helper reused by release tooling and tests.
pub fn public_key_hex(key: &VerifyingKey) -> String {
    to_hex(key.as_bytes())
}

/// Verify a detached signature with an explicit key (used by tests/rotation).
pub fn verify_with_key(body: &[u8], signature_hex: &str, key: &TrustedKey) -> bool {
    verify_signature(body, signature_hex, &key.public_key_hex).is_ok()
}

#[allow(dead_code)]
fn signature_is_valid(signature: &Signature, key: &VerifyingKey, bytes: &[u8]) -> bool {
    key.verify_strict(bytes, signature).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    const PRIVATE_A: [u8; 32] = [7u8; 32];
    const PRIVATE_B: [u8; 32] = [9u8; 32];

    fn trusted() -> Vec<TrustedKey> {
        let a = SigningKey::from_bytes(&PRIVATE_A);
        let b = SigningKey::from_bytes(&PRIVATE_B);
        vec![
            TrustedKey {
                id: "test-a".into(),
                public_key_hex: public_key_hex(&a.verifying_key()),
            },
            TrustedKey {
                id: "test-b".into(),
                public_key_hex: public_key_hex(&b.verifying_key()),
            },
        ]
    }

    fn base_context() -> DesktopUpdateContext {
        DesktopUpdateContext {
            current_version: "0.5.29".into(),
            current_channel: "stable".into(),
            current_platform: "windows-x64".into(),
            maintenance_protocol: 1,
            rollback_capability: 1,
            now_unix: 1000,
        }
    }

    fn body(version: &str, key_id: &str) -> String {
        serde_json::json!({
            "schema": DESKTOP_SCHEMA,
            "product": PRODUCT,
            "channel": "stable",
            "version": version,
            "published_at": "2026-12-15T00:00:00Z",
            "min_from_version": "0.5.0",
            "min_maintenance_protocol": 1,
            "platforms": ["windows-x64"],
            "target_install": TARGET_INSTALL,
            "assets": [{
                "name": "LocalReel-Setup-0.6.0-windows-x64.exe",
                "url": "https://example.invalid/LocalReel-Setup-0.6.0-windows-x64.exe",
                "bytes": 1234,
                "sha256": "aa".repeat(32),
                "kind": "setup"
            }],
            "signing_key_id": key_id,
            "rollback_compat_level": 1,
            "notes": "synthetic test release",
            "expires_at": 2000
        })
        .to_string()
    }

    fn sign(data: &str, private: [u8; 32]) -> String {
        let key = SigningKey::from_bytes(&private);
        to_hex(&key.sign(data.as_bytes()).to_bytes())
    }

    #[test]
    fn accepts_a_signed_current_release_and_supports_key_rotation() {
        let data = body("0.6.0", "test-a");
        let manifest = DesktopUpdateManifest::load_verified(
            data.as_bytes(),
            &sign(&data, PRIVATE_A),
            &trusted(),
            &base_context(),
        )
        .unwrap();
        assert_eq!(manifest.version, "0.6.0");
        assert_eq!(
            manifest.setup_asset().unwrap().name,
            "LocalReel-Setup-0.6.0-windows-x64.exe"
        );

        // Same shape signed by the next root is accepted while both keys are trusted.
        let rotated = body("0.6.1", "test-b");
        DesktopUpdateManifest::load_verified(
            rotated.as_bytes(),
            &sign(&rotated, PRIVATE_B),
            &trusted(),
            &base_context(),
        )
        .unwrap();
    }

    #[test]
    fn rejects_tampering_unknown_key_and_old_clients() {
        let data = body("0.6.0", "test-a");
        let tampered = data.replace("synthetic test release", "evil");
        assert_eq!(
            DesktopUpdateManifest::load_verified(
                tampered.as_bytes(),
                &sign(&tampered, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap()
            .schema,
            DESKTOP_SCHEMA
        );
        assert_eq!(
            DesktopUpdateManifest::load_verified(
                tampered.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::SignatureMismatch
        );
        let unknown = body("0.6.0", "test-c");
        assert_eq!(
            DesktopUpdateManifest::load_verified(
                unknown.as_bytes(),
                &sign(&unknown, PRIVATE_C),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::UnknownKey("test-c".into())
        );
        // The historical client never accepts the new shape as a valid update.
        assert!(crate::manifest::Manifest::parse(data.as_bytes()).is_err());
    }

    const PRIVATE_C: [u8; 32] = [11u8; 32];

    #[test]
    fn rejects_wrong_product_channel_platform_target_and_protocol() {
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        value["product"] = serde_json::Value::String("other".into());
        let data = value.to_string();
        assert_eq!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::WrongProduct
        );
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        value["platforms"] = serde_json::json!(["linux-x64"]);
        let data = value.to_string();
        assert_eq!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::WrongPlatform("windows-x64".into())
        );
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        value["target_install"] = serde_json::Value::String("server-zip".into());
        let data = value.to_string();
        assert_eq!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::WrongTarget("server-zip".into())
        );
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        value["min_maintenance_protocol"] = serde_json::json!(2);
        let data = value.to_string();
        assert!(matches!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::MaintenanceTooOld { .. }
        ));
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        value["channel"] = serde_json::Value::String("beta".into());
        let data = value.to_string();
        assert!(matches!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::WrongChannel(_)
        ));
        let mut ctx = base_context();
        ctx.current_version = "0.6.0".into();
        let data = body("0.6.0", "test-a");
        assert!(matches!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &ctx
            )
            .unwrap_err(),
            DesktopManifestError::NotNewer { .. }
        ));
        let mut ctx = base_context();
        ctx.current_version = "0.4.0".into();
        let data = body("0.6.0", "test-a");
        assert!(matches!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &ctx
            )
            .unwrap_err(),
            DesktopManifestError::TooOld { .. }
        ));
    }

    #[test]
    fn rejects_expired_wrong_asset_shape_and_unsafe_names() {
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        value["expires_at"] = serde_json::json!(999);
        let data = value.to_string();
        assert!(matches!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::Expired { .. }
        ));
        for (field, new_value) in [
            ("name", serde_json::json!("../evil.exe")),
            ("name", serde_json::json!("evil.msi")),
            ("url", serde_json::json!("http://example.invalid/a.exe")),
            ("sha256", serde_json::json!("AA".repeat(32))),
            ("bytes", serde_json::json!(0)),
            ("kind", serde_json::json!("msi")),
        ] {
            let mut value: serde_json::Value =
                serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
            value["assets"][0][field] = new_value.clone();
            let data = value.to_string();
            let result = DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context(),
            );
            assert!(result.is_err(), "{field} should be refused");
        }
        // A second asset is not a single setup package.
        let mut value: serde_json::Value = serde_json::from_str(&body("0.6.0", "test-a")).unwrap();
        let clone = value["assets"][0].clone();
        value["assets"].as_array_mut().unwrap().push(clone);
        let data = value.to_string();
        assert!(matches!(
            DesktopUpdateManifest::load_verified(
                data.as_bytes(),
                &sign(&data, PRIVATE_A),
                &trusted(),
                &base_context()
            )
            .unwrap_err(),
            DesktopManifestError::BadAssets(_)
        ));
    }

    #[test]
    fn offline_setup_must_match_the_signed_asset_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let setup = directory
            .path()
            .join("LocalReel-Setup-0.6.0-windows-x64.exe");
        let bytes = b"synthetic setup bytes for offline verification";
        std::fs::write(&setup, bytes).unwrap();
        let digest = sha256_file(&setup).unwrap();
        let asset = DesktopAsset {
            name: "LocalReel-Setup-0.6.0-windows-x64.exe".into(),
            url: "https://example.invalid/LocalReel-Setup-0.6.0-windows-x64.exe".into(),
            bytes: bytes.len() as u64,
            sha256: digest.clone(),
            kind: DesktopAssetKind::Setup,
        };
        verify_local_setup(&setup, &asset).unwrap();

        let mut same_size = bytes.to_vec();
        same_size[0] ^= 0xFF;
        std::fs::write(&setup, &same_size).unwrap();
        assert!(matches!(
            verify_local_setup(&setup, &asset).unwrap_err(),
            DesktopManifestError::SetupDigestMismatch { .. }
        ));

        std::fs::write(&setup, b"short").unwrap();
        assert!(matches!(
            verify_local_setup(&setup, &asset).unwrap_err(),
            DesktopManifestError::SetupSizeMismatch { .. }
        ));

        let mut wrong = asset.clone();
        wrong.sha256 = "AA".repeat(32);
        assert!(matches!(
            verify_local_setup(&setup, &wrong).unwrap_err(),
            DesktopManifestError::BadAssets(_)
        ));
        let missing = directory.path().join("missing.exe");
        assert!(matches!(
            verify_local_setup(&missing, &asset).unwrap_err(),
            DesktopManifestError::SetupIo { .. }
        ));
    }
}
