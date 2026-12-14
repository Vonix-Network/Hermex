//! HTTPS transport witnesses: a real rustls handshake against a local
//! fixture server, with certificates generated in-test by `rcgen`.
//!
//! No external network is touched: every server listens on `127.0.0.1`, and
//! every endpoint is reached through an explicit (ephemeral) port. The
//! negative cases use the same fixture CA so the only failing property is the
//! one under test — an untrusted root, or a host name the certificate does not
//! cover.

use hermes_agent_rs::tls::{TlsClient, TlsError};
use hermes_agent_rs::tools::{
    production_registry_with_web_config, DispatchRequest, DispatchStatus, ToolRuntime,
    WebProviderConfig,
};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct TestCa {
    certificate: rcgen::Certificate,
    key: KeyPair,
    pem: String,
}

fn test_ca() -> TestCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    params
        .distinguished_name
        .push(DnType::CommonName, "hermes tls test ca");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let key = KeyPair::generate().expect("CA key");
    let certificate = params.self_signed(&key).expect("CA certificate");
    let pem = certificate.pem();
    TestCa {
        certificate,
        key,
        pem,
    }
}

fn issue_certificate(
    ca: &TestCa,
    subject_alt_names: Vec<String>,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let mut params = CertificateParams::new(subject_alt_names).expect("leaf params");
    params
        .distinguished_name
        .push(DnType::CommonName, "hermes tls fixture");
    let key = KeyPair::generate().expect("leaf key");
    let certificate = params
        .signed_by(&key, &ca.certificate, &ca.key)
        .expect("leaf certificate");
    (
        certificate.der().clone(),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    )
}

fn server_config(
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Arc<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .expect("server certificate"),
    )
}

fn read_request(stream: &mut impl Read) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    request
}

fn response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Serve exactly one HTTPS request and return the bound port.
fn spawn_https(config: Arc<ServerConfig>, body: &'static str) -> u16 {
    spawn_https_raw(config, response(body))
}

fn spawn_https_raw(config: Arc<ServerConfig>, reply: String) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind TLS fixture");
    let port = listener.local_addr().expect("TLS fixture address").port();
    thread::spawn(move || {
        let Ok((tcp, _)) = listener.accept() else {
            return;
        };
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let Ok(connection) = ServerConnection::new(config) else {
            return;
        };
        let mut stream = StreamOwned::new(connection, tcp);
        let _ = read_request(&mut stream);
        let _ = stream.write_all(reply.as_bytes());
        let _ = stream.flush();
        stream.conn.send_close_notify();
        let _ = stream.flush();
    });
    port
}

fn spawn_http(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind HTTP fixture");
    let port = listener.local_addr().expect("HTTP fixture address").port();
    thread::spawn(move || {
        let Ok((mut tcp, _)) = listener.accept() else {
            return;
        };
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = read_request(&mut tcp);
        let _ = tcp.write_all(response(body).as_bytes());
    });
    port
}

fn https_fixture_with_sans(ca: &TestCa, subject_alt_names: Vec<String>, body: &'static str) -> u16 {
    let (certificate, key) = issue_certificate(ca, subject_alt_names);
    spawn_https(server_config(certificate, key), body)
}

fn web_extract(config: WebProviderConfig, url: &str) -> Value {
    let runtime =
        ToolRuntime::from_registry(production_registry_with_web_config(config)).expect("runtime");
    let arguments = json!({ "urls": [url] }).to_string();
    let outcome = runtime
        .dispatch(DispatchRequest::new("web_extract", &arguments).timeout(Duration::from_secs(20)));
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    let value: Value = serde_json::from_str(&outcome.content).expect("dispatch JSON");
    value["results"][0].clone()
}

