//! Offline loopback tests for the WebDAV storage provider.
//!
//! These tests freeze the pre-refactor behaviour of the provider: the request
//! shapes it sends (`PROPFIND` with `Depth`, `GET` with `Range` and basic auth)
//! and the way it maps responses and failures (`stat`/`list`/`read` ranges,
//! 404/401/503, malformed XML, out-of-base URIs and missing configuration).
//! A tiny mock WebDAV server is built with `std::net::TcpListener`; no external
//! network and no extra dev-dependency is used.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use localreel_plugin_sdk::{Handler, HandlerError};
use localreel_plugin_webdav::{
    handler_from_config, parse_multistatus, resolve_href, WebDavClient, WebDavConfig,
};
use serde_json::json;

/// 32 bytes: `WEBDAV-PROBE-0123456789-ABCDEFGH`.
const MEDIA: &[u8] = b"WEBDAV-PROBE-0123456789-ABCDEFGH";
/// Base64 of `reader:secret`.
const AUTH: &str = "Basic cmVhZGVyOnNlY3JldA==";
/// `Wed, 01 Nov 2023 10:00:00 GMT`.
const MODIFIED: i64 = 1_698_832_800;
const MALFORMED: &str =
    r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/dav/malformed/broken"#;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

struct MockServer {
    addr: SocketAddr,
    hits: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock WebDAV");
        let addr = listener.local_addr().expect("mock WebDAV address");
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_hits = Arc::clone(&hits);
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    handle_connection(stream, &thread_hits);
                }
            }
        });
        Self {
            addr,
            hits,
            stop,
            join: Some(join),
        }
    }

    fn base(&self) -> String {
        format!("http://{}/dav", self.addr)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base(), path)
    }

    fn client(&self) -> WebDavClient {
        WebDavClient::new(WebDavConfig {
            base_url: self.base(),
            username: String::new(),
            password: String::new(),
        })
    }

    fn hits(&self) -> Vec<RecordedRequest> {
        self.hits.lock().expect("hits lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, hits: &Arc<Mutex<Vec<RecordedRequest>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body_bytes = vec![0u8; content_length.min(1024 * 1024)];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body_bytes);
    }
    hits.lock().expect("hits lock").push(RecordedRequest {
        method: method.clone(),
        target: target.clone(),
        headers: headers.clone(),
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    });

    let path = target.split('?').next().unwrap_or("/").to_string();
    match method.as_str() {
        "PROPFIND" => serve_propfind(&mut stream, &path, &headers),
        "GET" => serve_get(&mut stream, &path, &headers),
        _ => respond(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain",
            b"method not allowed",
            &[],
        ),
    }
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn multistatus(entries: &[String]) -> String {
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"DAV:\">",
    );
    for entry in entries {
        body.push_str(entry);
    }
    body.push_str("</d:multistatus>");
    body
}

fn file_response(href: &str, size: u64, modified: Option<&str>) -> String {
    let modified = modified
        .map(|value| format!("<d:getlastmodified>{value}</d:getlastmodified>"))
        .unwrap_or_default();
    format!(
        "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype/>\
         <d:getcontentlength>{size}</d:getcontentlength>{modified}</d:prop></d:propstat></d:response>"
    )
}

fn dir_response(href: &str) -> String {
    format!(
        "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype>\
         <d:collection/></d:resourcetype></d:prop></d:propstat></d:response>"
    )
}

fn library_listing(depth: &str) -> String {
    let mut entries = vec![
        dir_response("/dav/library/"),
        dir_response("/dav/library/Show%20A/"),
        file_response(
            "/dav/library/Show%20A/ep01.mp4",
            MEDIA.len() as u64,
            Some("Wed, 01 Nov 2023 10:00:00 GMT"),
        ),
    ];
    if depth == "infinity" {
        entries.push(file_response("/dav/library/Show%20A/ep02.mp4", 7, None));
    }
    entries.push(file_response("/dav/library/plain.txt", 5, None));
    multistatus(&entries)
}

