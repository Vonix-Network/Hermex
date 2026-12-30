//! MCP default enablement, toolset rows/toggles, and a loopback JSON-RPC fixture.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, Scope, ToolRuntime};
use hermes_agent_rs::toolset_catalog;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct Fixture {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_http_body(stream: &mut TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end;
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            return (String::new(), String::new());
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            header_end = index + 4;
            break;
        }
    }
    let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut content_length = 0usize;
    for line in headers.lines() {
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    while raw.len() < header_end + content_length {
        let read = stream.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
    }
    let body =
        String::from_utf8_lossy(&raw[header_end..raw.len().min(header_end + content_length)])
            .to_string();
    (headers, body)
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn start_fixture() -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback MCP fixture");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).expect("nonblocking fixture");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let join = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    let (_headers, body) = read_http_body(&mut stream);
                    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let id = request.get("id").cloned().unwrap_or(Value::Null);
                    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => {
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2025-03-26",
                                    "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "fixture", "version": "1.0.0"}
                                }
                            });
                            respond(&mut stream, "200 OK", &response.to_string());
                        }
                        "notifications/initialized" => respond(&mut stream, "202 Accepted", ""),
                        "tools/list" => {
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [
                                        {
                                            "name": "echo",
                                            "description": "Echo supplied text.",
                                            "inputSchema": {
                                                "type": "object",
                                                "properties": {"text": {"type": "string"}},
                                                "required": ["text"]
                                            }
                                        },
                                        {
                                            "name": "skip",
                                            "description": "Excluded by config.",
                                            "inputSchema": {"type": "object", "properties": {}}
                                        }
                                    ]
                                }
                            });
                            respond(&mut stream, "200 OK", &response.to_string());
                        }
                        "tools/call" => {
                            let text = request
                                .pointer("/params/arguments/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{"type": "text", "text": format!("echo:{text}")}],
                                    "isError": false
                                }
                            });
                            respond(&mut stream, "200 OK", &response.to_string());
                        }
                        _ => {
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": -32601, "message": "unknown method"}
                            });
                            respond(&mut stream, "200 OK", &response.to_string());
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Fixture {
        port,
        stop,
        join: Some(join),
    }
}

fn temp_home(label: &str, port: u16) -> (ProfileHome, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-mcp-runtime-{}-{label}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "mcp_servers:\n  fixture:\n    url: http://127.0.0.1:{port}/mcp\n    timeout_seconds: 5\n    tools:\n      exclude: [skip]\n"
        ),
    )
    .unwrap();
    (home, root)
}

#[test]
fn configured_http_mcp_tools_are_enabled_by_default_and_callable() {
    let fixture = start_fixture();
    let (home, root) = temp_home("call", fixture.port);
    let runtime = ToolRuntime::production_for_home(home.clone());
    let names: Vec<String> = runtime.registry().names().map(str::to_owned).collect();
    assert!(
        names.iter().any(|name| name == "mcp__fixture__echo"),
        "MCP tool missing from default production runtime: {names:?}"
    );
    assert!(!names.iter().any(|name| name == "mcp__fixture__skip"));
    let definition = runtime
        .definitions()
        .into_iter()
        .find(|row| {
            row.pointer("/function/name").and_then(Value::as_str) == Some("mcp__fixture__echo")
        })
        .expect("raw MCP definition");
    assert_eq!(
        definition.pointer("/function/parameters/properties/text/type"),
        Some(&json!("string"))
    );
    assert!(definition
        .pointer("/function/description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .contains("[MCP server: fixture]"));

    let outcome = runtime.dispatch(
        DispatchRequest::new("mcp__fixture__echo", r#"{"text":"hello"}"#).scope(Scope::Local),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert!(
        outcome.content.contains("echo:hello"),
        "{}",
        outcome.content
    );

    let rows = toolset_catalog::toolset_rows(&home);
    let fixture_row = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some("mcp-fixture"))
        .expect("MCP toolset row");
    assert_eq!(fixture_row["enabled"], true);
    assert_eq!(fixture_row["available"], true);
    assert!(fixture_row["description"]
        .as_str()
        .unwrap_or("")
        .contains("tools/mcp/"));
    assert_eq!(fixture_row["tools"], json!(["mcp__fixture__echo"]));
    let web = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some("web"))
        .expect("web row");
    assert_eq!(web["enabled"], true);
    assert!(web["description"]
        .as_str()
        .unwrap_or("")
        .contains("web_search"));

    drop(runtime);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn toolsets_toggle_builtin_and_mcp_without_dropping_other_defaults() {
    let fixture = start_fixture();
    let (home, root) = temp_home("toggle", fixture.port);

    let toggled =
        toolset_catalog::toggle_toolset(&home, "mcp-fixture", false).expect("toggle mcp off");
    assert_eq!(toggled["enabled"], false);
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("enabled: false"), "{config}");
    let rows = toolset_catalog::toolset_rows(&home);
    let fixture_row = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some("mcp-fixture"))
        .unwrap();
    assert_eq!(fixture_row["enabled"], false);
    let runtime = ToolRuntime::production_for_home(home.clone());
    assert!(!runtime
        .registry()
        .names()
        .any(|name| name == "mcp__fixture__echo"));
    drop(runtime);

    toolset_catalog::toggle_toolset(&home, "mcp-fixture", true).expect("toggle mcp on");
    let web_off = toolset_catalog::toggle_toolset(&home, "web", false).expect("toggle web off");
    assert_eq!(web_off["enabled"], false);
    assert_eq!(web_off["platform"], "cli");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let names: Vec<&str> = runtime.registry().names().collect();
    assert!(!names.contains(&"web_search"), "{names:?}");
    assert!(names.contains(&"mcp__fixture__echo"), "{names:?}");
    assert!(names.contains(&"terminal"), "{names:?}");
    drop(runtime);
    let rows = toolset_catalog::toolset_rows(&home);
    let web = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some("web"))
        .unwrap();
    assert_eq!(web["enabled"], false);
    let fixture_row = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some("mcp-fixture"))
        .unwrap();
    assert_eq!(fixture_row["enabled"], true);
    assert!(toolset_catalog::toggle_toolset(&home, "not-a-toolset", true).is_err());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn mcp_tool_names_are_sanitized_and_clamped() {
    assert_eq!(
        hermes_agent_rs::mcp_runtime::prefixed_tool_name("my-server", "read.file"),
        "mcp__my_server__read_file"
    );
    let long = hermes_agent_rs::mcp_runtime::prefixed_tool_name(
        "a-very-long-mcp-server-name-that-keeps-going",
        "another-very-long-tool-name-that-keeps-going-too",
    );
    assert!(long.len() <= 64, "{}", long.len());
    assert!(long.starts_with("mcp__"));
    assert_eq!(
        long,
        hermes_agent_rs::mcp_runtime::prefixed_tool_name(
            "a-very-long-mcp-server-name-that-keeps-going",
            "another-very-long-tool-name-that-keeps-going-too",
        )
    );
}
