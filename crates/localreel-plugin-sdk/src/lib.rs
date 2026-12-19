//! Plugin-author SDK for the LocalReel sidecar protocol.
//!
//! This is the small, host-independent surface a sidecar plugin needs: a
//! [`Handler`] trait plus entry points that expose it over loopback HTTP
//! ([`run`]) or over stdin/stdout ([`run_stdio`]). The only dependencies are
//! `serde_json` and `base64`; the SDK does not depend on the LocalReel host,
//! storage engine, database, or network runtime.
//!
//! For compatibility, the host crate re-exports this crate through the old
//! `localreel_plugin::server` path, so existing plugins keep compiling
//! unchanged.

//! Host-facing HTTP side of the sidecar protocol.
//!
//! A plugin implements [`Handler`] and calls [`run`]: the module binds loopback,
//! prints the one `ready` line, checks the per-run token, and serves `stat`,
//! `list`, `walk` and `read` until the host closes stdin.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

use base64::Engine as _;
use serde_json::{json, Value};

/// Fixed-version media contract consumption for plugin authors.
///
/// 18b: the media contract is domain-maintained (`localreel-media-contract`)
/// and the SDK consumes it at a pinned version. `media_v1` exposes the v1
/// DTOs, the discovery/probe contracts, the error codes and the versioned
/// `format` module (backup/artifact formats). It is pure data: no I/O, no
/// database, no host runtime and no media/plugin crate dependency. A future
/// contract version ships as a new `media_v2` module; `media_v1` keeps
/// consuming v1 and does not guess at unknown versions.
pub mod media_v1 {
    pub use localreel_media_contract::format;
    pub use localreel_media_contract::v1::*;

    /// Contract version pinned by this SDK module.
    pub const CONTRACT_VERSION: u32 = 1;
}

/// One directory entry returned by a provider.
#[derive(Debug, Clone)]
pub struct Entry {
    pub uri: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<i64>,
}

/// Metadata for one object.
#[derive(Debug, Clone)]
pub struct Stat {
    pub size: u64,
    pub modified: Option<i64>,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandlerError {
    NotFound,
    Failed(String),
}

impl HandlerError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

/// A storage provider implemented by a plugin.
pub trait Handler: Send + Sync {
    fn stat(&self, uri: &str) -> Result<Stat, HandlerError>;
    fn list(&self, uri: &str, recursive: bool) -> Result<Vec<Entry>, HandlerError>;
    fn read(&self, uri: &str, start: u64, len: u64) -> Result<Vec<u8>, HandlerError>;
    /// One host-scheduled callback. The default refuses, so existing storage
    /// plugins keep their old behaviour.
    fn schedule(&self, _payload: &str) -> Result<(), HandlerError> {
        Err(HandlerError::NotFound)
    }
}

/// Serve the plugin protocol on loopback until the process is terminated.
pub fn run(handler: Box<dyn Handler>) -> std::io::Result<()> {
    let token = std::env::var("LOCALREEL_PLUGIN_TOKEN").unwrap_or_default();

    // Exit when the host closes stdin (normal shutdown or a crash that drops the
    // pipe), so no orphan process keeps the plugin port alive.
    std::thread::spawn(|| {
        let mut stdin = std::io::stdin();
        let mut buffer = [0u8; 64];
        while matches!(stdin.read(&mut buffer), Ok(read) if read > 0) {}
        std::process::exit(0);
    });

    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    println!("{}", json!({ "ready": true, "port": port }));
    std::io::stdout().flush()?;

    for stream in listener.incoming().flatten() {
        let _ = handle(stream, handler.as_ref(), &token);
    }
    Ok(())
}

/// Serve the same handlers over stdin/stdout instead of a TCP port.
///
/// One JSON request per line, one JSON response per line. No socket is opened
/// by the plugin; the host owns both pipes.
pub fn run_stdio(handler: Box<dyn Handler>) -> std::io::Result<()> {
    let token = std::env::var("LOCALREEL_PLUGIN_TOKEN").unwrap_or_default();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    let mut line = String::new();
    loop {
        line.clear();
        let read = stdin.lock().read_line(&mut line)?;
        if read == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                let _ = writeln!(
                    writer,
                    "{}",
                    json!({"id": null, "ok": false, "error": format!("invalid request: {error}")})
                );
                let _ = writer.flush();
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let response = if request.get("token").and_then(Value::as_str) != Some(token.as_str()) {
            Err("forbidden".to_string())
        } else {
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            dispatch_stdio(handler.as_ref(), method, &params)
        };
        let line = match response {
            Ok(result) => json!({"id": id, "ok": true, "result": result}),
            Err(error) => json!({"id": id, "ok": false, "error": error}),
        };
        writeln!(writer, "{line}")?;
        writer.flush()?;
    }
    Ok(())
}

fn dispatch_stdio(handler: &dyn Handler, method: &str, params: &Value) -> Result<Value, String> {
    match method {
        "health" => Ok(json!({"ok": true})),
        "stat" => {
            let uri = string_param(params, "uri")?;
            handler
                .stat(&uri)
                .map(|stat| json!({"size": stat.size, "modified": stat.modified, "is_dir": stat.is_dir}))
                .map_err(handler_error)
        }
        "list" | "walk" => {
            let uri = string_param(params, "uri")?;
            let recursive = params
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(method == "walk");
            handler
                .list(&uri, recursive)
                .map(|entries| {
                    json!({"entries": entries.into_iter().map(|entry| json!({
                        "uri": entry.uri,
                        "name": entry.name,
                        "is_dir": entry.is_dir,
                        "size": entry.size,
                        "modified": entry.modified,
                    })).collect::<Vec<_>>()})
                })
                .map_err(handler_error)
        }
        "read" => {
            let uri = string_param(params, "uri")?;
            let start = u64_param(params, "start").unwrap_or(0);
            let len = u64_param(params, "len").unwrap_or(0);
            handler
                .read(&uri, start, len)
                .map(|bytes| json!({"body_b64": base64::engine::general_purpose::STANDARD.encode(bytes)}))
                .map_err(handler_error)
        }
        "schedule" => {
            let payload = params
                .get("payload")
                .and_then(Value::as_str)
                .unwrap_or_default();
            handler
                .schedule(payload)
                .map(|()| json!({"ok": true}))
                .map_err(handler_error)
        }
        other => Err(format!("unknown method {other:?}")),
    }
}

fn string_param(params: &Value, name: &str) -> Result<String, String> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing parameter {name:?}"))
}

