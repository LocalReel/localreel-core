mod launch;
mod logging;
mod media_diagnostics;
mod tray;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tracing::{error, info, warn};

use localreel_api::AppState;
use localreel_business_contract::BusinessEndpoint;
use localreel_kernel::config::{Config, RunMode};
use localreel_kernel::db::Database;
use localreel_kernel::events::{Event, EventBus};
use localreel_kernel::jobs::{JobQueue, JobRegistry, JobWorker};
use localreel_kernel::media_ops::MediaOps;
use localreel_kernel::migrations;
use localreel_media::{
    read_backup_with_limit, restore_backup, MediaProcessingSlot, MediaService,
    MAX_BACKUP_RESTORE_BYTES,
};
use localreel_media_playback::{
    PlaybackFacts, PlaybackMode, PlaybackStrategy, PlaybackStrategyRegistry, PlaybackUnavailable,
};

#[derive(Debug, Parser)]
#[command(name = "localreel", version, about = "Local-first media server")]
struct Cli {
    /// Force a persona instead of detecting it: `desktop` opens the UI and
    /// heals a busy port, `server` stays headless on a fixed port.
    #[arg(long, global = true, value_name = "MODE")]
    mode: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the HTTP server (default).
    Serve {
        /// Do not open the web UI in a browser.
        #[arg(long)]
        no_open: bool,
        /// Show a notification-area icon and hide this console (desktop only).
        #[arg(long)]
        tray: bool,
        /// Bind this port instead of the configured one.
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,
        /// Bind this host instead of the configured one.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
    },
    /// Apply database migrations and exit.
    Migrate,
    /// Print configuration and environment checks.
    Doctor,
    /// Start LocalReel with the user session (enable/disable/status).
    Autostart {
        #[arg(value_enum, default_value_t = AutostartAction::Status)]
        action: AutostartAction,
    },
    /// Discover media under one configured source (walk/fingerprint/upsert).
    Scan { source_id: i64 },
    /// Rewrite a local source root, preserving media ids/state.
    RemapSource {
        source_id: i64,
        /// New local directory (or file:// URI).
        uri: String,
        /// Validate and report without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Import a copy of a LocalReel v1 database.
    Import {
        /// Path to the legacy `localreel.db` (a copy, never the live file).
        from: PathBuf,
        /// Validate and report without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Copy legacy video_states onto current media, matched by episode number.
    StateImport {
        /// Path to the legacy `localreel.db` (a copy, never the live file).
        from: PathBuf,
        /// Restrict targets to one current source.
        #[arg(long)]
        source_id: Option<i64>,
        /// Validate and report without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Export a versioned backup of sources and per-media state.
    BackupExport {
        /// Output JSON file.
        out: PathBuf,
    },
    /// Import a backup, merging flags and never lowering progress.
    BackupImport {
        /// Backup JSON file.
        from: PathBuf,
        /// Validate and report without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// One-command restore: sources, scan/probe/thumbnail, then state replay.
    Restore {
        /// Backup JSON file.
        from: PathBuf,
        /// Validate and report without writing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// A closed stdout is not an error worth a panic.
///
/// Rust ignores `SIGPIPE`, so `localreel doctor | head` (or any pipe that closes
/// early) turns the next `println!` into a panic with exit code 101 — a
/// backtrace where the user expected output. Restoring the default disposition
/// makes the write fail quietly and the process end, which is what every other
/// command-line tool does.
#[cfg(unix)]
fn tolerate_closed_stdout() {
    // SAFETY: setting a disposition for this signal is safe before any threads
    // are started, which is where `main` calls this.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn tolerate_closed_stdout() {}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tolerate_closed_stdout();
    let cli = Cli::parse();
    let explicit = match cli.mode.as_deref() {
        Some(raw) => Some(raw.parse::<RunMode>()?),
        None => None,
    };
    let mode = launch::decide(explicit, &launch::Signals::detect());
    logging::init(&localreel_kernel::config::default_log_dir());

    let result = dispatch(cli, mode).await;
    if let Err(error) = &result {
        // A double-clicked window must not vanish before it can be read.
        eprintln!();
        eprintln!("LocalReel could not start:");
        eprintln!("  {error:#}");
        if launch::is_interactive() {
            launch::pause_before_exit();
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum AutostartAction {
    Status,
    Enable,
    Disable,
}
async fn dispatch(cli: Cli, mode: RunMode) -> anyhow::Result<()> {
    match cli.command.unwrap_or(Command::Serve {
        no_open: false,
        tray: false,
        port: None,
        host: None,
    }) {
        Command::Serve {
            no_open,
            tray,
            port,
            host,
        } => serve(mode, no_open, tray, port, host).await,
        Command::Migrate => migrate(),
        Command::Doctor => doctor(),
        Command::Autostart { action } => autostart(action),
        Command::Scan { source_id } => scan(source_id),
        Command::RemapSource {
            source_id,
            uri,
            dry_run,
        } => remap_source(source_id, uri, dry_run),
        Command::Import { from, dry_run } => import(from, dry_run),
        Command::StateImport {
            from,
            source_id,
            dry_run,
        } => state_import(from, source_id, dry_run),
        Command::BackupExport { out } => backup_export(out),
        Command::BackupImport { from, dry_run } => backup_import(from, dry_run),
        Command::Restore { from, dry_run } => restore(from, dry_run),
    }
}

fn open_database(config: &Config) -> anyhow::Result<Database> {
    Database::open(&config.db_path_string(), 2).map_err(Into::into)
}

fn run_migrations(db: &Database) -> anyhow::Result<()> {
    migrations::apply(db, "kernel", localreel_kernel::jobs::migrations())?;
    migrations::apply(db, "media", localreel_media::migrations::list())?;
    migrations::apply(
        db,
        "media.processing",
        localreel_media_processing::migration_list(),
    )?;
    info!("database migrations are up to date ({})", db.path());
    Ok(())
}

/// Deterministic alternate playback strategy used by the explicit
/// `LOCALREEL_PLAYBACK_STRATEGY=remux` verification switch. It is a simulated
/// strategy provider (never advertised as a media engine); real deployments
/// keep the builtin strategy unless an operator opts in.
struct AlwaysRemuxStrategy;

impl PlaybackStrategy for AlwaysRemuxStrategy {
    fn provider(&self) -> &'static str {
        "playback.strategy.simulated-remux"
    }

    fn mode(
        &self,
        _facts: &PlaybackFacts<'_>,
    ) -> std::result::Result<PlaybackMode, PlaybackUnavailable> {
        Ok(PlaybackMode::Remux)
    }
}

fn playback_strategy_registry() -> anyhow::Result<PlaybackStrategyRegistry> {
    let raw = std::env::var("LOCALREEL_PLAYBACK_STRATEGY")
        .unwrap_or_else(|_| "builtin".to_string())
        .to_ascii_lowercase();
    match raw.as_str() {
        "" | "builtin" => Ok(PlaybackStrategyRegistry::builtin()),
        "remux" | "alt" => Ok(PlaybackStrategyRegistry::from_provider(Some(Arc::new(
            AlwaysRemuxStrategy,
        )))),
        "missing" | "none" => Ok(PlaybackStrategyRegistry::missing()),
        other => anyhow::bail!(
            "unknown LOCALREEL_PLAYBACK_STRATEGY '{other}' (expected builtin, remux or missing)"
        ),
    }
}

fn processing_slot_from_env(ops: Arc<MediaOps>) -> anyhow::Result<Arc<MediaProcessingSlot>> {
    let raw = std::env::var("LOCALREEL_PROCESSING_PROVIDER")
        .unwrap_or_else(|_| "builtin".to_string())
        .to_ascii_lowercase();
    match raw.as_str() {
        "" | "builtin" | "ffmpeg" => Ok(Arc::new(MediaProcessingSlot::ffmpeg(ops))),
        "probe-only" | "alt" => Ok(Arc::new(MediaProcessingSlot::probe_only(ops))),
        "missing" | "none" => Ok(Arc::new(MediaProcessingSlot::missing())),
        other => anyhow::bail!(
            "unknown LOCALREEL_PROCESSING_PROVIDER '{other}' (expected builtin, probe-only or missing)"
        ),
    }
}

fn scanner_available_from_env() -> bool {
    !matches!(
        std::env::var("LOCALREEL_MEDIA_SCANNER")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "missing" | "none" | "disabled" | "off" | "0"
    )
}

/// How long plugin audit rows are kept. Long enough to answer "what happened
/// last month", short enough that the table cannot grow forever.
const PLUGIN_AUDIT_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;

fn prune_plugin_audit(audit: &localreel_plugin::AuditLog) {
    match audit.prune(PLUGIN_AUDIT_RETENTION_SECS) {
        Ok(0) => {}
        Ok(removed) => info!(removed, "pruned plugin audit entries"),
        Err(error) => warn!("failed to prune the plugin audit: {error}"),
    }
}

/// The supervisor reports every state change here; the SSE stream forwards it
/// to the admin page.
struct PluginProviders {
    storage: Arc<localreel_media::StorageRegistry>,
    sources: MediaService,
    events: EventBus,
}

impl PluginProviders {
    fn new(
        storage: Arc<localreel_media::StorageRegistry>,
        sources: MediaService,
        events: EventBus,
    ) -> Self {
        Self {
            storage,
            sources,
            events,
        }
    }
}

impl localreel_plugin::ProviderSink for PluginProviders {
    fn register(&self, kind: &str, provider: Arc<dyn localreel_kernel::storage::Storage>) {
        self.storage.register(kind, provider);
    }

    fn unregister(&self, kind: &str) {
        self.storage.unregister(kind);
    }

    fn roots(&self, kind: &str) -> Vec<String> {
        match self.sources.list_sources_with_archived(false) {
            Ok(sources) => sources
                .into_iter()
                .filter(|source| source.kind == kind)
                .map(|source| source.uri)
                .collect(),
            Err(error) => {
                // A plugin with no roots is still usable; it just cannot be
                // told what it owns.
                warn!(plugin = %kind, "failed to list sources: {error}");
                Vec::new()
            }
        }
    }

    fn state_changed(&self, descriptor: &localreel_plugin::PluginDescriptor) {
        self.events.publish(Event::PluginStateChanged {
            id: descriptor.id.clone(),
            state: descriptor.state.as_str().to_string(),
            running: descriptor.running,
            error: descriptor.error.clone(),
        });
    }
}

fn migrate() -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    Ok(())
}

fn autostart(action: AutostartAction) -> anyhow::Result<()> {
    match action {
        AutostartAction::Status => println!("autostart: {}", localreel_kernel::autostart::status()),
        AutostartAction::Enable => {
            localreel_kernel::autostart::enable()?;
            println!("autostart: {}", localreel_kernel::autostart::status());
        }
        AutostartAction::Disable => {
            localreel_kernel::autostart::disable()?;
            println!("autostart: {}", localreel_kernel::autostart::status());
        }
    }
    Ok(())
}
fn doctor() -> anyhow::Result<()> {
    let (config, source) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let media_ops = MediaOps::discover(
        config.media.ffmpeg.clone(),
        config.media.ffprobe.clone(),
        config.media.probe_timeout,
        config.media.thumbnail_timeout,
        config.media.transcode_timeout,
    )
    .with_hwaccel(config.media.hwaccel);
    println!("LocalReel doctor");
    println!("  version:   {}", localreel_kernel::VERSION);
    println!("  mode:      {} ({})", config.mode, config.mode_source);
    println!("  autostart: {}", localreel_kernel::autostart::status());
    println!(
        "  config:    {}",
        source
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "defaults + environment".to_string())
    );
    println!("  host:      {}:{}", config.host, config.port);
    println!("  data dir:  {}", config.data_dir.display());
    println!("  log dir:   {}", config.log_dir.display());
    println!("  database:  {} (ok)", config.db_path.display());
    println!(
        "  ffmpeg:    {} ({})",
        media_ops.ffmpeg_path().display(),
        media_ops.capability().as_str()
    );
    println!("  ffprobe:   {}", media_ops.ffprobe_path().display());
    println!(
        "  hwaccel:   {} (preferred: {})",
        media_ops.hwaccel().as_str(),
        config.media.hwaccel.as_str()
    );
    match media_ops.capability() {
        localreel_kernel::media_ops::FfmpegCapability::Full => {}
        localreel_kernel::media_ops::FfmpegCapability::ProbeOnly => {
            println!(
                "  hint:      probe-only install: scanning works, thumbnails/transcoding/HLS do not"
            );
        }
        localreel_kernel::media_ops::FfmpegCapability::Missing => {
            println!(
                "  hint:      put ffmpeg/ffprobe on PATH, next to localreel.exe, or set LOCALREEL_FFMPEG_DIR"
            );
        }
    }
    let media_backends = localreel_media::backends::MediaBackends::from_media_ops(&media_ops);
    media_diagnostics::emit_capability_report(&media_backends, |line| println!("{line}"));
    let web = if localreel_api::web::is_embedded() {
        "embedded".to_string()
    } else if let Some(dir) = config.resolved_web_dir() {
        format!("disk ({})", dir.display())
    } else {
        "missing (API-only placeholder)".to_string()
    };
    println!("  web:       {web}");
    if config.plugins.is_empty() {
        println!("  plugins:   none configured");
    } else {
        println!(
            "  plugins:   {} (policy: {})",
            config.plugins.len(),
            if config.plugin_runtime.strict {
                "strict"
            } else {
                "degrade on failure"
            }
        );
        for plugin in &config.plugins {
            println!(
                "             {} [{}{}]",
                plugin.package.display(),
                if plugin.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                if plugin.package.is_file() {
                    ""
                } else {
                    ", package missing"
                }
            );
        }
    }
    println!("  workers:   {}", config.jobs.workers);
    Ok(())
}

fn state_import(from: PathBuf, source_id: Option<i64>, dry_run: bool) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let report = localreel_media::migrate_legacy_state(&db, &from, source_id, dry_run)?;
    println!(
        "legacy state import ({}): legacy={} matched={} updated={} unchanged={} ambiguous={} unmatched={} conflicts={}",
        if dry_run { "dry-run" } else { "write" },
        report.legacy_states,
        report.matched,
        report.updated,
        report.unchanged,
        report.ambiguous,
        report.unmatched,
        report.conflicts,
    );
    for detail in report.details.iter().take(20) {
        println!(
            "  {} -> {} [{}] episode={:?} position={:.1}->{:.1}",
            detail.legacy_filename,
            detail.target_filename.as_deref().unwrap_or("<none>"),
            detail.status,
            detail.episode,
            detail.before_position,
            detail.after_position,
        );
    }
    Ok(())
}

fn backup_export(out: PathBuf) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let backup = localreel_media::export_backup(&db)?;
    let bytes = serde_json::to_vec_pretty(&backup)?;
    if bytes.len() as u64 > localreel_media::MAX_BACKUP_BYTES {
        anyhow::bail!(
            "backup is too large: {} bytes (max {})",
            bytes.len(),
            localreel_media::MAX_BACKUP_BYTES
        );
    }
    std::fs::write(&out, &bytes)?;
    println!(
        "backup exported: {} sources, {} states, {} bytes -> {}",
        backup.sources.len(),
        backup.states.len(),
        bytes.len(),
        out.display()
    );
    Ok(())
}

fn backup_import(from: PathBuf, dry_run: bool) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let backup = localreel_media::read_backup(&from)?;
    let report = localreel_media::import_backup(&db, &backup, dry_run)?;
    println!(
        "backup import ({}): sources={} added={} states={} imported={} unchanged={} missing={} warnings={}",
        if dry_run { "dry-run" } else { "write" },
        report.sources,
        report.sources_added,
        report.states,
        report.imported,
        report.unchanged,
        report.missing,
        report.warnings.len(),
    );
    for warning in report.warnings.iter().take(20) {
        println!("  warning: {warning}");
    }
    Ok(())
}

fn restore(from: PathBuf, dry_run: bool) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let backup = read_backup_with_limit(&from, MAX_BACKUP_RESTORE_BYTES)?;
    let media_ops = Arc::new(MediaOps::discover(
        config.media.ffmpeg.clone(),
        config.media.ffprobe.clone(),
        config.media.probe_timeout,
        config.media.thumbnail_timeout,
        config.media.transcode_timeout,
    ));
    let processing = processing_slot_from_env(media_ops.clone())?;
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32, _: &str| {};
    let report = restore_backup(
        &db,
        localreel_media::restore::RestoreInput {
            backup: &backup,
            media_ops: &media_ops,
            thumbnail_dir: &config.media.thumbnail_dir,
            dry_run,
            cancel: &cancel,
            processing: Some(&processing),
        },
        &mut progress,
    )?;
    println!(
        "restore ({}): sources={} added={} states={} discovered={} probed={} thumbnails={} imported={} missing={}",
        if dry_run { "dry-run" } else { "write" },
        report.sources,
        report.sources_added,
        report.states,
        report.media_discovered,
        report.probed,
        report.thumbnails,
        report.states_imported,
        report.missing,
    );
    for warning in &report.warnings {
        println!("  warning: {warning}");
    }
    Ok(())
}

fn remap_source(source_id: i64, uri: String, dry_run: bool) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let report = MediaService::new(db).remap_source(source_id, &uri, dry_run)?;
    println!(
        "remap source {} ({}): total={} remapped={} missing={} skipped={}",
        report.source_id,
        if dry_run { "dry-run" } else { "write" },
        report.media_total,
        report.remapped,
        report.missing,
        report.skipped,
    );
    for warning in &report.warnings {
        println!("  warning: {warning}");
    }
    Ok(())
}

fn scan(source_id: i64) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let service = MediaService::new(db.clone());
    let source = service
        .get_source(source_id)?
        .ok_or_else(|| anyhow::anyhow!("source {source_id} was not found"))?;
    let result = localreel_media::discover_source(&db, &source)?;
    println!(
        "scan source {} ({}) status={} discovered={} added={} updated={} unchanged={} missing={} failed={}",
        source.id,
        source.uri,
        result.status,
        result.discovered,
        result.added,
        result.updated,
        result.unchanged,
        result.missing,
        result.failed
    );
    Ok(())
}

