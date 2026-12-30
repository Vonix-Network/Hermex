//! Bounded MCP client runtime for profile-configured `mcp_servers`.
//!
//! Oracle sources: `tools/mcp/transport.py` (stdio + Streamable HTTP transports),
//! `tools/mcp/manager.py` (connection lifecycle and tool dispatch), and
//! `tools/mcp/schema.py` (`mcp__<server>__<tool>` names, include/exclude filters,
//! schema normalization). This lane reads the normal upstream `mcp_servers`
//! config shape (`command`/`args`/`env`/`url`/`headers`/`enabled`/`tools`),
//! connects on demand, discovers tools, and registers them as ordinary
//! production tools. No credential value is logged or included in an error.

use crate::home::ProfileHome;
use crate::tools::{RegistryError, Scope, ToolContext, ToolError, ToolRegistry};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TOOLS: usize = 200;
const MAX_PAGES: usize = 10;
const MAX_DESCRIPTION_BYTES: usize = 8 * 1024;
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_MCP_TOOL_NAME_LENGTH: usize = 64;
const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
const DEFAULT_DISCOVERY_TIMEOUT_MS: u64 = 8_000;
const CACHE_TTL_SECONDS: u64 = 60;

#[derive(Clone, Debug)]
pub struct McpServerConfig {
    pub name: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub timeout: Duration,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoveredMcpTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone)]
struct CachedTools {
    fingerprint: String,
    fetched: Instant,
    tools: Vec<DiscoveredMcpTool>,
    error: Option<String>,
}

static DISCOVERY_CACHE: OnceLock<Mutex<HashMap<String, CachedTools>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, CachedTools>> {
    DISCOVERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn parse_boolish(value: &Value, default: bool) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn string_map(value: Option<&Value>) -> Vec<(String, String)> {
    value
        .and_then(Value::as_object)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn profile_env(home: &ProfileHome) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let path = home.env_path();
    for (key, value) in crate::web_common::read_env_file(&path) {
        env.insert(key, value);
    }
    if let Ok(target) = std::env::var("HERMES_HOME") {
        let decoy = PathBuf::from(target).join(".env");
        if decoy.is_file() {
            for (key, value) in crate::web_common::read_env_file(&decoy) {
                env.entry(key).or_insert(value);
            }
        }
    }
    env
}

fn expand_vars(input: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            if let Some(value) = env.get(key) {
                out.push_str(value);
            } else {
                out.push_str("${");
                out.push_str(key);
                out.push('}');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str("${");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Parse enabled `mcp_servers` entries from a loaded profile config.
pub fn enabled_server_configs(home: &ProfileHome, config: &Value) -> Vec<McpServerConfig> {
    let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let env = profile_env(home);
    let mut rows = Vec::new();
    for (name, raw) in servers {
        let Some(object) = raw.as_object() else {
            continue;
        };
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| expand_vars(value, &env));
        let command = object
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| expand_vars(value, &env));
        if url.is_none() && command.is_none() {
            continue;
        }
        let enabled_default = true;
        let enabled = object
            .get("enabled")
            .map(|value| parse_boolish(value, enabled_default))
            .unwrap_or(enabled_default)
            && !object
                .get("disabled")
                .map(|value| parse_boolish(value, false))
                .unwrap_or(false);
        let args = string_list(object.get("args"))
            .into_iter()
            .map(|value| expand_vars(&value, &env))
            .collect();
        let raw_env = object.get("env").and_then(Value::as_object);
        let mut server_env = Vec::new();
        if let Some(entries) = raw_env {
            for (key, value) in entries {
                let Some(text) = value.as_str() else {
                    continue;
                };
                server_env.push((key.clone(), expand_vars(text, &env)));
            }
        }
        let headers = string_map(object.get("headers"))
            .into_iter()
            .map(|(key, value)| (key, expand_vars(&value, &env)))
            .collect();
        let mut include = string_list(object.get("include"));
        let mut exclude = string_list(object.get("exclude"));
        if let Some(tools) = object.get("tools").and_then(Value::as_object) {
            include.extend(string_list(tools.get("include")));
            exclude.extend(string_list(tools.get("exclude")));
        }
        let timeout_seconds = object
            .get("timeout_seconds")
            .or_else(|| object.get("timeout"))
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
            })
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
            .clamp(1, 3600);
        rows.push(McpServerConfig {
            name: name.clone(),
            url,
            command,
            args,
            cwd: object.get("cwd").and_then(Value::as_str).map(PathBuf::from),
            env: server_env,
            headers,
            include,
            exclude,
            timeout: Duration::from_secs(timeout_seconds),
            enabled,
        });
    }
    rows.sort_by(|left, right| left.name.cmp(&right.name));
    rows
}