fn serve_propfind(stream: &mut TcpStream, path: &str, headers: &[(String, String)]) {
    if path.starts_with("/dav/auth/") {
        if header(headers, "authorization").as_deref() != Some(AUTH) {
            respond(
                stream,
                401,
                "Unauthorized",
                "text/plain",
                b"unauthorized",
                &[("WWW-Authenticate", "Basic realm=\"webdav\"")],
            );
            return;
        }
        let response = file_response(path, MEDIA.len() as u64, None);
        respond(
            stream,
            207,
            "Multi-Status",
            "application/xml; charset=utf-8",
            multistatus(&[response]).as_bytes(),
            &[],
        );
        return;
    }
    let depth = header(headers, "depth").unwrap_or_else(|| "infinity".to_string());
    let body = match path {
        "/dav/unavailable" => {
            respond(
                stream,
                503,
                "Service Unavailable",
                "text/plain",
                b"unavailable",
                &[],
            );
            return;
        }
        "/dav/notfound" => {
            respond(stream, 404, "Not Found", "text/plain", b"not found", &[]);
            return;
        }
        "/dav/malformed" => {
            respond(
                stream,
                200,
                "OK",
                "application/xml; charset=utf-8",
                MALFORMED.as_bytes(),
                &[],
            );
            return;
        }
        "/dav/library" | "/dav/library/" => {
            if depth == "0" {
                multistatus(&[dir_response("/dav/library/")])
            } else if depth == "infinity" {
                library_listing("infinity")
            } else {
                library_listing("1")
            }
        }
        "/dav/library/Show%20A" | "/dav/library/Show%20A/" => {
            let href = if path.ends_with('/') {
                path.to_string()
            } else {
                format!("{path}/")
            };
            multistatus(&[dir_response(&href)])
        }
        "/dav/library/Show%20A/ep01.mp4" => multistatus(&[file_response(
            path,
            MEDIA.len() as u64,
            Some("Wed, 01 Nov 2023 10:00:00 GMT"),
        )]),
        "/dav/library/plain.txt" => multistatus(&[file_response(path, 5, None)]),
        "/dav/ignore-range/file.mp4" => {
            multistatus(&[file_response(path, MEDIA.len() as u64, None)])
        }
        "/dav/cross" => multistatus(&[
            dir_response("/dav/cross/"),
            file_response("https://other.test/x.mp4", 9, None),
            file_response("inner/a.mp4", 3, None),
        ]),
        _ => {
            respond(stream, 404, "Not Found", "text/plain", b"not found", &[]);
            return;
        }
    };
    respond(
        stream,
        207,
        "Multi-Status",
        "application/xml; charset=utf-8",
        body.as_bytes(),
        &[],
    );
}

fn serve_get(stream: &mut TcpStream, path: &str, headers: &[(String, String)]) {
    if path.starts_with("/dav/auth/") {
        if header(headers, "authorization").as_deref() != Some(AUTH) {
            respond(
                stream,
                401,
                "Unauthorized",
                "text/plain",
                b"unauthorized",
                &[("WWW-Authenticate", "Basic realm=\"webdav\"")],
            );
            return;
        }
        serve_range(stream, headers, MEDIA);
        return;
    }
    match path {
        "/dav/unavailable" => respond(
            stream,
            503,
            "Service Unavailable",
            "text/plain",
            b"unavailable",
            &[],
        ),
        "/dav/notfound" => respond(stream, 404, "Not Found", "text/plain", b"not found", &[]),
        "/dav/ignore-range/file.mp4" => {
            respond(stream, 200, "OK", "application/octet-stream", MEDIA, &[])
        }
        "/dav/library/Show%20A/ep01.mp4" => serve_range(stream, headers, MEDIA),
        _ => respond(stream, 404, "Not Found", "text/plain", b"not found", &[]),
    }
}

fn preview_range(value: &str) -> Option<(usize, usize)> {
    let spec = value.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

fn serve_range(stream: &mut TcpStream, headers: &[(String, String)], media: &[u8]) {
    let Some(range) = header(headers, "range") else {
        respond(stream, 200, "OK", "application/octet-stream", media, &[]);
        return;
    };
    match preview_range(&range) {
        Some((start, end)) if start < media.len() => {
            let end = end.min(media.len() - 1);
            let slice: &[u8] = if start <= end {
                &media[start..=end]
            } else {
                &[]
            };
            let content_range = format!("bytes {start}-{end}/{}", media.len());
            respond(
                stream,
                206,
                "Partial Content",
                "application/octet-stream",
                slice,
                &[("Content-Range", content_range.as_str())],
            );
        }
        _ => {
            let content_range = format!("bytes */{}", media.len());
            respond(
                stream,
                416,
                "Range Not Satisfiable",
                "text/plain",
                b"",
                &[("Content-Range", content_range.as_str())],
            );
        }
    }
}

#[test]
fn stat_issues_depth_zero_propfind_and_reads_metadata() {
    let server = MockServer::start();
    let client = server.client();
    let file = server.url("/library/Show%20A/ep01.mp4");
    let stat = client.stat(&file).expect("stat file");
    assert_eq!(stat.size, MEDIA.len() as u64);
    assert_eq!(stat.modified, Some(MODIFIED));
    assert!(!stat.is_dir);

    let hits = server.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].method, "PROPFIND");
    assert_eq!(hits[0].target, "/dav/library/Show%20A/ep01.mp4");
    assert_eq!(hits[0].header("depth"), Some("0"));
    assert!(hits[0]
        .header("content-type")
        .expect("content type")
        .starts_with("application/xml"));
    assert!(hits[0].body.contains("<d:propfind"));
    assert!(hits[0].header("authorization").is_none());

    let dir = client
        .stat(&server.url("/library/Show%20A/"))
        .expect("stat directory");
    assert!(dir.is_dir);
    assert_eq!(dir.size, 0);
    assert_eq!(dir.modified, None);
}

