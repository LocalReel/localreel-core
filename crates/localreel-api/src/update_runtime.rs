//! The stateful half of the update path.
//!
//! `localreel-update` decides *what* is safe to install; this module owns the
//! one-at-a-time download, the state the console polls, and the hand-off to the
//! per-user setup. Nothing here runs unless an administrator asks for it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use localreel_update::{install, Manifest, Platform};

/// Where the release workflow publishes the signed manifest.
pub const DEFAULT_MANIFEST: &str =
    "https://github.com/LocalReel/LocalReel/releases/latest/download/update.json";

/// Both manifest files live next to the release assets, so the signature is one
/// more file whose name only the version changes.
const SIGNATURE_SUFFIX: &str = ".sig";

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Downloading,
    Ready,
    Installing,
    Failed,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Downloading => "downloading",
            Phase::Ready => "ready",
            Phase::Installing => "installing",
            Phase::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Download {
    pub phase: Phase,
    pub version: Option<String>,
    pub bytes: u64,
    pub total: u64,
    pub payload: Option<PathBuf>,
    pub error: Option<String>,
}

impl Download {
    fn idle() -> Self {
        Self {
            phase: Phase::Idle,
            version: None,
            bytes: 0,
            total: 0,
            payload: None,
            error: None,
        }
    }
}

struct Inner {
    install: install::InstallKind,
    state: Mutex<Download>,
}

/// Cheap to clone: one process-wide instance lives in `AppState` and the
/// download worker gets its own handle.
#[derive(Clone)]
pub struct Runtime {
    inner: Arc<Inner>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Runtime {
    pub fn new() -> Self {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("localreel"));
        Self {
            inner: Arc::new(Inner {
                install: install::detect(&exe),
                state: Mutex::new(Download::idle()),
            }),
        }
    }

    /// For tests and for a server that knows better than `current_exe`.
    pub fn with_install(kind: install::InstallKind) -> Self {
        Self {
            inner: Arc::new(Inner {
                install: kind,
                state: Mutex::new(Download::idle()),
            }),
        }
    }

    pub fn install(&self) -> &install::InstallKind {
        &self.inner.install
    }

    fn state(&self) -> Download {
        self.inner
            .state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_else(|_| Download::idle())
    }

    pub fn install_json(&self) -> serde_json::Value {
        let install = &self.inner.install;
        serde_json::json!({
            "kind": install.kind(),
            "can_apply": install.can_apply(),
            "reason": install.reason(),
            "install_dir": install.install_dir().display().to_string(),
        })
    }

    pub fn download_json(&self) -> serde_json::Value {
        let state = self.state();
        serde_json::json!({
            "phase": state.phase.as_str(),
            "version": state.version,
            "bytes": state.bytes,
            "total": state.total,
            "error": state.error,
            "ready": state.phase == Phase::Ready,
        })
    }

