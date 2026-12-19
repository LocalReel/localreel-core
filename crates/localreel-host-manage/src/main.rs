//! `localreel-host-manage` CLI: local, DB-free host maintenance.
//!
//! Every command prints a JSON document. Errors are printed as
//! `{"ok":false,"error":{"code":...,"message":...}}` on stderr and exit 1.
//! `harness` exits 0 only when every assertion passes.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use localreel_host_manage::config::HostPaths;
use localreel_host_manage::contracts;
use localreel_host_manage::error::{HostError, Result};
use localreel_host_manage::harness;
use localreel_host_manage::manager::HostManager;
use localreel_host_manage::migrate;
use localreel_host_manage::profile::PersistenceProfile;
use serde_json::json;

#[derive(Debug, Parser)]
#[command(
    name = "localreel-host-manage",
    version,
    about = "DB-free LocalReel host management and T18/18a persistence harness (local only; no network listener)"
)]
struct Cli {
    /// Explicit host data directory; it is never guessed from the platform.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Host TOML path (default: <data-dir>/localreel.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Package install root (default: <data-dir>/plugins).
    #[arg(long, global = true)]
    install_root: Option<PathBuf>,
    /// Persistence profile switch for the harness only (default legacy). This
    /// never writes production config or changes the server/API.
    #[arg(long, global = true, default_value = "legacy")]
    profile: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List configured plugins, package/config state and grants.
    List,
    /// Show one plugin's state.
    Status { id: String },
    /// Inspect a package without side effects.
    Inspect {
        package: PathBuf,
        #[arg(long)]
        publisher: Option<String>,
        #[arg(long)]
        signature: Option<String>,
    },
    /// Verify and copy a package into the host package directory.
    Stage {
        package: PathBuf,
        #[arg(long)]
        publisher: Option<String>,
        #[arg(long)]
        signature: Option<String>,
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Install a staged signed package and persist its config entry.
    Install {
        id: String,
        version: String,
        /// Bootstrap publisher trust for a host without a config:
        /// `id=public_key_hex`; repeat for several. Ignored when a config exists.
        #[arg(long = "publisher-key")]
        publisher_keys: Vec<String>,
    },
    /// Enable a plugin in the config and (with --live) an in-process DB-free host.
    Enable {
        id: String,
        #[arg(long)]
        live: bool,
    },
    /// Disable a plugin in the config and (with --live) an in-process DB-free host.
    Disable {
        id: String,
        #[arg(long)]
        live: bool,
    },
    /// Restart a plugin through a maintenance in-process DB-free host.
    Restart { id: String },
    /// Ask the running LocalReel host to stop/start/rebind its HTTP service on
    /// the configured port without stopping the host. Runtime port changes are
    /// intentionally unsupported (change the config and restart the host).
    /// This is a DB-free filesystem control channel; it works when HTTP is
    /// stopped and never opens the database.
    Http { action: String },
    /// Write a DB-free backup of the host authorization ledger.
    LedgerBackup { out: PathBuf },
    /// Restore a ledger backup snapshot, preserving revocations made after it
    /// (active grants added after the backup are removed; re-grant if needed).
    LedgerRestore { from: PathBuf },
    /// Uninstall a plugin (keeps user data and the grant ledger).
    Uninstall { id: String },
    /// Grant one capability for one plugin version.
    Grant {
        plugin: String,
        version: String,
        capability: String,
        /// JSON scope string (default {}).
        #[arg(long)]
        scope: Option<String>,
        /// Read the JSON scope from a file.
        #[arg(long)]
        scope_file: Option<PathBuf>,
        /// Unix timestamp after which the grant is inactive.
        #[arg(long)]
        expires_at: Option<i64>,
        /// Optional numeric administrator id (metadata only).
        #[arg(long)]
        granted_by: Option<i64>,
    },
    /// Revoke a capability for every recorded version of a plugin.
    Revoke { plugin: String, capability: String },
    /// Grant a T17 service authorization triple.
    GrantService {
        subject: String,
        capability: String,
        provider: String,
    },
    /// Revoke a T17 service authorization triple (durable tombstone).
    RevokeService {
        subject: String,
        capability: String,
        provider: String,
    },
    /// Evaluate an access request against the ledger and an active-provider view.
    CheckAccess {
        subject: String,
        capability: String,
        provider: String,
        /// Active provider as `id:capability[,capability]`; repeat for several.
        #[arg(long = "active-provider")]
        active_providers: Vec<String>,
    },
    /// List ledger grants (active and revoked).
    Grants { plugin: Option<String> },
    /// Disclose requested/granted capabilities for one configured plugin.
    Capabilities { id: String },
    /// One-time read-only import of the legacy plugin_grants table.
    ImportLegacyGrants {
        /// Legacy database path (default: <data-dir>/localreel.db).
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Apply the unified kernel -> media -> plugin migration plan.
    Migrate {
        /// Database path (default: <data-dir>/localreel.db).
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Print the frozen capability/data-contract declarations and table-owner map.
    Contracts,
    /// Run the T18/18a persistence harness (switching + ledger + contracts).
    Harness,
}

fn main() {
    let cli = Cli::parse();
    let profile = match cli.profile.parse::<PersistenceProfile>() {
        Ok(profile) => profile,
        Err(message) => fail(HostError::InvalidInput(message)),
    };
    match run(cli, profile) {
        Ok((command, value, exit_ok)) => {
            let document = json!({
                "ok": exit_ok,
                "command": command,
                "profile": profile.as_str(),
                "result": value,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&document).unwrap_or_default()
            );
            if !exit_ok {
                std::process::exit(1);
            }
        }
        Err(error) => fail(error),
    }
}

fn fail(error: HostError) -> ! {
    let document = json!({
        "ok": false,
        "error": {
            "code": error.code(),
            "message": error.to_string(),
        }
    });
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&document).unwrap_or_default()
    );
    std::process::exit(1);
}

fn run(cli: Cli, profile: PersistenceProfile) -> Result<(&'static str, serde_json::Value, bool)> {
    match cli.command {
        Command::Contracts => {
            let table_owners: Vec<serde_json::Value> = localreel_db::ownership::TABLE_OWNERS
                .iter()
                .map(|owner| {
                    json!({
                        "table": owner.table,
                        "owner": owner.owner,
                        "created_by": owner.created_by,
                        "writer": owner.writer,
                        "note": owner.note,
                    })
                })
                .collect();
            Ok((
                "contracts",
                json!({
                    "catalog": contracts::catalog(),
                    "host_authorization": {
                        "owner": contracts::HOST_AUTHORIZATION_OWNER,
                        "format": contracts::HOST_AUTHORIZATION_FORMAT,
                        "version": contracts::HOST_AUTHORIZATION_VERSION,
                        "ledger_schema": contracts::GRANT_LEDGER_SCHEMA,
                        "metadata_schema": contracts::GRANT_METADATA_SCHEMA,
                        "paths": ["<data_dir>/user/grants.json", "<data_dir>/user/grants.meta.json"],
                    },
                    "migrations": migrate::describe(),
                    "interface_notes": migrate::INTERFACE_NOTES,
                    "table_owners": table_owners,
                }),
                true,
            ))
        }
        Command::Http { action } => {
            let data_dir = cli.data_dir.ok_or_else(|| {
                HostError::InvalidInput("--data-dir is required for HTTP service control".into())
            })?;
            Ok(("http", run_http_control(&data_dir, &action)?, true))
        }
        Command::Harness => {
            let report = harness::run(profile)?;
            let passed = report.passed;
            Ok(("harness", serde_json::to_value(report)?, passed))
        }
        command => {
            let data_dir = cli.data_dir.ok_or_else(|| {
                HostError::InvalidInput(
                    "--data-dir is required for host management commands".into(),
                )
            })?;
            let paths = HostPaths::new(data_dir, cli.config, cli.install_root);
            let mut manager = HostManager::open(paths)?;
            match command {
                Command::List => Ok(("list", serde_json::to_value(manager.list()?)?, true)),
                Command::Status { id } => {
                    Ok(("status", serde_json::to_value(manager.status(&id)?)?, true))
                }
                Command::Inspect {
                    package,
                    publisher,
                    signature,
                } => Ok((
                    "inspect",
                    serde_json::to_value(manager.inspect(
                        &package,
                        publisher.as_deref(),
                        signature.as_deref(),
                    )?)?,
                    true,
                )),
                Command::Stage {
                    package,
                    publisher,
                    signature,
                    sha256,
                } => Ok((
                    "stage",
                    serde_json::to_value(manager.stage(
                        &package,
                        publisher.as_deref(),
                        signature.as_deref(),
                        sha256.as_deref(),
                    )?)?,
                    true,
                )),
                Command::Install {
                    id,
                    version,
                    publisher_keys,
                } => {
                    let keys = parse_publisher_keys(&publisher_keys)?;
                    Ok((
                        "install",
                        serde_json::to_value(
                            manager.install_with_publisher_keys(&id, &version, &keys)?,
                        )?,
                        true,
                    ))
                }
                Command::Enable { id, live } => {
                    if live {
                        manager.start_runtime()?;
                    }
                    let report = manager.set_enabled(&id, true)?;
                    manager.shutdown_runtime();
                    Ok(("enable", serde_json::to_value(report)?, true))
                }
                Command::Disable { id, live } => {
                    if live {
                        manager.start_runtime()?;
                    }
                    let report = manager.set_enabled(&id, false)?;
                    manager.shutdown_runtime();
                    Ok(("disable", serde_json::to_value(report)?, true))
                }
                Command::Restart { id } => Ok((
                    "restart",
                    serde_json::to_value(manager.restart(&id)?)?,
                    true,
                )),
                Command::LedgerBackup { out } => {
                    let document = manager.backup_ledger()?;
                    std::fs::write(&out, serde_json::to_vec_pretty(&document)?)?;
                    Ok(("ledger-backup", document, true))
                }
                Command::LedgerRestore { from } => {
                    let document: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&from)?)?;
                    let snapshot = manager.restore_ledger_backup(&document)?;
                    Ok(("ledger-restore", serde_json::to_value(snapshot)?, true))
                }
                Command::Uninstall { id } => Ok((
                    "uninstall",
                    serde_json::to_value(manager.uninstall(&id)?)?,
                    true,
                )),
                Command::Grant {
                    plugin,
                    version,
                    capability,
                    scope,
                    scope_file,
                    expires_at,
                    granted_by,
                } => {
                    let scope = parse_scope(scope, scope_file)?;
                    let grant = manager.grant(
                        &plugin,
                        &version,
                        &capability,
                        scope,
                        granted_by,
                        expires_at,
                    )?;
                    Ok(("grant", serde_json::to_value(grant)?, true))
                }
                Command::Revoke { plugin, capability } => Ok((
                    "revoke",
                    serde_json::to_value(manager.revoke(&plugin, &capability)?)?,
                    true,
                )),
                Command::GrantService {
                    subject,
                    capability,
                    provider,
                } => Ok((
                    "grant-service",
                    serde_json::to_value(manager.grant_service(
                        &subject,
                        &capability,
                        &provider,
                    )?)?,
                    true,
                )),
                Command::RevokeService {
                    subject,
                    capability,
                    provider,
                } => Ok((
                    "revoke-service",
                    serde_json::to_value(manager.revoke_service(
                        &subject,
                        &capability,
                        &provider,
                    )?)?,
                    true,
                )),
                Command::CheckAccess {
                    subject,
                    capability,
                    provider,
                    active_providers,
                } => {
                    let active = parse_active_providers(&active_providers)?;
                    Ok((
                        "check-access",
                        serde_json::to_value(manager.check_access(
                            &subject,
                            &capability,
                            &provider,
                            &active,
                        )?)?,
                        true,
                    ))
                }
                Command::Grants { plugin } => Ok((
                    "grants",
                    serde_json::to_value(manager.grants(plugin.as_deref())?)?,
                    true,
                )),
                Command::Capabilities { id } => Ok((
                    "capabilities",
                    serde_json::to_value(manager.capabilities(&id)?)?,
                    true,
                )),
                Command::ImportLegacyGrants { db } => {
                    let report = manager.import_legacy_grants(db.as_deref())?;
                    Ok(("import-legacy-grants", serde_json::to_value(report)?, true))
                }
                Command::Migrate { db } => {
                    let (report, database) = manager.migrate(db.as_deref())?;
                    let streams: Vec<serde_json::Value> = report
                        .streams
                        .iter()
                        .map(|stream| {
                            json!({
                                "owner": stream.owner,
                                "scope": stream.scope,
                                "before": stream.before,
                                "after": stream.after,
                                "applied": stream.applied(),
                            })
                        })
                        .collect();
                    Ok((
                        "migrate",
                        json!({
                            "database": database,
                            "applied": report.applied(),
                            "streams": streams,
                            "scopes": migrate::describe(),
                            "interface_notes": migrate::INTERFACE_NOTES,
                        }),
                        true,
                    ))
                }
                Command::Contracts | Command::Harness | Command::Http { .. } => {
                    unreachable!("handled above")
                }
            }
        }
    }
}