#[test]
fn list_depth_one_excludes_root_decodes_names_and_reads_metadata() {
    let server = MockServer::start();
    let client = server.client();
    let entries = client
        .list(&server.url("/library"), false)
        .expect("list library");
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["Show A", "ep01.mp4", "plain.txt"]);
    assert_eq!(entries[0].uri, server.url("/library/Show%20A/"));
    assert!(entries[0].is_dir);
    assert_eq!(entries[0].size, 0);
    assert!(!entries[1].is_dir);
    assert_eq!(entries[1].size, MEDIA.len() as u64);
    assert_eq!(entries[1].modified, Some(MODIFIED));
    assert_eq!(entries[2].size, 5);
    assert_eq!(entries[2].modified, None);

    let hits = server.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].method, "PROPFIND");
    assert_eq!(hits[0].target, "/dav/library");
    assert_eq!(hits[0].header("depth"), Some("1"));
}

#[test]
fn list_recursive_sends_depth_infinity_and_keeps_nested_entries() {
    let server = MockServer::start();
    let client = server.client();
    let entries = client
        .list(&server.url("/library"), true)
        .expect("recursive list");
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["Show A", "ep01.mp4", "ep02.mp4", "plain.txt"]);
    let hits = server.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].method, "PROPFIND");
    assert_eq!(hits[0].header("depth"), Some("infinity"));
}

#[test]
fn read_ranges_cover_empty_first_byte_cross_block_and_cross_tail() {
    let server = MockServer::start();
    let client = server.client();
    let url = server.url("/library/Show%20A/ep01.mp4");

    // Empty ranges never reach the server.
    assert_eq!(
        client.read(&url, 0, 0).expect("empty read"),
        Vec::<u8>::new()
    );
    assert_eq!(
        client.read(&url, 5, 0).expect("empty read"),
        Vec::<u8>::new()
    );
    assert!(server.hits().is_empty());

    // First byte.
    assert_eq!(
        client.read(&url, 0, 1).expect("first byte").as_slice(),
        &MEDIA[0..1]
    );
    // Cross-block: 13 bytes starting mid-block (10..23 crosses the 16-byte boundary).
    assert_eq!(
        client.read(&url, 10, 13).expect("cross block").as_slice(),
        &MEDIA[10..23]
    );
    // Cross-tail: asks for 20 bytes at offset 24 of a 32-byte object.
    assert_eq!(
        client.read(&url, 24, 20).expect("cross tail").as_slice(),
        &MEDIA[24..32]
    );
    // Whole object.
    assert_eq!(
        client.read(&url, 0, 40).expect("whole object").as_slice(),
        MEDIA
    );

    let hits = server.hits();
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|hit| hit.method == "GET"));
    let ranges: Vec<&str> = hits.iter().filter_map(|hit| hit.header("range")).collect();
    assert_eq!(
        ranges,
        ["bytes=0-0", "bytes=10-22", "bytes=24-43", "bytes=0-39"]
    );
    assert!(hits
        .iter()
        .all(|hit| hit.target == "/dav/library/Show%20A/ep01.mp4"));
}

