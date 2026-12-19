//! DB-free host management library.
//!
//! [`HostManager`] manages plugins through three host-owned pieces of state:
//! the package directory (`<data_dir>/plugins`), the host TOML
//! (`<data_dir>/localreel.toml` by default) and the host grant ledger
//! (`<data_dir>/user/grants.json` + `grants.meta.json`). It never opens a
//! database, never needs an account and never listens on a socket.
//!
//! When a command needs live lifecycle (`start`/`restart`/`enable`/`disable`/
//! `uninstall` with a supervisor), the manager builds a DB-free
//! [`PluginHost`] (`Option<Database> == None`) in-process. This is a local
//! maintenance path: it does not talk to a running server over IPC (18a adds no
//! cross-process protocol). `enable`/`disable` persist the TOML switch and can
//! optionally apply it to the in-process host; `restart` runs the in-process
//! host supervisor; `uninstall` stops the in-process entry (if any), removes
//! the config entry, staged packages and extracted generations, and keeps user
//! data and the grant ledger untouched.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use localreel_db::Database;
use localreel_kernel::config as kernel_config;
use localreel_plugin::host_ledger::{grants_path_in, meta_path_in};
use localreel_plugin::{
    safe_artifact_segment, AccessDecision, ActiveProvider, CapabilityGrant, CapabilityReport,
    FeatureAvailability, GrantChange, GrantLedgerSnapshot, HostGrantLedger, LegacyImportReport,
    PluginFailure, PluginHost, PluginSpec, PluginState, ProviderSink,
};
use serde::Serialize;
use serde_json::Value;

use crate::config::{ensure_config_bootstrap, HostConfigView, HostPaths, PluginEntry};
use crate::error::{HostError, Result};
use crate::migrate;

/// A sink for the DB-free host: no storage providers are registered because
/// management does not resolve media.
struct NoopSink;

impl ProviderSink for NoopSink {
    fn register(&self, _kind: &str, _provider: Arc<dyn localreel_kernel::storage::Storage>) {}
    fn unregister(&self, _kind: &str) {}
    fn roots(&self, _kind: &str) -> Vec<String> {
        Vec::new()
    }
}

struct RuntimeSession {
    host: Arc<PluginHost>,
}

/// What the manager knows about one configured plugin.
#[derive(Debug, Clone, Serialize)]
pub struct PluginView {
    pub id: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub package: String,
    pub package_exists: bool,
    pub enabled: bool,
    pub configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    pub signed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<PluginState>,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub grants: Vec<GrantView>,
}

/// Summary of one ledger grant for display.
#[derive(Debug, Clone, Serialize)]
pub struct GrantView {
    pub capability: String,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
}

/// Result of `host-manage list`.
#[derive(Debug, Clone, Serialize)]
pub struct HostListReport {
    pub data_dir: String,
    pub config_path: String,
    pub install_root: String,
    pub config_exists: bool,
    pub runtime_started: bool,
    pub database_opened: bool,
    pub grants_source: &'static str,
    pub ledger_revision: u64,
    pub ledger_active: usize,
    pub ledger_revoked: usize,
    pub plugins: Vec<PluginView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub features: Option<FeatureAvailability>,
}

/// Result of `host-manage inspect`.
#[derive(Debug, Clone, Serialize)]
pub struct InspectReport {
    pub path: String,
    pub sha256: String,
    pub manifest: localreel_plugin::Manifest,
    pub signature_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    pub capabilities: Vec<String>,
    pub permissions: Vec<String>,
}

/// Result of `host-manage stage`.
#[derive(Debug, Clone, Serialize)]
pub struct StageReport {
    pub id: String,
    pub version: String,
    pub staged_path: String,
    pub metadata_path: String,
    pub sha256: String,
    pub publisher: Option<String>,
    pub signature_verified: bool,
    pub manifest: localreel_plugin::Manifest,
}

/// Result of `host-manage install`.
#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub installed: bool,
    pub id: String,
    pub version: String,
    pub package: String,
    pub config_path: String,
    pub config_created: bool,
    pub signature_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    /// Observed supervisor state of the new generation when a maintenance host
    /// was live; `None` when no runtime session existed. On a placeholder or
    /// failing package this is `failed`, and `error` explains why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<PluginState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// True only when a live replacement was observed to publish a new
    /// generation that reached `Running`. A committed `replace` whose new
    /// generation failed to start reports `false` (F4) and keeps
    /// `restart_required = true`; it never claims success just because
    /// `replace` returned.
    pub restarted: bool,
    pub restart_required: bool,
}

/// Result of `enable`/`disable`.
#[derive(Debug, Clone, Serialize)]
pub struct ControlReport {
    pub id: String,
    pub enabled: bool,
    pub persisted: bool,
    pub runtime_applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<PluginState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub restart_required: bool,
}

/// Result of `restart`.
#[derive(Debug, Clone, Serialize)]
pub struct RestartReport {
    pub id: String,
    pub runtime_started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<PluginState>,
    pub generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// True only when a newly published generation advanced past the previous
    /// generation and reached `Running` inside the bounded wait. A healthy
    /// `Running` plugin that has not restarted yet no longer yields a false
    /// negative (18a R7), and a failed new generation keeps `restarted=false`
    /// while `state`/`error` report the observed outcome.
    pub restarted: bool,
}