fn discovery_timeout() -> Duration {
    let ms = std::env::var("HERMEX_MCP_DISCOVERY_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_DISCOVERY_TIMEOUT_MS);
    Duration::from_millis(ms.clamp(500, 60_000))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn tool_allowed(tool: &str, include: &[String], exclude: &[String]) -> bool {
    let included = include.is_empty() || include.iter().any(|pattern| glob_match(pattern, tool));
    let excluded = exclude.iter().any(|pattern| glob_match(pattern, tool));
    included && !excluded
}

pub fn sanitize_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Registry/wire name `mcp__<server>__<tool>`, clamped to 64 chars with a stable hash suffix.
pub fn prefixed_tool_name(server: &str, tool: &str) -> String {
    let full = format!(
        "mcp__{}__{}",
        sanitize_component(server),
        sanitize_component(tool)
    );
    if full.len() <= MAX_MCP_TOOL_NAME_LENGTH {
        return full;
    }
    let digest = Sha256::digest(full.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let suffix = format!("_{}", &hex[..8]);
    let keep = MAX_MCP_TOOL_NAME_LENGTH.saturating_sub(suffix.len());
    format!("{}{}", &full[..keep], suffix)
}

fn normalized_parameters(raw: Option<&Value>) -> Value {
    let Some(object) = raw.and_then(Value::as_object) else {
        return json!({"type": "object", "properties": {}});
    };
    let mut object = object.clone();
    object
        .entry("type".to_owned())
        .or_insert_with(|| json!("object"));
    object
        .entry("properties".to_owned())
        .or_insert_with(|| json!({}));
    object.remove("$schema");
    let value = Value::Object(object);
    if serde_json::to_vec(&value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
        > MAX_SCHEMA_BYTES
    {
        json!({"type": "object", "properties": {}})
    } else {
        value
    }
}

fn parse_tools(result: &Value, server: &McpServerConfig) -> Vec<DiscoveredMcpTool> {
    let mut rows = Vec::new();
    let Some(items) = result.get("tools").and_then(Value::as_array) else {
        return rows;
    };
    for item in items {
        if rows.len() >= MAX_TOOLS {
            break;
        }
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || !tool_allowed(name, &server.include, &server.exclude) {
            continue;
        }
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(MAX_DESCRIPTION_BYTES)
            .collect::<String>();
        rows.push(DiscoveredMcpTool {
            name: name.to_owned(),
            description,
            parameters: normalized_parameters(
                item.get("inputSchema").or_else(|| item.get("input_schema")),
            ),
        });
    }
    rows
}

fn rpc_error(result: &Value) -> Option<String> {
    let error = result.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("MCP server returned an error");
    Some(message.chars().take(400).collect())
}

fn parse_rpc_body(body: &[u8], id: u64) -> Result<Value, String> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("MCP server returned an empty response".to_owned());
    }
    let candidates: Vec<&str> = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        vec![trimmed]
    } else {
        trimmed
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("data:")
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
            })
            .collect()
    };
    let expected = json!(id);
    let expected_text = id.to_string();
    let mut last_error = None;
    for candidate in candidates {
        let parsed: Value = match serde_json::from_str(candidate) {
            Ok(value) => value,
            Err(error) => {
                last_error = Some(format!("invalid JSON-RPC response: {error}"));
                continue;
            }
        };
        let messages: Vec<&Value> = match &parsed {
            Value::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        for message in messages {
            let matches_id = message.get("id").is_some_and(|value| {
                value == &expected || value.as_str() == Some(expected_text.as_str())
            });
            let is_response = message.get("result").is_some() || message.get("error").is_some();
            if matches_id || (is_response && message.get("id").is_none()) {
                if let Some(error) = rpc_error(message) {
                    return Err(error);
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "MCP server did not return the requested response".to_owned()))
}

fn http_headers<'a>(
    config: &'a McpServerConfig,
    session: Option<&'a str>,
    accept: &'a str,
) -> Vec<(&'a str, &'a str)> {
    let mut headers: Vec<(&'a str, &'a str)> =
        vec![("Accept", accept), ("MCP-Protocol-Version", "2025-03-26")];
    for (key, value) in &config.headers {
        headers.push((key.as_str(), value.as_str()));
    }
    if let Some(session) = session {
        headers.push(("Mcp-Session-Id", session));
    }
    headers
}

fn http_rpc(
    config: &McpServerConfig,
    url: &str,
    method: &str,
    params: Value,
    id: u64,
    session: &mut Option<String>,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let headers = http_headers(
        config,
        session.as_deref(),
        "application/json, text/event-stream",
    );
    let response = crate::web_http::request_json(
        "POST",
        url,
        &headers,
        Some(&payload),
        timeout,
        MAX_RESPONSE_BYTES,
    )
    .map_err(|error| format!("MCP HTTP request failed: {error}"))?;
    if !response.is_success() {
        return Err(format!(
            "MCP HTTP server returned status {}",
            response.status
        ));
    }
    if let Some(value) = response.header("mcp-session-id") {
        if !value.trim().is_empty() {
            *session = Some(value.trim().to_owned());
        }
    }
    parse_rpc_body(&response.body, id)
}

fn http_initialize(
    config: &McpServerConfig,
    url: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let mut session = None;
    let params = json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {"name": "hermex", "version": env!("CARGO_PKG_VERSION")},
    });
    let result = http_rpc(config, url, "initialize", params, 1, &mut session, timeout)?;
    if result.is_null() && session.is_none() {
        return Err("MCP initialize returned no result".to_owned());
    }
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {},
    });
    let headers = http_headers(
        config,
        session.as_deref(),
        "application/json, text/event-stream",
    );
    let _ = crate::web_http::request_json(
        "POST",
        url,
        &headers,
        Some(&notification),
        timeout.min(Duration::from_secs(3)),
        MAX_RESPONSE_BYTES,
    );
    Ok(session)
}