    /// Fetch, verify and download the release in the background.
    ///
    /// `download_base` is an optional CDN or internal mirror. The manifest still
    /// comes from `manifest_url` and its signature is still checked against the
    /// compiled-in key; only the installer bytes are pulled from `base`, where
    /// the file keeps the name the manifest gives it. A mirror that is down,
    /// stale or wrong cannot substitute a file: the size and the SHA-256 from
    /// the signed manifest are checked on either path, and the release host is
    /// tried when the mirror fails.
    ///
    /// Returns immediately; the console polls [`Runtime::download_json`].
    pub fn start(
        &self,
        manifest_url: &str,
        data_dir: &Path,
        download_base: Option<&str>,
    ) -> Result<(), String> {
        if !self.inner.install.can_apply() {
            return Err(match self.inner.install.reason() {
                Some(reason) => format!("this installation cannot update itself ({reason})"),
                None => "this installation cannot update itself".to_string(),
            });
        }
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| "the update state is poisoned".to_string())?;
            if state.phase == Phase::Downloading || state.phase == Phase::Installing {
                return Err("an update is already in progress".to_string());
            }
            state.phase = Phase::Downloading;
            state.bytes = 0;
            state.total = 0;
            state.payload = None;
            state.error = None;
            state.version = None;
        }

        let runtime = self.clone();
        let manifest_url = manifest_url.to_string();
        let download_base = download_base.map(str::to_string);
        let directory = data_dir.join("updates");
        std::thread::Builder::new()
            .name("localreel-update".to_string())
            .spawn(move || {
                let result =
                    runtime.fetch_and_download(&manifest_url, &directory, download_base.as_deref());
                if let Ok(mut state) = runtime.inner.state.lock() {
                    match result {
                        Ok((version, payload)) => {
                            state.phase = Phase::Ready;
                            state.version = Some(version);
                            state.payload = Some(payload);
                            state.bytes = state.total;
                        }
                        Err(message) => {
                            state.phase = Phase::Failed;
                            state.error = Some(message);
                        }
                    }
                }
            })
            .map_err(|error| format!("cannot start the download worker: {error}"))?;
        Ok(())
    }

    fn fetch_and_download(
        &self,
        manifest_url: &str,
        directory: &Path,
        download_base: Option<&str>,
    ) -> Result<(String, PathBuf), String> {
        if !manifest_url.starts_with("https://") {
            return Err(format!("the manifest url {manifest_url:?} is not https"));
        }
        let body = fetch(manifest_url)?;
        let signature_url = format!("{manifest_url}{SIGNATURE_SUFFIX}");
        let signature = fetch(&signature_url)?;
        let manifest = Manifest::load(
            body.as_bytes(),
            signature.trim(),
            localreel_update::PUBLIC_KEY_HEX,
        )
        .map_err(|error| format!("the update manifest is not trusted: {error}"))?;
        manifest
            .check_against(localreel_kernel::VERSION)
            .map_err(|error| error.to_string())?;

        let edition = localreel_update::Manifest::edition_of(self.inner.install.install_dir());
        let asset = manifest
            .asset_for_edition(Platform::current(), edition)
            .ok_or_else(|| format!("this release has no build for {}", Platform::current()))?;
        if !matches!(
            asset.kind,
            localreel_update::AssetKind::Msi
                | localreel_update::AssetKind::MsiDesktop
                | localreel_update::AssetKind::Setup
                | localreel_update::AssetKind::SetupDesktop
        ) {
            return Err(format!(
                "this release carries a {} for {}, not an installer; update it by hand",
                asset.kind.slug(),
                Platform::current()
            ));
        }
        if let Ok(mut state) = self.inner.state.lock() {
            state.total = asset.size;
            state.version = Some(manifest.version.clone());
        }

        // Only now, with the signature verified, may the origin be swapped: the
        // mirror serves the same file name, and the digest below is the signed
        // one either way.
        let mirrored = download_base
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .map(|base| asset.with_base(base));

        let runtime = self.clone();
        let mut report = move |bytes: u64| {
            if let Ok(mut state) = runtime.inner.state.lock() {
                state.bytes = bytes;
            }
        };

        let payload = match &mirrored {
            Some(mirrored) => {
                match localreel_update::download_with_progress(mirrored, directory, &mut report) {
                    Ok(payload) => payload,
                    Err(mirror_error) => {
                        // Falling back is safe: the manifest still names the
                        // release host, and both paths verify the same digest.
                        if let Ok(mut state) = self.inner.state.lock() {
                            state.bytes = 0;
                        }
                        localreel_update::download_with_progress(asset, directory, &mut report)
                            .map_err(|error| format!("{mirror_error}; the release host: {error}"))?
                    }
                }
            }
            None => localreel_update::download_with_progress(asset, directory, &mut report)
                .map_err(|error| error.to_string())?,
        };
        Ok((manifest.version, payload))
    }

    /// Run the verified installer, then let the caller stop the server.
    ///
    /// The plan waits for this process to exit before it touches the install
    /// directory, which is the only way Windows lets the running executable be
    /// replaced. The launcher is started without a console window: an updater
    /// that flashes a PowerShell window reads like a malware dropper.
    pub fn apply(&self) -> Result<(), String> {
        self.apply_with(|plan| {
            let mut command = std::process::Command::new(&plan.program);
            command.args(&plan.args);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NO_WINDOW);
            }
            command.spawn().map(|_| ())
        })
    }

    /// Same sequence, with the process launch injected.
    ///
    /// The interesting parts — refusing to run when nothing is verified, running
    /// the installer the plan describes, and moving to `Installing` so the caller
    /// knows to stop the server — are testable without actually starting an
    /// installer, which on a real release replaces the running files.
    pub fn apply_with(
        &self,
        spawn: impl FnOnce(&localreel_update::ApplyPlan) -> std::io::Result<()>,
    ) -> Result<(), String> {
        if !self.inner.install.can_apply() {
            return Err("this installation cannot update itself".to_string());
        }
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| "the update state is poisoned".to_string())?;
        if state.phase != Phase::Ready {
            return Err("no verified installer is ready".to_string());
        }
        let payload = state
            .payload
            .clone()
            .ok_or_else(|| "the installer file is missing".to_string())?;
        let plan = install::plan(&self.inner.install, &payload, true)
            .ok_or_else(|| "this installation has no installer to run".to_string())?;
        spawn(&plan)
            .map_err(|error| format!("cannot start {}: {error}", plan.program.display()))?;
        state.phase = Phase::Installing;
        Ok(())
    }
}