/// Result of `uninstall`.
#[derive(Debug, Clone, Serialize)]
pub struct UninstallReport {
    pub id: String,
    pub config_removed: bool,
    pub package_removed: bool,
    pub generation_removed: bool,
    pub package_kept_external: bool,
    pub runtime_removed: bool,
    pub data_preserved: bool,
    pub grants_preserved: bool,
    pub ledger_revision: u64,
}

/// Result of `start_runtime` (used by the harness and live commands).
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeStartReport {
    pub runtime_started: bool,
    pub configured: usize,
    pub enabled_specs: usize,
    pub disabled_specs: usize,
    pub failures: Vec<PluginFailure>,
    pub uninspectable: Vec<String>,
}

/// Grants report for `grant`/`revoke` listing.
#[derive(Debug, Clone, Serialize)]
pub struct GrantsReport {
    pub revision: u64,
    pub active: usize,
    pub revoked: usize,
    pub grants: Vec<CapabilityGrant>,
    pub ledger: GrantLedgerSnapshot,
}

/// DB-free host manager.
pub struct HostManager {
    paths: HostPaths,
    ledger: HostGrantLedger,
    runtime: Option<RuntimeSession>,
}

impl HostManager {
    /// Open the host state for `paths`. Only the ledger is read here; no
    /// config, package directory or database is created until a mutating
    /// command needs it.
    pub fn open(paths: HostPaths) -> Result<Self> {
        let ledger = HostGrantLedger::open(&paths.data_dir)?;
        Ok(Self {
            paths,
            ledger,
            runtime: None,
        })
    }

    pub fn paths(&self) -> &HostPaths {
        &self.paths
    }

    pub fn ledger(&self) -> &HostGrantLedger {
        &self.ledger
    }

    pub fn runtime_started(&self) -> bool {
        self.runtime.is_some()
    }

    pub fn host(&self) -> Option<&PluginHost> {
        self.runtime.as_ref().map(|session| session.host.as_ref())
    }

    fn new_host(&self, config: &HostConfigView) -> PluginHost {
        PluginHost::with_host_state(
            self.paths.install_root.clone(),
            config.runtime.stop_timeout(),
            config.runtime.limits(),
            self.ledger.clone(),
            None,
            None,
        )
    }

    /// Start an in-process DB-free host supervisor for live lifecycle commands.
    pub fn start_runtime(&mut self) -> Result<RuntimeStartReport> {
        if self.runtime.is_some() {
            return Err(HostError::Conflict(
                "host runtime is already started".into(),
            ));
        }
        let config = HostConfigView::read(&self.paths.config_path)?;
        let host = Arc::new(self.new_host(&config));
        let mut specs = Vec::new();
        let mut uninspectable = Vec::new();
        let mut enabled_specs = 0usize;
        let mut disabled_specs = 0usize;
        for entry in &config.plugins {
            match config.spec_for(entry, entry.enabled) {
                Ok(spec) => {
                    if spec.enabled {
                        enabled_specs += 1;
                    } else {
                        disabled_specs += 1;
                    }
                    specs.push(spec);
                }
                Err(error) => {
                    uninspectable.push(entry.id());
                    host.record_failed(
                        &entry.package,
                        entry.manifest().as_ref(),
                        &error.to_string(),
                    );
                }
            }
        }
        let failures = host.start(specs, Arc::new(NoopSink));
        self.runtime = Some(RuntimeSession { host });
        Ok(RuntimeStartReport {
            runtime_started: true,
            configured: config.plugins.len(),
            enabled_specs,
            disabled_specs,
            failures,
            uninspectable,
        })
    }

    /// Stop the in-process supervisor. Idempotent.
    pub fn shutdown_runtime(&mut self) {
        if let Some(session) = self.runtime.take() {
            session.host.shutdown();
        }
    }

    /// List configured plugins with package, config, runtime and grant state.
    pub fn list(&self) -> Result<HostListReport> {
        let config = HostConfigView::read(&self.paths.config_path)?;
        let snapshot = self.ledger.snapshot()?;
        let mut plugins = Vec::new();
        for entry in &config.plugins {
            plugins.push(self.plugin_view(entry, self.runtime.as_ref()));
        }
        let features = self
            .runtime
            .as_ref()
            .map(|session| session.host.feature_availability());
        Ok(HostListReport {
            data_dir: self.paths.data_dir.to_string_lossy().into_owned(),
            config_path: self.paths.config_path.to_string_lossy().into_owned(),
            install_root: self.paths.install_root.to_string_lossy().into_owned(),
            config_exists: self.paths.config_path.is_file(),
            runtime_started: self.runtime.is_some(),
            database_opened: false,
            grants_source: "ledger",
            ledger_revision: snapshot.revision,
            ledger_active: snapshot.active.len(),
            ledger_revoked: snapshot.revoked.len(),
            plugins,
            features,
        })
    }

    /// Status of one plugin (configured entry plus live state if available).
    pub fn status(&self, id: &str) -> Result<PluginView> {
        let config = HostConfigView::read(&self.paths.config_path)?;
        if let Some(entry) = config.entry_by_id_in(id, &self.paths.install_root) {
            return Ok(self.plugin_view(entry, self.runtime.as_ref()));
        }
        if let Some(descriptor) = self
            .runtime
            .as_ref()
            .and_then(|session| session.host.descriptor(id))
        {
            let grants = self.grants_view(id, Some(&descriptor.version));
            return Ok(PluginView {
                id: descriptor.id.clone(),
                name: Some(descriptor.name.clone()),
                version: Some(descriptor.version.clone()),
                package: descriptor.package.clone(),
                package_exists: Path::new(&descriptor.package).is_file(),
                enabled: descriptor.enabled,
                configured: false,
                sha256: None,
                publisher: None,
                signed: false,
                state: Some(descriptor.state),
                running: descriptor.running,
                error: descriptor.error.clone(),
                grants,
            });
        }
        Err(HostError::NotFound(format!("plugin '{id}'")))
    }

