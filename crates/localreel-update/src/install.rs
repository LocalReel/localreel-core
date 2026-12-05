//! Which installation this process is running from, and whether it can be
//! replaced without an administrator.
//!
//! Two shapes exist on Windows: a per-user MSI under
//! `%LOCALAPPDATA%\Programs\LocalReel`, and a machine-wide MSI under
//! `Program Files` that needs elevation a background service must not ask for.
//! A bare executable (a zip or a build directory) has no installer to hand over
//! to.
//!
//! The per-user setup.exe that 0.5.x shipped is recognised only so that an
//! existing installation can move to the MSI on its next update; nothing builds
//! or runs it any more.

use std::path::{Path, PathBuf};

/// What this process is installed as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    /// A per-user MSI: replacing it needs no elevation.
    PerUserMsi { install_dir: PathBuf },
    /// A 0.5.x per-user `setup.exe` installation. Updates are applied with the
    /// MSI, which installs to the same folder.
    PerUserSetup { install_dir: PathBuf },
    /// A machine-wide MSI: replacing it needs an administrator.
    SystemMsi { install_dir: PathBuf },
    /// A bare executable: zip, tarball, or a `target/debug` run.
    Portable { install_dir: PathBuf },
}

impl InstallKind {
    pub fn install_dir(&self) -> &Path {
        match self {
            InstallKind::PerUserMsi { install_dir }
            | InstallKind::PerUserSetup { install_dir }
            | InstallKind::SystemMsi { install_dir }
            | InstallKind::Portable { install_dir } => install_dir,
        }
    }

    /// Whether the updater may run the new installer itself.
    ///
    /// Per-user installations can: the MSI is scoped to the current user, so
    /// `msiexec` needs no elevation. A machine-wide install cannot, and a bare
    /// copy has no installer at all.
    pub fn can_apply(&self) -> bool {
        matches!(
            self,
            InstallKind::PerUserMsi { .. } | InstallKind::PerUserSetup { .. }
        )
    }

    /// A stable identifier for the API and the UI.
    pub fn kind(&self) -> &'static str {
        match self {
            InstallKind::PerUserMsi { .. } => "per_user_msi",
            InstallKind::PerUserSetup { .. } => "per_user_setup",
            InstallKind::SystemMsi { .. } => "system_msi",
            InstallKind::Portable { .. } => "portable",
        }
    }

    /// Why an installation cannot be updated in place, for the UI.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            InstallKind::PerUserMsi { .. } | InstallKind::PerUserSetup { .. } => None,
            InstallKind::SystemMsi { .. } => Some("system_msi"),
            InstallKind::Portable { .. } => Some("portable"),
        }
    }
}

fn setup_name() -> &'static str {
    "localreel-setup.exe"
}