#[test]
fn read_past_end_maps_416_to_failed_and_ignored_range_to_empty() {
    let server = MockServer::start();
    let client = server.client();

    // A range-aware server answers 416 when the start offset is out of bounds.
    let ranged = server.url("/library/Show%20A/ep01.mp4");
    assert_eq!(
        client.read(&ranged, 32, 10).unwrap_err(),
        HandlerError::failed(format!("GET {ranged} returned HTTP 416"))
    );
    assert_eq!(
        client.read(&ranged, 40, 10).unwrap_err(),
        HandlerError::failed(format!("GET {ranged} returned HTTP 416"))
    );

    // A server that ignores Range returns 200 with the whole object: the old
    // client skips to the start offset and returns an empty short read.
    let ignored = server.url("/ignore-range/file.mp4");
    assert_eq!(
        client.read(&ignored, 40, 10).expect("past end"),
        Vec::<u8>::new()
    );
    assert_eq!(
        client
            .read(&ignored, 24, 20)
            .expect("cross tail")
            .as_slice(),
        &MEDIA[24..32]
    );
    assert_eq!(
        client.read(&ignored, 0, 1).expect("first byte").as_slice(),
        &MEDIA[0..1]
    );

    let hits = server.hits();
    let ranges: Vec<&str> = hits.iter().filter_map(|hit| hit.header("range")).collect();
    assert_eq!(
        ranges,
        [
            "bytes=32-41",
            "bytes=40-49",
            "bytes=40-49",
            "bytes=24-43",
            "bytes=0-0"
        ]
    );
}

#[test]
fn missing_objects_map_to_not_found_for_stat_list_and_read() {
    let server = MockServer::start();
    let client = server.client();
    let url = server.url("/notfound");
    assert_eq!(client.stat(&url).unwrap_err(), HandlerError::NotFound);
    assert_eq!(
        client.list(&url, false).unwrap_err(),
        HandlerError::NotFound
    );
    assert_eq!(client.read(&url, 0, 4).unwrap_err(), HandlerError::NotFound);

    let hits = server.hits();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].method, "PROPFIND");
    assert_eq!(hits[1].method, "PROPFIND");
    assert_eq!(hits[2].method, "GET");
    assert_eq!(hits[2].header("range"), Some("bytes=0-3"));
}

#[test]
fn server_errors_map_to_failed_with_old_texts() {
    let server = MockServer::start();
    let client = server.client();
    let url = server.url("/unavailable");
    let expected_propfind = HandlerError::failed(format!("PROPFIND {url} returned HTTP 503"));
    let expected_get = HandlerError::failed(format!("GET {url} returned HTTP 503"));
    assert_eq!(client.stat(&url).unwrap_err(), expected_propfind);
    assert_eq!(client.list(&url, false).unwrap_err(), expected_propfind);
    assert_eq!(client.read(&url, 0, 4).unwrap_err(), expected_get);
}

#[test]
fn basic_authorization_is_sent_and_401_maps_to_failed() {
    let server = MockServer::start();
    let url = server.url("/auth/file.bin");

    let anonymous = server.client();
    assert_eq!(
        anonymous.stat(&url).unwrap_err(),
        HandlerError::failed(format!("PROPFIND {url} returned HTTP 401"))
    );
    assert_eq!(
        anonymous.read(&url, 0, 4).unwrap_err(),
        HandlerError::failed(format!("GET {url} returned HTTP 401"))
    );
    let hits = server.hits();
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.header("authorization").is_none()));

    let authorized = WebDavClient::new(WebDavConfig {
        base_url: server.base(),
        username: "reader".into(),
        password: "secret".into(),
    });
    assert_eq!(
        authorized.stat(&url).expect("authenticated stat").size,
        MEDIA.len() as u64
    );
    assert_eq!(
        authorized
            .read(&url, 0, 4)
            .expect("authenticated read")
            .as_slice(),
        &MEDIA[0..4]
    );
    let hits = server.hits();
    let auth_hits: Vec<&RecordedRequest> = hits
        .iter()
        .filter(|hit| hit.header("authorization").is_some())
        .collect();
    assert_eq!(auth_hits.len(), 2);
    assert!(auth_hits
        .iter()
        .all(|hit| hit.header("authorization") == Some(AUTH)));
}

#[test]
fn malformed_multistatus_degrades_to_not_found_and_empty_list_like_the_old_parser() {
    let server = MockServer::start();
    let client = server.client();
    let url = server.url("/malformed");
    // The parser does not validate XML; an incomplete body yields zero entries,
    // so `stat` reports NotFound and `list` returns an empty list (pre-refactor
    // behaviour, frozen here).
    assert_eq!(client.stat(&url).unwrap_err(), HandlerError::NotFound);
    assert!(client.list(&url, false).expect("list").is_empty());
    assert!(parse_multistatus("<d:multistatus><d:response><d:href>/broken").is_empty());
    assert!(parse_multistatus("not xml at all").is_empty());
}