    fn plugin_view(&self, entry: &PluginEntry, runtime: Option<&RuntimeSession>) -> PluginView {
        let manifest = entry.manifest();
        let id = manifest
            .as_ref()
            .map(|manifest| manifest.id.clone())
            .unwrap_or_else(|| entry.id_with_root(&self.paths.install_root));
        let version = manifest.as_ref().map(|manifest| manifest.version.clone());
        let descriptor = runtime.and_then(|session| session.host.descriptor(&id));
        PluginView {
            id: id.clone(),
            name: manifest.as_ref().map(|manifest| manifest.name.clone()),
            version: version.clone(),
            package: entry.package.to_string_lossy().into_owned(),
            package_exists: entry.package.is_file(),
            enabled: descriptor
                .as_ref()
                .map(|descriptor| descriptor.enabled)
                .unwrap_or(entry.enabled),
            configured: true,
            sha256: entry.sha256.clone(),
            publisher: entry.publisher.clone(),
            signed: entry.is_signed(),
            state: descriptor.as_ref().map(|descriptor| descriptor.state),
            running: descriptor
                .as_ref()
                .map(|descriptor| descriptor.running)
                .unwrap_or(false),
            error: descriptor.and_then(|descriptor| descriptor.error.clone()),
            grants: self.grants_view(&id, version.as_deref()),
        }
    }

    fn grants_view(&self, id: &str, version: Option<&str>) -> Vec<GrantView> {
        let Ok(grants) = self.ledger.list(Some(id)) else {
            return Vec::new();
        };
        let now = localreel_kernel::time::now_secs();
        grants
            .into_iter()
            .filter(|grant| version.is_none_or(|version| grant.plugin_version == version))
            .map(|grant| GrantView {
                capability: grant.capability.clone(),
                active: grant.is_active_at(now),
                scope_digest: if grant.scope_digest.is_empty() {
                    None
                } else {
                    Some(grant.scope_digest.clone())
                },
                expires_at: grant.expires_at,
                revoked_at: grant.revoked_at,
            })
            .collect()
    }

    /// Inspect a `.lrplug` package (no side effects).
    pub fn inspect(
        &self,
        package: &Path,
        publisher: Option<&str>,
        signature: Option<&str>,
    ) -> Result<InspectReport> {
        let config = HostConfigView::read(&self.paths.config_path)?;
        let canonical = fs::canonicalize(package).map_err(|error| {
            HostError::InvalidInput(format!("cannot resolve {}: {error}", package.display()))
        })?;
        if !canonical.is_file() {
            return Err(HostError::InvalidInput(format!(
                "{} is not a file",
                canonical.display()
            )));
        }
        let manifest = localreel_plugin::inspect(&canonical)
            .map_err(|error| HostError::InvalidInput(format!("invalid package: {error}")))?;
        let sha256 = localreel_plugin::digest(&canonical)
            .map_err(|error| HostError::InvalidInput(error.to_string()))?;
        let signature_verified =
            verify_publisher_signature(&config, &canonical, publisher, signature)?;
        let capabilities = manifest
            .declared_capabilities()
            .iter()
            .map(|request| request.name.clone())
            .collect();
        let permissions = manifest.permissions.clone();
        Ok(InspectReport {
            path: canonical.to_string_lossy().into_owned(),
            sha256,
            manifest,
            signature_verified,
            publisher: publisher.map(str::to_string),
            capabilities,
            permissions,
        })
    }