fn http_discover(
    config: &McpServerConfig,
    url: &str,
    timeout: Duration,
) -> Result<Vec<DiscoveredMcpTool>, String> {
    let mut session = http_initialize(config, url, timeout)?;
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_PAGES {
        let mut params = Map::new();
        if let Some(cursor) = cursor.as_deref() {
            params.insert("cursor".to_owned(), json!(cursor));
        }
        let result = http_rpc(
            config,
            url,
            "tools/list",
            Value::Object(params),
            2 + page as u64,
            &mut session,
            timeout,
        )?;
        let mut page_tools = parse_tools(&result, config);
        for tool in page_tools.drain(..) {
            if tools.len() >= MAX_TOOLS {
                break;
            }
            tools.push(tool);
        }
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if cursor.is_none() || tools.len() >= MAX_TOOLS {
            break;
        }
    }
    Ok(tools)
}

fn http_call(
    config: &McpServerConfig,
    url: &str,
    tool: &str,
    arguments: &Value,
    timeout: Duration,
) -> Result<String, String> {
    let mut session = http_initialize(config, url, timeout)?;
    let params = json!({"name": tool, "arguments": arguments});
    let result = http_rpc(config, url, "tools/call", params, 2, &mut session, timeout)?;
    format_tool_result(&result)
}

fn format_tool_result(result: &Value) -> Result<String, String> {
    let is_error = result
        .get("isError")
        .map(|value| parse_boolish(value, false))
        .unwrap_or(false);
    let mut parts = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                Some(other) if !other.is_empty() => {
                    let rendered = serde_json::to_string(item).unwrap_or_default();
                    parts.push(format!(
                        "[{other}] {}",
                        rendered.chars().take(1000).collect::<String>()
                    ));
                }
                _ => {}
            }
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            parts.push(serde_json::to_string_pretty(structured).unwrap_or_default());
        } else if !result.is_null() {
            parts.push(serde_json::to_string_pretty(result).unwrap_or_default());
        }
    }
    let text = parts.join("\n");
    if is_error {
        return Err(if text.is_empty() {
            "MCP tool reported an error".to_owned()
        } else {
            text
        });
    }
    Ok(text)
}