fn import(from: PathBuf, dry_run: bool) -> anyhow::Result<()> {
    let (config, _) = Config::load_with_source()?;
    config.ensure_dirs()?;
    let db = open_database(&config)?;
    run_migrations(&db)?;
    let report = localreel_media::import_legacy(&db, &from, dry_run)?;
    println!(
        "legacy import ({}): sources={} media={} states={} missing_files={}",
        if dry_run { "dry-run" } else { "applied" },
        report.sources,
        report.media,
        report.states,
        report.missing_files
    );
    println!(
        "  legacy scan data: runs={} issues={} jobs={} pending_states={}",
        report.scan_runs, report.scan_issues, report.scan_jobs, report.pending_states
    );
    for warning in &report.warnings {
        println!("  warning: {warning}");
    }
    Ok(())
}

/// Remove crash-stale streaming backup uploads (jobs normally delete their own).
fn prune_backup_uploads(data_dir: &std::path::Path) {
    let upload_dir = data_dir.join("backup-uploads");
    let Ok(entries) = std::fs::read_dir(&upload_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age.as_secs() > 24 * 60 * 60);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Ctrl+C is the terminal way out. A service manager and the GUI launcher give
/// the process no console, so the signal can never arrive (and registering the
/// handler reports an error): wait forever instead of shutting down at once.
async fn wait_for_ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// `systemctl stop`, `docker stop` and a plain `kill` send SIGTERM; without a
/// handler the process would die with its destructors unrun, which in turn
/// means the plugin supervisor never drains or kills its children.
#[cfg(unix)]
async fn wait_for_terminate() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut stream) => {
            stream.recv().await;
        }
        Err(error) => {
            warn!("cannot listen for SIGTERM: {error}");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_terminate() {
    std::future::pending::<()>().await;
}

async fn serve(
    mode: RunMode,
    no_open: bool,
    tray_icon: bool,
    port: Option<u16>,
    host: Option<String>,
) -> anyhow::Result<()> {
    let (mut config, source) = Config::load_with_mode(Some(mode))?;
    if let Some(port) = port {
        config.port = port;
    }
    if let Some(host) = host {
        config.host = host;
    }
    config.validate()?;
    config.ensure_dirs()?;

    // Optional external metadata. A missing key degrades to "none" instead of
    // failing startup; the admin page reports what is actually active.
    let metadata_provider: Option<Arc<dyn localreel_media::MetadataProvider>> =
        localreel_media::provider_from_config(&config.metadata).map(Arc::from);
    match &metadata_provider {
        Some(provider) => info!(provider = provider.name(), "external metadata enabled"),
        None => info!(
            configured = config.metadata.provider.as_str(),
            "external metadata disabled"
        ),
    }

    if let Some(path) = &source {
        info!("loaded configuration from {}", path.display());
    }
    // Print the resolved directory, not the configured one: "data" says
    // nothing about where the library and its caches actually live.
    info!(data = %config.data_dir.display(), "data directory");

    // Desktop: a second double click means "show me the app", not "fail".
    if config.mode.is_desktop() {
        if let Some(running) = launch::probe(&config.host, config.port) {
            let url = launch::web_url(&config.host, config.port);
            println!();
            println!("LocalReel {} is already running.", running.version);
            println!("  Open: {url}");
            if launch::should_open_ui(&config, no_open) {
                if let Err(error) = launch::open_browser(&url) {
                    eprintln!("  Open the address above (no browser could be started: {error}).");
                }
            }
            return Ok(());
        }
    }

    // Bind before the expensive setup so a busy port fails fast and visibly.
    let http_enabled = !matches!(
        std::env::var("LOCALREEL_HTTP_SERVICE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "missing" | "none" | "disabled" | "off" | "0"
    );
    let requested_port = config.port;
    let (listener, bound_port) = if http_enabled {
        let (listener, bound_port) =
            launch::bind_listener(&config.host, requested_port, config.mode).await?;
        (Some(listener), bound_port)
    } else {
        (None, requested_port)
    };
    config.port = bound_port;
    if bound_port != requested_port {
        println!("Port {requested_port} is busy; using {bound_port} instead.");
    }
    let url = launch::web_url(&config.host, bound_port);
    if http_enabled {
        launch::print_banner(&config, &url, localreel_kernel::VERSION);
    } else {
        println!(
            "LocalReel {} host running without the HTTP service (LOCALREEL_HTTP_SERVICE=missing).",
            localreel_kernel::VERSION
        );
    }

    prune_backup_uploads(&config.data_dir);
    let db = open_database(&config)?;
    run_migrations(&db)?;

    let events = EventBus::new(256);
    let jobs = JobQueue::new(db.clone(), events.clone());

    // Start configured sidecar plugins before anything resolves a source.
    // The plugin audit table has its own migration stream.
    migrations::apply(&db, "plugin", localreel_plugin::audit::migrations())?;
    if config.plugin_runtime.app_container {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            localreel_plugin::runtime::sweep_stale_appcontainers(
                &std::path::PathBuf::from(local).join("Packages"),
            );
        }
    }
    let storage = Arc::new(localreel_media::StorageRegistry::new());
    let plugin_host = localreel_plugin::PluginHost::with_options_and_limits(
        db.clone(),
        config.data_dir.join("plugins"),
        config.plugin_runtime.stop_timeout,
        localreel_plugin::PluginLimits {
            max_memory_bytes: config.plugin_runtime.max_memory_bytes,
            max_processes: config.plugin_runtime.max_processes,
        },
    );
    let broker_host = match config.host.as_str() {
        "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        host => host,
    };
    plugin_host.with_host_url(format!("http://{broker_host}:{}", config.port));
    let source_index = localreel_media::MediaService::new(db.clone());
    let mut plugin_failures: Vec<localreel_plugin::PluginFailure> = Vec::new();
    let mut specs = Vec::new();
    for plugin in &config.plugins {
        let package = &plugin.package;
        match localreel_plugin::inspect(package) {
            Ok(manifest) => {
                // The kind is known from the manifest even if the process never
                // starts, so a source that points at it can answer
                // "unavailable" instead of "unknown".
                if manifest.kind == localreel_plugin::PluginKind::Storage {
                    storage.declare(manifest.id.clone());
                }
                let publisher_keys = plugin
                    .publisher
                    .as_ref()
                    .map(|id| {
                        let now = localreel_kernel::time::now_secs();
                        config
                            .publishers
                            .iter()
                            .filter(|publisher| &publisher.id == id && publisher.is_active_at(now))
                            .map(|publisher| publisher.public_key.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                specs.push(
                    localreel_plugin::PluginSpec::new(
                        package.clone(),
                        manifest,
                        plugin.config.clone(),
                        plugin.enabled,
                    )
                    .with_sha256(plugin.sha256.clone())
                    .with_signature(
                        plugin.publisher.clone(),
                        plugin.signature.clone(),
                        publisher_keys,
                    )
                    .with_app_container(
                        plugin
                            .app_container
                            .unwrap_or(config.plugin_runtime.app_container),
                        None,
                    ),
                );
                if !plugin.enabled {
                    info!(package = %package.display(), "plugin is disabled in the configuration");
                }
            }
            Err(error) if plugin.enabled => {
                error!(package = %package.display(), "plugin package is unusable: {error}");
                plugin_host.record_failed_with_sandbox(
                    package,
                    None,
                    &error.to_string(),
                    plugin
                        .app_container
                        .unwrap_or(config.plugin_runtime.app_container),
                );
                plugin_failures.push(localreel_plugin::PluginFailure {
                    id: package.display().to_string(),
                    error: error.to_string(),
                });
            }
            Err(_) => {
                // A disabled package that cannot even be read is still just
                // disabled: nothing asked the host to load it.
                plugin_host.record_disabled_with_sandbox(
                    package,
                    plugin
                        .app_container
                        .unwrap_or(config.plugin_runtime.app_container),
                );
            }
        }
    }
    let sink = Arc::new(PluginProviders::new(
        storage.clone(),
        source_index.clone(),
        events.clone(),
    ));
    // A service plugin opens the business database and holds the owner lease
    // as soon as it starts. Only the explicitly selected service plugin may
    // run; an unselected service plugin (enabled or disabled) is skipped
    // (never a lease holder alongside the host's local business owner).
    let selected_business_plugin = std::env::var("LOCALREEL_BUSINESS_PLUGIN")
        .ok()
        .and_then(|value| {
            value
                .strip_prefix("plugin:")
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|id| !id.is_empty());
    let skipped_services: Vec<String> = specs
        .iter()
        .filter(|spec| {
            spec.manifest.kind == localreel_plugin::PluginKind::Service
                && Some(spec.id.as_str()) != selected_business_plugin.as_deref()
        })
        .map(|spec| spec.id.clone())
        .collect();
    if !skipped_services.is_empty() {
        specs.retain(|spec| {
            !(spec.manifest.kind == localreel_plugin::PluginKind::Service
                && Some(spec.id.as_str()) != selected_business_plugin.as_deref())
        });
        warn!(
            skipped = %skipped_services.join(", "),
            "service plugin is present in config but not selected by LOCALREEL_BUSINESS_PLUGIN=plugin:<id>; it was not registered and cannot be enabled at runtime"
        );
    }
    plugin_failures.extend(plugin_host.start(specs, sink));
    if config.plugin_runtime.strict && !plugin_failures.is_empty() {
        let details: Vec<String> = plugin_failures
            .iter()
            .map(|failure| format!("{}: {}", failure.id, failure.error))
            .collect();
        anyhow::bail!(
            "strict plugin loading is enabled and {} plugin(s) failed: {}",
            plugin_failures.len(),
            details.join("; ")
        );
    }
    // The audit trail answers "what did this plugin do"; it is history, not an
    // unbounded log.
    if let Some(audit) = plugin_host.audit().cloned() {
        prune_plugin_audit(&audit);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(24 * 60 * 60));
            ticker.tick().await; // the first tick fires immediately
            loop {
                ticker.tick().await;
                prune_plugin_audit(&audit);
            }
        });
    }
    let plugin_host = Arc::new(plugin_host);
    // Host-owned schedules: plugins ask for a callback, the host runs due rows.
    // A blocking thread keeps plugin HTTP/DB work off the async runtime.
    {
        let scheduler_host = plugin_host.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            ticker.tick().await; // the first tick fires immediately
            loop {
                ticker.tick().await;
                let host = scheduler_host.clone();
                let _ = tokio::task::spawn_blocking(move || host.run_due_schedules()).await;
            }
        });
    }
    let playback_registry = playback_strategy_registry()?;
    let scanner_available = scanner_available_from_env();
    if let Some(provider) = playback_registry.active_provider() {
        info!(provider, "playback strategy provider selected");
    } else {
        warn!("playback strategy provider is missing (feed fails closed)");
    }
    let requested_business_plugin = std::env::var("LOCALREEL_BUSINESS_PLUGIN")
        .ok()
        .and_then(|value| {
            value
                .strip_prefix("plugin:")
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|id| !id.trim().is_empty());
    let initial_business_endpoint = requested_business_plugin
        .as_deref()
        .and_then(|id| plugin_host.runtime_endpoint(id))
        .is_some();
    let business_endpoint = requested_business_plugin.as_deref().map(|plugin_id| {
        let host = plugin_host.clone();
        let plugin_id = plugin_id.to_string();
        BusinessEndpoint::from_resolver(move || host.runtime_endpoint(&plugin_id))
    });
    let mut remote_business_usable = initial_business_endpoint;
    if requested_business_plugin.is_some() && !initial_business_endpoint {
        warn!(
            plugin = ?requested_business_plugin,
            "business service plugin is not running; account/business capabilities fail closed"
        );
    }
    let mut media = MediaService::with_storage(db.clone(), storage.clone())
        .with_playback_registry(&playback_registry);
    if let Some(endpoint) = &business_endpoint {
        media = media.with_remote_business(endpoint.clone());
    }
    let accounts = if let Some(endpoint) = &business_endpoint {
        localreel_media::AccountService::with_remote(db.clone(), endpoint.clone())
    } else {
        localreel_media::AccountService::new(db.clone())
    };
    if let Ok(removed) = accounts.purge_expired_sessions() {
        if removed > 0 {
            info!(removed, "removed expired sessions");
        }
    }
    if let Ok(removed) = accounts.purge_expired_devices() {
        if removed > 0 {
            info!(removed, "removed expired devices");
        }
    }
    if accounts.setup_required().unwrap_or(false) {
        println!("  First run: open the UI and set the owner password.");
        println!();
    }
    let media_ops = Arc::new(
        MediaOps::discover(
            config.media.ffmpeg.clone(),
            config.media.ffprobe.clone(),
            config.media.probe_timeout,
            config.media.thumbnail_timeout,
            config.media.transcode_timeout,
        )
        .with_hwaccel(config.media.hwaccel),
    );
    let ffmpeg_capability = media_ops.capability(); // Resolve once, at startup: the encoder table needs one ffmpeg spawn and the
                                                    // answer does not change while the process runs.
    let hwaccel = media_ops.hwaccel();
    if ffmpeg_capability.can_transcode() {
        info!(
            hwaccel = hwaccel.as_str(),
            preferred = config.media.hwaccel.as_str(),
            "hardware acceleration resolved"
        );
    }
    if !ffmpeg_capability.can_probe() {
        tracing::warn!(
            "ffprobe is not available; scanning cannot read metadata and no encoding is possible"
        );
        println!("  ffmpeg not found: metadata, thumbnails and transcoding are disabled.");
        println!(
            "  Install ffmpeg on PATH, place it in ffmpeg/bin next to the program, or set LOCALREEL_FFMPEG."
        );
        println!();
    } else if !ffmpeg_capability.can_transcode() {
        tracing::warn!(
            "probe-only install: scanning works, but thumbnails, transcoding and HLS packaging are disabled"
        );
        println!("  ffprobe only: scanning works, thumbnails/transcoding are disabled.");
        println!("  Add ffmpeg.exe next to ffprobe.exe to enable them.");
        println!();
    }
    // Per-capability report of what was actually verified (probe, thumbnail,
    // preview, remux, audio/video encoders, HLS, burn-in, tone-map, hwaccel).
    // The old `ffmpeg not found` / `ffprobe only` lines above are unchanged.
    let media_backends = localreel_media::backends::MediaBackends::from_media_ops(&media_ops);
    media_diagnostics::emit_capability_report(&media_backends, |line| println!("{line}"));
    let processing_slot = processing_slot_from_env(media_ops.clone())?;
    if let Some(provider) = processing_slot.active_provider() {
        info!(provider, "media processing provider selected");
    } else {
        warn!("media processing provider is missing; processing is disabled");
    }

    // Kernel workers are generic; the media crate registers the domain handlers.
    let mut registry = JobRegistry::new();
    // Remote media is read through the server's own range-capable stream
    // endpoint; bind address `0.0.0.0` is reached via loopback.
    let stream_host = match config.host.as_str() {
        "0.0.0.0" | "::" | "[::]" => "127.0.0.1".to_string(),
        host => host.to_string(),
    };
    let mut media_jobs = localreel_media::MediaJobs::with_storage(
        db.clone(),
        media_ops.clone(),
        config.media.thumbnail_dir.clone(),
        config.media.transcode_dir.clone(),
        storage.clone(),
    )
    .with_stream_base(format!("http://{stream_host}:{}", config.port))
    .with_hls_dir(config.media.hls_dir.clone())
    .with_previews(
        config.media.preview_dir.clone(),
        config.media.preview_sprites,
        config.media.preview_min_secs as f64,
    )
    .with_metadata(metadata_provider.clone(), config.media.poster_dir.clone())
    .with_processing_slot(processing_slot.clone());
    if !scanner_available {
        media_jobs = media_jobs.with_scanner(None);
    }
    media_jobs.register(&mut registry);
    let registry = Arc::new(registry);
    let shutdown = Arc::new(AtomicBool::new(false));

    // One ffmpeg budget for the whole process. The workers draw from it, the API
    // reports it and the reaper cancels work nobody is watching.
    let transcodes = Arc::new(localreel_media::TranscodeGate::new(
        config.media.max_concurrent_transcodes,
        Duration::from_secs(config.media.idle_session_secs),
    ));
    info!(
        limit = transcodes.limit(),
        idle_session_secs = config.media.idle_session_secs,
        "transcode budget configured"
    );

    // Recover jobs left `running` by a previous process (crash, kill, reboot).
    // Workers only claim `queued` rows, so without a reclaimer such a row would
    // stay stuck until the lease expires and then forever.
    match jobs.reclaim_expired() {
        Ok(0) => {}
        Ok(count) => info!(count, "reclaimed jobs with expired leases on startup"),
        Err(error) => tracing::warn!("failed to reclaim jobs on startup: {error}"),
    }

    let mut workers = Vec::new();
    let transcode_capacity: Arc<dyn localreel_kernel::jobs::JobCapacity> = transcodes.clone();
    for index in 0..config.jobs.workers {
        workers.push(
            JobWorker::new(
                jobs.clone(),
                registry.clone(),
                format!("worker-{index}"),
                config.jobs.lease,
                config.jobs.poll_interval,
            )
            .with_capacity(transcode_capacity.clone())
            .spawn_with_shutdown(shutdown.clone()),
        );
    }

    // Reclaim playback sessions that stopped being used. The interval is short
    // so a cancelled encode frees the budget quickly, but every pass is a cheap
    // in-memory scan when nothing is idle.
    {
        let reaper_gate = transcodes.clone();
        let reaper_jobs = jobs.clone();
        let reaper_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            loop {
                ticker.tick().await;
                if reaper_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let report = reaper_gate.reap_idle(&reaper_jobs);
                if report.sessions > 0 {
                    info!(
                        sessions = report.sessions,
                        canceled = report.canceled,
                        "reclaimed idle playback sessions"
                    );
                }
            }
        });
    }

    // Keep reclaiming: a job whose worker died while its lease was still valid
    // is only reclaimable once the lease has expired.
    {
        let reclaim_jobs = jobs.clone();
        let reclaim_shutdown = shutdown.clone();
        let reclaim_interval = Duration::from_secs((config.jobs.lease.as_secs() / 2).max(1));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(reclaim_interval).await;
                if reclaim_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                match reclaim_jobs.reclaim_expired() {
                    Ok(0) => {}
                    Ok(count) => tracing::warn!(count, "reclaimed jobs with expired leases"),
                    Err(error) => tracing::warn!("failed to reclaim expired jobs: {error}"),
                }
            }
        });
    }

    let cache_gc_interval = config.jobs.cache_gc_interval;
    if !cache_gc_interval.is_zero() {
        let payload = serde_json::json!({
            "max_bytes": config.media.cache_max_bytes,
            "max_age_secs": config.media.cache_max_age.as_secs(),
            "protect_recent_secs": 3600,
        })
        .to_string();
        if let Err(error) = jobs.enqueue("cache_gc", &payload, Some("cache_gc:periodic"), 1) {
            tracing::warn!("failed to enqueue initial cache_gc: {error}");
        }
        let gc_jobs = jobs.clone();
        let gc_payload = payload;
        let gc_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(cache_gc_interval).await;
                if gc_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if let Err(error) =
                    gc_jobs.enqueue("cache_gc", &gc_payload, Some("cache_gc:periodic"), 1)
                {
                    tracing::warn!("failed to enqueue periodic cache_gc: {error}");
                }
            }
        });
        info!(
            interval_secs = cache_gc_interval.as_secs(),
            "periodic cache GC enabled"
        );
    }

    let open_ui = launch::should_open_ui(&config, no_open);

    // A shortcut goes through localreel-desktop.exe, which passes --tray. A
    // double-click on the server itself does not, so the console stays and is
    // the only way out. When that console is ours alone, treat the double-click
    // like the shortcut: tray in, console out.
    let tray_icon = tray::wants_tray(
        tray_icon,
        config.mode.is_desktop(),
        tray::console_is_exclusive(),
    );

    // The tray is the desktop persona's way to stop the server without the
    // console. It is only installed when asked for, and the console is only
    // hidden once the icon really exists.
    let (quit_tx, mut quit_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    // Once per library: Windows 11 files a new tray icon under the hidden
    // icons, so the first run says where it went instead of looking silent.
    let hint_marker = config.data_dir.join(".tray-hint");
    let show_tray_hint = !hint_marker.exists();
    let tray_handle: Option<tray::Tray> = if tray_icon && config.mode.is_desktop() {
        let tray_url = url.clone();
        tray::spawn(
            tray_url,
            move || {
                let _ = quit_tx.send(());
            },
            show_tray_hint,
        )
    } else {
        None
    };
    let tray_active = tray_handle.is_some();
    if tray_active && show_tray_hint {
        // The marker only keeps the balloon from repeating; failing to write
        // it is not worth failing startup for.
        let _ = std::fs::write(&hint_marker, b"shown\n");
    }
    if tray_active {
        let console = tray::hide_console();
        info!(
            "tray icon installed; console {}",
            match console {
                tray::ConsoleState::Absent => "absent",
                tray::ConsoleState::Hidden => "hidden",
                tray::ConsoleState::Kept => "kept",
            }
        );
        println!("  Tray:    right-click the notification-area icon to open or quit");
        if console == tray::ConsoleState::Kept {
            println!("  Stop:    close this window, or press Ctrl+C");
        }
    } else if tray_icon {
        println!("  Tray:    not available on this platform or in server mode");
    }

    let mut state = AppState::new(localreel_api::state::AppStateParts {
        config,
        db,
        events: events.clone(),
        jobs,
        media,
        accounts,
        transcodes,
        plugins: plugin_host.clone(),
        config_source: source.clone(),
        metadata_provider: metadata_provider.as_ref().map(|p| p.name().to_string()),
        ffmpeg_capability,
        hwaccel,
        media_backends,
        processing: Some(processing_slot.clone()),
    });
    if let Some(endpoint) = &business_endpoint {
        if let Some(inner) = Arc::get_mut(&mut state) {
            inner.history =
                localreel_media::HistoryService::with_remote(inner.db.clone(), endpoint.clone());
        } else {
            remote_business_usable = false;
            warn!("cannot attach the remote history owner to the freshly built AppState");
        }
    }
    if requested_business_plugin.is_some() && !remote_business_usable {
        let mut capabilities = state
            .capabilities
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        capabilities.account = false;
        capabilities.business = false;
        capabilities.user_state = false;
        capabilities.history = false;
        capabilities.share = false;
    }
    // Subscribe to every enabled local source before the first request can
    // change one. Unwatchable sources are logged and reported, never fatal.
    state.watchers.set_scanner_available(scanner_available);
    state.refresh_watchers();
    let watcher_status = state.watchers.status();
    if watcher_status.enabled {
        info!(
            active = watcher_status.active,
            skipped = watcher_status.skipped.len(),
            "watching local sources for changes"
        );
        if !watcher_status.skipped.is_empty() {
            warn!(
                skipped = ?watcher_status.skipped,
                "some sources cannot be watched and will only rescan on demand"
            );
        }
    } else {
        info!("filesystem watching is disabled (LOCALREEL_WATCH=0)");
    }

    if http_enabled {
        info!("LocalReel listening on {url}");
    } else {
        info!("HTTP service disabled; host management and local direct access remain available");
    }
    events.publish(Event::ServerStarted {
        version: localreel_kernel::VERSION.to_string(),
    });

    if open_ui && http_enabled {
        let url = url.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if let Err(error) = launch::open_browser(&url) {
                warn!("could not open a browser: {error}");
            }
        });
    }

    let shutdown_signal = shutdown.clone();
    let shutdown_notify = state.shutdown.clone();
    let tray_shutdown = async move {
        if tray_active {
            let _ = quit_rx.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    let (host_stop_tx, mut host_stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = wait_for_ctrl_c() => {}
            _ = wait_for_terminate() => {
                info!("shutdown requested by SIGTERM");
            }
            _ = tray_shutdown => {}
            _ = shutdown_notify.notified() => {
                info!("shutdown requested from the admin page");
            }
        }
        let _ = host_stop_tx.send(true);
    });

    // HTTP is an independent runtime service. The host stays alive while it is
    // stopped; a DB-free `localreel-host-manage http` command writes the
    // control file, which this loop polls without depending on HTTP or SQLite.
    let control_path = state.config.data_dir.join("http-service.control");
    let result_path = state.config.data_dir.join("http-service.result");
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let control_task_path = control_path.clone();
    let control_task = tokio::spawn(async move {
        // A command left by an earlier host process is not for this run.
        let mut seen = tokio::fs::read_to_string(&control_task_path)
            .await
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        loop {
            if let Ok(text) = tokio::fs::read_to_string(&control_task_path).await {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    let id = value
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if !id.is_empty() && id != seen {
                        seen = id;
                        let _ = control_tx.send(value);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });

    let write_http_result = |id: &str,
                             ok: bool,
                             action: &str,
                             state: &str,
                             port: Option<u16>,
                             error: Option<String>| {
        let value = serde_json::json!({
            "id": id,
            "ok": ok,
            "action": action,
            "state": state,
            "port": port,
            "error": error,
        });
        if let Ok(bytes) = serde_json::to_vec(&value) {
            let temp = result_path.with_extension("tmp");
            let _ = std::fs::write(&temp, bytes);
            let _ = std::fs::rename(&temp, &result_path);
        }
    };

    let mut listener = listener;
    'http: loop {
        if let Some(active_listener) = listener.take() {
            let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
            let app = localreel_api::router(state.clone());
            let server = std::future::IntoFuture::into_future(
                axum::serve(
                    active_listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.changed().await;
                }),
            );
            tokio::pin!(server);
            loop {
                tokio::select! {
                    result = &mut server => {
                        if let Err(error) = result {
                            error!(%error, "HTTP service ended unexpectedly");
                        }
                        listener = None;
                        break;
                    }
                    Some(command) = control_rx.recv() => {
                        let id = command.get("id").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                        let action = command.get("action").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                        let requested_port = command.get("port").and_then(serde_json::Value::as_u64).map(|p| p as u16);
                        if requested_port.is_some_and(|port| port != state.config.port) {
                            write_http_result(&id, false, &action, "running", None, Some("runtime port changes are not supported; update config and restart the host".into()));
                            continue;
                        }
                        match action.as_str() {
                            "stop" => {
                                let _ = stop_tx.send(true);
                                tokio::select! {
                                    _ = &mut server => {}
                                    _ = tokio::time::sleep(Duration::from_secs(5)) => {
                                        warn!("HTTP drain deadline reached; stopping listener");
                                    }
                                }
                                write_http_result(&id, true, &action, "stopped", None, None);
                                listener = None;
                                break;
                            }
                            "start" => {
                                write_http_result(&id, false, &action, "running", None, Some("HTTP service is already running".into()));
                            }
                            "rebind" | "restart" => {
                                let port = state.config.port;
                                let _ = stop_tx.send(true);
                                tokio::select! {
                                    _ = &mut server => {}
                                    _ = tokio::time::sleep(Duration::from_secs(5)) => {
                                        warn!("HTTP drain deadline reached before rebind");
                                    }
                                }
                                match tokio::net::TcpListener::bind(format!("{}:{port}", state.config.host)).await {
                                    Ok(bound) => {
                                        let actual = bound.local_addr().ok().map(|address| address.port());
                                        listener = Some(bound);
                                        write_http_result(&id, true, &action, "running", actual, None);
                                    }
                                    Err(error) => {
                                        listener = None;
                                        write_http_result(&id, false, &action, "stopped", None, Some(format!("cannot bind HTTP port {port}: {error}")));
                                    }
                                }
                                break;
                            }
                            other => {
                                write_http_result(&id, false, other, "running", None, Some("unknown HTTP action".into()));
                            }
                        }
                    }
                    _ = host_stop_rx.changed() => {
                        let _ = stop_tx.send(true);
                        tokio::select! {
                            _ = &mut server => {}
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                                warn!("HTTP drain deadline reached; proceeding with shutdown");
                            }
                        }
                        break 'http;
                    }
                }
            }
        } else {
            tokio::select! {
                Some(command) = control_rx.recv() => {
                    let id = command.get("id").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                    let action = command.get("action").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                    let requested_port = command.get("port").and_then(serde_json::Value::as_u64).map(|p| p as u16);
                    if requested_port.is_some_and(|port| port != state.config.port) {
                        write_http_result(&id, false, &action, "stopped", None, Some("runtime port changes are not supported; update config and restart the host".into()));
                        continue;
                    }
                    match action.as_str() {
                        "start" | "rebind" | "restart" => {
                            let port = state.config.port;
                            match tokio::net::TcpListener::bind(format!("{}:{port}", state.config.host)).await {
                                Ok(bound) => {
                                    let actual = bound.local_addr().ok().map(|address| address.port());
                                    listener = Some(bound);
                                    write_http_result(&id, true, &action, "running", actual, None);
                                }
                                Err(error) => {
                                    write_http_result(&id, false, &action, "stopped", None, Some(format!("cannot bind HTTP port {port}: {error}")));
                                }
                            }
                        }
                        "stop" => {
                            write_http_result(&id, true, &action, "stopped", None, None);
                        }
                        other => {
                            write_http_result(&id, false, other, "stopped", None, Some("unknown HTTP action".into()));
                        }
                    }
                }
                _ = host_stop_rx.changed() => {
                    break 'http;
                }
            }
        }
    }
    control_task.abort();
    shutdown_signal.store(true, Ordering::SeqCst);
    state.draining.send_replace(true);

    // Stop the sidecars after the HTTP server stops accepting work, so their
    // in-flight reads are drained rather than cut off mid-stream.
    plugin_host.shutdown();

    if let Some(mut tray) = tray_handle {
        tray.close();
    }

    // Give workers a short window to finish/release the current job.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for worker in workers {
        let _ = tokio::time::timeout_at(deadline, worker).await;
    }
    Ok(())
}
