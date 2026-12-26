//! SSH remote connection transport for Hermex Desktop.
//!
//! A saved SSH connection starts `hermex serve --port 0 --json` on the remote host over
//! OpenSSH, reads the ephemeral web/gateway ports and access token from the readiness line,
//! then opens `ssh -N -L` port forwards to the remote loopback ports. Every remote REST
//! request and WebSocket dial goes through those loopback tunnels; local profiles and
//! sessions are never returned for a remote-scoped request.

use crate::util::hidden_command;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn valid_host(host: &str) -> bool {
    let host = host.trim();
    !host.is_empty()
        && !host.starts_with('-')
        && host.len() <= 255
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '@' | '[' | ']' | '%'))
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

struct Tunnel {
    serve: Child,
    forward: Child,
    local_web: u16,
    local_gateway: u16,
    token: String,
    profile: String,
    remote_host: String,
    key: String,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.forward.kill();
        let _ = self.forward.wait();
        let _ = self.serve.kill();
        let _ = self.serve.wait();
    }
}

static TUNNELS: LazyLock<Mutex<HashMap<String, Tunnel>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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
        // Saved SSH rows store the composite `user@host:port` string in `host`.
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
        if !key_path.is_empty()
            && (key_path.starts_with('-') || key_path.contains('\0'))
        {
            return Err("invalid SSH key path".into());
        }
        let remote_path = get_str(&["remoteHermesPath", "sshRemoteHermesPath"]);
        let profile = payload
            .get("profile")
            .or_else(|| connection.get("remoteProfile"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("default")
            .to_owned();
        if !profile
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err("invalid remote profile name".into());
        }
        let flavor = get_str(&["remoteFlavor", "sshRemoteFlavor"])
            .to_ascii_lowercase();
        let flavor = match flavor.as_str() {
            "hermes" | "hermex" => flavor,
            _ => "auto".to_owned(),
        };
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
            .arg("-o").arg("BatchMode=yes")
            .arg("-o").arg("ConnectTimeout=10")
            .arg("-o").arg("StrictHostKeyChecking=accept-new")
            .arg("-o").arg("LogLevel=ERROR")
            .arg("-o").arg("ServerAliveInterval=15");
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

    fn remote_serve_command(&self) -> String {
        let flavor = shell_quote(&self.flavor);
        let explicit = shell_quote(self.remote_path.trim());
        let profile = shell_quote(&self.profile);
        format!(
            r#"flavor={flavor}; explicit={explicit}; home=""; if [ -n "$explicit" ]; then home="$explicit"; else case "$flavor" in hermex) home="$HOME/.hermex" ;; hermes) home="$HOME/.hermes" ;; *) if [ -d "$HOME/.hermex" ]; then home="$HOME/.hermex"; flavor=hermex; elif [ -d "$HOME/.hermes" ]; then home="$HOME/.hermes"; flavor=hermes; fi ;; esac; fi; if [ -z "$home" ] || [ ! -d "$home" ]; then echo '{{"error":"No Hermex or Hermes home found on the remote host"}}'; exit 3; fi; bin=""; for candidate in hermex "$HOME/.local/bin/hermex" "$HOME/.hermex/bin/hermex"; do if command -v "$candidate" >/dev/null 2>&1; then bin=$(command -v "$candidate"); break; fi; done; if [ -z "$bin" ]; then echo '{{"error":"Hermex CLI is not installed on the remote host"}}'; exit 4; fi; HERMEX_HOME="$home" exec "$bin" --profile {profile} serve --port 0 --json"#
        )
    }
}

fn read_first_line(child: &mut Child, timeout: Duration) -> Result<String, String> {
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
        let read = reader.read_line(&mut line).unwrap_or(0);
        let trimmed = if read > 0 { line.trim().to_owned() } else { String::new() };
        let _ = tx.send(trimmed);
        // Drain remaining stdout so the remote serve never blocks on a full pipe.
        let mut sink = std::io::sink();
        let _ = std::io::copy(&mut reader, &mut sink);
    });
    match rx.recv_timeout(timeout) {
        Ok(line) if !line.is_empty() => Ok(line),
        Ok(_) => {
            let detail = stderr_log.lock().map(|s| s.trim().to_owned()).unwrap_or_default();
            Err(if detail.is_empty() {
                "remote serve exited without a readiness line".to_owned()
            } else {
                detail
            })
        }
        Err(_) => Err("timed out waiting for remote `hermex serve` readiness".to_owned()),
    }
}

