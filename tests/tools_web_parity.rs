//! Parity witnesses for the web lane (search memo, extract cache, truncation,
//! blocked-page recovery), A2A over HTTPS with typed failures, and the
//! hosted-connector fail-closed surface.
//!
//! Every network fixture is a loopback listener; no external host is touched.
//! The TLS fixture generates its own CA with `rcgen`, and A2A trusts it only
//! through the explicit `A2A_CA_BUNDLE` seam.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{
    production_registry_with_web_config, DispatchOutcome, DispatchRequest, DispatchStatus,
    ToolRuntime, WebProviderConfig,
};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rume-web-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn temp_home(label: &str) -> ProfileHome {
    let root = temp_dir(label);
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn write_config(home: &ProfileHome, body: &str) {
    fs::write(home.config_path(), body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.config_path(), fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn dispatch(runtime: &ToolRuntime, tool: &str, arguments: Value) -> DispatchOutcome {
    runtime.dispatch(DispatchRequest::new(tool, &arguments.to_string()))
}

fn ok_json(outcome: &DispatchOutcome) -> Value {
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    serde_json::from_str(&outcome.content).expect("success payload is JSON")
}

fn error_json(outcome: &DispatchOutcome) -> Value {
    serde_json::from_str(&outcome.content).expect("error payload is JSON")
}

fn string_payload(outcome: &DispatchOutcome) -> String {
    let value: Value = serde_json::from_str(&outcome.content).expect("string payload is JSON");
    value.as_str().expect("payload is a string").to_owned()
}

// ── HTTP fixture ────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
    location: Option<String>,
}

impl Reply {
    fn ok(content_type: &'static str, body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type,
            body: body.into(),
            location: None,
        }
    }

    fn status(status: u16, content_type: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type,
            body: body.into(),
            location: None,
        }
    }

    fn redirect(status: u16, location: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: String::new(),
            location: Some(location.into()),
        }
    }
}

struct HttpFixture {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl HttpFixture {
    fn finish(self) -> Vec<String> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap();
        self.requests.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut impl Read) -> String {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return String::new(),
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
        }
    }
    let head_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = raw[head_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => body.extend_from_slice(&buffer[..read]),
        }
    }
    format!("{head}{}", String::from_utf8_lossy(&body))
}

