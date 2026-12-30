//! SSH remote connection transport for Hermex Desktop.
//!
//! A saved SSH connection starts a headless backend on the remote host over OpenSSH:
//! - Hermex remotes run `hermex serve --port 0 --json` and print one JSON readiness line;
//! - upstream Hermes removals (v1.1.1+) run `hermes serve --isolated --port 0` with a
//!   private `--ssh-session-token-file` and announce `HERMES_BACKEND_READY port=N`.
//!
//! The transport then opens `ssh -N -L` port forwards to the remote loopback port(s).
//! Every remote REST request and WebSocket dial goes through those tunnels; local profiles
//! and sessions are never returned for a remote-scoped request.

use crate::util::hidden_command;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn valid_host(host: &str) -> bool {
    let host = host.trim();
    !host.is_empty()
        && !host.starts_with('-')
        && host.len() <= 255
        && host.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '@' | '[' | ']' | '%')
        })
}

fn valid_user(user: &str) -> bool {
    user.trim().is_empty()
        || (!user.chars().any(char::is_whitespace)
            && !user.starts_with('-')
            && user.len() <= 128
            && user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '\\' | '@')))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    Hermex,
    Hermes,
}

impl Protocol {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hermex => "hermex",
            Self::Hermes => "hermes",
        }
    }
}

/// Raw TCP WebSocket relay for upstream Hermes serve. The embedded WebView2 page has
/// origin `http://tauri.localhost`; Hermes' loopback WS gate rejects that non-loopback
/// web origin even with a valid token. This relay strips the browser Origin header
/// (no-Origin loopback clients are trusted by Hermes) and forwards the rest verbatim.
struct WsProxy {
    port: u16,
    shutdown: Arc<AtomicBool>,
}

impl Drop for WsProxy {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn start_ws_proxy(upstream_port: u16) -> Result<WsProxy, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|error| format!("bind WS proxy: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("WS proxy address: {error}"))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("WS proxy nonblocking: {error}"))?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&shutdown);
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((client, _)) => {
                    std::thread::spawn(move || proxy_ws_client(client, upstream_port));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });
    Ok(WsProxy { port, shutdown })
}

fn proxy_ws_client(mut client: TcpStream, upstream_port: u16) {
    // Accepted sockets inherit the listener's non-blocking flag on Windows.
    let _ = client.set_nonblocking(false);
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(15)));
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let read = match client.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        request.extend_from_slice(&buf[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if request.len() > 64 * 1024 {
            return;
        }
    }
    let header_end = match request.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(index) => index + 4,
        None => return,
    };
    let head = String::from_utf8_lossy(&request[..header_end]);
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut rewritten = String::with_capacity(head.len());
    rewritten.push_str(request_line);
    rewritten.push_str("\r\n");
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, _)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("origin") {
                continue;
            }
        }
        rewritten.push_str(line);
        rewritten.push_str("\r\n");
    }
    rewritten.push_str("\r\n");
    let mut upstream = match TcpStream::connect(("127.0.0.1", upstream_port)) {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let _ = upstream.set_nodelay(true);
    if upstream.write_all(rewritten.as_bytes()).is_err() {
        return;
    }
    if header_end < request.len() && upstream.write_all(&request[header_end..]).is_err() {
        return;
    }
    let _ = client.set_read_timeout(None);
    let _ = client.set_write_timeout(None);
    let _ = upstream.set_read_timeout(None);
    let _ = upstream.set_write_timeout(None);
    let Ok(mut client_read) = client.try_clone() else {
        return;
    };
    let Ok(mut upstream_write) = upstream.try_clone() else {
        return;
    };
    let reader = std::thread::spawn(move || {
        let _ = std::io::copy(&mut client_read, &mut upstream_write);
        let _ = upstream_write.shutdown(Shutdown::Both);
    });
    let _ = std::io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(Shutdown::Both);
    let _ = upstream.shutdown(Shutdown::Both);
    let _ = reader.join();
}

struct TunnelCleanup {
    destination: String,
    port: Option<u64>,
    key_path: String,
    nonce: String,
}