fn wait_health(local_web: u16, token: &str, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("not attempted");
    while Instant::now() < deadline {
        match http_request(local_web, token, "GET", "/api/health", None) {
            Ok((200..=299, _)) => return Ok(()),
            Ok((status, _)) => last = format!("HTTP {status}"),
            Err(error) => last = error,
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!("remote Hermex server did not become ready: {last}"))
}

fn ensure_tunnel(payload: &Value) -> Result<Value, String> {
    let target = Target::from_payload(payload)?;
    let key = target.key();
    if let Ok(mut map) = TUNNELS.lock() {
        if let Some(existing) = map.get(&target.connection_id) {
            if existing.key == key {
                // Confirm the tunnel still answers before reusing it.
                if wait_health(existing.local_web, &existing.token, Duration::from_secs(2)).is_ok()
                {
                    return Ok(info_json(existing));
                }
            }
            if let Some(stale) = map.remove(&target.connection_id) {
                drop(stale);
            }
        }
    }

    let mut serve = target.ssh_base();
    serve
        .arg(target.destination())
        .arg(target.remote_serve_command())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut serve_child = serve
        .spawn()
        .map_err(|error| format!("could not start ssh: {error}"))?;
    let line = match read_first_line(&mut serve_child, Duration::from_secs(35)) {
        Ok(line) => line,
        Err(error) => {
            let _ = serve_child.kill();
            let _ = serve_child.wait();
            return Err(error);
        }
    };
    let readiness: Value = match serde_json::from_str(&line) {
        Ok(value) => value,
        Err(_) => {
            let _ = serve_child.kill();
            let _ = serve_child.wait();
            return Err(format!("remote serve returned an unexpected readiness line: {line}"));
        }
    };
    if let Some(error) = readiness.get("error").and_then(Value::as_str) {
        let _ = serve_child.kill();
        let _ = serve_child.wait();
        return Err(error.to_owned());
    }
    let remote_web = readiness
        .get("web_port")
        .and_then(Value::as_u64)
        .ok_or_else(|| "remote readiness has no web_port".to_owned())? as u16;
    let remote_gateway = readiness
        .get("gateway_port")
        .and_then(Value::as_u64)
        .ok_or_else(|| "remote readiness has no gateway_port".to_owned())? as u16;
    let token = readiness
        .get("token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "remote readiness has no access token".to_owned())?
        .to_owned();
    let profile = readiness
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or(&target.profile)
        .to_owned();

    let local_web = free_port()?;
    let local_gateway = free_port()?;
    let mut forward = target.ssh_base();
    forward
        .arg("-N")
        .arg("-o").arg("ExitOnForwardFailure=yes")
        .arg("-L")
        .arg(format!("127.0.0.1:{local_web}:127.0.0.1:{remote_web}"))
        .arg("-L")
        .arg(format!(
            "127.0.0.1:{local_gateway}:127.0.0.1:{remote_gateway}"
        ))
        .arg(target.destination())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let forward_child = match forward.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = serve_child.kill();
            let _ = serve_child.wait();
            return Err(format!("could not start ssh port forward: {error}"));
        }
    };
    if let Err(error) = wait_health(local_web, &token, Duration::from_secs(12)) {
        let mut forward_child = forward_child;
        let _ = forward_child.kill();
        let _ = forward_child.wait();
        let _ = serve_child.kill();
        let _ = serve_child.wait();
        return Err(error);
    }
    let tunnel = Tunnel {
        serve: serve_child,
        forward: forward_child,
        local_web,
        local_gateway,
        token,
        profile,
        remote_host: target.host.clone(),
        key,
    };
    let info = info_json(&tunnel);
    if let Ok(mut map) = TUNNELS.lock() {
        map.insert(target.connection_id.clone(), tunnel);
    }
    Ok(info)
}

fn info_json(tunnel: &Tunnel) -> Value {
    json!({
        "ok": true,
        "connectionId": tunnel.connection_id(),
        "baseUrl": format!("http://127.0.0.1:{}", tunnel.local_web),
        "token": tunnel.token,
        "profile": tunnel.profile,
        "remoteHost": tunnel.remote_host,
        "remoteKind": "ssh",
        "localWebPort": tunnel.local_web,
        "localGatewayPort": tunnel.local_gateway,
    })
}

impl Tunnel {
    fn connection_id(&self) -> String {
        self.key.split('|').next().unwrap_or("ssh").to_owned()
    }
}

fn ws_url_for(payload: &Value) -> Result<Value, String> {
    let info = ensure_tunnel(payload)?;
    let local_web = info
        .get("localWebPort")
        .and_then(Value::as_u64)
        .ok_or_else(|| "tunnel has no local web port".to_owned())? as u16;
    let local_gateway = info
        .get("localGatewayPort")
        .and_then(Value::as_u64)
        .ok_or_else(|| "tunnel has no local gateway port".to_owned())? as u16;
    let token = info
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let (status, value) =
        http_request(local_web, &token, "POST", "/api/remote/ticket", Some(&json!({})))?;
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
) -> Result<(u16, Value), String> {
    let body_bytes = match body {
        Some(value) => serde_json::to_vec(value).map_err(|error| error.to_string())?,
        None => Vec::new(),
    };
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).map_err(|error| format!("connect tunnel: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(90)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .map_err(|error| error.to_string())?;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n"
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
    let token = info.get("token").and_then(Value::as_str).unwrap_or("").to_owned();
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
    let (status, value) = http_request(local_web, &token, &method, path, body)?;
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
    let token = info.get("token").and_then(Value::as_str).unwrap_or("").to_owned();
    let (status, value) = http_request(local_web, &token, "GET", "/api/profiles", None)?;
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
                    Some(json!({
                        "name": name,
                        "display_name": row.get("display_name").and_then(Value::as_str).unwrap_or(name),
                        "bot_title": row.get("bot_title").and_then(Value::as_str),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "ok": true,
        "connectionId": info.get("connectionId"),
        "profile": info.get("profile"),
        "profiles": profiles,
    }))
}

pub fn disconnect(payload: &Value) -> Result<Value, String> {
    let connection_id = payload
        .get("connectionId")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Ok(mut map) = TUNNELS.lock() {
        if let Some(tunnel) = map.remove(connection_id) {
            drop(tunnel);
            return Ok(json!({"ok": true, "disconnected": true}));
        }
    }
    Ok(json!({"ok": true, "disconnected": false}))
}