    /// Verify and copy a package into `<install_root>/packages/<id>/<version>.lrplug`
    /// with a metadata sidecar. Does not edit config or start anything.
    ///
    /// # Path safety (T18/18ar F1)
    ///
    /// `manifest.id` and `manifest.version` must each be a single
    /// [`localreel_plugin::safe_artifact_segment`] (already enforced by
    /// `Manifest::validate`, and checked again here before any directory is
    /// created). Path separators, `./`, `../`, drive prefixes, empty segments,
    /// reserved device names and trailing dots are rejected; nothing outside
    /// `<install_root>/packages/` can be written. Safe semver versions such as
    /// `0.1.0+build.7` remain valid file names and keep their original name.
    ///
    /// # Signature handling (F8)
    ///
    /// * `publisher` and `signature` are supplied together or not at all.
    /// * Both omitted: the package is staged as **unsigned**
    ///   (`signature_verified = false`). Staging an unsigned package writes
    ///   only under `<install_root>/packages/`; `install` always rejects it
    ///   with `unsigned_package`.
    /// * One of the two supplied, an unknown/revoked/expired publisher, or a
    ///   signature that does not match: `invalid_signature` /
    ///   `unknown_publisher` / `publisher_inactive`, and nothing is written.
    pub fn stage(
        &self,
        package: &Path,
        publisher: Option<&str>,
        signature: Option<&str>,
        expected_sha256: Option<&str>,
    ) -> Result<StageReport> {
        let config = HostConfigView::read(&self.paths.config_path)?;
        let canonical = fs::canonicalize(package).map_err(|error| {
            HostError::InvalidInput(format!("cannot resolve {}: {error}", package.display()))
        })?;
        if !canonical.is_file() {
            return Err(HostError::InvalidInput(format!(
                "{} is not a file",
                canonical.display()
            )));
        }
        let manifest = localreel_plugin::inspect(&canonical)
            .map_err(|error| HostError::InvalidInput(format!("invalid package: {error}")))?;
        // Defence in depth: `inspect`/`Manifest::validate` already rejects an
        // unsafe version, but `stage` constructs file names from it, so check
        // both segments explicitly before touching the filesystem.
        if !safe_artifact_segment(&manifest.id) || !safe_artifact_segment(&manifest.version) {
            return Err(HostError::InvalidInput(format!(
                "unsafe plugin id or version: id={:?}, version={:?}; each must be a single \
                 path-safe segment (no separators, '..', './', drive prefix or control characters)",
                manifest.id, manifest.version
            )));
        }
        let sha256 = localreel_plugin::digest(&canonical)
            .map_err(|error| HostError::InvalidInput(error.to_string()))?;
        if let Some(expected) = expected_sha256 {
            if !expected.eq_ignore_ascii_case(&sha256) {
                return Err(HostError::DigestMismatch(
                    "the package digest does not match the expected SHA-256".into(),
                ));
            }
        }
        let signature_verified =
            verify_publisher_signature(&config, &canonical, publisher, signature)?;

        let directory = self.paths.install_root.join("packages").join(&manifest.id);
        fs::create_dir_all(&directory).map_err(|error| {
            HostError::Io(std::io::Error::new(
                error.kind(),
                format!("cannot create {}: {error}", directory.display()),
            ))
        })?;
        let destination = directory.join(format!("{}.lrplug", manifest.version));
        let temporary = directory.join(format!(".{}.{}.tmp", manifest.version, std::process::id()));
        fs::copy(&canonical, &temporary)?;
        replace_file(&temporary, &destination)?;
        let metadata = serde_json::json!({
            "id": manifest.id,
            "version": manifest.version,
            "sha256": sha256,
            "publisher": publisher,
            "signature": signature,
            "signature_verified": signature_verified,
            "staged_at": localreel_kernel::time::now_secs(),
        });
        let sidecar = directory.join(format!("{}.json", manifest.version));
        atomic_write_json(&sidecar, &metadata)?;
        Ok(StageReport {
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            staged_path: destination.to_string_lossy().into_owned(),
            metadata_path: sidecar.to_string_lossy().into_owned(),
            sha256,
            publisher: publisher.map(str::to_string),
            signature_verified,
            manifest,
        })
    }

    /// Install a staged package: verify metadata/digest/trust, persist the
    /// `[[plugins]]` entry, and hot-restart only when a live host session is
    /// running.
    ///
    /// # Behaviour without a config file (fixed and documented)
    ///
    /// * A staged package must have `signature_verified = true`; unsigned
    ///   packages are always rejected with `unsigned_package`, and nothing is
    ///   written.
    /// * If `<config>` is missing and no bootstrap publisher key is supplied,
    ///   `install` returns `config_unavailable` and writes nothing: without
    ///   trusted publisher keys a signature cannot be verified, so the manager
    ///   does not fabricate trust.
    /// * If `publisher_keys` (`id`, `public_key` hex) are supplied through
    ///   [`Self::install_with_publisher_keys`] / CLI `--publisher-key`, a
    ///   minimal `<data_dir>/localreel.toml` is created safely (never
    ///   overwriting an existing file) containing `[data] dir` and
    ///   `[[publishers]]`; the signature is then verified against those keys
    ///   and the install proceeds (`config_created = true`).
    /// * If a config exists, the supplied bootstrap keys are ignored and the
    ///   existing `[[publishers]]` list is the only trust source. The user's
    ///   file is updated in place (comments/other sections preserved).
    /// * `id`/`version` and the staged metadata's `id`/`version` must be safe
    ///   single path segments and agree with each other and with the staged
    ///   package manifest (F1); mismatches and unsafe names are rejected
    ///   before any config/package write.
    /// * When a maintenance host is live, `restarted` is true only if the
    ///   replacement published a new generation that reached `Running`
    ///   (`state`/`error` report what was observed; F4). A committed replace of
    ///   a failing package reports `restarted = false` and
    ///   `restart_required = true`.
    pub fn install(&mut self, id: &str, version: &str) -> Result<InstallReport> {
        self.install_with_publisher_keys(id, version, &[])
    }