fn serve_http(respond: impl Fn(&str) -> Reply + Send + Sync + 'static) -> HttpFixture {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_nonblocking(false)
                        .expect("accepted stream blocking");
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let request = read_request(&mut stream);
                    if request.is_empty() {
                        continue;
                    }
                    captured.lock().unwrap().push(request.clone());
                    let reply = respond(&request);
                    let mut head = format!(
                        "HTTP/1.1 {} Fixture\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.content_type,
                        reply.body.len()
                    );
                    if let Some(location) = &reply.location {
                        head.push_str(&format!("Location: {location}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(reply.body.as_bytes());
                    let _ = stream.flush();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    HttpFixture {
        base: format!("http://{address}"),
        requests,
        stop,
        handle,
    }
}

fn request_count(fixture: &HttpFixture) -> usize {
    fixture.requests.lock().unwrap().len()
}

// ── Search memo ─────────────────────────────────────────────────────────────

fn search_reply() -> Reply {
    let results: Vec<Value> = (0..12)
        .map(|index| {
            json!({
                "title": format!("Result {index}"),
                "url": format!("https://example.test/{index}"),
                "content": format!("snippet {index}"),
                "score": (12 - index) as f64,
            })
        })
        .collect();
    Reply::ok("application/json", json!({"results": results}).to_string())
}

#[test]
fn web_search_refuses_without_a_provider_before_any_cache_lookup() {
    let runtime = ToolRuntime::from_registry(production_registry_with_web_config(
        WebProviderConfig::for_fixtures("", ""),
    ))
    .unwrap();
    let refused = dispatch(
        &runtime,
        "web_search",
        json!({"query": "Cache Bucket Test", "limit": 3}),
    );
    assert_eq!(
        refused.status,
        DispatchStatus::Failed,
        "{}",
        refused.content
    );
    assert!(
        error_json(&refused)["error"]
            .as_str()
            .unwrap()
            .contains("No web search provider configured"),
        "{}",
        refused.content
    );

    let reader = dispatch(
        &runtime,
        "jina_extract",
        json!({"url": "https://example.test"}),
    );
    assert_eq!(reader.status, DispatchStatus::Failed);
    assert!(
        error_json(&reader)["error"]
            .as_str()
            .unwrap()
            .contains("Jina reader endpoint is not configured"),
        "{}",
        reader.content
    );
}

#[test]
fn search_memo_buckets_queries_and_slices_to_the_caller_limit() {
    let fixture = serve_http(|_request| search_reply());
    let runtime = ToolRuntime::from_registry(production_registry_with_web_config(
        WebProviderConfig::for_fixtures(fixture.base.clone(), ""),
    ))
    .unwrap();

    let first = ok_json(&dispatch(
        &runtime,
        "web_search",
        json!({"query": "Cache Bucket Test", "limit": 3}),
    ));
    assert_eq!(first["data"]["web"].as_array().unwrap().len(), 3);
    assert_eq!(first["data"]["web"][2]["position"], 3);

    // Case/whitespace variants and a different limit in the same 10-bucket
    // share one provider call; the response is sliced to the caller's count.
    let second = ok_json(&dispatch(
        &runtime,
        "web_search",
        json!({"query": "  cache   bucket TEST ", "limit": 5}),
    ));
    assert_eq!(second["data"]["web"].as_array().unwrap().len(), 5);
    assert_eq!(request_count(&fixture), 1);

    // 11 rounds up to the 20 bucket: one more provider call, eleven results.
    let third = ok_json(&dispatch(
        &runtime,
        "web_search",
        json!({"query": "cache bucket test", "limit": 11}),
    ));
    assert_eq!(third["data"]["web"].as_array().unwrap().len(), 11);
    assert_eq!(request_count(&fixture), 2);

    let requests = fixture.finish();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("GET /search?"), "{:?}", requests[0]);
    assert!(requests[0].contains("format=json"), "{:?}", requests[0]);
    assert!(requests[0].contains("pageno=1"), "{:?}", requests[0]);
}

#[test]
fn search_memo_single_flights_identical_calls() {
    let fixture = serve_http(|_request| {
        thread::sleep(Duration::from_millis(150));
        Reply::ok(
            "application/json",
            json!({"results": [
                {"title": "only", "url": "https://example.test/only", "content": "one", "score": 1}
            ]})
            .to_string(),
        )
    });
    let runtime = Arc::new(
        ToolRuntime::from_registry(production_registry_with_web_config(
            WebProviderConfig::for_fixtures(fixture.base.clone(), ""),
        ))
        .unwrap(),
    );
    let results = thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..4 {
            let runtime = Arc::clone(&runtime);
            handles.push(scope.spawn(move || {
                dispatch(
                    &runtime,
                    "web_search",
                    json!({"query": "single flight alpha 7f3c", "limit": 2}),
                )
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    for outcome in results {
        let value = ok_json(&outcome);
        assert_eq!(value["data"]["web"].as_array().unwrap().len(), 1);
    }
    assert_eq!(request_count(&fixture), 1);
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn search_cache_honors_web_cache_enabled_false() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fixture = serve_http(|_request| search_reply());
    let home = temp_home("cache-disabled");
    write_config(&home, "web:\n  cache_enabled: false\n");
    let search = fixture.base.clone();
    let _env = EnvGuard::set(&[
        ("SEARXNG_URL", Some(search.as_str())),
        ("JINA_READER_URL", None),
        ("JINA_API_KEY", None),
    ]);
    let runtime = ToolRuntime::production_for_home(home);
    for _ in 0..2 {
        let value = ok_json(&dispatch(
            &runtime,
            "web_search",
            json!({"query": "disabled cache query", "limit": 3}),
        ));
        assert_eq!(value["data"]["web"].as_array().unwrap().len(), 3);
    }
    // No memo: both identical calls reached the provider.
    assert_eq!(request_count(&fixture), 2);
    assert_eq!(fixture.finish().len(), 2);
}

// ── Extract cache and truncation ────────────────────────────────────────────

fn long_page() -> String {
    let mut body = String::from("![chart](data:image/png;base64,AAAA)\nHEAD-MARKER\n");
    for index in 0..1200 {
        body.push_str(&format!("line {index:04} abcdefghijklmnopqrstuvwxyz\n"));
    }
    body.push_str("MIDDLE-UNIQUE\n");
    for index in 0..1200 {
        body.push_str(&format!("line {index:04} abcdefghijklmnopqrstuvwxyz\n"));
    }
    body.push_str("TAIL-MARKER\n");
    body
}

#[test]
fn extract_cache_hits_rerun_truncation_and_store_the_full_text() {
    let body = long_page();
    let served = body.clone();
    let fixture =
        serve_http(move |_request| Reply::ok("text/plain; charset=utf-8", served.clone()));
    let cache_dir = temp_dir("extract-cache");
    let runtime = ToolRuntime::from_registry(production_registry_with_web_config(
        WebProviderConfig::for_fixtures("", "").with_cache_dir(cache_dir.clone()),
    ))
    .unwrap();
    let url = format!("{}/long-page", fixture.base);

    let first = ok_json(&dispatch(
        &runtime,
        "web_extract",
        json!({"urls": [url], "char_limit": 2000}),
    ));
    let first_entry = &first["results"][0];
    assert!(
        first_entry.get("error").is_none_or(Value::is_null),
        "{first_entry}"
    );
    let first_content = first_entry["content"].as_str().unwrap();
    assert!(first_content.contains("[IMAGE: chart]"), "{first_content}");
    assert!(first_content.contains("HEAD-MARKER"), "{first_content}");
    assert!(first_content.contains("TAIL-MARKER"), "{first_content}");
    assert!(!first_content.contains("MIDDLE-UNIQUE"), "{first_content}");
    assert!(first_content.contains("[TRUNCATED]"), "{first_content}");
    assert!(
        first_content.contains("Full text saved to:"),
        "{first_content}"
    );
    assert!(first_content.contains("read_file path="), "{first_content}");
    assert!(
        first_content.contains("[... middle omitted"),
        "{first_content}"
    );
    assert_eq!(first_entry["url"], url);

    let cache_files: Vec<PathBuf> = fs::read_dir(&cache_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(".cache.md"))
        .collect();
    assert_eq!(cache_files.len(), 1, "{cache_files:?}");
    let stored = fs::read_to_string(&cache_files[0]).unwrap();
    assert!(
        stored.contains("MIDDLE-UNIQUE"),
        "stored copy lost the middle"
    );
    assert!(stored.contains("TAIL-MARKER"));
    assert!(cache_dir.join("extract-index.json").exists());

    // A second call with a larger budget must hit the cache (no provider
    // request) and re-run truncation over the full stored text.
    let second = ok_json(&dispatch(
        &runtime,
        "web_extract",
        json!({"urls": [url], "char_limit": 5000}),
    ));
    let second_content = second["results"][0]["content"].as_str().unwrap();
    assert!(second_content.len() > first_content.len());
    assert!(second_content.contains("[TRUNCATED]"));
    assert!(!second_content.contains("MIDDLE-UNIQUE"));
    assert_eq!(request_count(&fixture), 1);
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn extract_keeps_an_origin_error_body_and_refuses_binary_payloads() {
    let fixture = serve_http(|request| {
        if request.starts_with("GET /missing") {
            Reply::status(
                404,
                "text/html; charset=utf-8",
                "<html><head><title>Not found</title></head><body><p>origin error body</p></body></html>",
            )
        } else {
            Reply::ok("text/plain", "SQLite format 3\u{0}\u{0}rest of a database")
        }
    });
    let runtime = ToolRuntime::from_registry(production_registry_with_web_config(
        WebProviderConfig::for_fixtures("", ""),
    ))
    .unwrap();
    let missing = format!("{}/missing", fixture.base);
    let sqlite = format!("{}/sqlite", fixture.base);
    let value = ok_json(&dispatch(
        &runtime,
        "web_extract",
        json!({"urls": [missing, sqlite]}),
    ));
    let results = value["results"].as_array().unwrap();
    assert_eq!(results[0]["error"], "HTTP 404");
    assert!(
        results[0]["content"]
            .as_str()
            .unwrap()
            .contains("origin error body"),
        "{}",
        results[0]
    );
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap()
            .contains("SQLite database"),
        "{}",
        results[1]
    );
    assert_eq!(results[1]["content"], "");
    assert_eq!(fixture.finish().len(), 2);
}

// ── Blocked-page recovery ───────────────────────────────────────────────────

#[test]
fn blocked_page_recovers_through_the_configured_reader() {
    let target = serve_http(|_request| {
        Reply::status(
            403,
            "text/html; charset=utf-8",
            "<html><head><title>Just a moment...</title></head><body>challenge</body></html>",
        )
    });
    let recovered_body = format!("READER-RECOVERED\n{}", "real page text ".repeat(80));
    let reader = serve_http(move |_request| Reply::ok("text/plain", recovered_body.clone()));
    let runtime = ToolRuntime::from_registry(production_registry_with_web_config(
        WebProviderConfig::for_fixtures("", reader.base.clone()),
    ))
    .unwrap();
    let url = format!("{}/private-page", target.base);
    let value = ok_json(&dispatch(&runtime, "web_extract", json!({"urls": [url]})));
    let entry = &value["results"][0];
    assert!(entry.get("error").is_none_or(Value::is_null), "{entry}");
    assert!(
        entry["content"]
            .as_str()
            .unwrap()
            .contains("READER-RECOVERED"),
        "{entry}"
    );
    assert_eq!(entry["recovered"]["route"], "jina_reader");
    assert_eq!(entry["recovered"]["provenance"], "live");
    assert_eq!(request_count(&target), 1);
    let reader_requests = reader.finish();
    assert_eq!(reader_requests.len(), 1);
    assert!(
        reader_requests[0].contains("/http://127.0.0.1:"),
        "{:?}",
        reader_requests[0]
    );
    assert_eq!(target.finish().len(), 1);
}

#[test]
fn blocked_page_recovery_accepts_a_validated_wayback_snapshot() {
    let target = serve_http(|_request| Reply::status(403, "text/html", "blocked"));
    let wayback = serve_http(|request| {
        if request.starts_with("GET /wayback/available") {
            let snapshot = format!(
                "http://{}/snap/20240102030405/https://example.test/article",
                request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("host")
                            .then(|| value.trim().to_owned())
                    })
                    .expect("host header")
            );
            Reply::ok(
                "application/json",
                json!({"archived_snapshots": {"closest": {"available": true, "url": snapshot, "timestamp": "20240102030405"}}})
                    .to_string(),
            )
        } else {
            Reply::ok(
                "text/plain",
                format!("ARCHIVE-BODY {}", "archived text ".repeat(300)),
            )
        }
    });
    let runtime = ToolRuntime::from_registry(production_registry_with_web_config(
        WebProviderConfig::for_fixtures("", "").with_wayback_base(wayback.base.clone()),
    ))
    .unwrap();
    let url = format!("{}/blocked", target.base);
    let value = ok_json(&dispatch(&runtime, "web_extract", json!({"urls": [url]})));
    let entry = &value["results"][0];
    assert!(entry.get("error").is_none_or(Value::is_null), "{entry}");
    assert!(
        entry["content"].as_str().unwrap().contains("ARCHIVE-BODY"),
        "{entry}"
    );
    assert_eq!(entry["recovered"]["route"], "wayback");
    assert_eq!(entry["recovered"]["provenance"], "snapshot");
    assert_eq!(entry["recovered"]["snapshot_timestamp"], "20240102030405");
    assert_eq!(wayback.finish().len(), 2);
    assert_eq!(target.finish().len(), 1);
}

// ── A2A over HTTPS and typed failures ───────────────────────────────────────

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::new();
        for (name, value) in pairs {
            saved.push((*name, std::env::var_os(name)));
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

struct TestCa {
    certificate: rcgen::Certificate,
    key: KeyPair,
    pem: String,
}

fn test_ca() -> TestCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "hermes web parity ca");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let key = KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    let pem = certificate.pem();
    TestCa {
        certificate,
        key,
        pem,
    }
}

fn server_config(ca: &TestCa, subject_alt_names: Vec<String>) -> Arc<ServerConfig> {
    let mut params = CertificateParams::new(subject_alt_names).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "hermes web parity leaf");
    let key = KeyPair::generate().unwrap();
    let certificate = params.signed_by(&key, &ca.certificate, &ca.key).unwrap();
    let certificate: CertificateDer<'static> = certificate.der().clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap(),
    )
}

struct HttpsFixture {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl HttpsFixture {
    fn finish(self) -> Vec<String> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap();
        self.requests.lock().unwrap().clone()
    }
}

fn serve_https(
    config: Arc<ServerConfig>,
    respond: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> HttpsFixture {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((tcp, _)) => {
                    tcp.set_nonblocking(false)
                        .expect("accepted stream blocking");
                    let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
                    let Ok(connection) = ServerConnection::new(Arc::clone(&config)) else {
                        continue;
                    };
                    let mut stream = StreamOwned::new(connection, tcp);
                    let request = read_request(&mut stream);
                    if request.is_empty() {
                        continue;
                    }
                    captured.lock().unwrap().push(request.clone());
                    let reply = respond(&request);
                    let mut head = format!(
                        "HTTP/1.1 {} Fixture\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.content_type,
                        reply.body.len()
                    );
                    if let Some(location) = &reply.location {
                        head.push_str(&format!("Location: {location}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(reply.body.as_bytes());
                    let _ = stream.flush();
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    HttpsFixture {
        base: format!("https://{address}"),
        requests,
        stop,
        handle,
    }
}

fn agent_card(port: u16) -> String {
    json!({
        "name": "Echo",
        "description": "TLS peer",
        "url": format!("https://127.0.0.1:{port}/rpc"),
        "supportedInterfaces": [
            {"protocolBinding": "JSONRPC", "protocolVersion": "1.0", "url": format!("https://127.0.0.1:{port}/rpc")}
        ],
        "capabilities": {"streaming": false, "pushNotifications": false},
        "skills": [{"id": "echo", "name": "research", "description": "echoes"}]
    })
    .to_string()
}

fn rpc_reply() -> String {
    json!({
        "jsonrpc": "2.0",
        "id": "task-fixture",
        "result": {
            "task": {
                "id": "task-fixture",
                "contextId": "ctx-https",
                "status": {
                    "state": "TASK_STATE_COMPLETED",
                    "message": {"role": "ROLE_AGENT", "parts": [{"text": "interim"}]}
                },
                "artifacts": [{"artifactId": "a1", "parts": [{"text": "secure answer"}]}]
            }
        }
    })
    .to_string()
}

#[test]
fn a2a_https_round_trip_and_typed_failures() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // ── HTTPS success through a pinned CA ──
    let ca = test_ca();
    let certificate = server_config(&ca, vec!["127.0.0.1".to_owned()]);
    let agent = serve_https(certificate, |request| {
        if request.starts_with("GET ") {
            let port = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("host")
                        .then(|| value.trim().rsplit(':').next()?.parse::<u16>().ok())
                        .flatten()
                })
                .expect("host header");
            Reply::ok("application/json", agent_card(port))
        } else {
            Reply::ok("application/json", rpc_reply())
        }
    });
    let ca_path = temp_dir("a2a-ca").join("ca.pem");
    fs::write(&ca_path, &ca.pem).unwrap();
    let home = temp_home("a2a-https");
    write_config(
        &home,
        &format!(
            "a2a_agents:\n  echo:\n    url: {}\n    capabilities: [research]\n    timeout: 5\n",
            agent.base
        ),
    );
    {
        let _env = EnvGuard::set(&[
            ("A2A_CA_BUNDLE", Some(ca_path.to_str().unwrap())),
            ("A2A_TRUSTED_SIGNERS", None),
            ("A2A_REQUIRE_CARD_SIGNATURE", None),
        ]);
        let runtime = ToolRuntime::production_for_home(home.clone());
        let call = dispatch(
            &runtime,
            "a2a_call",
            json!({"agent": "echo", "message": "hello over tls"}),
        );
        assert_eq!(call.status, DispatchStatus::Ok, "{}", call.content);
        let text = string_payload(&call);
        assert!(
            text.starts_with("[echo · context ctx-https · completed]"),
            "{text}"
        );
        assert!(text.contains("secure answer"), "{text}");

        // The same peer without the pinned bundle is an untrusted certificate.
        let _unpinned = EnvGuard::set(&[("A2A_CA_BUNDLE", None)]);
        let untrusted = dispatch(&runtime, "a2a_discover", json!({"url": agent.base}));
        let text = string_payload(&untrusted);
        assert!(text.starts_with("Error: could not reach"), "{text}");
        assert!(text.contains("certificate"), "{text}");
    }
    let requests = agent.finish();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        requests[0].starts_with("GET /.well-known/agent-card.json"),
        "{:?}",
        requests[0]
    );
    assert!(
        requests[1].starts_with("POST /rpc HTTP/1.1"),
        "{:?}",
        requests[1]
    );

    // ── Redirects are typed, not followed ──
    let redirector = serve_http(|_request| Reply::redirect(307, "https://example.test/elsewhere"));
    // `a2a_discover` is profile-backed; bind one by rebuilding through the
    // profile constructor (web config is irrelevant to this call).
    let home = temp_home("a2a-redirect");
    let runtime = ToolRuntime::production_for_home(home);
    let discovered = dispatch(&runtime, "a2a_discover", json!({"url": redirector.base}));
    let text = string_payload(&discovered);
    assert!(
        text.contains("redirected with HTTP 307"),
        "unexpected runtime state: {text}"
    );
    assert!(text.contains("redirects are not followed"), "{text}");
    assert_eq!(redirector.finish().len(), 1);

    // ── Malformed JSON and an invalid scheme are distinct messages ──
    let malformed = serve_http(|_request| Reply::ok("application/json", "not-json"));
    let home = temp_home("a2a-malformed");
    let runtime = ToolRuntime::production_for_home(home);
    let text = string_payload(&dispatch(
        &runtime,
        "a2a_discover",
        json!({"url": malformed.base}),
    ));
    assert!(text.contains("response was not valid JSON"), "{text}");
    assert_eq!(malformed.finish().len(), 1);

    let invalid = string_payload(&dispatch(
        &runtime,
        "a2a_discover",
        json!({"url": "ftp://example.test/agent"}),
    ));
    assert!(
        invalid.contains("unsupported URL scheme 'ftp'"),
        "{invalid}"
    );
}

// ── Hosted connectors fail closed ───────────────────────────────────────────

#[test]
fn hosted_connectors_fail_closed_without_a_portal() {
    let home = temp_home("connectors");
    let runtime = ToolRuntime::production_for_home(home);
    let hosted = dispatch(
        &runtime,
        "manage_connections",
        json!({"action": "status", "kind": "hosted"}),
    );
    assert_eq!(hosted.status, DispatchStatus::Failed, "{}", hosted.content);
    assert!(
        error_json(&hosted)["error"]
            .as_str()
            .unwrap()
            .contains("Hosted connectors are not available in this session"),
        "{}",
        hosted.content
    );

    let display = dispatch(
        &runtime,
        "manage_connections",
        json!({"action": "display", "connectors": ["gmail"]}),
    );
    assert_eq!(
        display.status,
        DispatchStatus::Failed,
        "{}",
        display.content
    );
    assert!(
        error_json(&display)["error"]
            .as_str()
            .unwrap()
            .contains("Connectors are not available in this session."),
        "{}",
        display.content
    );

    let mcp = ok_json(&dispatch(
        &runtime,
        "manage_connections",
        json!({"action": "status", "kind": "mcp"}),
    ));
    assert_eq!(mcp["mcp_servers"], json!([]));
    assert_eq!(mcp["hosted_available"], Value::Null);
    assert!(mcp["hint"].as_str().unwrap().contains("action 'install'"));
}

#[test]
fn website_blocklist_config_and_shared_rules_block_before_dialing() {
    let home = temp_home("website-blocklist");
    fs::write(
        home.root.join("shared-blocklist.txt"),
        "\u{feff}*.shared.test\n",
    )
    .unwrap();
    write_config(
        &home,
        "security:\n  website_blocklist:\n    enabled: true\n    domains:\n      - blocked.test\n      - '*.wide.test'\n      - '# comment'\n    shared_files:\n      - shared-blocklist.txt\n      - missing-file.txt\n",
    );
    let runtime = ToolRuntime::production_for_home(home);

    let outcome = dispatch(
        &runtime,
        "web_extract",
        json!({"urls": [
            "https://blocked.test/a",
            "https://sub.wide.test/b",
            "https://nested.shared.test/c",
            "https://blocked.test/d"
        ]}),
    );
    let extracted = ok_json(&outcome);
    let results = extracted["results"].as_array().expect("results array");
    assert_eq!(results.len(), 4);
    assert_eq!(results[0]["blocked_by_policy"]["host"], "blocked.test");
    assert_eq!(results[0]["blocked_by_policy"]["rule"], "blocked.test");
    assert_eq!(results[0]["blocked_by_policy"]["source"], "config");
    assert!(results[0]["error"]
        .as_str()
        .unwrap()
        .contains("Blocked by website policy"));
    assert_eq!(results[1]["blocked_by_policy"]["rule"], "*.wide.test");
    assert_eq!(results[2]["blocked_by_policy"]["rule"], "*.shared.test");
    assert!(results[2]["blocked_by_policy"]["source"]
        .as_str()
        .unwrap()
        .ends_with("shared-blocklist.txt"));

    let jina = dispatch(
        &runtime,
        "jina_extract",
        json!({"url": "https://sub.wide.test/page"}),
    );
    assert_eq!(jina.status, DispatchStatus::Failed, "{}", jina.content);
    assert!(
        jina.content.contains("Blocked by website policy"),
        "{}",
        jina.content
    );
}