fn wait_response(
    rx: &mpsc::Receiver<Result<String, String>>,
    writer: &mut impl Write,
    id: u64,
    deadline: Instant,
) -> Result<Value, String> {
    let expected = json!(id);
    let expected_text = id.to_string();
    for _ in 0..256 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("MCP server timed out".to_owned());
        }
        let line = match rx.recv_timeout(remaining) {
            Ok(Ok(line)) => line,
            Ok(Err(error)) => return Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err("MCP server timed out".to_owned()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("MCP server closed its output".to_owned())
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            continue;
        }
        let has_id = message.get("id").is_some();
        let is_request = message.get("method").is_some();
        if is_request && has_id {
            let reply = if message.get("method").and_then(Value::as_str) == Some("ping") {
                json!({"jsonrpc": "2.0", "id": message.get("id").cloned().unwrap_or(Value::Null), "result": {}})
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "error": {"code": -32601, "message": "client method not supported"},
                })
            };
            let mut encoded = serde_json::to_string(&reply).map_err(|error| error.to_string())?;
            encoded.push('\n');
            writer
                .write_all(encoded.as_bytes())
                .and_then(|_| writer.flush())
                .map_err(|_| "MCP server stdin closed".to_owned())?;
            continue;
        }
        let matches_id = message.get("id").is_some_and(|value| {
            value == &expected || value.as_str() == Some(expected_text.as_str())
        });
        if !matches_id {
            continue;
        }
        if let Some(error) = rpc_error(&message) {
            return Err(error);
        }
        return Ok(message.get("result").cloned().unwrap_or(Value::Null));
    }
    Err("MCP server sent too many unrelated messages".to_owned())
}

fn resolve_program(command: &str) -> (PathBuf, bool) {
    let path = Path::new(command);
    let has_separator = command.contains('/') || command.contains('\\');
    if has_separator || path.extension().is_some() {
        let shell = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        return (path.to_path_buf(), shell);
    }
    #[cfg(windows)]
    {
        if let Some(path_var) = std::env::var_os("PATH") {
            let exts =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
            for dir in std::env::split_paths(&path_var) {
                for ext in exts.split(';').filter(|ext| !ext.is_empty()) {
                    let candidate = dir.join(format!("{command}{ext}"));
                    if candidate.is_file() {
                        let shell =
                            ext.eq_ignore_ascii_case(".bat") || ext.eq_ignore_ascii_case(".cmd");
                        return (candidate, shell);
                    }
                }
            }
        }
    }
    (path.to_path_buf(), false)
}

fn spawn_server(
    config: &McpServerConfig,
) -> Result<
    (
        Child,
        mpsc::Receiver<Result<String, String>>,
        std::process::ChildStdin,
    ),
    String,
> {
    let command = config
        .command
        .as_deref()
        .ok_or_else(|| "MCP stdio server has no command".to_owned())?;
    let (program, use_shell) = resolve_program(command);
    let mut process = Command::new(program);
    if use_shell {
        process.arg("/C");
    }
    process.args(&config.args);
    for (key, value) in &config.env {
        process.env(key, value);
    }
    if let Some(cwd) = &config.cwd {
        process.current_dir(cwd);
    }
    process
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = process
        .spawn()
        .map_err(|error| format!("could not start MCP server {command}: {error}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "MCP server stdin unavailable".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "MCP server stdout unavailable".to_owned())?;
    if let Some(mut stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(Err("MCP server closed its output".to_owned()));
                    break;
                }
                Ok(_) => {
                    if line.len() > MAX_RESPONSE_BYTES {
                        let _ =
                            tx.send(Err("MCP server response exceeded the size limit".to_owned()));
                        break;
                    }
                    if tx.send(Ok(line.clone())).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(format!("MCP server output failed: {error}")));
                    break;
                }
            }
        }
    });
    Ok((child, rx, stdin))
}

fn send_line(writer: &mut impl Write, value: &Value) -> Result<(), String> {
    let mut encoded = serde_json::to_string(value).map_err(|error| error.to_string())?;
    if encoded.len() > MAX_RESPONSE_BYTES {
        return Err("MCP request exceeded the size limit".to_owned());
    }
    encoded.push('\n');
    writer
        .write_all(encoded.as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|error| format!("MCP server stdin write failed: {error}"))
}

struct StdioSession {
    child: Child,
    rx: mpsc::Receiver<Result<String, String>>,
    stdin: std::process::ChildStdin,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn stdio_initialize(session: &mut StdioSession, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let params = json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {"name": "hermex", "version": env!("CARGO_PKG_VERSION")},
    });
    send_line(
        &mut session.stdin,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params}),
    )?;
    let _ = wait_response(&session.rx, &mut session.stdin, 1, deadline)?;
    send_line(
        &mut session.stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    )
}