    /// [`Self::install`] with explicit bootstrap publisher keys for a fresh
    /// host (see the no-config behaviour above).
    pub fn install_with_publisher_keys(
        &mut self,
        id: &str,
        version: &str,
        publisher_keys: &[(String, String)],
    ) -> Result<InstallReport> {
        if !safe_artifact_segment(id) || !safe_artifact_segment(version) {
            return Err(HostError::InvalidInput(format!(
                "unsafe plugin id or version: id={id:?}, version={version:?}; each must be a \
                 single path-safe segment (no separators, '..', './', drive prefix or control \
                 characters)"
            )));
        }
        let directory = self.paths.install_root.join("packages").join(id);
        let package = directory.join(format!("{version}.lrplug"));
        let metadata_path = directory.join(format!("{version}.json"));
        if !package.is_file() {
            return Err(HostError::NotFound(
                "that staged package does not exist".into(),
            ));
        }
        let metadata: Value = fs::read(&metadata_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| HostError::Conflict("the staged package has no metadata".into()))?;
        if metadata["signature_verified"].as_bool() != Some(true) {
            return Err(HostError::UnsignedPackage(
                "only packages with a verified publisher signature can be installed".into(),
            ));
        }
        // The sidecar must agree with the requested coordinates and must itself
        // be path-safe (F1): a tampered metadata file must not select another
        // package/version or a traversal path.
        let metadata_id = metadata["id"]
            .as_str()
            .ok_or_else(|| HostError::Conflict("the staged metadata has no id".into()))?;
        let metadata_version = metadata["version"]
            .as_str()
            .ok_or_else(|| HostError::Conflict("the staged metadata has no version".into()))?;
        if !safe_artifact_segment(metadata_id) || !safe_artifact_segment(metadata_version) {
            return Err(HostError::InvalidInput(format!(
                "unsafe staged metadata coordinates: id={metadata_id:?}, \
                 version={metadata_version:?}"
            )));
        }
        if metadata_id != id || metadata_version != version {
            return Err(HostError::Conflict(format!(
                "the staged metadata is for {metadata_id}@{metadata_version}, but \
                 {id}@{version} was requested"
            )));
        }
        let sha256 = metadata["sha256"]
            .as_str()
            .ok_or_else(|| HostError::Conflict("the staged metadata has no sha256".into()))?;
        let actual = localreel_plugin::digest(&package)
            .map_err(|error| HostError::Conflict(error.to_string()))?;
        if !actual.eq_ignore_ascii_case(sha256) {
            return Err(HostError::DigestMismatch(
                "the staged package no longer matches its metadata".into(),
            ));
        }
        let publisher = metadata["publisher"].as_str();
        let signature = metadata["signature"].as_str();
        if publisher.is_none() || signature.is_none() {
            return Err(HostError::UnsignedPackage(
                "the staged package has no verified publisher signature".into(),
            ));
        }
        // Verify the staged package itself against the requested coordinates
        // and the path-safe rules. `inspect` re-validates the manifest; this
        // also closes the "safe file name + unsafe manifest.version" mismatch
        // (for example a package signed after being renamed to 0.2.0.lrplug).
        let staged_manifest = localreel_plugin::inspect(&package)
            .map_err(|error| HostError::InvalidInput(format!("invalid staged package: {error}")))?;
        if !safe_artifact_segment(&staged_manifest.id)
            || !safe_artifact_segment(&staged_manifest.version)
        {
            return Err(HostError::InvalidInput(format!(
                "unsafe plugin id or version inside the staged package: id={:?}, version={:?}",
                staged_manifest.id, staged_manifest.version
            )));
        }
        if staged_manifest.id != id || staged_manifest.version != version {
            return Err(HostError::Conflict(format!(
                "the staged package manifest is {}@{}, but {id}@{version} was requested",
                staged_manifest.id, staged_manifest.version
            )));
        }
        if !self.paths.config_path.is_file() && publisher_keys.is_empty() {
            return Err(HostError::ConfigUnavailable(format!(
                "no configuration file at {}; create it first or pass --publisher-key <id>=<hex> \
                 to bootstrap a minimal config with an explicit trust decision (nothing was written)",
                self.paths.config_path.display()
            )));
        }
        if !self.paths.config_path.is_file() {
            // Bootstrap path: prove the package is signed by one of the
            // explicitly supplied keys *before* creating any file, so a bad
            // key cannot leave a half-trusted minimal config behind.
            let publisher = publisher.unwrap_or_default();
            let signature = signature.unwrap_or_default();
            let key = publisher_keys
                .iter()
                .find(|(id, _)| id == publisher)
                .ok_or_else(|| {
                    HostError::UnknownPublisher(format!(
                        "publisher '{publisher}' has no bootstrap --publisher-key"
                    ))
                })?;
            localreel_plugin::verify_signature(&package, signature, &key.1)
                .map_err(|error| HostError::InvalidSignature(error.to_string()))?;
        }

        let bootstrap = ensure_config_bootstrap(
            &self.paths.config_path,
            &self.paths.data_dir,
            publisher_keys,
        )?;
        let config_view = HostConfigView::read(&self.paths.config_path)?;
        // Re-verify the trust gate at install time against the current (or
        // freshly bootstrapped) publisher list rather than trusting stage-time
        // metadata blindly.
        let verified = verify_publisher_signature(&config_view, &package, publisher, signature)?;
        if !verified {
            return Err(HostError::UnsignedPackage(
                "only packages with a verified publisher signature can be installed".into(),
            ));
        }
        let previous = config_view
            .entry_by_id_in(id, &self.paths.install_root)
            .map(|entry| entry.package.to_string_lossy().into_owned());
        let package_text = package.to_string_lossy().into_owned();
        let updated = kernel_config::set_plugin_package(
            &self.paths.config_path,
            previous.as_deref(),
            &package_text,
            sha256,
            publisher,
            signature,
        )
        .map_err(HostError::from)?;
        if !updated {
            return Err(HostError::Conflict(
                "the running host has no plugin with that id".into(),
            ));
        }
        // F4: a committed `replace` is not the same as a healthy new
        // generation. Wait for the replacement to settle, report its observed
        // state/error, and only claim `restarted` when the new generation
        // actually reached `Running`.
        let (restarted, state, error) = if let Some(session) = &self.runtime {
            let config = HostConfigView::read(&self.paths.config_path)?;
            let entry = config.entry_by_id_in(id, &self.paths.install_root);
            match entry {
                Some(entry) => {
                    let before_generation = session
                        .host
                        .descriptor(id)
                        .map(|descriptor| descriptor.generation)
                        .unwrap_or(0);
                    let spec: PluginSpec = config.spec_for(entry, true)?;
                    if session.host.replace(spec).is_ok() {
                        wait_until(Duration::from_secs(3), || {
                            session.host.descriptor(id).is_some_and(|descriptor| {
                                descriptor.generation > before_generation
                                    && descriptor.state != PluginState::Starting
                            })
                        });
                        let descriptor = session.host.descriptor(id);
                        let state = descriptor.as_ref().map(|descriptor| descriptor.state);
                        let error = descriptor.and_then(|descriptor| descriptor.error);
                        let restarted = state == Some(PluginState::Running);
                        (restarted, state, error)
                    } else {
                        let descriptor = session.host.descriptor(id);
                        (
                            false,
                            descriptor.as_ref().map(|descriptor| descriptor.state),
                            descriptor.and_then(|descriptor| descriptor.error),
                        )
                    }
                }
                None => (false, None, None),
            }
        } else {
            (false, None, None)
        };
        Ok(InstallReport {
            installed: true,
            id: id.to_string(),
            version: version.to_string(),
            package: package_text,
            config_path: self.paths.config_path.to_string_lossy().into_owned(),
            config_created: bootstrap.created,
            signature_verified: true,
            publisher: publisher.map(str::to_string),
            state,
            error,
            restarted,
            restart_required: !restarted,
        })
    }