fn u64_param(params: &Value, name: &str) -> Option<u64> {
    params.get(name).and_then(Value::as_u64)
}

fn handler_error(error: HandlerError) -> String {
    match error {
        HandlerError::NotFound => "not found".to_string(),
        HandlerError::Failed(message) => message,
    }
}

fn handle(mut stream: TcpStream, handler: &dyn Handler, token: &str) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut authorized = token.is_empty();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("x-localreel-token") && value.trim() == token {
                authorized = true;
            }
        }
    }
    if !authorized {
        return respond(&mut stream, 403, "text/plain", b"forbidden");
    }

    let target = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    match path {
        "/v1/health" => respond(&mut stream, 200, "application/json", b"{\"ok\":true}"),
        "/v1/stat" => stat(&mut stream, handler, query),
        "/v1/list" => entries(&mut stream, handler, query, false),
        "/v1/walk" => entries(&mut stream, handler, query, true),
        "/v1/read" => read(&mut stream, handler, query),
        "/v1/schedule" => schedule(&mut stream, handler, query),
        _ => respond(&mut stream, 404, "text/plain", b"unknown route"),
    }
}

fn stat(stream: &mut TcpStream, handler: &dyn Handler, query: &str) -> std::io::Result<()> {
    let Some(uri) = param(query, "uri") else {
        return respond(stream, 400, "text/plain", b"missing uri");
    };
    match handler.stat(&uri) {
        Ok(stat) => {
            let body = json!({
                "size": stat.size,
                "modified": stat.modified,
                "is_dir": stat.is_dir,
            });
            respond(stream, 200, "application/json", body.to_string().as_bytes())
        }
        Err(error) => error_response(stream, error),
    }
}

fn entries(
    stream: &mut TcpStream,
    handler: &dyn Handler,
    query: &str,
    recursive: bool,
) -> std::io::Result<()> {
    let Some(uri) = param(query, "uri") else {
        return respond(stream, 400, "text/plain", b"missing uri");
    };
    match handler.list(&uri, recursive) {
        Ok(entries) => {
            let items: Vec<_> = entries
                .into_iter()
                .map(|entry| {
                    json!({
                        "uri": entry.uri,
                        "name": entry.name,
                        "is_dir": entry.is_dir,
                        "size": entry.size,
                        "modified": entry.modified,
                    })
                })
                .collect();
            let body = json!({ "entries": items });
            respond(stream, 200, "application/json", body.to_string().as_bytes())
        }
        Err(error) => error_response(stream, error),
    }
}

