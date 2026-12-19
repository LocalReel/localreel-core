//! Minimal host-side configuration and package directory handling.
//!
//! 18a keeps `Config`/`paths`/`autostart` in `localreel-kernel` (the host); this
//! module only reads the host sections a DB-free manager needs (`[[plugins]]`,
//! `[[publishers]]`, `[plugin_runtime]`) and can create a *minimal* config when
//! none exists, without ever overwriting a user's config.
//!
//! The domain sections (`[jobs]`, `[media]`, `[scan]`, `[metadata]`) remain
//! built-in defaults and are not written by the minimal file; their split from
//! the host sections is T18b/T18c/T19 work.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use localreel_kernel::error::KernelError;
use localreel_plugin::{safe_artifact_segment, Manifest, PluginLimits, PluginSpec};
use serde::Serialize;
use serde_json::Value;

use crate::error::{HostError, Result};

/// Resolved host paths. All of them are explicit: nothing is inferred from the
/// process working directory or the platform account.
#[derive(Debug, Clone)]
pub struct HostPaths {
    /// Host data directory (`config.data_dir`); ledger lives under `user/`.
    pub data_dir: PathBuf,
    /// Host config file; defaults to `<data_dir>/localreel.toml`.
    pub config_path: PathBuf,
    /// Package install root (`<data_dir>/plugins`), matching the server.
    pub install_root: PathBuf,
}

impl HostPaths {
    pub fn new(
        data_dir: impl Into<PathBuf>,
        config_path: Option<PathBuf>,
        install_root: Option<PathBuf>,
    ) -> Self {
        let data_dir = data_dir.into();
        let config_path = config_path.unwrap_or_else(|| data_dir.join("localreel.toml"));
        let install_root = install_root.unwrap_or_else(|| data_dir.join("plugins"));
        Self {
            data_dir,
            config_path,
            install_root,
        }
    }

    pub fn ledger_path(&self) -> PathBuf {
        localreel_plugin::host_ledger::grants_path_in(&self.data_dir)
    }

    pub fn meta_path(&self) -> PathBuf {
        localreel_plugin::host_ledger::meta_path_in(&self.data_dir)
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("localreel.db")
    }
}

/// One configured `[[plugins]]` entry as read from the host TOML.
#[derive(Debug, Clone, Serialize)]
pub struct PluginEntry {
    pub package: PathBuf,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub config: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_container: Option<bool>,
}

impl PluginEntry {
    /// Manifest id when the package can be inspected; otherwise a stable,
    /// sanitized id derived from the package file name (for diagnostics only).
    pub fn id(&self) -> String {
        if let Ok(manifest) = localreel_plugin::inspect(&self.package) {
            return manifest.id;
        }
        plugin_id_from_package(&self.package)
    }

    /// Manifest id when the package can be inspected; otherwise the id inferred
    /// from the host's install layout (`<install_root>/packages/<id>/<version>.lrplug`
    /// or `<install_root>/<id>/<version>/...`), falling back to the sanitized
    /// file stem only for packages outside the install root.
    ///
    /// This keeps `status`/`list`/`uninstall` usable for a plugin whose package
    /// file was moved or deleted after it was configured (T18/18ar F5).
    pub fn id_with_root(&self, install_root: &Path) -> String {
        if let Ok(manifest) = localreel_plugin::inspect(&self.package) {
            return manifest.id;
        }
        plugin_id_from_install_layout(&self.package, install_root)
            .unwrap_or_else(|| plugin_id_from_package(&self.package))
    }

    pub fn manifest(&self) -> Option<Manifest> {
        localreel_plugin::inspect(&self.package).ok()
    }

    pub fn is_signed(&self) -> bool {
        self.publisher.is_some() && self.signature.is_some()
    }
}

/// One `[[publishers]]` entry.
#[derive(Debug, Clone, Serialize)]
pub struct PublisherKey {
    pub id: String,
    pub public_key: String,
    pub not_after: Option<i64>,
    pub revoked: bool,
}

impl PublisherKey {
    pub fn is_active_at(&self, now: i64) -> bool {
        !self.revoked && self.not_after.is_none_or(|expires| expires > now)
    }
}

/// Host-side runtime/limits subset.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct RuntimeSettings {
    pub stop_timeout_secs: u64,
    pub strict: bool,
    pub app_container: bool,
    pub max_memory_mb: u64,
    pub max_processes: u32,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            stop_timeout_secs: 5,
            strict: false,
            app_container: false,
            max_memory_mb: 512,
            max_processes: 16,
        }
    }
}

