//! Plugin package lifecycle through the real API, supervisor and broker.
//!
//! The fixture package is a storage plugin whose every read goes through the
//! host's `fs.read` broker. It is built from the same test binary once per
//! transport, so HTTP and stdio are compared on identical source data.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use localreel_api::state::AppStateParts;
use localreel_api::{router, AppState};
use localreel_kernel::config::{Config, PluginPublisherConfig};
use localreel_kernel::db::Database;
use localreel_kernel::events::EventBus;
use localreel_kernel::jobs::JobQueue;
use localreel_kernel::migrations;
use localreel_kernel::storage::{MediaUri, Storage};
use localreel_media::MediaService;
use localreel_plugin::{
    inspect, package, PluginDescriptor, PluginHost, PluginSpec, PluginState, ProviderSink,
};
use serde_json::{json, Value};

const PUBLISHER: &str = "acme";
const SIGNING_SEED: &str = "2222222222222222222222222222222222222222222222222222222222222222";

#[derive(Default)]
struct Sink {
    provider: Mutex<Option<Arc<dyn Storage>>>,
}

impl Sink {
    fn provider(&self) -> Option<Arc<dyn Storage>> {
        self.provider
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ProviderSink for Sink {
    fn register(&self, _kind: &str, provider: Arc<dyn Storage>) {
        *self
            .provider
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(provider);
    }

    fn unregister(&self, _kind: &str) {
        *self
            .provider
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn roots(&self, _kind: &str) -> Vec<String> {
        Vec::new()
    }
}

struct SignedPackage {
    path: PathBuf,
    public_key: String,
    signature: String,
    sha256: String,
}

fn fixture_package(
    dir: &Path,
    version: &str,
    transport: &str,
    library: &Path,
    runnable: bool,
) -> SignedPackage {
    let source = dir.join(format!("source-{version}-{transport}"));
    std::fs::create_dir_all(source.join("bin")).unwrap();
    let program = format!("bin/plugin-fs-fixture{}", std::env::consts::EXE_SUFFIX);
    if runnable {
        std::fs::copy(
            env!("CARGO_BIN_EXE_plugin-fs-fixture"),
            source.join(&program),
        )
        .unwrap();
    } else {
        std::fs::write(source.join(&program), b"not a runnable plugin").unwrap();
    }
    let args = if transport == "http" {
        vec!["--http"]
    } else {
        Vec::new()
    };
    std::fs::write(
        source.join("manifest.json"),
        serde_json::to_vec(&json!({
            "id": "fs-fixture",
            "name": "FS fixture",
            "version": version,
            "api_version": localreel_plugin::API_VERSION,
            "kind": "storage",
            "entry": { "program": program, "args": args, "transport": transport },
            "permissions": [],
            "capabilities": [{
                "name": "fs.read",
                "scope": {
                    "roots": [library.to_string_lossy()],
                    "read_only": true
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let path = dir.join(format!("fs-fixture-{version}-{transport}.lrplug"));
    package::pack(&source, &path).unwrap();
    let (public_key, signature) = package::sign_package(&path, SIGNING_SEED).unwrap();
    let sha256 = package::digest(&path).unwrap();
    SignedPackage {
        path,
        public_key,
        signature,
        sha256,
    }
}

fn wait_for(
    host: &PluginHost,
    id: &str,
    what: &str,
    timeout: Duration,
    predicate: impl Fn(&PluginDescriptor) -> bool,
) -> PluginDescriptor {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(descriptor) = host.descriptor(id) {
            if predicate(&descriptor) {
                return descriptor;
            }
        }
        if Instant::now() > deadline {
            panic!(
                "timed out waiting for {what}; last state: {:?}",
                host.descriptor(id)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn api(method: &str, url: &str, body: Option<&Value>) -> (u16, Value) {
    let response = match method {
        "GET" => ureq::get(url).call(),
        "POST" => {
            let request = ureq::post(url).set("content-type", "application/json");
            match body {
                Some(body) => request.send_string(&body.to_string()),
                None => request.send_string(""),
            }
        }
        "DELETE" => ureq::delete(url).call(),
        other => panic!("unsupported method {other}"),
    };
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("API request failed: {error}"),
    };
    let status = response.status();
    let text = response.into_string().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value)
}

fn expect_ok(method: &str, url: &str, body: Option<&Value>) -> Value {
    let (status, value) = api(method, url, body);
    assert!(
        (200..300).contains(&status),
        "{method} {url} returned {status}: {value}"
    );
    value
}

fn read_all(provider: &Arc<dyn Storage>, file: &Path) -> Result<Vec<u8>, String> {
    let uri = MediaUri::Local(file.to_path_buf());
    let size = provider.stat(&uri).map_err(|error| error.to_string())?.size;
    let mut reader = provider
        .open_range(&uri, 0, size)
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

async fn run_management_flow(transport: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let data = b"abcdef".to_vec();
    let source_file = library.join("a.txt");
    std::fs::write(&source_file, &data).unwrap();

    let old = fixture_package(dir.path(), "0.1.0", transport, &library, true);
    let next = fixture_package(dir.path(), "0.2.0", transport, &library, true);
    let broken = fixture_package(dir.path(), "0.3.0", transport, &library, false);

    let config_path = dir.path().join("localreel.toml");
    std::fs::write(
        &config_path,
        format!(
            "[[publishers]]\nid = \"{PUBLISHER}\"\npublic_key = \"{}\"\n\n\
             [[plugins]]\npackage = \"{}\"\nenabled = true\nsha256 = \"{}\"\n\
             publisher = \"{PUBLISHER}\"\nsignature = \"{}\"\n",
            old.public_key,
            old.path.to_string_lossy().replace('\\', "/"),
            old.sha256,
            old.signature
        ),
    )
    .unwrap();

    let db = Database::open(dir.path().join("api.db").to_str().unwrap(), 1).unwrap();
    migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
    migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    migrations::apply(&db, "plugin", localreel_plugin::audit::migrations()).unwrap();

    let mut config = Config::default();
    config.set_data_dir(dir.path().to_path_buf());
    config.auth.require_sign_in = false;
    config.publishers = vec![PluginPublisherConfig {
        id: PUBLISHER.into(),
        public_key: old.public_key.clone(),
        not_after: None,
        revoked: false,
    }];

    let host = Arc::new(PluginHost::with_options(
        db.clone(),
        dir.path().join("plugins"),
        Duration::from_secs(5),
    ));
    let events = EventBus::new(16);
    let jobs = JobQueue::new(db.clone(), events.clone());
    let state = AppState::new(AppStateParts {
        config,
        db: db.clone(),
        events,
        jobs,
        media: MediaService::new(db.clone()),
        accounts: localreel_media::AccountService::new(db.clone()),
        transcodes: Arc::new(localreel_media::TranscodeGate::new(
            2,
            Duration::from_secs(900),
        )),
        plugins: host.clone(),
        config_source: Some(config_path.clone()),
        metadata_provider: None,
        ffmpeg_capability: localreel_kernel::media_ops::FfmpegCapability::Missing,
        hwaccel: localreel_kernel::media_ops::HwAccel::None,
        media_backends: localreel_media::backends::MediaBackends::from_ffmpeg_capability(
            localreel_kernel::media_ops::FfmpegCapability::Missing,
        ),
        processing: None,
    });

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let app = router(state);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    host.with_host_url(base.clone());
    let sink = Arc::new(Sink::default());
    let manifest = inspect(&old.path).unwrap();
    let spec = PluginSpec::new(old.path.clone(), manifest, json!({ "root": library }), true)
        .with_sha256(Some(old.sha256.clone()))
        .with_signature(
            Some(PUBLISHER.into()),
            Some(old.signature.clone()),
            vec![old.public_key.clone()],
        );
    let failures = host.start(vec![spec], sink.clone());
    assert!(failures.is_empty(), "{failures:?}");
    wait_for(
        &host,
        "fs-fixture",
        "the old package to start",
        Duration::from_secs(12),
        |descriptor| descriptor.version == "0.1.0" && descriptor.state == PluginState::Running,
    );
    let provider = sink.provider().expect("the old package registered");

    // The old package is installed and readable after an explicit grant.
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/fs-fixture/capabilities"),
        Some(&json!({
            "capability": "fs.read",
            "scope": { "roots": [library.to_string_lossy()], "read_only": true }
        })),
    );
    assert_eq!(read_all(&provider, &source_file).unwrap(), data);

    // Stage, then install the next version through the API. The new version
    // starts, but it does not inherit the old version's grant.
    for package in [&old, &next, &broken] {
        expect_ok(
            "POST",
            &format!("{base}/api/v1/plugins/packages/stage"),
            Some(&json!({
                "path": package.path.to_string_lossy(),
                "publisher": PUBLISHER,
                "signature": package.signature
            })),
        );
    }
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/packages/install"),
        Some(&json!({
            "id": "fs-fixture",
            "version": "0.2.0",
            "config": { "root": library }
        })),
    );
    wait_for(
        &host,
        "fs-fixture",
        "the upgraded package to start",
        Duration::from_secs(12),
        |descriptor| descriptor.version == "0.2.0" && descriptor.state == PluginState::Running,
    );
    assert!(
        !dir.path()
            .join("plugins")
            .join("fs-fixture")
            .join("0.1.0")
            .exists(),
        "the retired 0.1.0 extraction must be removed before 0.2.0 is reported running"
    );
    let provider = sink.provider().expect("the upgraded package registered");
    assert!(
        read_all(&provider, &source_file).is_err(),
        "a new version must not inherit an old grant"
    );
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/fs-fixture/capabilities"),
        Some(&json!({
            "capability": "fs.read",
            "scope": { "roots": [library.to_string_lossy()], "read_only": true }
        })),
    );
    assert_eq!(read_all(&provider, &source_file).unwrap(), data);

    // Revocation is effective immediately and remains so after a rollback.
    expect_ok(
        "DELETE",
        &format!("{base}/api/v1/plugins/fs-fixture/capabilities/fs.read"),
        None,
    );
    assert!(read_all(&provider, &source_file).is_err());
    assert!(!host
        .grants()
        .unwrap()
        .is_active("fs-fixture", "0.1.0", "fs.read")
        .unwrap());
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/packages/install"),
        Some(&json!({ "id": "fs-fixture", "version": "0.1.0" })),
    );
    wait_for(
        &host,
        "fs-fixture",
        "the rolled-back package to start",
        Duration::from_secs(12),
        |descriptor| descriptor.version == "0.1.0" && descriptor.state == PluginState::Running,
    );
    assert!(
        !dir.path()
            .join("plugins")
            .join("fs-fixture")
            .join("0.2.0")
            .exists(),
        "the retired 0.2.0 extraction must be removed before the rollback is reported running"
    );
    let provider = sink.provider().expect("the rolled-back package registered");
    assert!(
        read_all(&provider, &source_file).is_err(),
        "rolling back must not revive the withdrawn grant"
    );
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/fs-fixture/capabilities"),
        Some(&json!({
            "capability": "fs.read",
            "scope": { "roots": [library.to_string_lossy()], "read_only": true }
        })),
    );
    assert_eq!(read_all(&provider, &source_file).unwrap(), data);

    // Restart replaces the generation without losing the explicit grant.
    let generation = host.descriptor("fs-fixture").unwrap().generation;
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/fs-fixture/restart"),
        None,
    );
    wait_for(
        &host,
        "fs-fixture",
        "the restarted package",
        Duration::from_secs(12),
        |descriptor| descriptor.state == PluginState::Running && descriptor.generation > generation,
    );
    let provider = sink.provider().expect("the restarted package registered");
    assert_eq!(read_all(&provider, &source_file).unwrap(), data);

    // Disabling closes the gate and unregisters the provider.
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/fs-fixture/disable"),
        None,
    );
    wait_for(
        &host,
        "fs-fixture",
        "the disabled package",
        Duration::from_secs(12),
        |descriptor| descriptor.state == PluginState::Disabled,
    );
    assert!(sink.provider().is_none());
    assert!(
        read_all(&provider, &source_file).is_err(),
        "a disabled provider must not keep serving"
    );
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/fs-fixture/enable"),
        None,
    );
    wait_for(
        &host,
        "fs-fixture",
        "the re-enabled package",
        Duration::from_secs(12),
        |descriptor| descriptor.state == PluginState::Running,
    );
    let provider = sink.provider().expect("the re-enabled package registered");
    assert_eq!(read_all(&provider, &source_file).unwrap(), data);

    // A broken package is rejected by startup, and the operator can select the
    // last usable staged version again without repacking it.
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/packages/install"),
        Some(&json!({ "id": "fs-fixture", "version": "0.3.0" })),
    );
    wait_for(
        &host,
        "fs-fixture",
        "the broken upgrade to be reported",
        Duration::from_secs(12),
        |descriptor| descriptor.version == "0.3.0" && descriptor.state == PluginState::Failed,
    );
    // The last usable package stays registered while the broken upgrade is
    // reported. (Its host-broker calls are not re-authenticated until an
    // explicit rollback; old HTTP plugins that talk to their own root keep
    // serving. Re-authenticating the retired generation is left for the later
    // runtime/capability work.)
    assert!(sink.provider().is_some());
    // Rolling back to the same version that is still registered must work even
    // while a provider handle is held: each start extracts into its own
    // generation directory, so the running executable is never overwritten.
    expect_ok(
        "POST",
        &format!("{base}/api/v1/plugins/packages/install"),
        Some(&json!({ "id": "fs-fixture", "version": "0.1.0" })),
    );
    wait_for(
        &host,
        "fs-fixture",
        "the restored package",
        Duration::from_secs(12),
        |descriptor| descriptor.version == "0.1.0" && descriptor.state == PluginState::Running,
    );
    let provider = sink.provider().expect("the restored package registered");
    assert_eq!(read_all(&provider, &source_file).unwrap(), data);

    // Uninstalling removes the plugin and its installed packages, never the
    // original media.
    let uninstalled = expect_ok("DELETE", &format!("{base}/api/v1/plugins/fs-fixture"), None);
    assert_eq!(uninstalled["ok"], true);
    assert_eq!(uninstalled["config_removed"], true);
    assert_eq!(uninstalled["package_removed"], true);
    assert!(sink.provider().is_none());
    assert_eq!(std::fs::read(&source_file).unwrap(), data);
    assert!(!dir.path().join("plugins/packages/fs-fixture").exists());
    for version in ["0.1.0", "0.2.0", "0.3.0"] {
        assert!(
            !dir.path()
                .join("plugins")
                .join("fs-fixture")
                .join(version)
                .exists(),
            "the extracted {version} generation must be removed with the plugin"
        );
    }

    server.abort();
    host.shutdown();
    data
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_plugin_package_lifecycle_is_identical_over_http_and_stdio() {
    let over_http = run_management_flow("http").await;
    let over_stdio = run_management_flow("stdio").await;
    assert_eq!(over_http, over_stdio);
    assert_eq!(over_http, b"abcdef");
}