fn read(stream: &mut TcpStream, handler: &dyn Handler, query: &str) -> std::io::Result<()> {
    let Some(uri) = param(query, "uri") else {
        return respond(stream, 400, "text/plain", b"missing uri");
    };
    let start = param(query, "start")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let len = param(query, "len")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    match handler.read(&uri, start, len) {
        Ok(bytes) => respond(stream, 200, "application/octet-stream", &bytes),
        Err(error) => error_response(stream, error),
    }
}

fn schedule(stream: &mut TcpStream, handler: &dyn Handler, query: &str) -> std::io::Result<()> {
    let payload = param(query, "payload").unwrap_or_default();
    match handler.schedule(&payload) {
        Ok(()) => respond(stream, 200, "application/json", b"{\"ok\":true}"),
        Err(error) => error_response(stream, error),
    }
}

fn error_response(stream: &mut TcpStream, error: HandlerError) -> std::io::Result<()> {
    match error {
        HandlerError::NotFound => respond(stream, 404, "text/plain", b"not found"),
        HandlerError::Failed(message) => respond(stream, 500, "text/plain", message.as_bytes()),
    }
}

/// Read one query parameter, percent-decoding the value.
pub fn param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key) == name {
            return Some(percent_decode(value));
        }
    }
    None
}

pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TestHandler;

    impl Handler for TestHandler {
        fn stat(&self, uri: &str) -> Result<Stat, HandlerError> {
            match uri {
                "/ok" => Ok(Stat {
                    size: 3,
                    modified: Some(7),
                    is_dir: false,
                }),
                "/missing" => Err(HandlerError::NotFound),
                "/fail" => Err(HandlerError::failed("stat failed")),
                _ => Err(HandlerError::failed("unexpected uri")),
            }
        }

        fn list(&self, uri: &str, recursive: bool) -> Result<Vec<Entry>, HandlerError> {
            match uri {
                "/ok" => {
                    let mut entries = vec![Entry {
                        uri: "/ok/a".to_string(),
                        name: "a".to_string(),
                        is_dir: false,
                        size: 1,
                        modified: Some(42),
                    }];
                    if recursive {
                        entries.push(Entry {
                            uri: "/ok/dir/b".to_string(),
                            name: "b".to_string(),
                            is_dir: true,
                            size: 0,
                            modified: None,
                        });
                    }
                    Ok(entries)
                }
                "/missing" => Err(HandlerError::NotFound),
                "/fail" => Err(HandlerError::failed("list failed")),
                _ => Err(HandlerError::failed("unexpected uri")),
            }
        }

        fn read(&self, uri: &str, start: u64, len: u64) -> Result<Vec<u8>, HandlerError> {
            match uri {
                "/ok" => Ok(b"hello".to_vec()),
                "/range" => Ok(format!("{start}:{len}").into_bytes()),
                "/missing" => Err(HandlerError::NotFound),
                "/fail" => Err(HandlerError::failed("read failed")),
                _ => Err(HandlerError::failed("unexpected uri")),
            }
        }

        fn schedule(&self, payload: &str) -> Result<(), HandlerError> {
            if payload == "go" {
                Ok(())
            } else {
                Err(HandlerError::NotFound)
            }
        }
    }

    struct DefaultSchedule;

    impl Handler for DefaultSchedule {
        fn stat(&self, _uri: &str) -> Result<Stat, HandlerError> {
            Err(HandlerError::NotFound)
        }

        fn list(&self, _uri: &str, _recursive: bool) -> Result<Vec<Entry>, HandlerError> {
            Err(HandlerError::NotFound)
        }

        fn read(&self, _uri: &str, _start: u64, _len: u64) -> Result<Vec<u8>, HandlerError> {
            Err(HandlerError::NotFound)
        }
    }

    #[test]
    fn percent_decode_matches_sidecar_query_rules() {
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("a%2Bb"), "a+b");
        assert_eq!(percent_decode("%2Fok%2Ffile"), "/ok/file");
        assert_eq!(percent_decode("%e4%b8%ad"), "中");
        // Invalid escapes and truncated escapes are kept verbatim.
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%2"), "%2");
        assert_eq!(percent_decode("trailing%"), "trailing%");
        // Non-UTF-8 escape sequences are replaced lossily, like before.
        assert_eq!(percent_decode("%FF"), "\u{FFFD}");
        assert_eq!(percent_decode(""), "");
    }

    #[test]
    fn param_reads_percent_decoded_query_parameters() {
        assert_eq!(param("uri=%2Fok&len=5", "uri").as_deref(), Some("/ok"));
        assert_eq!(param("uri=%2Fok&len=5", "len").as_deref(), Some("5"));
        assert_eq!(param("a=1&ur%69=2", "uri").as_deref(), Some("2"));
        assert_eq!(param("uri=/ok+dir", "uri").as_deref(), Some("/ok dir"));
        assert_eq!(param("flag", "flag").as_deref(), Some(""));
        assert_eq!(param("uri=%2Fok", "missing"), None);
        assert_eq!(param("first=1&first=2", "first").as_deref(), Some("1"));
        assert_eq!(param("", "uri"), None);
    }

    #[test]
    fn error_and_parameter_helpers_keep_old_texts() {
        assert_eq!(handler_error(HandlerError::NotFound), "not found");
        assert_eq!(
            handler_error(HandlerError::failed("disk full")),
            "disk full"
        );
        assert_eq!(HandlerError::failed("x"), HandlerError::Failed("x".into()));

        let params = json!({"uri": "/ok", "start": 5, "len": 2});
        assert_eq!(string_param(&params, "uri").as_deref(), Ok("/ok"));
        assert_eq!(
            string_param(&params, "missing"),
            Err("missing parameter \"missing\"".to_string())
        );
        assert_eq!(
            string_param(&json!({"uri": 7}), "uri"),
            Err("missing parameter \"uri\"".to_string())
        );
        assert_eq!(u64_param(&params, "start"), Some(5));
        assert_eq!(u64_param(&params, "len"), Some(2));
        assert_eq!(u64_param(&params, "missing"), None);
        assert_eq!(u64_param(&json!({"start": -1}), "start"), None);
        assert_eq!(u64_param(&json!({"start": "5"}), "start"), None);
    }

    #[test]
    fn default_schedule_refuses_like_old_storage_plugins() {
        let handler = DefaultSchedule;
        assert_eq!(handler.schedule("anything"), Err(HandlerError::NotFound));
    }

    #[test]
    fn stdio_dispatch_keeps_wire_shapes_and_error_texts() {
        let handler = TestHandler;

        assert_eq!(
            dispatch_stdio(&handler, "health", &json!({})),
            Ok(json!({"ok": true}))
        );

        assert_eq!(
            dispatch_stdio(&handler, "stat", &json!({"uri": "/ok"})),
            Ok(json!({"size": 3, "modified": 7, "is_dir": false}))
        );
        assert_eq!(
            dispatch_stdio(&handler, "stat", &json!({"uri": "/missing"})),
            Err("not found".to_string())
        );
        assert_eq!(
            dispatch_stdio(&handler, "stat", &json!({"uri": "/fail"})),
            Err("stat failed".to_string())
        );
        assert_eq!(
            dispatch_stdio(&handler, "stat", &json!({})),
            Err("missing parameter \"uri\"".to_string())
        );

        assert_eq!(
            dispatch_stdio(&handler, "list", &json!({"uri": "/ok"})),
            Ok(json!({"entries": [{
                "uri": "/ok/a",
                "name": "a",
                "is_dir": false,
                "size": 1,
                "modified": 42,
            }]}))
        );
        assert_eq!(
            dispatch_stdio(&handler, "walk", &json!({"uri": "/ok"})),
            Ok(json!({"entries": [
                {
                    "uri": "/ok/a",
                    "name": "a",
                    "is_dir": false,
                    "size": 1,
                    "modified": 42,
                },
                {
                    "uri": "/ok/dir/b",
                    "name": "b",
                    "is_dir": true,
                    "size": 0,
                    "modified": null,
                },
            ]}))
        );
        // An explicit recursive flag overrides the method default.
        assert_eq!(
            dispatch_stdio(&handler, "walk", &json!({"uri": "/ok", "recursive": false})),
            dispatch_stdio(&handler, "list", &json!({"uri": "/ok"}))
        );
        assert_eq!(
            dispatch_stdio(&handler, "list", &json!({"uri": "/missing"})),
            Err("not found".to_string())
        );
        assert_eq!(
            dispatch_stdio(&handler, "list", &json!({"uri": "/fail"})),
            Err("list failed".to_string())
        );

        assert_eq!(
            dispatch_stdio(&handler, "read", &json!({"uri": "/ok"})),
            Ok(json!({"body_b64": "aGVsbG8="}))
        );
        // Missing start/len default to 0; present values are parsed as u64.
        assert_eq!(
            dispatch_stdio(&handler, "read", &json!({"uri": "/range"})),
            Ok(json!({"body_b64": "MDow"}))
        );
        assert_eq!(
            dispatch_stdio(
                &handler,
                "read",
                &json!({"uri": "/range", "start": 5, "len": 2})
            ),
            Ok(json!({"body_b64": "NToy"}))
        );
        assert_eq!(
            dispatch_stdio(&handler, "read", &json!({"uri": "/missing"})),
            Err("not found".to_string())
        );
        assert_eq!(
            dispatch_stdio(&handler, "read", &json!({"uri": "/fail"})),
            Err("read failed".to_string())
        );

        assert_eq!(
            dispatch_stdio(&handler, "schedule", &json!({"payload": "go"})),
            Ok(json!({"ok": true}))
        );
        assert_eq!(
            dispatch_stdio(&handler, "schedule", &json!({})),
            Err("not found".to_string())
        );

        assert_eq!(
            dispatch_stdio(&handler, "unknown", &json!({})),
            Err("unknown method \"unknown\"".to_string())
        );
    }

    #[test]
    fn media_v1_pins_contract_version_one() {
        assert_eq!(media_v1::CONTRACT_VERSION, 1);
        assert_eq!(media_v1::MEDIA_CONTRACT_VERSION, 1);
        assert_eq!(
            media_v1::MEDIA_CONTRACT_SCHEMA,
            "localreel.media.contract/v1"
        );
        assert!(media_v1::supports_version(1));
        assert!(!media_v1::supports_version(2));
        assert_eq!(
            media_v1::MEDIA_SCANNER_UNAVAILABLE,
            "media_scanner_unavailable"
        );
        assert_eq!(
            media_v1::MEDIA_LIBRARY_UNAVAILABLE,
            "media_library_unavailable"
        );
        // The versioned backup/artifact format is reachable through the SDK.
        assert_eq!(media_v1::format::BACKUP_FORMAT_VERSION, 3);
    }

    #[test]
    fn media_v1_discovery_and_media_dtos_round_trip() {
        let batch = media_v1::DiscoveryBatch {
            source_id: 2,
            source_uri: "file:///D:/videos".into(),
            candidates: vec![media_v1::DiscoveryCandidate {
                uri: "file:///D:/videos/Show/ep01.mp4".into(),
                canonical_path: r"D:\videos\Show\ep01.mp4".into(),
                filename: "ep01.mp4".into(),
                file_size: 10,
                modified_at: 20,
            }],
            traversal: media_v1::TraversalCompleteness::Complete,
            scanner: Some("media.scanner.local@1.0.0".into()),
        };
        let encoded = serde_json::to_string(&batch).unwrap();
        let decoded: media_v1::DiscoveryBatch = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, batch);
        assert!(encoded.contains("\"traversal\":\"complete\""));

        let report = media_v1::DiscoveryApplyReport {
            discovered: 1,
            added: 1,
            deferred_invalidation: false,
            ..media_v1::DiscoveryApplyReport::default()
        };
        let decoded: media_v1::DiscoveryReport =
            serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
        assert_eq!(decoded, report);

        let applied = media_v1::ProbeApplyReport {
            applied: true,
            tracks_written: 2,
            deferred_invalidation: false,
        };
        let decoded: media_v1::AppliedProbe =
            serde_json::from_str(&serde_json::to_string(&applied).unwrap()).unwrap();
        assert_eq!(decoded, applied);

        let media = media_v1::Media {
            id: 1,
            uid: "uid-1".into(),
            source_id: 2,
            uri: "file:///D:/videos/a.mp4".into(),
            canonical_path: r"D:\videos\a.mp4".into(),
            filename: "a.mp4".into(),
            title: Some("a".into()),
            duration: None,
            width: None,
            height: None,
            file_size: 1,
            modified_at: 2,
            video_codec: None,
            audio_codec: None,
            bitrate: None,
            thumbnail_path: None,
            missing_at: None,
            created_at: 3,
            updated_at: 4,
            series_key: None,
            series_title: None,
            episode: None,
            series_id: None,
        };
        let value = serde_json::to_value(&media).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 23);
        assert_eq!(value["series_id"], Value::Null);
    }
}