impl RuntimeSettings {
    pub fn limits(&self) -> PluginLimits {
        PluginLimits {
            max_memory_bytes: self.max_memory_mb.saturating_mul(1024 * 1024),
            max_processes: self.max_processes,
        }
    }

    pub fn stop_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.stop_timeout_secs)
    }
}

/// Parsed host view of the config file.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HostConfigView {
    pub plugins: Vec<PluginEntry>,
    pub publishers: Vec<PublisherKey>,
    pub runtime: RuntimeSettings,
}

impl HostConfigView {
    /// Read the host view from `path`; a missing file is an empty host.
    pub fn read(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path).map_err(|error| {
            HostError::ConfigUnavailable(format!("cannot read {}: {error}", path.display()))
        })?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let root: toml::Value = toml::from_str(text)?;
        let mut view = Self::default();

        if let Some(plugins) = root.get("plugins").and_then(toml::Value::as_array) {
            for (index, item) in plugins.iter().enumerate() {
                let table = item
                    .as_table()
                    .ok_or_else(|| HostError::Toml(format!("plugins[{index}] must be a table")))?;
                let package = table
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        HostError::Toml(format!("plugins[{index}] is missing 'package'"))
                    })?;
                view.plugins.push(PluginEntry {
                    package: PathBuf::from(package),
                    enabled: table
                        .get("enabled")
                        .and_then(toml::Value::as_bool)
                        .unwrap_or(true),
                    sha256: table
                        .get("sha256")
                        .and_then(toml::Value::as_str)
                        .map(str::to_string),
                    publisher: table
                        .get("publisher")
                        .and_then(toml::Value::as_str)
                        .map(str::to_string),
                    signature: table
                        .get("signature")
                        .and_then(toml::Value::as_str)
                        .map(str::to_string),
                    config: table
                        .get("config")
                        .map(toml_to_json)
                        .unwrap_or_else(|| serde_json::json!({})),
                    app_container: table.get("app_container").and_then(toml::Value::as_bool),
                });
            }
        }

        if let Some(publishers) = root.get("publishers").and_then(toml::Value::as_array) {
            for (index, item) in publishers.iter().enumerate() {
                let table = item.as_table().ok_or_else(|| {
                    HostError::Toml(format!("publishers[{index}] must be a table"))
                })?;
                let id = table
                    .get("id")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        HostError::Toml(format!("publishers[{index}] is missing 'id'"))
                    })?;
                let public_key = table
                    .get("public_key")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        HostError::Toml(format!("publishers[{index}] is missing 'public_key'"))
                    })?;
                view.publishers.push(PublisherKey {
                    id: id.to_string(),
                    public_key: public_key.to_string(),
                    not_after: table.get("not_after").and_then(toml::Value::as_integer),
                    revoked: table
                        .get("revoked")
                        .and_then(toml::Value::as_bool)
                        .unwrap_or(false),
                });
            }
        }

        if let Some(runtime) = root.get("plugin_runtime").and_then(toml::Value::as_table) {
            view.runtime.stop_timeout_secs = runtime
                .get("stop_timeout_secs")
                .and_then(toml::Value::as_integer)
                .map(|value| value.max(1) as u64)
                .unwrap_or(view.runtime.stop_timeout_secs);
            view.runtime.strict = runtime
                .get("strict")
                .and_then(toml::Value::as_bool)
                .unwrap_or(view.runtime.strict);
            view.runtime.app_container = runtime
                .get("app_container")
                .and_then(toml::Value::as_bool)
                .unwrap_or(view.runtime.app_container);
            view.runtime.max_memory_mb = runtime
                .get("max_memory_mb")
                .and_then(toml::Value::as_integer)
                .map(|value| value.max(1) as u64)
                .unwrap_or(view.runtime.max_memory_mb);
            view.runtime.max_processes = runtime
                .get("max_processes")
                .and_then(toml::Value::as_integer)
                .map(|value| value.clamp(1, 256) as u32)
                .unwrap_or(view.runtime.max_processes);
        }

        Ok(view)
    }

    /// Find a configured plugin entry by manifest id (or fallback id).
    pub fn entry_by_id(&self, id: &str) -> Option<&PluginEntry> {
        self.plugins.iter().find(|entry| entry.id() == id)
    }

    /// Like [`Self::entry_by_id`], but also resolves missing/broken packages
    /// from the install layout when `install_root` is known.
    pub fn entry_by_id_in(&self, id: &str, install_root: &Path) -> Option<&PluginEntry> {
        self.plugins
            .iter()
            .find(|entry| entry.id_with_root(install_root) == id)
    }

    pub fn publisher(&self, id: &str) -> Option<&PublisherKey> {
        self.publishers.iter().find(|publisher| publisher.id == id)
    }

    /// Build a [`PluginSpec`] for a configured entry, using only config data.
    pub fn spec_for(&self, entry: &PluginEntry, enabled: bool) -> Result<PluginSpec> {
        let manifest = localreel_plugin::inspect(&entry.package).map_err(|error| {
            HostError::InvalidInput(format!(
                "cannot inspect package {}: {error}",
                entry.package.display()
            ))
        })?;
        let mut spec = PluginSpec::new(
            entry.package.clone(),
            manifest,
            entry.config.clone(),
            enabled,
        );
        spec.expected_sha256 = entry.sha256.clone();
        spec.publisher = entry.publisher.clone();
        spec.expected_signature = entry.signature.clone();
        let now = localreel_kernel::time::now_secs();
        spec.publisher_public_keys = entry
            .publisher
            .as_ref()
            .map(|id| {
                self.publishers
                    .iter()
                    .filter(|publisher| &publisher.id == id && publisher.is_active_at(now))
                    .map(|publisher| publisher.public_key.clone())
                    .collect()
            })
            .unwrap_or_default();
        spec.app_container = entry.app_container.unwrap_or(self.runtime.app_container);
        Ok(spec)
    }
}

