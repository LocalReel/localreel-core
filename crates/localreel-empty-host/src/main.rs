//! Empty LocalReel host: demonstrate the minimal runtime without any business
//! plugin, database, listener or tool process.
//!
//! Running without arguments constructs an empty host, confirms it is empty and
//! closes it twice. `--demo` registers the simulated Echo capability, exercises
//! default-deny, grant, call, revoke, remove and repeated shutdown.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use localreel_empty_host::{
    echo_plugin, EchoService, MemoryPolicy, MemoryResources, RecordingEvents, ECHO_CAPABILITY,
};
use localreel_runtime::{CoreHost, HostEnvironment, HostError, InstanceState, SystemClock};

const USAGE: &str = "\
localreel-empty-host - minimal LocalReel host (no database, HTTP listener or tool process)

USAGE:
    localreel-empty-host            Build an empty host, verify it is empty, shut down twice
    localreel-empty-host --demo     Register a simulated capability, deny, grant, revoke, remove, close
    localreel-empty-host --help     Show this help

No files are written, no sockets are opened and no child processes are started.
";

enum Mode {
    Empty,
    Demo,
    Help,
}

fn parse_args(args: &[String]) -> Result<Mode, String> {
    match args {
        [] => Ok(Mode::Empty),
        [arg] if arg == "--demo" => Ok(Mode::Demo),
        [arg] if arg == "--help" || arg == "-h" => Ok(Mode::Help),
        other => Err(format!("unknown argument(s): {}", other.join(" "))),
    }
}

fn empty_environment() -> (HostEnvironment, Arc<RecordingEvents>) {
    let events = Arc::new(RecordingEvents::new());
    let environment = HostEnvironment::new(
        Arc::new(SystemClock),
        Arc::new(MemoryPolicy::new()),
        events.clone(),
        Arc::new(MemoryResources::new()),
    );
    (environment, events)
}

fn run_empty() -> Result<(), String> {
    let (environment, events) = empty_environment();
    let mut host = CoreHost::new(environment);
    if !host.is_empty() {
        return Err("a new host must be empty".into());
    }
    if host.is_closed() {
        return Err("a new host must not be closed".into());
    }
    host.shutdown();
    host.shutdown();
    if !host.is_closed() {
        return Err("host must report closed after shutdown".into());
    }
    if !host.is_empty() || !host.instances().is_empty() || host.instance("echo").is_some() {
        return Err("closed empty host must expose no instances".into());
    }
    let closed = events.closed_count();
    if closed != 1 {
        return Err(format!("expected exactly one Closed event, got {closed}"));
    }
    println!("empty host: instances=0 closed=true closed_events={closed}");
    Ok(())
}

fn run_demo() -> Result<(), String> {
    let (environment, events) = empty_environment();
    let mut host = CoreHost::new(environment);
    let cleanups = Arc::new(AtomicUsize::new(0));
    let handle = host
        .install("echo", echo_plugin(Some(cleanups.clone())))
        .map_err(|error| format!("install failed: {error}"))?;
    if !matches!(
        host.instance("echo").map(|info| info.state),
        Some(InstanceState::Active)
    ) {
        return Err("the eager echo plugin did not become Active".into());
    }
    println!("demo: registered echo (generation {})", handle.generation);

    // Default deny: no grant exists yet.
    match host
        .call::<EchoService, String>(&handle, "alice", ECHO_CAPABILITY, |echo| echo.echo("hello"))
    {
        Err(HostError::PermissionDenied { .. }) => {}
        other => return Err(format!("expected PermissionDenied, got {other:?}")),
    }
    println!("demo: default deny ok");

    host.grant("alice", ECHO_CAPABILITY)
        .map_err(|error| format!("grant failed: {error}"))?;
    let echoed = host
        .call::<EchoService, String>(&handle, "alice", ECHO_CAPABILITY, |echo| echo.echo("hello"))
        .map_err(|error| format!("granted call failed: {error}"))?;
    if echoed != "echo:hello" {
        return Err(format!("unexpected echo result: {echoed:?}"));
    }
    println!("demo: granted call ok: {echoed}");

    host.revoke("alice", ECHO_CAPABILITY)
        .map_err(|error| format!("revoke failed: {error}"))?;
    match host
        .call::<EchoService, String>(&handle, "alice", ECHO_CAPABILITY, |echo| echo.echo("hello"))
    {
        Err(HostError::PermissionDenied { .. }) => {}
        other => {
            return Err(format!(
                "expected PermissionDenied after revoke, got {other:?}"
            ))
        }
    }
    println!("demo: revoked call denied");

    if !host.remove("echo") {
        return Err("remove returned false for an installed plugin".into());
    }
    let cleanup_count = cleanups.load(Ordering::SeqCst);
    if cleanup_count != 1 {
        return Err(format!(
            "expected one cleanup after remove, got {cleanup_count}"
        ));
    }
    if host.instance("echo").is_some() || !host.is_empty() {
        return Err("removed plugin must not remain registered".into());
    }
    println!("demo: removed cleanup={cleanup_count}");

    host.shutdown();
    host.shutdown();
    let closed = events.closed_count();
    if !host.is_closed() || closed != 1 {
        return Err(format!(
            "expected closed host with one Closed event, got closed={} events={closed}",
            host.is_closed()
        ));
    }
    println!("demo: closed closed_events={closed}");
    println!("demo: PASS");
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match parse_args(&args) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("error: {message}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let result = match mode {
        Mode::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Mode::Empty => run_empty(),
        Mode::Demo => run_demo(),
    };
    if let Err(error) = result {
        eprintln!("localreel-empty-host: {error}");
        std::process::exit(1);
    }
}
