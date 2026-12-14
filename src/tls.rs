//! Synchronous TLS client for the crate's blocking HTTP transports.
//!
//! The HTTP lanes (`provider`, `tools::web`, `platforms::discord`) speak
//! HTTP/1.1 over `std::net::TcpStream`. This module supplies the scheme-aware
//! stream those lanes use: `http` keeps the plain socket, `https` wraps it in
//! a rustls client session with SNI and full certificate verification
//! against either the system roots ([`TlsClient::from_system_roots`]) or an
//! explicit PEM bundle ([`TlsClient::from_pem_roots`], for tests and
//! pinning).
//!
//! There is deliberately no insecure-verification switch. A certificate
//! failure is a typed [`TlsError::Certificate`] or
//! [`TlsError::HostnameMismatch`]; callers surface it instead of falling back
//! to plaintext.

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::fmt::{Debug, Display, Formatter};
use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Typed failure classes for DNS, TCP, TLS handshake, and certificate
/// verification. Each variant carries a message safe to print; none contains
/// credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsError {
    /// The host name could not be resolved or is not a usable TLS server name.
    Dns(String),
    /// Every resolved address refused or failed the TCP connection.
    Connect(String),
    /// The TLS handshake failed or timed out outside certificate verification.
    Handshake(String),
    /// The peer's certificate chain did not verify against the root store.
    Certificate(String),
    /// The peer's certificate is valid but does not cover the requested host.
    HostnameMismatch(String),
    /// Socket option setup failed.
    Io(String),
}

impl Display for TlsError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dns(message) => write!(formatter, "dns: {message}"),
            Self::Connect(message) => write!(formatter, "connect: {message}"),
            Self::Handshake(message) => write!(formatter, "handshake: {message}"),
            Self::Certificate(message) => write!(formatter, "certificate: {message}"),
            Self::HostnameMismatch(message) => write!(formatter, "hostname mismatch: {message}"),
            Self::Io(message) => write!(formatter, "io: {message}"),
        }
    }
}

impl std::error::Error for TlsError {}

/// A verified TLS client session factory over the system roots or a pinned
/// PEM bundle. Cloning is cheap (the session configuration is shared).
#[derive(Clone)]
pub struct TlsClient {
    config: Arc<ClientConfig>,
}

impl Debug for TlsClient {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TlsClient")
    }
}

impl TlsClient {
    /// Build a client that trusts the platform root store.
    pub fn from_system_roots() -> Result<Self, TlsError> {
        let loaded = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        let mut added = 0usize;
        for certificate in loaded.certs {
            if roots.add(certificate).is_ok() {
                added += 1;
            }
        }
        if added == 0 {
            return Err(TlsError::Certificate(
                "the system root store contains no usable certificates".into(),
            ));
        }
        Self::from_roots(roots)
    }

    /// Build a client that trusts exactly the certificates in `pem`. Used by
    /// deterministic tests and by callers that pin a private CA.
    pub fn from_pem_roots(pem: &[u8]) -> Result<Self, TlsError> {
        let mut reader = io::BufReader::new(pem);
        let mut roots = RootCertStore::empty();
        let mut added = 0usize;
        for certificate in rustls_pemfile::certs(&mut reader) {
            let certificate = certificate
                .map_err(|error| TlsError::Certificate(format!("cannot read PEM root: {error}")))?;
            roots.add(certificate).map_err(|error| {
                TlsError::Certificate(format!("cannot use PEM root certificate: {error}"))
            })?;
            added += 1;
        }
        if added == 0 {
            return Err(TlsError::Certificate(
                "the PEM bundle contains no certificates".into(),
            ));
        }
        Self::from_roots(roots)
    }

    fn from_roots(roots: RootCertStore) -> Result<Self, TlsError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| TlsError::Handshake(format!("TLS protocol setup: {error}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            config: Arc::new(config),
        })
    }

    /// Resolve `host`, open the first reachable address, and complete the TLS
    /// handshake identified by `host` (sent as SNI for DNS names; IP literals
    /// are verified against IP SANs and send no SNI). Each TCP attempt and the
    /// handshake use `timeout` as their read/write budget.
    pub fn connect(&self, host: &str, port: u16, timeout: Duration) -> Result<TlsStream, TlsError> {
        let addresses = resolve_host(host, port)?;
        self.connect_addresses(host, &addresses, timeout)
    }

    /// Like [`Self::connect`] but dials an already-resolved (and, for the web
    /// lane, SSRF-checked) address list instead of resolving again.
    pub fn connect_addresses(
        &self,
        host: &str,
        addresses: &[SocketAddr],
        timeout: Duration,
    ) -> Result<TlsStream, TlsError> {
        let tcp = connect_tcp(host, addresses, timeout)?;
        self.handshake(tcp, host, timeout)
    }

    fn handshake(
        &self,
        tcp: TcpStream,
        host: &str,
        timeout: Duration,
    ) -> Result<TlsStream, TlsError> {
        tcp.set_read_timeout(Some(timeout))
            .map_err(|error| TlsError::Io(format!("read timeout setup: {error}")))?;
        tcp.set_write_timeout(Some(timeout))
            .map_err(|error| TlsError::Io(format!("write timeout setup: {error}")))?;
        let server_name = parse_server_name(host)?;
        let mut connection = ClientConnection::new(Arc::clone(&self.config), server_name)
            .map_err(|error| TlsError::Handshake(format!("TLS client for {host}: {error}")))?;
        let mut tcp = tcp;
        connection
            .complete_io(&mut tcp)
            .map_err(|error| classify_handshake_error(error, host))?;
        Ok(TlsStream {
            stream: StreamOwned::new(connection, tcp),
        })
    }
}