fn toml_to_json(value: &toml::Value) -> Value {
    serde_json::to_value(value).unwrap_or_else(|_| serde_json::json!({}))
}

/// Fallback id from a package path when the manifest cannot be inspected.
pub fn plugin_id_from_package(package: &Path) -> String {
    let stem = package
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plugin".to_string());
    let mut id: String = stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while id.starts_with('-') {
        id.remove(0);
    }
    while id.ends_with('-') {
        id.pop();
    }
    if id.is_empty() {
        "plugin".to_string()
    } else {
        id
    }
}

/// Infer a plugin id from the standard install layout when the package cannot
/// be inspected. Returns `None` for paths outside `install_root`, so external
/// packages keep the file-stem fallback.
fn plugin_id_from_install_layout(package: &Path, install_root: &Path) -> Option<String> {
    let relative = package.strip_prefix(install_root).ok()?;
    let mut components = relative.components();
    let first = components.next()?.as_os_str().to_str()?;
    if first == "packages" {
        let id = components.next()?.as_os_str().to_str()?;
        // Require a file component below `packages/<id>/`.
        components.next()?;
        return safe_artifact_segment(id).then(|| id.to_string());
    }
    // Generation layout: `<install_root>/<id>/<version>/...`.
    components.next()?;
    safe_artifact_segment(first).then(|| first.to_string())
}

/// Result of [`ensure_minimal_config`].
#[derive(Debug, Clone, Serialize)]
pub struct ConfigBootstrap {
    pub path: PathBuf,
    /// True when this call created the file; false when an existing config was
    /// kept untouched.
    pub created: bool,
    pub data_dir: PathBuf,
}

/// Ensure a usable host config exists at `path`.
///
/// * If the file exists, it is parsed and returned untouched
///   (`created = false`). This is the "never overwrite the user's config" rule.
/// * If it is missing, a minimal host config containing only `[data] dir` is
///   created atomically with `create_new` (a race loses safely: an existing file
///   is never replaced). The domain sections keep their built-in defaults.
/// * A parent path that is not a directory, or a malformed existing file, is a
///   [`HostError::ConfigUnavailable`] — the manager never guesses or repairs a
///   user file.
pub fn ensure_minimal_config(path: &Path, data_dir: &Path) -> Result<ConfigBootstrap> {
    ensure_config_bootstrap(path, data_dir, &[])
}