fn stdio_rpc(
    session: &mut StdioSession,
    id: u64,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    send_line(
        &mut session.stdin,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )?;
    wait_response(&session.rx, &mut session.stdin, id, deadline)
}

fn stdio_discover(
    config: &McpServerConfig,
    timeout: Duration,
) -> Result<Vec<DiscoveredMcpTool>, String> {
    let (child, rx, stdin) = spawn_server(config)?;
    let mut session = StdioSession { child, rx, stdin };
    stdio_initialize(&mut session, timeout)?;
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_PAGES {
        let mut params = Map::new();
        if let Some(cursor) = cursor.as_deref() {
            params.insert("cursor".to_owned(), json!(cursor));
        }
        let result = stdio_rpc(
            &mut session,
            2 + page as u64,
            "tools/list",
            Value::Object(params),
            timeout,
        )?;
        let mut page_tools = parse_tools(&result, config);
        for tool in page_tools.drain(..) {
            if tools.len() >= MAX_TOOLS {
                break;
            }
            tools.push(tool);
        }
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if cursor.is_none() || tools.len() >= MAX_TOOLS {
            break;
        }
    }
    Ok(tools)
}

fn stdio_call(
    config: &McpServerConfig,
    tool: &str,
    arguments: &Value,
    timeout: Duration,
) -> Result<String, String> {
    let (child, rx, stdin) = spawn_server(config)?;
    let mut session = StdioSession { child, rx, stdin };
    stdio_initialize(&mut session, timeout)?;
    let result = stdio_rpc(
        &mut session,
        2,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
        timeout,
    )?;
    format_tool_result(&result)
}

fn discover(config: &McpServerConfig, timeout: Duration) -> Result<Vec<DiscoveredMcpTool>, String> {
    if let Some(url) = config.url.as_deref() {
        http_discover(config, url, timeout)
    } else {
        stdio_discover(config, timeout)
    }
}

fn call_server_tool(
    config: &McpServerConfig,
    tool: &str,
    arguments: &Value,
) -> Result<String, String> {
    if let Some(url) = config.url.as_deref() {
        http_call(config, url, tool, arguments, config.timeout)
    } else {
        stdio_call(config, tool, arguments, config.timeout)
    }
}