fn run_http_control(data_dir: &Path, action: &str) -> Result<serde_json::Value> {
    let control_path = data_dir.join("http-service.control");
    let result_path = data_dir.join("http-service.result");
    let id = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let _ = std::fs::remove_file(&result_path);
    let request = json!({"id": id, "action": action});
    let temp = control_path.with_extension("tmp");
    std::fs::write(&temp, serde_json::to_vec(&request)?)?;
    std::fs::rename(&temp, &control_path)?;
    let deadline = Instant::now() + Duration::from_secs(7);
    loop {
        if let Ok(text) = std::fs::read_to_string(&result_path) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if value.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str()) {
                    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                        return Err(HostError::Conflict(
                            value
                                .get("error")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("HTTP service control failed")
                                .to_string(),
                        ));
                    }
                    return Ok(value);
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(HostError::Conflict(
                "HTTP service control timed out; is localreel running with this data dir?".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn parse_scope(scope: Option<String>, scope_file: Option<PathBuf>) -> Result<serde_json::Value> {
    match (scope, scope_file) {
        (Some(_), Some(_)) => Err(HostError::InvalidInput(
            "--scope and --scope-file are mutually exclusive".into(),
        )),
        (None, None) => Ok(json!({})),
        (Some(raw), None) => serde_json::from_str(&raw).map_err(|error| {
            HostError::InvalidInput(format!("--scope is not valid JSON: {error}"))
        }),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(&path).map_err(|error| {
                HostError::InvalidInput(format!("cannot read {}: {error}", path.display()))
            })?;
            serde_json::from_str(&text).map_err(|error| {
                HostError::InvalidInput(format!("{} is not valid JSON: {error}", path.display()))
            })
        }
    }
}

fn parse_active_providers(raw: &[String]) -> Result<Vec<localreel_plugin::ActiveProvider>> {
    let mut providers = Vec::new();
    for spec in raw {
        let (id, capabilities) = spec.split_once(':').ok_or_else(|| {
            HostError::InvalidInput(format!(
                "--active-provider {spec:?} must be id:capability[,capability]"
            ))
        })?;
        let provides: Vec<&str> = capabilities
            .split(',')
            .map(str::trim)
            .filter(|capability| !capability.is_empty())
            .collect();
        if id.trim().is_empty() || provides.is_empty() {
            return Err(HostError::InvalidInput(format!(
                "--active-provider {spec:?} needs a provider id and at least one capability"
            )));
        }
        providers.push(localreel_plugin::ActiveProvider::new(id.trim(), &provides));
    }
    Ok(providers)
}

fn parse_publisher_keys(raw: &[String]) -> Result<Vec<(String, String)>> {
    let mut keys = Vec::new();
    for spec in raw {
        let (id, public_key) = spec.split_once('=').ok_or_else(|| {
            HostError::InvalidInput(format!(
                "--publisher-key {spec:?} must be <id>=<public_key_hex>"
            ))
        })?;
        let id = id.trim();
        let public_key = public_key.trim();
        if id.is_empty() || public_key.is_empty() {
            return Err(HostError::InvalidInput(format!(
                "--publisher-key {spec:?} needs both an id and a public key"
            )));
        }
        keys.push((id.to_string(), public_key.to_string()));
    }
    Ok(keys)
}