/// Like [`ensure_minimal_config`], but when a new minimal file is created it
/// also records explicit publisher trust keys (`id`, `public_key` hex) under
/// `[[publishers]]`.
///
/// This is the bootstrap path used by `install --publisher-key`: an operator
/// explicitly trusts a publisher so the first signed package can be verified
/// without a pre-existing config. An existing config is never overwritten, so
/// the supplied keys are ignored in that case (the existing trust list wins).
pub fn ensure_config_bootstrap(
    path: &Path,
    data_dir: &Path,
    publishers: &[(String, String)],
) -> Result<ConfigBootstrap> {
    if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|error| {
            HostError::ConfigUnavailable(format!("cannot read {}: {error}", path.display()))
        })?;
        toml::from_str::<toml::Value>(&text).map_err(|error| {
            HostError::Toml(format!("invalid config {}: {error}", path.display()))
        })?;
        return Ok(ConfigBootstrap {
            path: path.to_path_buf(),
            created: false,
            data_dir: data_dir.to_path_buf(),
        });
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        HostError::ConfigUnavailable(format!(
            "cannot create config directory {}: {error}",
            parent.display()
        ))
    })?;

    let mut data_table = toml::map::Map::new();
    data_table.insert(
        "dir".to_string(),
        toml::Value::String(data_dir.to_string_lossy().into_owned()),
    );
    let mut root = toml::map::Map::new();
    root.insert("data".to_string(), toml::Value::Table(data_table));
    if !publishers.is_empty() {
        let mut entries = Vec::new();
        for (id, public_key) in publishers {
            let mut table = toml::map::Map::new();
            table.insert("id".to_string(), toml::Value::String(id.clone()));
            table.insert(
                "public_key".to_string(),
                toml::Value::String(public_key.clone()),
            );
            entries.push(toml::Value::Table(table));
        }
        root.insert("publishers".to_string(), toml::Value::Array(entries));
    }
    let body = toml::to_string(&toml::Value::Table(root))?;
    let content = format!(
        "# Minimal LocalReel host configuration.\n\
         # Created by localreel-host-manage because no configuration existed.\n\
         # Publisher/plugin entries are managed by localreel-host-manage; domain\n\
         # sections ([jobs], [media], [scan], [metadata]) keep built-in defaults.\n\
         {body}"
    );

    let mut file = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process created it between the check and the open: keep it.
            let text = std::fs::read_to_string(path).map_err(|error| {
                HostError::ConfigUnavailable(format!("cannot read {}: {error}", path.display()))
            })?;
            toml::from_str::<toml::Value>(&text).map_err(|error| {
                HostError::Toml(format!("invalid config {}: {error}", path.display()))
            })?;
            return Ok(ConfigBootstrap {
                path: path.to_path_buf(),
                created: false,
                data_dir: data_dir.to_path_buf(),
            });
        }
        Err(error) => {
            return Err(HostError::ConfigUnavailable(format!(
                "cannot create config {}: {error}",
                path.display()
            )))
        }
    };
    let write_result = file
        .write_all(content.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(path);
        return Err(HostError::ConfigUnavailable(format!(
            "cannot write config {}: {error}",
            path.display()
        )));
    }
    Ok(ConfigBootstrap {
        path: path.to_path_buf(),
        created: true,
        data_dir: data_dir.to_path_buf(),
    })
}

/// Convert a kernel/plugin error into the host error type while keeping its
/// message (used by small glue helpers).
pub fn kernel_error(error: KernelError) -> HostError {
    HostError::Kernel(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_config_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("localreel.toml");
        std::fs::write(&path, "# user notes\n[server]\nport = 4000\n").unwrap();
        let bootstrap = ensure_minimal_config(&path, dir.path()).unwrap();
        assert!(!bootstrap.created);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# user notes\n[server]\nport = 4000\n"
        );
    }

    #[test]
    fn minimal_config_is_created_once_and_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("localreel.toml");
        let first = ensure_minimal_config(&path, dir.path()).unwrap();
        assert!(first.created);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[data]"));
        let second = ensure_minimal_config(&path, dir.path()).unwrap();
        assert!(!second.created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn host_view_reads_plugins_publishers_and_runtime() {
        let view = HostConfigView::parse(
            r#"
[plugin_runtime]
stop_timeout_secs = 9
max_processes = 4

[[publishers]]
id = "acme"
public_key = "00"

[[plugins]]
package = "plugins/demo.lrplug"
enabled = false
publisher = "acme"
signature = "sig"
[plugins.config]
root = "/library"
"#,
        )
        .unwrap();
        assert_eq!(view.plugins.len(), 1);
        assert!(!view.plugins[0].enabled);
        assert_eq!(view.plugins[0].config["root"], "/library");
        assert_eq!(view.publishers.len(), 1);
        assert_eq!(view.runtime.stop_timeout_secs, 9);
        assert_eq!(view.runtime.max_processes, 4);
    }
}