    /// Persist an `enabled` switch in the host TOML and, when a live host
    /// session is running, apply it to the supervisor and report the observed
    /// state.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<ControlReport> {
        if self.paths.config_path.is_file() {
            let config = HostConfigView::read(&self.paths.config_path)?;
            let entry = config
                .entry_by_id_in(id, &self.paths.install_root)
                .ok_or_else(|| HostError::NotFound(format!("plugin '{id}'")))?;
            let package = entry.package.to_string_lossy().into_owned();
            let persisted =
                kernel_config::set_plugin_enabled(&self.paths.config_path, &package, enabled)
                    .map_err(HostError::from)?;
            let mut runtime_applied = false;
            let mut state = None;
            let mut error = None;
            if let Some(session) = self
                .runtime
                .as_ref()
                .filter(|session| session.host.descriptor(id).is_some())
            {
                match session.host.set_enabled(id, enabled) {
                    Ok(()) => {
                        runtime_applied = true;
                        wait_until(Duration::from_secs(2), || {
                            session.host.descriptor(id).is_some_and(|descriptor| {
                                if enabled {
                                    descriptor.state != PluginState::Starting
                                } else {
                                    matches!(
                                        descriptor.state,
                                        PluginState::Disabled
                                            | PluginState::Stopped
                                            | PluginState::Failed
                                    )
                                }
                            })
                        });
                        if let Some(descriptor) = session.host.descriptor(id) {
                            state = Some(descriptor.state);
                            error = descriptor.error;
                        }
                    }
                    Err(failure) => {
                        error = Some(failure.to_string());
                    }
                }
            }
            return Ok(ControlReport {
                id: id.to_string(),
                enabled,
                persisted,
                runtime_applied,
                state,
                error,
                restart_required: !runtime_applied,
            });
        }
        Err(HostError::ConfigUnavailable(format!(
            "there is no configuration file at {}",
            self.paths.config_path.display()
        )))
    }

    /// Restart one plugin through an in-process DB-free host supervisor
    /// (starting the supervisor for this command if it was not running).
    pub fn restart(&mut self, id: &str) -> Result<RestartReport> {
        let started_here = if self.runtime.is_none() {
            let config = HostConfigView::read(&self.paths.config_path)?;
            if config
                .entry_by_id_in(id, &self.paths.install_root)
                .is_none()
            {
                return Err(HostError::NotFound(format!("plugin '{id}'")));
            }
            self.start_runtime()?;
            true
        } else {
            false
        };
        let session = self
            .runtime
            .as_ref()
            .ok_or_else(|| HostError::Conflict("host runtime is unavailable".into()))?;
        let before = session.host.descriptor(id).ok_or_else(|| {
            HostError::NotFound(format!(
                "plugin '{id}' has no runnable package entry in this maintenance host"
            ))
        })?;
        let before_generation = before.generation;
        session.host.restart(id)?;
        let settled = wait_until(Duration::from_secs(3), || {
            session.host.descriptor(id).is_some_and(|descriptor| {
                descriptor.generation > before_generation
                    && descriptor.state != PluginState::Starting
            })
        });
        let descriptor = session.host.descriptor(id);
        let restarted = settled
            && descriptor.as_ref().is_some_and(|descriptor| {
                descriptor.generation > before_generation
                    && descriptor.state == PluginState::Running
            });
        let report = RestartReport {
            id: id.to_string(),
            runtime_started: true,
            state: descriptor.as_ref().map(|descriptor| descriptor.state),
            generation: descriptor
                .as_ref()
                .map(|descriptor| descriptor.generation)
                .unwrap_or(0),
            error: descriptor.and_then(|descriptor| descriptor.error),
            restarted,
        };
        if started_here {
            self.shutdown_runtime();
        }
        Ok(report)
    }

    /// Uninstall a plugin: stop it in the in-process host (if any), remove its
    /// `[[plugins]]` entry, and delete packages/generations under the install
    /// root. User data and the grant ledger are kept (T17: uninstall/restore
    /// never revives a revoked permission).
    pub fn uninstall(&mut self, id: &str) -> Result<UninstallReport> {
        if !safe_artifact_segment(id) {
            return Err(HostError::InvalidInput(
                "the plugin id is not a safe single path segment".into(),
            ));
        }
        let config = HostConfigView::read(&self.paths.config_path)?;
        let entry = config.entry_by_id_in(id, &self.paths.install_root);
        let runtime_package = self
            .runtime
            .as_ref()
            .and_then(|session| session.host.package_of(id));
        let package_text = entry
            .map(|entry| entry.package.to_string_lossy().into_owned())
            .or(runtime_package);
        let package = package_text.as_deref().map(PathBuf::from);
        if package.is_none() {
            return Err(HostError::NotFound(format!("plugin '{id}'")));
        }

        let mut runtime_removed = false;
        if let Some(session) = self
            .runtime
            .as_ref()
            .filter(|session| session.host.descriptor(id).is_some())
        {
            if session.host.remove(id).is_ok() {
                runtime_removed = wait_until(Duration::from_secs(5), || {
                    session.host.descriptor(id).is_none()
                });
            }
        }

        let config_removed = if self.paths.config_path.is_file() {
            match package.as_ref() {
                Some(package) => kernel_config::remove_plugin(
                    &self.paths.config_path,
                    &package.to_string_lossy(),
                )
                .map_err(HostError::from)?,
                None => false,
            }
        } else {
            false
        };

        let packages_dir = self.paths.install_root.join("packages").join(id);
        let generations_dir = self.paths.install_root.join(id);
        let mut package_removed = false;
        let mut generation_removed = false;
        let mut package_kept_external = false;
        if let Some(package) = &package {
            let install_root = &self.paths.install_root;
            let inside_install_root = package.starts_with(install_root);
            if packages_dir.exists() && packages_dir.is_dir() {
                package_removed = fs::remove_dir_all(&packages_dir).is_ok();
            } else if package.starts_with(&packages_dir) && package.is_file() {
                // A staged package directly under packages/<id> (directory already gone).
                package_removed = fs::remove_file(package).is_ok();
            } else if !inside_install_root {
                package_kept_external = true;
            }
        }
        if generations_dir.exists() && generations_dir.is_dir() {
            generation_removed = fs::remove_dir_all(&generations_dir).is_ok();
        }

        Ok(UninstallReport {
            id: id.to_string(),
            config_removed,
            package_removed,
            generation_removed,
            package_kept_external,
            runtime_removed,
            data_preserved: true,
            grants_preserved: true,
            ledger_revision: self.ledger.revision()?,
        })
    }

    /// Disclose requested/granted capabilities using an in-process DB-free host
    /// (disabled spec; no plugin process is started).
    pub fn capabilities(&self, id: &str) -> Result<CapabilityReport> {
        if let Some(report) = self
            .runtime
            .as_ref()
            .and_then(|session| session.host.capability_report(id))
        {
            return Ok(report);
        }
        let config = HostConfigView::read(&self.paths.config_path)?;
        let entry = config
            .entry_by_id_in(id, &self.paths.install_root)
            .ok_or_else(|| HostError::NotFound(format!("plugin '{id}'")))?;
        let mut spec = config.spec_for(entry, false)?;
        spec.enabled = false;
        let host = self.new_host(&config);
        host.start(vec![spec], Arc::new(NoopSink));
        let report = host.capability_report(id);
        host.shutdown();
        report.ok_or_else(|| HostError::NotFound(format!("plugin '{id}'")))
    }

    /// Grant one capability for one explicit plugin version.
    #[allow(clippy::too_many_arguments)]
    pub fn grant(
        &self,
        plugin_id: &str,
        plugin_version: &str,
        capability: &str,
        scope: Value,
        granted_by: Option<i64>,
        expires_at: Option<i64>,
    ) -> Result<CapabilityGrant> {
        self.ledger
            .grant(
                plugin_id,
                plugin_version,
                capability,
                scope,
                granted_by,
                expires_at,
            )
            .map_err(map_ledger_error)
    }

    /// Revoke a capability for all recorded versions of a plugin. The
    /// revocation tombstone is durable; reinstalling or rolling back a package
    /// never revives it.
    pub fn revoke(&self, plugin_id: &str, capability: &str) -> Result<GrantChange> {
        let changed = self
            .ledger
            .revoke(plugin_id, "", capability)
            .map_err(map_ledger_error)?;
        Ok(GrantChange {
            changed,
            revision: self.ledger.revision()?,
            subject: format!("plugin:{plugin_id}:*"),
            capability: capability.to_string(),
            provider: localreel_plugin::host_ledger::HOST_PROVIDER.to_string(),
        })
    }

    /// Grant a T17 service authorization triple directly.
    pub fn grant_service(
        &self,
        subject: &str,
        capability: &str,
        provider: &str,
    ) -> Result<GrantChange> {
        self.ledger
            .grant_service(subject, capability, provider)
            .map_err(map_ledger_error)
    }

    /// Revoke a T17 service authorization triple.
    pub fn revoke_service(
        &self,
        subject: &str,
        capability: &str,
        provider: &str,
    ) -> Result<GrantChange> {
        self.ledger
            .revoke_service(subject, capability, provider)
            .map_err(map_ledger_error)
    }

    /// Evaluate an access request with an optional active-provider view.
    pub fn check_access(
        &self,
        subject: &str,
        capability: &str,
        provider: &str,
        active_providers: &[ActiveProvider],
    ) -> Result<AccessDecision> {
        Ok(self
            .ledger
            .check_access(subject, capability, provider, active_providers)?)
    }

    /// Ledger snapshot plus `GrantStore::list`-shaped plugin grants.
    pub fn grants(&self, plugin_id: Option<&str>) -> Result<GrantsReport> {
        let snapshot = self.ledger.snapshot()?;
        Ok(GrantsReport {
            revision: snapshot.revision,
            active: snapshot.active.len(),
            revoked: snapshot.revoked.len(),
            grants: self.ledger.list(plugin_id)?,
            ledger: snapshot,
        })
    }

    /// DB-free backup of the authorization ledger (grants + metadata) for
    /// operators. Restoring it unions revocation tombstones; see
    /// `restore_ledger_backup`.
    pub fn backup_ledger(&self) -> Result<serde_json::Value> {
        Ok(self.ledger.backup_document()?)
    }

    /// Restore a ledger backup without reviving anything revoked since the
    /// backup was taken.
    pub fn restore_ledger_backup(
        &self,
        backup: &serde_json::Value,
    ) -> Result<localreel_plugin::host_ledger::GrantLedgerSnapshot> {
        Ok(self.ledger.restore_backup_document(backup)?)
    }

    /// Import the legacy `plugin_grants` table into the host ledger, read-only.
    ///
    /// The database path defaults to `<data_dir>/localreel.db`. A missing file
    /// is an explicit `database_unavailable` error: 18a never creates a
    /// database just to look for legacy grants. The database is opened through
    /// `Database::open_read_only`, so the legacy table cannot be modified.
    pub fn import_legacy_grants(&self, database_path: Option<&Path>) -> Result<LegacyImportReport> {
        let path = database_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.paths.database_path());
        if !path.is_file() {
            return Err(HostError::DatabaseUnavailable(format!(
                "no legacy database at {} (nothing to import; the database was not created)",
                path.display()
            )));
        }
        let db = Database::open_read_only(&path.to_string_lossy())?;
        Ok(self.ledger.import_legacy_grants(&db)?)
    }

    /// Apply the unified migration plan (kernel -> media -> plugin) to
    /// `database_path` (default `<data_dir>/localreel.db`).
    pub fn migrate(
        &self,
        database_path: Option<&Path>,
    ) -> Result<(localreel_db::PlanReport, String)> {
        let path = database_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.paths.database_path());
        migrate::open_and_apply(&path)
    }
}