/// The per-user programs folder the MSI installs into, as a path fragment.
///
/// Matching the text rather than joining directories keeps the check usable for
/// a Windows path examined from any platform (the tests do exactly that), and a
/// configured install folder under the same parent is covered too.
fn is_per_user_programs(text: &str) -> bool {
    text.contains(r"\appdata\local\programs\")
}

fn is_program_files(text: &str) -> bool {
    text.contains(r"\program files\") || text.contains(r"\program files (x86)\")
}

/// Decide the installation kind from the running executable's location.
pub fn detect(exe: &Path) -> InstallKind {
    let install_dir = exe
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let text = exe.to_string_lossy().to_lowercase();

    if is_program_files(&text) {
        return InstallKind::SystemMsi { install_dir };
    }
    // A leftover from 0.5.x. Checked before the MSI rule so the updater knows to
    // bring an old installation across rather than assume it is already MSI.
    if install_dir.join(setup_name()).is_file() {
        return InstallKind::PerUserSetup { install_dir };
    }
    if is_per_user_programs(&text) {
        return InstallKind::PerUserMsi { install_dir };
    }
    InstallKind::Portable { install_dir }
}

/// The command that replaces this installation, when there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The installer waits for this process to exit before touching the files.
    pub waits_for_exit: bool,
}

/// The Windows PowerShell used to sequence "wait for us, then install".
fn powershell() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Build the command for `kind`, or `None` when the installation cannot update
/// itself.
///
/// `payload` is the verified installer downloaded for this platform. `wait`
/// asks the installer to hold off until this process is gone: Windows will not
/// replace a running executable, and the server shuts itself down right after
/// handing over.
pub fn plan(kind: &InstallKind, payload: &Path, wait: bool) -> Option<ApplyPlan> {
    match kind {
        InstallKind::PerUserMsi { .. } | InstallKind::PerUserSetup { .. } => {
            let msi = payload.display().to_string();
            // Windows Installer has no "wait for that process" switch, so the
            // wait is the `Wait-Process` in front of it. `/qb` shows a small
            // progress bar instead of a silent pause with no explanation.
            let script = if wait {
                format!(
                    "Wait-Process -Id {} -ErrorAction SilentlyContinue; \
                     Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i','\"{}\"','/qb','/norestart' -Wait",
                    std::process::id(),
                    msi
                )
            } else {
                format!(
                    "Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i','\"{}\"','/qb','/norestart' -Wait",
                    msi
                )
            };
            Some(ApplyPlan {
                program: powershell(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-ExecutionPolicy".to_string(),
                    "Bypass".to_string(),
                    "-Command".to_string(),
                    script,
                ],
                waits_for_exit: wait,
            })
        }
        InstallKind::SystemMsi { .. } | InstallKind::Portable { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "localreel-update-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_msi_install_folder_is_a_per_user_install() {
        let kind = detect(Path::new(
            r"C:\Users\ana\AppData\Local\Programs\LocalReel\localreel.exe",
        ));
        assert_eq!(kind.kind(), "per_user_msi");
        assert!(kind.can_apply());
        assert_eq!(kind.reason(), None);
    }

    #[test]
    fn a_legacy_setup_is_still_recognised_and_updates_through_the_msi() {
        let dir = temp_dir("legacy");
        let exe = dir.join("localreel.exe");
        fs::write(&exe, b"stub").unwrap();
        fs::write(dir.join(setup_name()), b"stub").unwrap();
        let kind = detect(&exe);
        assert_eq!(kind.kind(), "per_user_setup");
        assert!(kind.can_apply());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn applying_runs_msiexec_after_this_process_is_gone() {
        let kind = InstallKind::PerUserMsi {
            install_dir: PathBuf::from(r"C:\Users\ana\AppData\Local\Programs\LocalReel"),
        };
        let payload = PathBuf::from(r"C:\Users\ana\AppData\Local\Temp\localreel-0.5.10-x64.msi");
        let waiting = plan(&kind, &payload, true).unwrap();
        assert!(waiting.waits_for_exit);
        assert!(waiting
            .program
            .to_string_lossy()
            .ends_with("powershell.exe"));
        let script = waiting.args.last().unwrap();
        assert!(script.contains("msiexec.exe"));
        assert!(script.contains("Wait-Process"));
        assert!(script.contains("localreel-0.5.10-x64.msi"));
        assert!(script.contains("/norestart"));
        // The same plan without the wait still installs.
        let immediate = plan(&kind, &payload, false).unwrap();
        let script = immediate.args.last().unwrap();
        assert!(!script.contains("Wait-Process"));
        assert!(script.contains("msiexec.exe"));
    }

    #[test]
    fn a_bare_executable_is_portable_and_cannot_apply() {
        let dir = temp_dir("portable");
        let exe = dir.join("localreel");
        fs::write(&exe, b"stub").unwrap();
        let kind = detect(&exe);
        assert_eq!(kind.kind(), "portable");
        assert!(!kind.can_apply());
        assert_eq!(kind.reason(), Some("portable"));
        assert!(plan(&kind, &dir.join("x"), true).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn program_files_is_a_machine_wide_install_that_needs_an_administrator() {
        let kind = detect(Path::new(r"C:\Program Files\LocalReel\localreel.exe"));
        assert_eq!(kind.kind(), "system_msi");
        assert!(!kind.can_apply());
        assert_eq!(kind.reason(), Some("system_msi"));
        assert!(plan(&kind, Path::new("x"), true).is_none());
    }
}
