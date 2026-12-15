//! `localreel-maintenance`: the stable maintenance entry for the Windows
//! install lifecycle. It never writes install registration or shortcuts;
//! Setup retains that responsibility. This binary reads the verified active
//! pointer, stages releases and journals every operation.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use localreel_lifecycle::{
    backup_sqlite, classify_legacy, restore_sqlite, verify_backup, ApplyOptions, FaultPoint,
    Installation, LegacyInventory, LifecycleError,
};
use localreel_update::{
    verify_local_setup, DesktopUpdateContext, DesktopUpdateManifest, TrustedKey,
};
use serde_json::json;

#[derive(Parser)]
#[command(
    name = "localreel-maintenance",
    version,
    about = "LocalReel install lifecycle maintenance"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check an incoming release or the ownership of an uninstall target.
    Preflight {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        package: Option<PathBuf>,
    },
    /// Read-only status of an install root.
    Status {
        #[arg(long)]
        root: PathBuf,
    },
    /// Build a release package from a staged payload directory.
    Pack {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long, default_value = "stable")]
        channel: String,
        #[arg(long, default_value = "localreel.exe")]
        entry: String,
    },
    /// Install fresh, upgrade, or repair according to the installed version.
    Apply {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        package: PathBuf,
        #[arg(long)]
        shortcut: bool,
        #[arg(long, default_value = "local-default")]
        data_root_id: String,
        #[arg(long)]
        fail_health: bool,
        #[arg(long)]
        fault: Option<String>,
    },
    /// Verify the active release and every manifest file.
    Verify {
        #[arg(long)]
        root: PathBuf,
    },
    /// Recover an interrupted transaction (same action as a launcher start).
    Recover {
        #[arg(long)]
        root: PathBuf,
    },
    /// Resolve the verified active entry point, recovering first if needed.
    Resolve {
        #[arg(long)]
        root: PathBuf,
    },
    /// Remove manifest-owned program files; user data is untouched.
    Uninstall {
        #[arg(long)]
        root: PathBuf,
    },
    /// Consistent SQLite online backup with a verifiable manifest.
    BackupDb {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Verify a backup directory's manifest, digest, integrity and row counts.
    VerifyBackup {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Restore a verified backup into a fresh database path.
    RestoreDb {
        #[arg(long)]
        backup: PathBuf,
        #[arg(long)]
        target: PathBuf,
    },
    /// Read-only legacy-install classification from a collected inventory.
    ClassifyLegacy {
        #[arg(long)]
        inventory: PathBuf,
    },
    /// Verify a signed desktop-update-v2 manifest and optionally a local Setup.
    VerifyUpdate {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        signature: PathBuf,
        /// Trusted key as `<id>=<32-byte-hex>`, repeatable.
        #[arg(long = "trusted-key")]
        trusted_keys: Vec<String>,
        #[arg(long)]
        current_version: String,
        #[arg(long, default_value = "stable")]
        channel: String,
        #[arg(long, default_value = "windows-x64")]
        platform: String,
        #[arg(long, default_value_t = 1)]
        maintenance_protocol: u32,
        #[arg(long, default_value_t = 1)]
        rollback_capability: u32,
        #[arg(long, default_value_t = 0)]
        now: u64,
        #[arg(long)]
        setup: Option<PathBuf>,
    },
}

fn fault_from(value: Option<String>) -> Result<Option<FaultPoint>, LifecycleError> {
    match value {
        None => Ok(None),
        Some(text) => FaultPoint::parse(&text)
            .map(Some)
            .ok_or_else(|| LifecycleError::Unsupported(format!("unknown fault point {text:?}"))),
    }
}

fn options(
    cli_shortcut: bool,
    data_root_id: String,
    fail_health: bool,
    fault: Option<String>,
) -> Result<ApplyOptions, LifecycleError> {
    Ok(ApplyOptions {
        shortcut: cli_shortcut,
        data_root_id,
        fail_health,
        fault: fault_from(fault)?,
    })
}

fn run(cli: Cli) -> Result<serde_json::Value, LifecycleError> {
    match cli.command {
        Command::Preflight { root, package } => {
            let manifest = package
                .as_deref()
                .map(localreel_lifecycle::manager::read_release_manifest)
                .transpose()?;
            let installation = Installation::open(&root)?;
            if root.join("state/journal.json").exists() {
                installation.recover()?;
            }
            installation.preflight(manifest.as_ref())?;
            Ok(json!({ "ok": true }))
        }
        Command::Status { root } => {
            let installation = Installation::open(&root)?;
            let status = installation.status()?;
            Ok(json!(status))
        }
        Command::Pack {
            source,
            out,
            version,
            channel,
            entry,
        } => {
            let manifest = Installation::build_package(&source, &out, &version, &channel, &entry)?;
            Ok(json!({
                "ok": true,
                "package": out,
                "version": manifest.version,
                "release_id": manifest.release_id(),
                "files": manifest.files.len(),
                "entry": manifest.entry,
            }))
        }
        Command::Apply {
            root,
            package,
            shortcut,
            data_root_id,
            fail_health,
            fault,
        } => {
            let installation = Installation::open(&root)?;
            let options = options(shortcut, data_root_id, fail_health, fault)?;
            let outcome = installation.apply(&package, &options)?;
            Ok(json!({ "ok": true, "outcome": outcome }))
        }
        Command::Verify { root } => {
            let installation = Installation::open(&root)?;
            let status = installation.status()?;
            if let Some(active) = &status.active {
                installation.verify_release(&active.current)?;
            }
            Ok(json!({ "ok": status.active.is_some(), "status": status }))
        }
        Command::Recover { root } => {
            let installation = Installation::open(&root)?;
            let outcome = installation.recover()?;
            Ok(json!({ "ok": true, "recovery": outcome }))
        }
        Command::Resolve { root } => {
            let installation = Installation::open(&root)?;
            let entry = installation.resolve_active_entry()?;
            Ok(json!({ "ok": true, "entry": entry }))
        }
        Command::Uninstall { root } => {
            let installation = Installation::open(&root)?;
            let report = installation.uninstall()?;
            Ok(json!({ "ok": true, "report": report }))
        }
        Command::BackupDb { source, out } => {
            let report = backup_sqlite(&source, &out)?;
            Ok(json!({
                "ok": true,
                "directory": report.directory,
                "manifest": report.manifest,
            }))
        }
        Command::VerifyBackup { dir } => {
            let manifest = verify_backup(&dir)?;
            Ok(json!({ "ok": true, "manifest": manifest }))
        }
        Command::RestoreDb { backup, target } => {
            let manifest = restore_sqlite(&backup, &target)?;
            Ok(json!({ "ok": true, "target": target, "manifest": manifest }))
        }
        Command::ClassifyLegacy { inventory } => {
            let bytes = std::fs::read(&inventory).map_err(|error| LifecycleError::Io {
                context: format!("reading {}", inventory.display()),
                source: error,
            })?;
            let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
            let parsed: LegacyInventory =
                serde_json::from_slice(bytes).map_err(|error| LifecycleError::Json {
                    path: inventory.display().to_string(),
                    message: error.to_string(),
                })?;
            let decision = classify_legacy(&parsed);
            Ok(json!({ "ok": true, "decision": decision }))
        }
        Command::VerifyUpdate {
            manifest,
            signature,
            trusted_keys,
            current_version,
            channel,
            platform,
            maintenance_protocol,
            rollback_capability,
            now,
            setup,
        } => {
            let manifest_bytes = std::fs::read(&manifest).map_err(|error| LifecycleError::Io {
                context: format!("reading {}", manifest.display()),
                source: error,
            })?;
            let signature_hex =
                std::fs::read_to_string(&signature).map_err(|error| LifecycleError::Io {
                    context: format!("reading {}", signature.display()),
                    source: error,
                })?;
            let mut keys = Vec::new();
            for item in trusted_keys {
                let (id, key) = item.split_once('=').ok_or_else(|| {
                    LifecycleError::Unsupported(format!("trusted key {item:?} is not <id>=<hex>"))
                })?;
                keys.push(TrustedKey {
                    id: id.to_string(),
                    public_key_hex: key.to_string(),
                });
            }
            let context = DesktopUpdateContext {
                current_version,
                current_channel: channel,
                current_platform: platform,
                maintenance_protocol,
                rollback_capability,
                now_unix: now,
            };
            let verified = DesktopUpdateManifest::load_verified(
                &manifest_bytes,
                signature_hex.trim(),
                &keys,
                &context,
            )?;
            let setup_verified = if let Some(path) = setup {
                let asset = verified.setup_asset()?;
                verify_local_setup(&path, asset)?;
                true
            } else {
                false
            };
            Ok(json!({
                "ok": true,
                "version": verified.version,
                "signing_key_id": verified.signing_key_id,
                "asset": verified.setup_asset()?,
                "setup_verified": setup_verified,
            }))
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or(value.to_string())
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            let code = error.code();
            eprintln!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "code": code,
                    "message": error.to_string(),
                }))
                .unwrap_or_else(|_| error.to_string())
            );
            if code == "test.fault_injected" {
                ExitCode::from(2)
            } else {
                ExitCode::from(1)
            }
        }
    }
}