#[test]
fn https_get_with_a_pinned_root_succeeds() {
    let ca = test_ca();
    let port = https_fixture_with_sans(&ca, vec!["127.0.0.1".to_owned()], "secure hello");
    let client = TlsClient::from_pem_roots(ca.pem.as_bytes()).expect("pinned roots");
    let mut stream = client
        .connect("127.0.0.1", port, CONNECT_TIMEOUT)
        .expect("verified TLS session");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("request write");
    let mut reply = Vec::new();
    stream
        .take(64 * 1024)
        .read_to_end(&mut reply)
        .expect("response read");
    let text = String::from_utf8_lossy(&reply);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
    assert!(text.ends_with("secure hello"), "{text}");
}

#[test]
fn https_extract_uses_the_configured_root_store() {
    let ca = test_ca();
    let port = https_fixture_with_sans(
        &ca,
        vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        "wired through the web lane",
    );
    let config = WebProviderConfig::for_fixtures("", "").with_tls_roots_pem(ca.pem.as_str());
    let result = web_extract(config, &format!("https://127.0.0.1:{port}/page"));
    assert_eq!(result["content"], "wired through the web lane");
    assert_eq!(result["title"], "");
    assert!(result.get("error").is_none(), "{result}");
}

#[test]
fn untrusted_certificate_is_a_typed_certificate_error() {
    let ca = test_ca();
    let port = https_fixture_with_sans(&ca, vec!["127.0.0.1".to_owned()], "never reached");
    let client = TlsClient::from_system_roots().expect("system roots");
    let error = client
        .connect("127.0.0.1", port, CONNECT_TIMEOUT)
        .expect_err("the fixture CA is not in the system root store");
    assert!(matches!(error, TlsError::Certificate(_)), "{error:?}");
}

#[test]
fn hostname_mismatch_is_a_typed_error() {
    let ca = test_ca();
    let port = https_fixture_with_sans(&ca, vec!["example.test".to_owned()], "never reached");
    let client = TlsClient::from_pem_roots(ca.pem.as_bytes()).expect("pinned roots");
    let error = client
        .connect("127.0.0.1", port, CONNECT_TIMEOUT)
        .expect_err("the certificate does not cover 127.0.0.1");
    assert!(matches!(error, TlsError::HostnameMismatch(_)), "{error:?}");
}

#[test]
fn https_redirect_to_plain_http_is_refused() {
    let ca = test_ca();
    let plain_port = spawn_http("downgraded");
    let (certificate, key) = issue_certificate(&ca, vec!["127.0.0.1".to_owned()]);
    let port = spawn_https_raw(
        server_config(certificate, key),
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{plain_port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    let config = WebProviderConfig::for_fixtures("", "").with_tls_roots_pem(ca.pem.as_str());
    let result = web_extract(config, &format!("https://127.0.0.1:{port}/"));
    let error = result["error"].as_str().expect("error entry");
    assert!(error.contains("https redirect"), "{error}");
}

#[test]
fn plain_http_extract_still_works() {
    let port = spawn_http("plain hello");
    let config = WebProviderConfig::for_fixtures("", "");
    let result = web_extract(config, &format!("http://127.0.0.1:{port}/page"));
    assert_eq!(result["content"], "plain hello");
    assert!(result.get("error").is_none(), "{result}");
}

#[test]
fn a_server_that_drops_the_handshake_returns_a_typed_error() {
    let ca = test_ca();
    let client = TlsClient::from_pem_roots(ca.pem.as_bytes()).expect("pinned roots");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent fixture");
    let port = listener
        .local_addr()
        .expect("silent fixture address")
        .port();
    thread::spawn(move || {
        if let Ok((tcp, _)) = listener.accept() {
            thread::sleep(Duration::from_millis(1_500));
            drop(tcp);
        }
    });
    let started = Instant::now();
    let error = client
        .connect("127.0.0.1", port, Duration::from_millis(300))
        .expect_err("a silent peer cannot complete the handshake");
    assert!(matches!(error, TlsError::Handshake(_)), "{error:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "handshake ignored the timeout: {:?}",
        started.elapsed()
    );
}