impl TunnelCleanup {
    fn run(self) {
        let mut command = hidden_command("ssh");
        command
            .arg("-T")
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("ConnectTimeout=4")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-o")
            .arg("LogLevel=ERROR");
        if let Some(port) = self.port {
            if port > 0 && port <= 65535 {
                command.arg("-p").arg(port.to_string());
            }
        }
        if !self.key_path.is_empty() {
            command.arg("-i").arg(&self.key_path);
        }
        let mut script = String::from("python3 -c 'import glob,os\nnonce=\"");
        script.push_str(&self.nonce);
        script.push_str(
            "\"\nskip={os.getpid(), os.getppid()}\nfor path in glob.glob(\"/proc/[0-9]*/cmdline\"):\n    try:\n        pid=int(path.split(\"/\")[2])\n        if pid in skip: continue\n        raw=open(path,\"rb\").read().replace(b\"\\0\",b\" \")\n        text=raw.decode(\"utf-8\",\"replace\")\n        if nonce in text and \"desktop-ssh\" in text:\n            os.kill(pid, 15)\n    except Exception:\n        pass\n'",
        );
        command
            .arg(self.destination)
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = command.spawn() {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

struct Tunnel {
    serve: Child,
    forward: Child,
    ws_proxy: Option<WsProxy>,
    cleanup: Option<TunnelCleanup>,
    protocol: Protocol,
    local_web: u16,
    local_gateway: u16,
    token: String,
    profile: String,
    backend_version: String,
    remote_host: String,
    key: String,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.forward.kill();
        let _ = self.forward.wait();
        let _ = self.serve.kill();
        let _ = self.serve.wait();
        if let Some(cleanup) = self.cleanup.take() {
            cleanup.run();
        }
    }
}

static TUNNELS: LazyLock<Mutex<HashMap<String, Tunnel>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// Per-connection bootstrap guards. A slow or hung remote must never serialize
// local or unrelated remote calls behind one global lock.
static TUNNELS_INIT: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// Remember recent bootstrap failures briefly so a hung remote is not retried
// (and queued) by every renderer poll. Key includes the connection settings.
static TUNNEL_FAILURES: LazyLock<Mutex<HashMap<String, (String, Instant, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ROSTER_CACHE: LazyLock<Mutex<HashMap<String, (Instant, Value)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const TUNNEL_FAILURE_COOLDOWN: Duration = Duration::from_secs(4);
const TUNNEL_READY_TIMEOUT: Duration = Duration::from_secs(15);
const TUNNEL_HEALTH_TIMEOUT: Duration = Duration::from_secs(6);
const REMOTE_HTTP_DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const ROSTER_CACHE_TTL: Duration = Duration::from_secs(30);

fn connection_init_guard(connection_id: &str) -> Arc<Mutex<()>> {
    let mut guards = TUNNELS_INIT
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    Arc::clone(
        guards
            .entry(connection_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn recent_tunnel_failure(connection_id: &str, key: &str) -> Option<String> {
    let failures = TUNNEL_FAILURES.lock().ok()?;
    let (failed_key, at, message) = failures.get(connection_id)?;
    if failed_key == key && at.elapsed() < TUNNEL_FAILURE_COOLDOWN {
        return Some(message.clone());
    }
    None
}

fn remember_tunnel_failure(connection_id: &str, key: &str, message: &str) {
    if let Ok(mut failures) = TUNNEL_FAILURES.lock() {
        failures.insert(
            connection_id.to_owned(),
            (key.to_owned(), Instant::now(), message.to_owned()),
        );
    }
}

fn clear_tunnel_failure(connection_id: &str) {
    if let Ok(mut failures) = TUNNEL_FAILURES.lock() {
        failures.remove(connection_id);
    }
}

fn free_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind local port: {e}"))?;
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|e| format!("local port addr: {e}"))
}

struct Target {
    connection_id: String,
    host: String,
    user: String,
    port: Option<u64>,
    key_path: String,
    remote_path: String,
    profile: String,
    flavor: String,
}

impl Target {
    fn from_payload(payload: &Value) -> Result<Self, String> {
        let connection = payload
            .get("connection")
            .filter(|value| value.is_object())
            .unwrap_or(payload);
        let get_str = |names: &[&str]| -> String {
            for name in names {
                if let Some(value) = connection.get(*name).and_then(Value::as_str) {
                    if !value.trim().is_empty() {
                        return value.trim().to_owned();
                    }
                }
                if let Some(value) = payload.get(*name).and_then(Value::as_str) {
                    if !value.trim().is_empty() {
                        return value.trim().to_owned();
                    }
                }
            }
            String::new()
        };
        let connection_id = get_str(&["connectionId", "id"]);
        let raw_host = get_str(&["host", "sshHost"]);
        // Saved SSH rows may store the composite `user@host:port` string in `host`.
        let mut host = raw_host.as_str();
        let mut user_from_host = String::new();
        if let Some((prefix, rest)) = host.rsplit_once('@') {
            user_from_host = prefix.trim().to_owned();
            host = rest;
        }
        let mut port_from_host = None;
        if !host.starts_with('[') {
            if let Some((prefix, suffix)) = host.rsplit_once(':') {
                if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
                    if let Ok(parsed) = suffix.parse::<u64>() {
                        port_from_host = Some(parsed);
                        host = prefix;
                    }
                }
            }
        }
        let host = host.trim().to_owned();
        if !valid_host(&host) {
            return Err("invalid SSH host".into());
        }
        let mut user = get_str(&["user", "sshUser"]);
        if user.is_empty() {
            user = user_from_host;
        }
        if !valid_user(&user) {
            return Err("invalid SSH user".into());
        }
        let port = connection
            .get("port")
            .or_else(|| payload.get("sshPort"))
            .or_else(|| payload.get("port"))
            .and_then(Value::as_u64)
            .or(port_from_host);
        let key_path = get_str(&["keyPath", "sshKeyPath"]);
        if !key_path.is_empty() && (key_path.starts_with('-') || key_path.contains('\0')) {
            return Err("invalid SSH key path".into());
        }
        let remote_path = get_str(&["remoteHermesPath", "sshRemoteHermesPath"]);
        let flavor = get_str(&["remoteFlavor", "sshRemoteFlavor"]).to_ascii_lowercase();
        let flavor = match flavor.as_str() {
            "hermes" | "hermex" => flavor,
            _ => "auto".to_owned(),
        };
        // An upstream Hermes headless backend rooted at the account home serves every
        // profile through API query parameters; its `--profile` only preselects the
        // launch profile. Ignore renderer-local profile names (e.g. a stale "hermex"
        // route) for the tunnel unless the saved connection pinned remoteProfile.
        let requested_profile = payload
            .get("profile")
            .or_else(|| connection.get("remoteProfile"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("default")
            .to_owned();
        let profile = if flavor == "hermes" {
            connection
                .get("remoteProfile")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("default")
                .to_owned()
        } else {
            requested_profile
        };
        if !profile
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err("invalid remote profile name".into());
        }
        Ok(Self {
            connection_id: if connection_id.is_empty() {
                format!("ssh-{}", host)
            } else {
                connection_id
            },
            host,
            user,
            port,
            key_path,
            remote_path,
            profile,
            flavor,
        })
    }

    fn destination(&self) -> String {
        if self.user.is_empty() {
            self.host.clone()
        } else {
            format!("{}@{}", self.user, self.host)
        }
    }

    fn ssh_base(&self) -> Command {
        let mut command = hidden_command("ssh");
        command
            .arg("-T")
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("ConnectTimeout=5")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-o")
            .arg("LogLevel=ERROR")
            .arg("-o")
            .arg("ServerAliveInterval=15");
        if let Some(port) = self.port {
            if port > 0 && port <= 65535 {
                command.arg("-p").arg(port.to_string());
            }
        }
        if !self.key_path.is_empty() {
            command.arg("-i").arg(&self.key_path);
        }
        command
    }

    fn key(&self) -> String {
        format!(
            "{}|{}|{}|{:?}|{}|{}|{}|{}",
            self.connection_id,
            self.host,
            self.user,
            self.port,
            self.key_path,
            self.remote_path,
            self.profile,
            self.flavor
        )
    }

    /// Remote update command for a Hermex-flavored target. Mirrors the serve
    /// command's home/flavor/binary resolution, then runs the unified updater
    /// and reports sentinel lines with the pre/post `--version` and exit code.
    /// Upstream Hermes targets exit after printing their protocol so the
    /// caller refuses without running a Hermes update.
    fn remote_update_script(&self, correlation_id: &str) -> String {
        let flavor = shell_quote(&self.flavor);
        let explicit = shell_quote(self.remote_path.trim());
        let profile = shell_quote(&self.profile);
        let correlation = shell_quote(correlation_id);
        format!(
            r#"flavor={flavor}; explicit={explicit}; home=""
if [ -n "$explicit" ]; then home="$explicit"; else
  case "$flavor" in
    hermex) home="$HOME/.hermex" ;;
    hermes) home="$HOME/.hermes" ;;
    *) if [ -d "$HOME/.hermex" ]; then home="$HOME/.hermex"; flavor=hermex; elif [ -d "$HOME/.hermes" ]; then home="$HOME/.hermes"; flavor=hermes; fi ;;
  esac
fi
if [ -z "$home" ] || [ ! -d "$home" ]; then echo 'HERMEX_ERROR=No Hermex or Hermes home found on the remote host'; exit 3; fi
if [ "$flavor" = "auto" ]; then
  case "$home" in */.hermex|*/.hermex/*) flavor=hermex ;; */.hermes|*/.hermes/*) flavor=hermes ;; esac
fi
if [ "$flavor" = "auto" ]; then
  if [ -x "$HOME/.local/bin/hermex" ] || [ -x "$home/bin/hermex" ] || command -v hermex >/dev/null 2>&1; then flavor=hermex; else flavor=hermes; fi
fi
printf 'HERMEX_PROTOCOL=%s\n' "$flavor"
printf 'HERMEX_HOME=%s\n' "$home"
if [ "$flavor" != "hermex" ]; then exit 0; fi
bin=""
for candidate in "$HOME/.local/bin/hermex" "$home/bin/hermex" "$HOME/.hermex/bin/hermex" hermex; do
  if [ -x "$candidate" ] || command -v "$candidate" >/dev/null 2>&1; then bin="$candidate"; break; fi
done
if [ -z "$bin" ]; then echo 'HERMEX_ERROR=Hermex CLI is not installed on the remote host'; exit 4; fi
printf 'HERMEX_BIN=%s\n' "$bin"
printf 'HERMEX_CORRELATION=%s\n' {correlation}
pre=$("$bin" --version 2>&1 | head -n 1)
printf 'HERMEX_PRE_VERSION=%s\n' "$pre"
set +e
output=$(env HERMEX_HOME="$home" HERMEX_NO_TUI=1 HERMEX_FORCE_TUI=0 NO_COLOR=1 CI=1 "$bin" --profile {profile} update --yes --no-gateway-restart 2>&1)
rc=$?
set -e
printf 'HERMEX_UPDATE_EXIT=%s\n' "$rc"
post=$("$bin" --version 2>&1 | head -n 1)
printf 'HERMEX_POST_VERSION=%s\n' "$post"
printf '%s\n' 'HERMEX_UPDATE_OUTPUT_BEGIN'
printf '%s\n' "$output"
printf '%s\n' 'HERMEX_UPDATE_OUTPUT_END'
exit 0"#
        )
    }

    /// The remote command started over SSH. It writes `HERMEX_PROTOCOL=<flavor>` first
    /// so the readiness parser knows whether to expect our JSON line or upstream
    /// Hermes' `HERMES_BACKEND_READY port=N` sentinel.
    fn remote_serve_command(&self, token: &str, nonce: &str, owner: &str) -> String {
        let flavor = shell_quote(&self.flavor);
        let explicit = shell_quote(self.remote_path.trim());
        let profile = shell_quote(&self.profile);
        format!(
            r#"flavor={flavor}; explicit={explicit}; profile={profile}; owner={owner}; nonce={nonce}; token={token}; home=""
if [ -n "$explicit" ]; then home="$explicit"; else
  case "$flavor" in
    hermex) home="$HOME/.hermex" ;;
    hermes) home="$HOME/.hermes" ;;
    *) if [ -d "$HOME/.hermex" ]; then home="$HOME/.hermex"; flavor=hermex; elif [ -d "$HOME/.hermes" ]; then home="$HOME/.hermes"; flavor=hermes; fi ;;
  esac
fi
if [ -z "$home" ] || [ ! -d "$home" ]; then echo 'HERMEX_ERROR=No Hermex or Hermes home found on the remote host'; exit 3; fi
if [ "$flavor" = "auto" ]; then
  case "$home" in */.hermex|*/.hermex/*) flavor=hermex ;; */.hermes|*/.hermes/*) flavor=hermes ;; esac
fi
if [ "$flavor" = "auto" ]; then
  if [ -x "$HOME/.local/bin/hermex" ] || [ -x "$home/bin/hermex" ] || command -v hermex >/dev/null 2>&1; then flavor=hermex; else flavor=hermes; fi
fi
printf 'HERMEX_PROTOCOL=%s\n' "$flavor"
if [ "$flavor" = "hermes" ]; then
  bin=""
  for candidate in "$HOME/.local/bin/hermes" "$home/bin/hermes" "$home/hermes-agent/.hermes/bin/hermes" "$home/hermes-agent/venv/bin/hermes" hermes; do
    if [ -x "$candidate" ] || command -v "$candidate" >/dev/null 2>&1; then bin="$candidate"; break; fi
  done
  if [ -z "$bin" ]; then echo 'HERMEX_ERROR=Hermes CLI is not installed on the remote host'; exit 4; fi
  token_path="$HOME/.hermes/desktop-ssh/$owner/$nonce.token"
  umask 077
  mkdir -p "$HOME/.hermes/desktop-ssh/$owner" || {{ echo 'HERMEX_ERROR=Could not create remote desktop-ssh directory'; exit 5; }}
  chmod 700 "$HOME/.hermes/desktop-ssh" "$HOME/.hermes/desktop-ssh/$owner" 2>/dev/null || true
  printf '%s' "$token" > "$token_path" || {{ echo 'HERMEX_ERROR=Could not write remote SSH session token'; exit 5; }}
  chmod 600 "$token_path"
  env HERMES_HOME="$home" "$bin" --profile "$profile" serve --isolated --host 127.0.0.1 --port 0 --ssh-session-token-file "$token_path" --ssh-owner-nonce "$nonce" &
  serve_pid=$!
  cleanup() {{ kill "$serve_pid" 2>/dev/null || true; wait "$serve_pid" 2>/dev/null || true; }}
  trap cleanup HUP INT TERM EXIT
  wait "$serve_pid"
  exit $?
else
  bin=""
  for candidate in "$HOME/.local/bin/hermex" "$home/bin/hermex" "$HOME/.hermex/bin/hermex" hermex; do
    if [ -x "$candidate" ] || command -v "$candidate" >/dev/null 2>&1; then bin="$candidate"; break; fi
  done
  if [ -z "$bin" ]; then echo 'HERMEX_ERROR=Hermex CLI is not installed on the remote host'; exit 4; fi
  exec env HERMEX_HOME="$home" "$bin" --profile "$profile" serve --port 0 --json
fi"#
        )
    }
}

struct Readiness {
    protocol: Protocol,
    web_port: u16,
    gateway_port: u16,
    token: String,
    profile: String,
    backend_version: String,
}

fn parse_hermes_ready_port(line: &str) -> Option<u16> {
    if !line.contains("HERMES_BACKEND_READY") && !line.contains("HERMES_DASHBOARD_READY") {
        return None;
    }
    line.split_whitespace()
        .find_map(|part| part.strip_prefix("port="))
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port > 0)
}

fn read_readiness(
    child: &mut Child,
    timeout: Duration,
    fallback_token: &str,
    fallback_profile: &str,
) -> Result<Readiness, String> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ssh stdout unavailable".to_owned())?;
    let stderr = child.stderr.take();
    let stderr_log = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = stderr {
        let log = Arc::clone(&stderr_log);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let mut guard = log.lock().expect("stderr log");
                if guard.len() < 4096 {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });
    }
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(String::new());
                    break;
                }
                Ok(_) => {
                    if tx.send(line.trim().to_owned()).is_err() {
                        // The receiver returned; drain so the remote process never blocks
                        // on a full stdout pipe while its tunnel stays alive.
                        let mut sink = std::io::sink();
                        let _ = std::io::copy(&mut reader, &mut sink);
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(String::new());
                    break;
                }
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let mut protocol: Option<Protocol> = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            let detail = stderr_log
                .lock()
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            return Err(if detail.is_empty() {
                "timed out waiting for remote backend readiness".to_owned()
            } else {
                format!("timed out waiting for remote backend readiness: {detail}")
            });
        }
        match rx.recv_timeout(deadline - now) {
            Ok(line) if line.is_empty() => break,
            Ok(line) => {
                if let Some(value) = line.strip_prefix("HERMEX_PROTOCOL=") {
                    protocol = Some(if value.trim() == "hermes" {
                        Protocol::Hermes
                    } else {
                        Protocol::Hermex
                    });
                    continue;
                }
                if let Some(error) = line.strip_prefix("HERMEX_ERROR=") {
                    return Err(error.trim().to_owned());
                }
                if let Some(port) = parse_hermes_ready_port(&line) {
                    return Ok(Readiness {
                        protocol: Protocol::Hermes,
                        web_port: port,
                        gateway_port: port,
                        token: fallback_token.to_owned(),
                        profile: fallback_profile.to_owned(),
                        backend_version: String::new(),
                    });
                }
                if line.starts_with('{') {
                    if let Ok(value) = serde_json::from_str::<Value>(&line) {
                        if let Some(error) = value.get("error").and_then(Value::as_str) {
                            return Err(error.to_owned());
                        }
                        if let Some(web_port) = value.get("web_port").and_then(Value::as_u64) {
                            let gateway_port = value
                                .get("gateway_port")
                                .and_then(Value::as_u64)
                                .unwrap_or(web_port);
                            let token = value
                                .get("token")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                                .unwrap_or(fallback_token)
                                .to_owned();
                            let profile = value
                                .get("profile")
                                .and_then(Value::as_str)
                                .unwrap_or(fallback_profile)
                                .to_owned();
                            let backend_version = value
                                .get("version")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            return Ok(Readiness {
                                protocol: protocol.unwrap_or(Protocol::Hermex),
                                web_port: web_port as u16,
                                gateway_port: gateway_port as u16,
                                token,
                                profile,
                                backend_version,
                            });
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let detail = stderr_log
        .lock()
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    Err(if detail.is_empty() {
        "remote serve exited without a readiness line".to_owned()
    } else {
        detail
    })
}

fn wait_health(local_web: u16, token: &str, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("not attempted");
    while Instant::now() < deadline {
        match http_request(
            local_web,
            token,
            "GET",
            "/api/health",
            None,
            Duration::from_secs(4),
        ) {
            Ok((200..=299, _)) => return Ok(()),
            Ok((status, _)) => last = format!("HTTP {status}"),
            Err(error) => last = error,
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!("remote backend did not become ready: {last}"))
}

fn tunnel_running(tunnel: &mut Tunnel) -> bool {
    matches!(tunnel.serve.try_wait(), Ok(None)) && matches!(tunnel.forward.try_wait(), Ok(None))
}

fn reuse_tunnel(connection_id: &str, key: &str) -> Option<Value> {
    let mut map = TUNNELS.lock().ok()?;
    let existing = map.get_mut(connection_id)?;
    if existing.key == key && tunnel_running(existing) {
        return Some(info_json(existing));
    }
    map.remove(connection_id);
    None
}

fn ensure_tunnel(payload: &Value) -> Result<Value, String> {
    let target = Target::from_payload(payload)?;
    let key = target.key();
    // The fast path is lock-free except for the tunnel map and never probes HTTP:
    // a healthy tunnel must not serialize every remote API call behind one another.
    if let Some(info) = reuse_tunnel(&target.connection_id, &key) {
        return Ok(info);
    }
    let guard = connection_init_guard(&target.connection_id);
    let _init_guard = guard
        .lock()
        .map_err(|_| "remote tunnel initializer lock poisoned".to_owned())?;
    if let Some(info) = reuse_tunnel(&target.connection_id, &key) {
        return Ok(info);
    }
    if let Some(error) = recent_tunnel_failure(&target.connection_id, &key) {
        return Err(format!(
            "remote connection '{}' is unavailable ({error}); retry shortly",
            target.connection_id
        ));
    }

    let token = hermes_agent_rs::web_common::random_secret_hex(32);
    let nonce = hermes_agent_rs::web_common::random_secret_hex(8);
    let owner = hermes_agent_rs::web_common::random_secret_hex(16);
    let remote_command = target.remote_serve_command(&token, &nonce, &owner);

    let started = Instant::now();
    crate::health::append_log(
        "remote",
        &format!(
            "connecting {} ({} -> {}) flavor={}",
            target.connection_id, target.host, target.profile, target.flavor
        ),
    );
    let mut serve = target.ssh_base();
    serve
        .arg(target.destination())
        .arg(remote_command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut serve_child = serve.spawn().map_err(|error| {
        let message = format!("could not start ssh: {error}");
        remember_tunnel_failure(&target.connection_id, &key, &message);
        message
    })?;
    let readiness = match read_readiness(
        &mut serve_child,
        TUNNEL_READY_TIMEOUT,
        &token,
        &target.profile,
    ) {
        Ok(readiness) => readiness,
        Err(error) => {
            let _ = serve_child.kill();
            let _ = serve_child.wait();
            remember_tunnel_failure(&target.connection_id, &key, &error);
            crate::health::append_log(
                "remote",
                &format!(
                    "readiness failed for {} after {}ms: {error}",
                    target.connection_id,
                    started.elapsed().as_millis()
                ),
            );
            return Err(error);
        }
    };
    crate::health::append_log(
        "remote",
        &format!(
            "ready {} protocol={} web={} gateway={} ({}ms)",
            target.connection_id,
            readiness.protocol.as_str(),
            readiness.web_port,
            readiness.gateway_port,
            started.elapsed().as_millis()
        ),
    );
    let remote_web = readiness.web_port;
    let remote_gateway = readiness.gateway_port;
    let protocol = readiness.protocol;

    let local_web = free_port()?;
    let local_gateway = if protocol == Protocol::Hermex {
        free_port()?
    } else {
        local_web
    };
    let mut forward = target.ssh_base();
    forward
        .arg("-N")
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .arg("-L")
        .arg(format!("127.0.0.1:{local_web}:127.0.0.1:{remote_web}"));
    if protocol == Protocol::Hermex {
        forward.arg("-L").arg(format!(
            "127.0.0.1:{local_gateway}:127.0.0.1:{remote_gateway}"
        ));
    }
    forward
        .arg(target.destination())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let forward_child = match forward.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = serve_child.kill();
            let _ = serve_child.wait();
            let message = format!("could not start ssh port forward: {error}");
            remember_tunnel_failure(&target.connection_id, &key, &message);
            return Err(message);
        }
    };
    if let Err(error) = wait_health(local_web, &readiness.token, TUNNEL_HEALTH_TIMEOUT) {
        let mut forward_child = forward_child;
        let _ = forward_child.kill();
        let _ = forward_child.wait();
        let _ = serve_child.kill();
        let _ = serve_child.wait();
        remember_tunnel_failure(&target.connection_id, &key, &error);
        crate::health::append_log(
            "remote",
            &format!(
                "health failed for {} after {}ms: {error}",
                target.connection_id,
                started.elapsed().as_millis()
            ),
        );
        return Err(error);
    }
    crate::health::append_log(
        "remote",
        &format!(
            "tunnel ready {} local_web={} local_gateway={} ({}ms)",
            target.connection_id,
            local_web,
            local_gateway,
            started.elapsed().as_millis()
        ),
    );
    let ws_proxy = if protocol == Protocol::Hermes {
        match start_ws_proxy(local_web) {
            Ok(proxy) => Some(proxy),
            Err(error) => {
                let mut forward_child = forward_child;
                let _ = forward_child.kill();
                let _ = forward_child.wait();
                let _ = serve_child.kill();
                let _ = serve_child.wait();
                remember_tunnel_failure(&target.connection_id, &key, &error);
                return Err(error);
            }
        }
    } else {
        None
    };
    let cleanup = if protocol == Protocol::Hermes {
        Some(TunnelCleanup {
            destination: target.destination(),
            port: target.port,
            key_path: target.key_path.clone(),
            nonce: nonce.clone(),
        })
    } else {
        None
    };
    let tunnel = Tunnel {
        serve: serve_child,
        forward: forward_child,
        ws_proxy,
        cleanup,
        protocol,
        local_web,
        local_gateway,
        token: readiness.token,
        profile: readiness.profile,
        backend_version: readiness.backend_version,
        remote_host: target.host.clone(),
        key,
    };
    let info = info_json(&tunnel);
    if let Ok(mut map) = TUNNELS.lock() {
        map.insert(target.connection_id.clone(), tunnel);
    }
    clear_tunnel_failure(&target.connection_id);
    Ok(info)
}

fn info_json(tunnel: &Tunnel) -> Value {
    json!({
        "ok": true,
        "connectionId": tunnel.connection_id(),
        "protocol": tunnel.protocol.as_str(),
        "baseUrl": format!("http://127.0.0.1:{}", tunnel.local_web),
        "token": tunnel.token,
        "profile": tunnel.profile,
        "remoteHost": tunnel.remote_host,
        "remoteKind": "ssh",
        "localWebPort": tunnel.local_web,
        "localGatewayPort": tunnel.local_gateway,
        "wsProxyPort": tunnel.ws_proxy.as_ref().map(|proxy| proxy.port),
        "backendVersion": tunnel.backend_version,
    })
}

impl Tunnel {
    fn connection_id(&self) -> String {
        self.key.split('|').next().unwrap_or("ssh").to_owned()
    }
}

fn ws_url_for(payload: &Value) -> Result<Value, String> {
    let info = ensure_tunnel(payload)?;
    let protocol = info
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("hermex");
    let local_web = info
        .get("localWebPort")
        .and_then(Value::as_u64)
        .ok_or_else(|| "tunnel has no local web port".to_owned())? as u16;
    let local_gateway =
        info.get("localGatewayPort")
            .and_then(Value::as_u64)
            .ok_or_else(|| "tunnel has no local gateway port".to_owned())? as u16;
    let token = info
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if protocol == "hermes" {
        // Upstream Hermes token-mode sockets authenticate with ?token= on the same
        // port as the headless backend (no separate one-use remote ticket route).
        // Dial through the local origin-stripping relay when present so WebView2's
        // `http://tauri.localhost` Origin does not trip Hermes' loopback WS gate.
        let dial_port = info
            .get("wsProxyPort")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(local_web)) as u16;
        return Ok(json!({
            "ok": true,
            "wsUrl": format!("ws://127.0.0.1:{dial_port}/api/ws?token={token}"),
        }));
    }
    let (status, value) = http_request(
        local_web,
        &token,
        "POST",
        "/api/remote/ticket",
        Some(&json!({})),
        Duration::from_secs(8),
    )?;
    if !(200..300).contains(&status) {
        return Err(format!("remote ticket mint failed (HTTP {status})"));
    }
    let ticket = value
        .get("ticket")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "remote ticket response had no ticket".to_owned())?;
    Ok(json!({
        "ok": true,
        "wsUrl": format!("ws://127.0.0.1:{local_gateway}/api/ws?ticket={ticket}"),
    }))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(end) = body.windows(2).position(|w| w == b"\r\n") else {
            return Err("chunked body missing size line".into());
        };
        let size_text = std::str::from_utf8(&body[..end]).map_err(|_| "invalid chunk size")?;
        let size_hex = size_text.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| "invalid chunk size")?;
        body = &body[end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err("truncated chunked body".into());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

fn http_request(
    port: u16,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, Value), String> {
    let body_bytes = match body {
        Some(value) => serde_json::to_vec(value).map_err(|error| error.to_string())?,
        None => Vec::new(),
    };
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(3))
        .map_err(|error| format!("connect tunnel: {error}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(timeout.min(Duration::from_secs(10))))
        .map_err(|error| error.to_string())?;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nX-Hermes-Session-Token: {token}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if !body_bytes.is_empty() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.write_all(&body_bytes))
        .and_then(|()| stream.flush())
        .map_err(|error| format!("send remote request: {error}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|error| format!("read remote response: {error}"))?;
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed remote HTTP response".to_owned())?;
    let head = String::from_utf8_lossy(&response[..header_end]).to_string();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        })
        .collect();
    let raw_body = &response[header_end + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).to_string()))
    };
    Ok((status, value))
}

pub fn connection(payload: &Value) -> Result<Value, String> {
    ensure_tunnel(payload)
}

pub fn ws_url(payload: &Value) -> Result<Value, String> {
    ws_url_for(payload)
}

pub fn api(payload: &Value) -> Result<Value, String> {
    let info = ensure_tunnel(payload)?;
    let local_web = info
        .get("localWebPort")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u16;
    let token = info
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "api request missing path".to_owned())?;
    if !path.starts_with("/api/") {
        return Err("desktop API requests require an /api/ path".into());
    }
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let body = payload.get("body").filter(|value| !value.is_null());
    let timeout_ms = payload
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(REMOTE_HTTP_DEFAULT_TIMEOUT.as_millis() as u64)
        .clamp(1_000, 60_000);
    let timeout = Duration::from_millis(timeout_ms);
    let (status, value) = http_request(local_web, &token, &method, path, body, timeout)?;
    if status == 404 {
        return Ok(json!({"hermesIpc": "not-found", "message": "API route or resource not found"}));
    }
    if !(200..300).contains(&status) {
        let detail = match &value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        return Ok(json!({
            "hermesIpc": "error",
            "message": format!("backend returned {status}: {}", detail.chars().take(200).collect::<String>()),
        }));
    }
    Ok(json!({"hermesIpc": "ok", "value": value}))
}

pub fn roster(payload: &Value) -> Result<Value, String> {
    let info = ensure_tunnel(payload)?;
    let local_web = info
        .get("localWebPort")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u16;
    let cache_key = format!(
        "{}|{}|{}",
        info.get("connectionId")
            .and_then(Value::as_str)
            .unwrap_or(""),
        info.get("profile").and_then(Value::as_str).unwrap_or(""),
        local_web
    );
    if let Ok(cache) = ROSTER_CACHE.lock() {
        if let Some((at, value)) = cache.get(&cache_key) {
            if at.elapsed() < ROSTER_CACHE_TTL {
                return Ok(value.clone());
            }
        }
    }
    let token = info
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let response = http_request(
        local_web,
        &token,
        "GET",
        "/api/profiles",
        None,
        Duration::from_secs(8),
    );
    let (status, value) = match response {
        Ok(result) => result,
        Err(error) => {
            // Serve the last successful roster while the remote is unreachable
            // instead of leaving the profile rail empty or blocking on retries.
            if let Ok(cache) = ROSTER_CACHE.lock() {
                if let Some((_, cached)) = cache.get(&cache_key) {
                    let mut stale = cached.clone();
                    if let Some(object) = stale.as_object_mut() {
                        object.insert("stale".into(), json!(true));
                        object.insert("error".into(), json!(error));
                    }
                    return Ok(stale);
                }
            }
            return Err(error);
        }
    };
    if !(200..300).contains(&status) {
        return Err(format!("remote /api/profiles returned HTTP {status}"));
    }
    let profiles: Vec<Value> = value
        .get("profiles")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let name = row.get("name").and_then(Value::as_str)?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let display_name = row
                        .get("display_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or(name);
                    Some(json!({
                        "name": name,
                        "display_name": display_name,
                        "bot_title": row.get("bot_title").and_then(Value::as_str),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let result = json!({
        "ok": true,
        "connectionId": info.get("connectionId"),
        "protocol": info.get("protocol"),
        "profile": info.get("profile"),
        "profiles": profiles,
    });
    if let Ok(mut cache) = ROSTER_CACHE.lock() {
        cache.insert(cache_key, (Instant::now(), result.clone()));
    }
    Ok(result)
}

/// Drop every live SSH tunnel. Called when the desktop window closes so owned remote
/// serves receive SIGHUP/EXIT cleanup instead of lingering.
pub fn disconnect_all() -> usize {
    let drained: Vec<Tunnel> = {
        let mut map = match TUNNELS.lock() {
            Ok(map) => map,
            Err(poison) => poison.into_inner(),
        };
        map.drain().map(|(_, tunnel)| tunnel).collect()
    };
    let count = drained.len();
    drop(drained);
    count
}

fn drop_tunnel(connection_id: &str) -> bool {
    let removed = if let Ok(mut map) = TUNNELS.lock() {
        map.remove(connection_id)
    } else {
        None
    };
    if let Some(tunnel) = removed {
        drop(tunnel);
        true
    } else {
        false
    }
}

pub fn disconnect(payload: &Value) -> Result<Value, String> {
    let connection_id = payload
        .get("connectionId")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let disconnected = drop_tunnel(connection_id);
    if !connection_id.is_empty() {
        clear_tunnel_failure(connection_id);
    }
    Ok(json!({"ok": true, "disconnected": disconnected}))
}

// ── Desktop-managed SSH update ───────────────────────────────────────────

const REMOTE_UPDATE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const REMOTE_UPDATE_OUTPUT_LIMIT: usize = 500;

static MANAGED_UPDATES: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct ManagedUpdateLease {
    connection_id: String,
}

impl Drop for ManagedUpdateLease {
    fn drop(&mut self) {
        if let Ok(mut active) = MANAGED_UPDATES.lock() {
            active.remove(&self.connection_id);
        }
    }
}

fn claim_managed_update(connection_id: &str) -> Option<ManagedUpdateLease> {
    let mut active = MANAGED_UPDATES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if !active.insert(connection_id.to_owned()) {
        return None;
    }
    Some(ManagedUpdateLease {
        connection_id: connection_id.to_owned(),
    })
}

fn managed_correlation_id(payload: &Value) -> String {
    let supplied = payload
        .get("correlationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if (8..=64).contains(&supplied.len())
        && supplied
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return supplied.to_owned();
    }
    hermes_agent_rs::web_common::random_secret_hex(16)
}

fn managed_receipt(
    correlation_id: &str,
    outcome: &str,
    pre_version: &str,
    post_version: &str,
    stop_reason: Option<&str>,
) -> Value {
    let mut receipt = serde_json::Map::new();
    receipt.insert("correlationId".into(), json!(correlation_id));
    receipt.insert("outcome".into(), json!(outcome));
    if !pre_version.is_empty() {
        receipt.insert("preVersion".into(), json!(pre_version));
    }
    if !post_version.is_empty() {
        receipt.insert("postVersion".into(), json!(post_version));
    }
    if let Some(reason) = stop_reason.filter(|reason| !reason.is_empty()) {
        receipt.insert("stopReason".into(), json!(reason));
    }
    receipt.insert("userAction".into(), Value::Null);
    Value::Object(receipt)
}

fn refused_managed_update(connection_id: &str, correlation_id: &str, message: &str) -> Value {
    json!({
        "connectionId": connection_id,
        "correlationId": correlation_id,
        "ok": false,
        "updateOk": false,
        "restoreOk": true,
        "outcome": "refused",
        "exitCode": Value::Null,
        "receipt": Value::Null,
        "scopes": [],
        "error": message,
        "message": message,
    })
}

fn failed_managed_update(
    connection_id: &str,
    correlation_id: &str,
    profile: &str,
    exit_code: Option<i32>,
    pre_version: &str,
    post_version: &str,
    reason: &str,
    message: &str,
) -> Value {
    let receipt = managed_receipt(
        correlation_id,
        "failed",
        pre_version,
        post_version,
        Some(reason),
    );
    json!({
        "connectionId": connection_id,
        "correlationId": correlation_id,
        "ok": false,
        "updateOk": false,
        "restoreOk": true,
        "outcome": "update-failed",
        "exitCode": exit_code.map(Value::from).unwrap_or(Value::Null),
        "receipt": receipt,
        "scopes": [{ "profile": profile, "restored": true }],
        "error": reason,
        "message": message,
    })
}

fn run_remote_script(
    target: &Target,
    script: &str,
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let mut command = target.ssh_base();
    command
        .arg(target.destination())
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start ssh: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ssh stdout unavailable".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ssh stderr unavailable".to_owned())?;
    let stdout_reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut text = String::new();
        let _ = reader.read_to_string(&mut text);
        text
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut text = String::new();
        let _ = reader.read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err("remote update timed out".to_owned());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("remote update process failed: {error}"));
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok((status.code().unwrap_or(-1), stdout, stderr))
}

#[derive(Default)]
struct RemoteUpdateObservation {
    protocol: String,
    error: Option<String>,
    exit_code: Option<i32>,
    pre_version: String,
    post_version: String,
    output: String,
}

fn parse_remote_update_observation(raw: &str) -> RemoteUpdateObservation {
    let mut observation = RemoteUpdateObservation::default();
    let mut in_output = false;
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line == "HERMEX_UPDATE_OUTPUT_BEGIN" {
            in_output = true;
            continue;
        }
        if line == "HERMEX_UPDATE_OUTPUT_END" {
            in_output = false;
            continue;
        }
        if in_output {
            if !observation.output.is_empty() {
                observation.output.push('\n');
            }
            observation.output.push_str(line);
            continue;
        }
        if let Some(value) = line.strip_prefix("HERMEX_PROTOCOL=") {
            observation.protocol = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("HERMEX_ERROR=") {
            observation.error = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("HERMEX_UPDATE_EXIT=") {
            observation.exit_code = value.trim().parse::<i32>().ok();
        } else if let Some(value) = line.strip_prefix("HERMEX_PRE_VERSION=") {
            observation.pre_version = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("HERMEX_POST_VERSION=") {
            observation.post_version = value.trim().to_owned();
        }
    }
    observation
}

/// Reduce a `--version` line (or a bare version) to the bare version token.
fn normalized_remote_version(raw: &str) -> String {
    let line = raw.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return String::new();
    }
    for token in line.split_whitespace() {
        let cleaned = token
            .trim_matches(|character: char| matches!(character, ',' | ';' | '(' | ')' | '[' | ']'));
        if hermes_agent_rs::operations::parse_build_version(cleaned).is_some() {
            return cleaned.trim_start_matches(['v', 'V']).to_owned();
        }
    }
    line.to_owned()
}

fn last_output_line(output: &str) -> String {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(REMOTE_UPDATE_OUTPUT_LIMIT)
        .collect()
}

fn reconnect_payload(payload: &Value, target: &Target) -> Value {
    if payload.get("connection").is_some_and(Value::is_object) {
        return payload.clone();
    }
    json!({
        "connection": {
            "id": target.connection_id,
            "kind": "ssh",
            "host": target.host,
            "user": target.user,
            "port": target.port,
            "keyPath": target.key_path,
            "remoteHermesPath": target.remote_path,
            "remoteFlavor": target.flavor,
            "remoteProfile": target.profile,
        },
        "connectionId": target.connection_id,
        "profile": target.profile,
    })
}

fn verify_reconnected_version(
    payload: &Value,
    target: &Target,
    expected_version: &str,
) -> Result<(), String> {
    let reconnect = reconnect_payload(payload, target);
    let info = ensure_tunnel(&reconnect)?;
    let local_web = info
        .get("localWebPort")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u16;
    let token = info
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let (status, value) = http_request(
        local_web,
        &token,
        "GET",
        "/api/health",
        None,
        Duration::from_secs(5),
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "reconnected remote /api/health returned HTTP {status}"
        ));
    }
    let health_version =
        normalized_remote_version(value.get("version").and_then(Value::as_str).unwrap_or(""));
    if health_version.is_empty() {
        return Err("reconnected remote did not report its version".to_owned());
    }
    if !hermes_agent_rs::operations::same_build_version(&health_version, expected_version) {
        return Err(format!(
            "reconnected remote reports v{health_version}, expected v{expected_version}"
        ));
    }
    Ok(())
}

/// Desktop-managed update for a registered Hermex SSH connection. Refuses
/// upstream Hermes targets honestly; for Hermex it runs
/// `hermex update --yes --no-gateway-restart` on the remote, verifies the
/// binary version before/after, cycles the tunnel so the next dial runs the new
/// binary, and returns the renderer's `DesktopManagedConnectionUpdateResult`.
pub fn update_managed(payload: &Value) -> Result<Value, String> {
    let connection = payload
        .get("connection")
        .filter(|value| value.is_object())
        .unwrap_or(payload);
    let requested_id = payload
        .get("connectionId")
        .or_else(|| connection.get("id"))
        .or_else(|| connection.get("connectionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let correlation_id = managed_correlation_id(payload);
    if connection
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "ssh")
    {
        return Ok(refused_managed_update(
            &requested_id,
            &correlation_id,
            "Only registered SSH connections can use managed remote updates.",
        ));
    }
    let target = match Target::from_payload(payload) {
        Ok(target) => target,
        Err(error) => {
            return Ok(refused_managed_update(
                &requested_id,
                &correlation_id,
                &format!("Invalid SSH connection: {error}"),
            ));
        }
    };
    let connection_id = if requested_id.is_empty() {
        target.connection_id.clone()
    } else {
        requested_id
    };
    let Some(_lease) = claim_managed_update(&connection_id) else {
        return Ok(refused_managed_update(
            &connection_id,
            &correlation_id,
            "A managed update is already in progress for this connection.",
        ));
    };
    let script = target.remote_update_script(&correlation_id);
    let (ssh_code, stdout, stderr) =
        match run_remote_script(&target, &script, REMOTE_UPDATE_TIMEOUT) {
            Ok(result) => result,
            Err(error) => {
                return Ok(failed_managed_update(
                    &connection_id,
                    &correlation_id,
                    &target.profile,
                    None,
                    "",
                    "",
                    &error,
                    &format!("Could not run the remote Hermex update over SSH: {error}"),
                ));
            }
        };
    let observation = parse_remote_update_observation(&stdout);
    if observation.protocol == "hermes" {
        return Ok(refused_managed_update(
            &connection_id,
            &correlation_id,
            "Hermex Desktop cannot update an upstream Hermes installation. Update Hermes manually on that machine, or point this connection at a Hermex install.",
        ));
    }
    if let Some(error) = observation.error {
        return Ok(failed_managed_update(
            &connection_id,
            &correlation_id,
            &target.profile,
            None,
            "",
            "",
            &error,
            &format!("Remote Hermex update could not start: {error}"),
        ));
    }
    let Some(exit_code) = observation.exit_code else {
        let detail = if !stderr.trim().is_empty() {
            stderr
                .trim()
                .chars()
                .take(REMOTE_UPDATE_OUTPUT_LIMIT)
                .collect::<String>()
        } else {
            format!("SSH command exited with status {ssh_code} without a managed-update result")
        };
        return Ok(failed_managed_update(
            &connection_id,
            &correlation_id,
            &target.profile,
            None,
            "",
            "",
            &detail,
            &format!("Remote Hermex update did not report a result: {detail}"),
        ));
    };
    let pre = normalized_remote_version(&observation.pre_version);
    let post = normalized_remote_version(&observation.post_version);
    if exit_code != 0 {
        let tail = last_output_line(&observation.output);
        let reason = if tail.is_empty() {
            format!("remote update exited with status {exit_code}")
        } else {
            tail
        };
        return Ok(failed_managed_update(
            &connection_id,
            &correlation_id,
            &target.profile,
            Some(exit_code),
            &pre,
            &post,
            &reason,
            &format!("Remote Hermex update failed (exit {exit_code}): {reason}"),
        ));
    }
    if pre != post && !post.is_empty() {
        drop_tunnel(&connection_id);
        clear_tunnel_failure(&connection_id);
        let restore_error = verify_reconnected_version(payload, &target, &post).err();
        let restore_ok = restore_error.is_none();
        let receipt = managed_receipt(&correlation_id, "success", &pre, &post, None);
        let outcome = if restore_ok {
            "updated"
        } else {
            "restore-failed"
        };
        let scopes = if restore_ok {
            json!([{ "profile": target.profile, "restored": true }])
        } else {
            json!([{
                "profile": target.profile,
                "restored": false,
                "error": restore_error.clone().unwrap_or_default(),
            }])
        };
        let message = if restore_ok {
            format!(
                "Remote Hermex updated from v{pre} to v{post}; the connection is now running the new backend."
            )
        } else {
            format!(
                "Remote Hermex was updated to v{post}, but reconnecting failed: {}. Reconnect this machine to use the new binary.",
                restore_error.clone().unwrap_or_default()
            )
        };
        let mut result = json!({
            "connectionId": connection_id,
            "correlationId": correlation_id,
            "ok": restore_ok,
            "updateOk": true,
            "restoreOk": restore_ok,
            "outcome": outcome,
            "exitCode": exit_code,
            "receipt": receipt,
            "scopes": scopes,
            "message": message,
        });
        if let Some(error) = restore_error {
            result["error"] = json!(error);
        }
        return Ok(result);
    }
    let lower = observation.output.to_ascii_lowercase();
    if lower.contains("already up to date") && pre == post {
        let label = if pre.is_empty() {
            "unknown"
        } else {
            pre.as_str()
        };
        let receipt = managed_receipt(&correlation_id, "up-to-date", &pre, &post, None);
        return Ok(json!({
            "connectionId": connection_id,
            "correlationId": correlation_id,
            "ok": true,
            "updateOk": true,
            "restoreOk": true,
            "outcome": "updated",
            "exitCode": exit_code,
            "receipt": receipt,
            "scopes": [{ "profile": target.profile, "restored": true }],
            "message": format!("Remote Hermex is already up to date (v{label})."),
        }));
    }
    let tail = last_output_line(&observation.output);
    let reason = if tail.is_empty() {
        "remote updater did not replace the binary".to_owned()
    } else {
        format!("remote updater did not replace the binary: {tail}")
    };
    let label = if pre.is_empty() {
        "unknown"
    } else {
        pre.as_str()
    };
    let message = format!(
        "Remote updater exited 0, but the installed Hermex binary is still v{label}. Nothing was replaced; in-place remote updates are not supported on this remote installation, so update Hermex manually on that machine."
    );
    Ok(failed_managed_update(
        &connection_id,
        &correlation_id,
        &target.profile,
        Some(exit_code),
        &pre,
        &post,
        &reason,
        &message,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hermes_backend_ready_lines() {
        assert_eq!(
            parse_hermes_ready_port("HERMES_BACKEND_READY port=41667"),
            Some(41667)
        );
        assert_eq!(
            parse_hermes_ready_port("  HERMES_DASHBOARD_READY port=9122"),
            Some(9122)
        );
        assert_eq!(parse_hermes_ready_port("HERMES_DASHBOARD_READY"), None);
        assert_eq!(parse_hermes_ready_port("HERMES_BACKEND_READY port=0"), None);
    }

    #[test]
    fn payload_parses_composite_ssh_host_and_flavor() {
        let target = Target::from_payload(&json!({
            "connection": {
                "id": "conn-2",
                "kind": "ssh",
                "host": "vibegonex@192.168.0.78",
                "remoteHermesPath": "/home/vibegonex/.hermes",
                "remoteFlavor": "hermes"
            }
        }))
        .unwrap();
        assert_eq!(target.host, "192.168.0.78");
        assert_eq!(target.user, "vibegonex");
        assert_eq!(target.flavor, "hermes");
        assert_eq!(target.remote_path, "/home/vibegonex/.hermes");
    }

    #[test]
    fn hermes_remote_command_uses_isolated_serve_and_private_token() {
        let target = Target {
            connection_id: "conn-2".into(),
            host: "192.168.0.78".into(),
            user: "vibegonex".into(),
            port: None,
            key_path: String::new(),
            remote_path: "/home/vibegonex/.hermes".into(),
            profile: "default".into(),
            flavor: "hermes".into(),
        };
        let script =
            target.remote_serve_command(&"ab".repeat(32), &"cd".repeat(8), &"ef".repeat(16));
        assert!(script.contains("hermes serve") || script.contains("serve --isolated"));
        assert!(script.contains("--ssh-session-token-file"));
        assert!(script.contains("--ssh-owner-nonce"));
        assert!(script.contains("HERMEX_PROTOCOL"));
        assert!(script.contains(".hermes/desktop-ssh"));
    }

    #[test]
    fn managed_update_script_quotes_inputs_and_refuses_non_hermex_before_update() {
        let target = Target::from_payload(&json!({
            "connection": {
                "id": "conn-2",
                "kind": "ssh",
                "host": "box",
                "user": "u",
                "remoteHermesPath": "/opt/it's hermex",
                "remoteFlavor": "auto",
                "remoteProfile": "work"
            },
            "connectionId": "conn-2"
        }))
        .unwrap();
        let script = target.remote_update_script("corr-1234");
        assert!(script.contains("flavor='auto'"));
        assert!(script.contains("explicit='/opt/it'\\''s hermex'"));
        assert!(script.contains("--profile 'work'"));
        assert!(script.contains("HERMEX_PRE_VERSION="));
        assert!(script.contains("HERMEX_POST_VERSION="));
        assert!(script.contains("HERMEX_UPDATE_EXIT="));
        assert!(script.contains("HERMEX_UPDATE_OUTPUT_BEGIN"));
        assert!(script.contains("update --yes --no-gateway-restart"));
        let guard = script
            .find("if [ \"$flavor\" != \"hermex\" ]; then exit 0; fi")
            .unwrap();
        let update = script.find("update --yes --no-gateway-restart").unwrap();
        assert!(
            guard < update,
            "upstream Hermes must exit before running update"
        );
    }

    #[test]
    fn parses_managed_update_observation_and_versions() {
        let raw = "\
HERMEX_PROTOCOL=hermex
HERMEX_HOME=/home/u/.hermex
HERMEX_BIN=/home/u/.local/bin/hermex
HERMEX_PRE_VERSION=Hermex v1.1.2-rs (2026.9.24) · stable
HERMEX_UPDATE_EXIT=0
HERMEX_POST_VERSION=Hermex v1.1.2-p1-rs (2026.9.24) · stable
HERMEX_UPDATE_OUTPUT_BEGIN
→ Checking for updates...
✓ Hermex upgraded: v1.1.2-rs → v1.1.2-p1-rs
  Release archive SHA-256: abc
HERMEX_UPDATE_OUTPUT_END
";
        let observation = parse_remote_update_observation(raw);
        assert_eq!(observation.protocol, "hermex");
        assert_eq!(observation.exit_code, Some(0));
        assert_eq!(observation.error, None);
        assert_eq!(
            normalized_remote_version(&observation.pre_version),
            "1.1.2-rs"
        );
        assert_eq!(
            normalized_remote_version(&observation.post_version),
            "1.1.2-p1-rs"
        );
        assert!(observation.output.contains("Hermex upgraded"));
        assert_eq!(
            last_output_line(&observation.output),
            "Release archive SHA-256: abc"
        );
    }

    #[test]
    fn managed_update_refuses_non_ssh_and_invalid_payloads_without_running_ssh() {
        let local = update_managed(&json!({
            "connection": { "id": "local", "kind": "local" },
            "connectionId": "local",
            "correlationId": "corr-local"
        }))
        .unwrap();
        assert_eq!(local["outcome"], "refused");
        assert_eq!(local["ok"], false);
        assert_eq!(local["connectionId"], "local");
        assert_eq!(local["correlationId"], "corr-local");
        assert!(local["receipt"].is_null());
        assert_eq!(local["scopes"], json!([]));

        let invalid = update_managed(&json!({
            "connection": { "id": "bad", "kind": "ssh", "host": "-oProxyCommand=evil" },
            "connectionId": "bad"
        }))
        .unwrap();
        assert_eq!(invalid["outcome"], "refused");
        assert!(invalid["message"]
            .as_str()
            .unwrap()
            .contains("Invalid SSH connection"));
        assert!(!invalid["correlationId"].as_str().unwrap().is_empty());
    }

    #[test]
    fn managed_update_busy_gate_refuses_second_update() {
        let _lease = claim_managed_update("conn-busy").expect("first claim");
        assert!(claim_managed_update("conn-busy").is_none());
        assert!(claim_managed_update("conn-other").is_some());
    }
}