fn fetch(url: &str) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
    let response = agent
        .get(url)
        .set("Accept", "text/plain, application/json")
        .set(
            "User-Agent",
            concat!("LocalReel/", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|error| format!("{url}: {error}"))?;
    response
        .into_string()
        .map_err(|error| format!("{url}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_start_without_an_installer() {
        let runtime = Runtime::with_install(install::InstallKind::Portable {
            install_dir: PathBuf::from("/tmp"),
        });
        let error = runtime
            .start(
                "https://example.invalid/update.json",
                Path::new("/tmp"),
                None,
            )
            .unwrap_err();
        assert!(error.contains("cannot update itself"));
        assert_eq!(runtime.download_json()["phase"], "idle");
    }

    #[test]
    fn a_verified_installer_is_the_only_thing_that_can_be_applied() {
        let runtime = Runtime::with_install(install::InstallKind::Portable {
            install_dir: PathBuf::from("/tmp"),
        });
        assert!(runtime.apply().is_err());
    }

    #[test]
    fn reports_the_install_kind() {
        let runtime = Runtime::with_install(install::InstallKind::SystemMsi {
            install_dir: PathBuf::from(r"C:\Program Files\LocalReel"),
        });
        let json = runtime.install_json();
        assert_eq!(json["kind"], "system_msi");
        assert_eq!(json["can_apply"], false);
        assert_eq!(json["reason"], "system_msi");
    }

    /// End to end for the hand-off: a verified payload, then exactly one launch
    /// of the installer the plan describes, then `Installing` so the caller
    /// knows to stop the server.
    #[test]
    fn applying_runs_msiexec_and_moves_to_installing() {
        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("LocalReel");
        std::fs::create_dir_all(&install_dir).unwrap();
        let payload = dir.path().join("localreel-0.5.10-x64.msi");
        std::fs::write(&payload, b"stub payload").unwrap();

        let runtime = Runtime::with_install(install::InstallKind::PerUserMsi {
            install_dir: install_dir.clone(),
        });
        {
            // Reach the state `start` would have left behind after a verified
            // download, without making a network request in a unit test.
            let mut state = runtime.inner.state.lock().unwrap();
            state.phase = Phase::Ready;
            state.payload = Some(payload.clone());
        }

        let mut launched: Option<(std::path::PathBuf, Vec<String>)> = None;
        runtime
            .apply_with(|plan| {
                launched = Some((plan.program.clone(), plan.args.clone()));
                Ok(())
            })
            .unwrap();

        let (program, args) = launched.expect("the installer must be launched once");
        // The launcher is the sequencer, not the package: it waits for this
        // process and then runs msiexec on the downloaded MSI.
        assert!(
            program.to_string_lossy().ends_with("powershell.exe"),
            "{program:?}"
        );
        let script = args.last().expect("a script argument");
        assert!(script.contains("msiexec.exe"), "{script}");
        assert!(script.contains("/norestart"), "{script}");
        // The downloaded file is what gets installed, not one already on disk:
        // that is the whole point of downloading and verifying it first.
        assert!(script.contains(&payload.display().to_string()), "{script}");
        assert_eq!(runtime.download_json()["phase"], "installing");
    }

    #[test]
    fn a_failed_launch_does_not_claim_the_update_started() {
        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("LocalReel");
        std::fs::create_dir_all(&install_dir).unwrap();
        let payload = dir.path().join("localreel-0.5.10-x64.msi");
        std::fs::write(&payload, b"stub payload").unwrap();

        let runtime = Runtime::with_install(install::InstallKind::PerUserMsi { install_dir });
        {
            let mut state = runtime.inner.state.lock().unwrap();
            state.phase = Phase::Ready;
            state.payload = Some(payload);
        }
        let error = runtime
            .apply_with(|_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no")))
            .unwrap_err();
        assert!(error.contains("cannot start"), "{error}");
        assert_eq!(runtime.download_json()["phase"], "ready");
    }
}