/// Process-wide client over the system roots, built once on first use.
pub fn system_client() -> Result<TlsClient, TlsError> {
    static SYSTEM: OnceLock<Result<TlsClient, TlsError>> = OnceLock::new();
    SYSTEM.get_or_init(TlsClient::from_system_roots).clone()
}

/// An established HTTP transport: either the plain TCP socket (`http`) or a
/// verified TLS session (`https`). Both halves implement [`Read`] and
/// [`Write`], so one response reader serves both schemes.
pub enum HttpStream {
    Plain(TcpStream),
    Tls(TlsStream),
}

impl HttpStream {
    /// Wrap an established TCP connection. `https` completes the handshake
    /// identified by `host` (SNI for DNS names, no SNI for IP literals) using
    /// `client` (or the cached system-root client when `client` is `None`);
    /// `http` keeps the plain socket. Read/write timeouts are installed before
    /// the handshake so a silent peer fails at `timeout` instead of hanging.
    pub fn establish(
        secure: bool,
        tcp: TcpStream,
        host: &str,
        timeout: Duration,
        client: Option<&TlsClient>,
    ) -> Result<Self, TlsError> {
        if !secure {
            tcp.set_read_timeout(Some(timeout))
                .map_err(|error| TlsError::Io(format!("read timeout setup: {error}")))?;
            tcp.set_write_timeout(Some(timeout))
                .map_err(|error| TlsError::Io(format!("write timeout setup: {error}")))?;
            return Ok(Self::Plain(tcp));
        }
        let owned;
        let client = match client {
            Some(client) => client,
            None => {
                owned = system_client()?;
                &owned
            }
        };
        client.handshake(tcp, host, timeout).map(Self::Tls)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.set_read_timeout(timeout),
            Self::Tls(stream) => stream.set_read_timeout(timeout),
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.set_write_timeout(timeout),
            Self::Tls(stream) => stream.set_write_timeout(timeout),
        }
    }

    /// Close the sending direction. Plain TCP shuts the socket down; TLS sends
    /// a TLS `close_notify` alert instead, so the peer still receives a clean
    /// end of the request.
    pub fn shutdown(&mut self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.shutdown(how),
            Self::Tls(stream) => stream.shutdown(how),
        }
    }
}

impl Read for HttpStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for HttpStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// A completed, certificate-verified client session.
pub struct TlsStream {
    stream: StreamOwned<ClientConnection, TcpStream>,
}

impl Debug for TlsStream {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TlsStream")
    }
}

impl TlsStream {
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.sock.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.sock.set_write_timeout(timeout)
    }

    /// Close the sending direction with a TLS `close_notify` (the TLS
    /// equivalent of a TCP write shutdown). Responses can still be read.
    pub fn shutdown(&mut self, how: Shutdown) -> io::Result<()> {
        match how {
            Shutdown::Write => {
                self.stream.conn.send_close_notify();
                self.stream.flush()
            }
            Shutdown::Both => {
                self.stream.conn.send_close_notify();
                self.stream.flush()?;
                self.stream.sock.shutdown(Shutdown::Both)
            }
            Shutdown::Read => self.stream.sock.shutdown(how),
        }
    }
}

impl Read for TlsStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn resolve_host(host: &str, port: u16) -> Result<Vec<SocketAddr>, TlsError> {
    let target = if !host.starts_with('[') && host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let addresses = target
        .to_socket_addrs()
        .map_err(|error| TlsError::Dns(format!("cannot resolve {host}: {error}")))?
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        return Err(TlsError::Dns(format!("{host} resolved to no addresses")));
    }
    Ok(addresses)
}

fn connect_tcp(
    host: &str,
    addresses: &[SocketAddr],
    timeout: Duration,
) -> Result<TcpStream, TlsError> {
    if addresses.is_empty() {
        return Err(TlsError::Connect(format!(
            "{host} resolved to no addresses"
        )));
    }
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    let detail = last_error
        .map(|error| error.to_string())
        .unwrap_or_else(|| "no address".to_owned());
    Err(TlsError::Connect(format!(
        "cannot connect to {host}: {detail}"
    )))
}

fn parse_server_name(host: &str) -> Result<ServerName<'static>, TlsError> {
    let trimmed = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(trimmed.to_ascii_lowercase())
        .map(|name| name.to_owned())
        .map_err(|_| TlsError::Dns(format!("{host} is not a valid TLS server name")))
}

fn classify_handshake_error(error: io::Error, host: &str) -> TlsError {
    if let Some(tls_error) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        return match tls_error {
            rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName
                | rustls::CertificateError::NotValidForNameContext { .. },
            ) => TlsError::HostnameMismatch(format!(
                "peer certificate is not valid for {host}: {tls_error}"
            )),
            rustls::Error::InvalidCertificate(certificate_error) => TlsError::Certificate(format!(
                "peer certificate failed verification for {host}: {certificate_error}"
            )),
            other => TlsError::Handshake(format!("TLS handshake with {host} failed: {other}")),
        };
    }
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            TlsError::Handshake(format!("TLS handshake with {host} timed out"))
        }
        io::ErrorKind::UnexpectedEof => {
            TlsError::Handshake(format!("TLS handshake with {host} ended before completion"))
        }
        _ => TlsError::Handshake(format!("TLS handshake with {host} failed: {error}")),
    }
}