impl Drop for HostManager {
    fn drop(&mut self) {
        self.shutdown_runtime();
    }
}

fn verify_publisher_signature(
    config: &HostConfigView,
    package: &Path,
    publisher: Option<&str>,
    signature: Option<&str>,
) -> Result<bool> {
    match (publisher, signature) {
        (None, None) => Ok(false),
        (Some(publisher), Some(signature)) => {
            let key = config
                .publisher(publisher)
                .ok_or_else(|| HostError::UnknownPublisher(publisher.to_string()))?;
            if !key.is_active_at(localreel_kernel::time::now_secs()) {
                return Err(HostError::PublisherInactive(format!(
                    "publisher '{publisher}' is revoked or expired"
                )));
            }
            localreel_plugin::verify_signature(package, signature, &key.public_key)
                .map_err(|error| HostError::InvalidSignature(error.to_string()))?;
            Ok(true)
        }
        _ => Err(HostError::InvalidSignature(
            "publisher and signature must be supplied together".into(),
        )),
    }
}

/// Map ledger validation errors to the host's stable `invalid_input` code so
/// CLI/JSON callers see `invalid_input` (not a generic `kernel_error`) for
/// rejected grants/revocations, including token-collision refusals (F2).
fn map_ledger_error(error: localreel_kernel::error::KernelError) -> HostError {
    match error {
        localreel_kernel::error::KernelError::InvalidInput(message) => {
            HostError::InvalidInput(message)
        }
        other => HostError::from(other),
    }
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "metadata.json".to_string());
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(HostError::Io)
}

fn replace_file(temporary: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if destination.exists() {
            let _ = fs::remove_file(destination);
        }
    }
    fs::rename(temporary, destination)
}

/// Convenience: path of the host ledger for `data_dir` (re-exported for CLI/tests).
pub fn ledger_path(data_dir: &Path) -> PathBuf {
    grants_path_in(data_dir)
}

/// Convenience: path of the ledger metadata file for `data_dir`.
pub fn ledger_meta_path(data_dir: &Path) -> PathBuf {
    meta_path_in(data_dir)
}

/// Public list of DB-free management capabilities for evidence/`--help`.
pub const DB_FREE_COMMANDS: &[&str] = &[
    "list",
    "status",
    "inspect",
    "stage",
    "install",
    "enable",
    "disable",
    "restart",
    "uninstall",
    "grant",
    "revoke",
    "grant-service",
    "revoke-service",
    "check-access",
    "grants",
    "capabilities",
    "import-legacy-grants",
    "migrate",
    "contracts",
    "harness",
];