fn server_fingerprint(config: &McpServerConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server_config_fingerprint(config).as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn server_config_fingerprint(config: &McpServerConfig) -> String {
    format!(
        "{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{}",
        config.name,
        config.url,
        config.command,
        config.args,
        config.cwd,
        config.env,
        config.headers,
        config.include,
        config.exclude,
        config.timeout,
        config.enabled,
        config.timeout.as_secs()
    )
}

fn cached_discover(
    home: &ProfileHome,
    config: &McpServerConfig,
) -> (Vec<DiscoveredMcpTool>, Option<String>) {
    let key = format!("{}::{}", home.home.to_string_lossy(), config.name);
    let fingerprint = server_fingerprint(config);
    if let Ok(guard) = cache().lock() {
        if let Some(entry) = guard.get(&key) {
            if entry.fingerprint == fingerprint
                && entry.fetched.elapsed() < Duration::from_secs(CACHE_TTL_SECONDS)
            {
                return (entry.tools.clone(), entry.error.clone());
            }
        }
    }
    let timeout = config
        .timeout
        .min(discovery_timeout())
        .max(Duration::from_millis(500));
    let (tools, error) = match discover(config, timeout) {
        Ok(tools) => (tools, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    if let Ok(mut guard) = cache().lock() {
        guard.insert(
            key,
            CachedTools {
                fingerprint,
                fetched: Instant::now(),
                tools: tools.clone(),
                error: error.clone(),
            },
        );
    }
    (tools, error)
}

fn valid_definition_parameters(parameters: &Value) -> Value {
    if parameters.is_object() {
        parameters.clone()
    } else {
        json!({"type": "object", "properties": {}})
    }
}

/// Register all enabled profile MCP servers' discovered tools into `registry`.
/// Servers that fail to connect are skipped; one broken server never removes
/// the rest of the production tools. Returns the registered wire names.
pub fn register_profile_tools(
    registry: &mut ToolRegistry,
    home: &ProfileHome,
) -> Result<Vec<String>, RegistryError> {
    let config = crate::web_common::config_file(home);
    let servers = enabled_server_configs(home, &config)
        .into_iter()
        .filter(|server| server.enabled)
        .collect::<Vec<_>>();
    let mut registered = Vec::new();
    for server in servers {
        let (tools, _error) = cached_discover(home, &server);
        for tool in tools {
            let wire = prefixed_tool_name(&server.name, &tool.name);
            if registry.contains(&wire) || registered.contains(&wire) {
                continue;
            }
            if wire.len() > MAX_MCP_TOOL_NAME_LENGTH {
                continue;
            }
            let description = if tool.description.trim().is_empty() {
                format!("MCP tool '{}' from server '{}'", tool.name, server.name)
            } else {
                format!("[MCP server: {}] {}", server.name, tool.description)
            };
            let parameters = valid_definition_parameters(&tool.parameters);
            let definition = json!({
                "type": "function",
                "function": {
                    "name": wire,
                    "description": description,
                    "parameters": parameters,
                }
            });
            let call_server = server.clone();
            let call_tool = tool.name.clone();
            let timeout = server.timeout;
            registry.register_with_definition(
                &wire,
                &description,
                definition,
                &[Scope::Local],
                move |_context: &ToolContext, arguments: &Value| {
                    let arguments = if arguments.is_object() {
                        arguments.clone()
                    } else {
                        json!({})
                    };
                    match call_server_tool(&call_server, &call_tool, &arguments) {
                        Ok(text) => Ok(Value::String(text)),
                        Err(error) => {
                            let text: String = error.chars().take(400).collect();
                            Err(ToolError::new(
                                crate::tools::ToolErrorCode::HandlerError,
                                format!("MCP tool '{}' failed: {text}", call_tool),
                            ))
                        }
                    }
                },
            )?;
            if timeout > Duration::from_secs(30) {
                let _ = registry.set_timeout_ceiling(&wire, timeout);
            }
            registered.push(wire);
        }
    }
    Ok(registered)
}

/// Probe one configured server with a bounded timeout (used by `/api/mcp/servers/{name}/test`).
pub fn probe_tools(
    home: &ProfileHome,
    name: &str,
    raw: &Value,
    timeout: Duration,
) -> Result<Vec<DiscoveredMcpTool>, String> {
    let config = enabled_server_configs(home, &json!({"mcp_servers": {name: raw.clone()}}))
        .into_iter()
        .next()
        .ok_or_else(|| "Server needs a url or command".to_owned())?;
    discover(&config, timeout)
}

/// Best-effort MCP server/tool rows for the toolset configurator. Uses only the
/// bounded discovery cache or a short probe; never fails the whole request.
pub fn toolset_row_for_server(home: &ProfileHome, name: &str, server: &Value) -> Value {
    let enabled = server
        .get("enabled")
        .map(|value| parse_boolish(value, true))
        .unwrap_or(true)
        && !server
            .get("disabled")
            .map(|value| parse_boolish(value, false))
            .unwrap_or(false);
    let config = enabled_server_configs(home, &json!({"mcp_servers": {name: server.clone()}}))
        .into_iter()
        .next();
    let mut tool_names = Vec::new();
    if let Some(config) = config {
        let (tools, _) = cached_discover(home, &config);
        tool_names = tools
            .into_iter()
            .map(|tool| prefixed_tool_name(name, &tool.name))
            .collect();
    }
    let transport = if server.get("url").and_then(Value::as_str).is_some() {
        "Streamable HTTP"
    } else {
        "stdio"
    };
    json!({
        "name": format!("mcp-{name}"),
        "label": format!("MCP: {name}"),
        "description": format!("MCP server '{name}' ({transport}) configured in mcp_servers.{name}. Enabled by default; tools are exposed as mcp__{name}__<tool>. Oracle: tools/mcp/ (transport.py, manager.py, schema.py)."),
        "platform": "cli",
        "platform_label": "CLI",
        "enabled": enabled,
        "available": enabled,
        "configured": true,
        "tools": tool_names,
    })
}

/// Clear cached discovery for one profile (or all profiles when `home` is None).
pub fn invalidate_cache(home: Option<&ProfileHome>) {
    if let Ok(mut guard) = cache().lock() {
        if let Some(home) = home {
            let prefix = format!("{}::", home.home.to_string_lossy());
            guard.retain(|key, _| !key.starts_with(&prefix));
        } else {
            guard.clear();
        }
    }
}