#[test]
fn out_of_base_uris_are_rejected_before_any_http_request() {
    let server = MockServer::start();
    let client = server.client();
    let rejected = [
        format!("http://{}/dav2/file.mp4", server.addr),
        format!("http://{}/other/file.mp4", server.addr),
        format!("https://{}/dav/file.mp4", server.addr),
        "https://evil.test/dav/library/a.mp4".to_string(),
    ];
    for url in &rejected {
        let expected =
            HandlerError::failed(format!("uri is outside the configured WebDAV base: {url}"));
        assert_eq!(client.stat(url).unwrap_err(), expected, "stat {url}");
        assert_eq!(client.list(url, false).unwrap_err(), expected, "list {url}");
        assert_eq!(client.read(url, 0, 4).unwrap_err(), expected, "read {url}");
        assert_eq!(
            client.read(url, 0, 0).unwrap_err(),
            expected,
            "empty read {url}"
        );
    }
    assert!(
        server.hits().is_empty(),
        "out-of-base URIs must not reach the network"
    );
}

#[test]
fn config_validation_keeps_old_error_texts() {
    assert_eq!(
        handler_from_config(&json!({})).err(),
        Some("config.base_url is required".to_string())
    );
    assert_eq!(
        handler_from_config(&json!({"base_url": 7})).err(),
        Some("config.base_url is required".to_string())
    );
    assert_eq!(
        handler_from_config(&json!({"base_url": "ftp://x"})).err(),
        Some("config.base_url must be an http(s) URL".to_string())
    );
    assert_eq!(
        handler_from_config(&json!({"base_url": "//host/dav"})).err(),
        Some("config.base_url must be an http(s) URL".to_string())
    );
    assert!(handler_from_config(&json!({"base_url": "http://x/dav"})).is_ok());
    assert!(handler_from_config(
        &json!({"base_url": "https://x/dav", "username": "reader", "password": "secret"})
    )
    .is_ok());
}

#[test]
fn handler_from_config_serves_the_storage_contract() {
    let server = MockServer::start();
    // A trailing slash on the configured base must be tolerated.
    let handler = handler_from_config(&json!({
        "base_url": format!("{}/", server.base()),
        "username": "reader",
        "password": "secret",
    }))
    .expect("valid config");

    let file = server.url("/library/Show%20A/ep01.mp4");
    let stat = handler.stat(&file).expect("handler stat");
    assert_eq!(stat.size, MEDIA.len() as u64);
    assert_eq!(stat.modified, Some(MODIFIED));

    let entries = handler
        .list(&server.url("/library"), false)
        .expect("handler list");
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["Show A", "ep01.mp4", "plain.txt"]);

    assert_eq!(
        handler
            .read(&file, 10, 13)
            .expect("handler read")
            .as_slice(),
        &MEDIA[10..23]
    );
    assert!(server
        .hits()
        .iter()
        .all(|hit| hit.header("authorization") == Some(AUTH)));
}

#[test]
fn resolve_href_keeps_absolute_cross_origin_hrefs_and_base_relative_join() {
    let base = "https://nas.local/dav/library";
    assert_eq!(
        resolve_href(base, "https://other.test/x.mp4").unwrap(),
        "https://other.test/x.mp4"
    );
    assert_eq!(
        resolve_href(base, "Show%20A/ep01.mp4").unwrap(),
        "https://nas.local/dav/library/Show%20A/ep01.mp4"
    );
    assert_eq!(
        resolve_href(base, "/dav/library/a.mp4").unwrap(),
        "https://nas.local/dav/library/a.mp4"
    );
    assert_eq!(
        resolve_href("not-a-url", "/x").unwrap_err(),
        HandlerError::failed("invalid base url: not-a-url")
    );
}

#[test]
fn list_preserves_external_and_relative_hrefs_from_the_server() {
    let server = MockServer::start();
    let client = server.client();
    let entries = client
        .list(&server.url("/cross"), false)
        .expect("list cross-origin hrefs");
    // The old implementation resolves hrefs but does not filter entries that
    // point outside the configured base; external and relative hrefs are kept.
    let pairs: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| (entry.uri.as_str(), entry.name.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("https://other.test/x.mp4", "x.mp4"),
            (server.url("/cross/inner/a.mp4").as_str(), "a.mp4"),
        ]
    );
}
