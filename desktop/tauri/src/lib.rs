//! Hermex desktop shell (Tauri v2) library.
//!
//! Single-executable architecture: the Rust backend crate (`hermes-agent-rs`) is linked into this
//! binary. On startup we launch:
//!   * the Hermex web server (loopback, ephemeral port, bearer auth) for the REST/API surface;
//!   * the Hermex gateway runtime (loopback, ephemeral port, ticket-authenticated `/api/ws`).
//! The `hermes_bridge` Tauri command maps the renderer's `window.hermesDesktop` calls onto those
//! in-process services. Closing the app terminates the process (and both services) by default.
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayProviderConfig, GatewayServer, TicketPurpose, TicketStore,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::web_server::{WebServer, WebServerConfig};
use serde_json::{json, Value};

struct BackendInfo {
    web_addr: SocketAddr,
    web_token: String,
    gateway_addr: SocketAddr,
    tickets: Arc<TicketStore>,
}

static BACKEND: OnceLock<Result<BackendInfo, String>> = OnceLock::new();

fn profile_home() -> String {
    if let Some(value) = std::env::var_os("HERMEX_HOME") {
        if !value.is_empty() {
            return value.to_string_lossy().into_owned();
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    home.join(".hermex").to_string_lossy().into_owned()
}

fn start_backend() -> Result<BackendInfo, String> {
    let home = {
        #[cfg(windows)]
        {
            ProfileHome::resolve(None)
                .map_err(|error| format!("profile resolve failed: {error}"))?
        }
        #[cfg(not(windows))]
        {
            // Desktop Hermex never shares a profile with upstream Hermes on Unix either: default
            // to the isolated ~/.hermex unless HERMEX_HOME explicitly points elsewhere.
            let user_home = std::env::var_os("HOME");
            let hermex_home = std::env::var_os("HERMEX_HOME")
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    user_home.as_ref().map(|home| {
                        std::path::PathBuf::from(home)
                            .join(".hermex")
                            .into_os_string()
                    })
                });
            ProfileHome::resolve_from(None, hermex_home, user_home)
                .map_err(|error| format!("profile resolve failed: {error}"))?
        }
    };
    home.ensure()
        .map_err(|error| format!("profile ensure failed: {error}"))?;

    // ---- Hermex web server (REST API) ----
    let profile_for_web = home.clone();
    let (web_tx, web_rx) = mpsc::channel::<Result<(SocketAddr, String), String>>();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = web_tx.send(Err(format!("web runtime init failed: {error}")));
                return;
            }
        };
        runtime.block_on(async move {
            let config = WebServerConfig::new(profile_for_web);
            let server = match WebServer::new(config).bind().await {
                Ok(server) => server,
                Err(error) => {
                    let _ = web_tx.send(Err(format!("web server bind failed: {error}")));
                    return;
                }
            };
            let addr = server.local_addr();
            let token = server.token().to_owned();
            if web_tx.send(Ok((addr, token))).is_err() {
                return;
            }
            let _ = server.run().await;
        });
    });
    let (web_addr, web_token) = web_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|error| format!("web server start timeout: {error}"))?
        .map_err(|error| format!("web server start failed: {error}"))?;

    // ---- Hermex gateway (WebSocket /api/ws) ----
    let gw_dir = home.home.join("desktop-gateway");
    std::fs::create_dir_all(&gw_dir).map_err(|error| format!("gateway dir failed: {error}"))?;
    let gateway_provider =
        hermes_agent_rs::web_server::configured_provider_route(&home).and_then(|route| {
            let base_url = route.base_url?;
            if base_url.trim().is_empty() || route.model.trim().is_empty() {
                return None;
            }
            let api_key =
                hermes_agent_rs::web_server::configured_provider_api_key(&home, &route.provider);
            Some(GatewayProviderConfig::new(base_url, route.model).with_api_key(api_key))
        });
    let config = GatewayConfig {
        bind_addr: "127.0.0.1:0"
            .parse()
            .map_err(|error| format!("gateway bind parse: {error}"))?,
        instance_id: "hermex-desktop".to_owned(),
        profile_id: home.name.clone(),
        profile_home: home.home.clone(),
        control_socket_path: gw_dir.join("control.sock"),
        control_pointer_path: gw_dir.join("control.path"),
        readiness_path: gw_dir.join("readiness.json"),
        provider: gateway_provider,
    };
    let (gw_tx, gw_rx) = mpsc::channel::<Result<(SocketAddr, Arc<TicketStore>), String>>();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = gw_tx.send(Err(format!("gateway runtime init failed: {error}")));
                return;
            }
        };
        runtime.block_on(async move {
            let server = match GatewayServer::new(config).bind().await {
                Ok(server) => server,
                Err(error) => {
                    let _ = gw_tx.send(Err(format!("gateway bind failed: {error}")));
                    return;
                }
            };
            let addr = match server.local_addr() {
                Ok(addr) => addr,
                Err(error) => {
                    let _ = gw_tx.send(Err(format!("gateway addr failed: {error}")));
                    return;
                }
            };
            let tickets = server.ticket_store();
            if gw_tx.send(Ok((addr, tickets))).is_err() {
                return;
            }
            let _ = server.run().await;
        });
    });
    let (gateway_addr, tickets) = gw_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|error| format!("gateway start timeout: {error}"))?
        .map_err(|error| format!("gateway start failed: {error}"))?;

    Ok(BackendInfo {
        web_addr,
        web_token,
        gateway_addr,
        tickets,
    })
}

fn backend() -> Result<&'static BackendInfo, String> {
    match BACKEND.get_or_init(start_backend) {
        Ok(info) => Ok(info),
        Err(error) => Err(error.clone()),
    }
}

fn connection_value(info: &BackendInfo, window: &tauri::WebviewWindow) -> Value {
    json!({
        "baseUrl": format!("http://{}", info.web_addr),
        "customWindowControls": true,
        "isFullscreen": window.is_fullscreen().unwrap_or(false),
        "isMaximized": window.is_maximized().unwrap_or(false),
        "nativeOverlayWidth": 0,
        "windowButtonPosition": null,
        "mode": "local",
        "source": "local",
        "authMode": "native",
        "token": "",
        "wsUrl": format!("ws://{}/api/ws?native_dial=unminted", info.gateway_addr),
        "logs": [],
        "profile": "default",
        "connectionId": "local",
    })
}

fn mint_ws_url(info: &BackendInfo) -> Result<String, String> {
    let ticket = info
        .tickets
        .mint(TicketPurpose::Interactive)
        .map_err(|error| format!("ticket mint failed: {error}"))?;
    Ok(format!(
        "ws://{}/api/ws?native_dial=1&ticket={}",
        info.gateway_addr, ticket
    ))
}

fn decode_chunked(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    loop {
        let Some(line_end) = rest.find("\r\n") else {
            break;
        };
        let size_text = rest[..line_end].split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size {
            out.push_str(rest);
            break;
        }
        out.push_str(&rest[..size]);
        rest = &rest[size..];
        if let Some(stripped) = rest.strip_prefix("\r\n") {
            rest = stripped;
        }
    }
    out
}

fn http_api_proxy(info: &BackendInfo, payload: &Value) -> Result<Value, String> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "api request missing path".to_owned())?;
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let body = match payload.get("body") {
        Some(Value::Null) | None => String::new(),
        Some(value) => serde_json::to_string(value).unwrap_or_default(),
    };
    let mut stream = TcpStream::connect(info.web_addr)
        .map_err(|error| format!("api connect failed: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        info.web_addr,
        info.web_token,
        body.len(),
        body
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("api write failed: {error}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|error| format!("api read failed: {error}"))?;
    let text = String::from_utf8_lossy(&raw);
    let split = text
        .find("\r\n\r\n")
        .ok_or_else(|| "api response had no header terminator".to_owned())?;
    let head = &text[..split];
    let mut body_text = text[split + 4..].to_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body_text = decode_chunked(&body_text);
    }
    if status == 404 {
        return Ok(json!({
            "hermesIpc": "not-found",
            "message": format!("not found: {path}"),
        }));
    }
    if !(200..300).contains(&status) {
        return Ok(json!({
            "hermesIpc": "error",
            "message": format!("backend returned {status} for {path}: {}", body_text.chars().take(200).collect::<String>()),
        }));
    }
    let parsed: Value = if body_text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body_text).map_err(|error| format!("invalid API response: {error}"))?
    };
    Ok(json!({ "hermesIpc": "ok", "value": parsed }))
}

/// Transport for `window.hermesDesktop` bridge calls.
#[tauri::command]
fn hermes_bridge(
    channel: String,
    payload: Value,
    window: tauri::WebviewWindow,
) -> Result<Value, String> {
    match channel.as_str() {
        "hermes:connection" | "hermes:connection:for" | "hermes:connection:revalidate" => {
            Ok(connection_value(backend()?, &window))
        }
        "hermes:gateway:ws-url" | "hermes:gateway:ws-url-for" => {
            let info = backend()?;
            Ok(json!({ "ok": true, "wsUrl": mint_ws_url(info)? }))
        }
        "hermes:api" => {
            let info = backend()?;
            http_api_proxy(info, &payload)
        }
        "hermes:window-control" => {
            let action = payload
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    payload
                        .get("action")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            match action.as_str() {
                "minimize" => window.minimize().map_err(|error| error.to_string())?,
                "toggle-maximize" => {
                    if window.is_maximized().unwrap_or(false) {
                        window.unmaximize().map_err(|error| error.to_string())?;
                    } else {
                        window.maximize().map_err(|error| error.to_string())?;
                    }
                }
                "close" => window.close().map_err(|error| error.to_string())?,
                "start-dragging" => window.start_dragging().map_err(|error| error.to_string())?,
                "state" => {
                    return Ok(json!({
                        "ok": true,
                        "isMaximized": window.is_maximized().unwrap_or(false),
                        "isFullscreen": window.is_fullscreen().unwrap_or(false),
                    }));
                }
                other => return Err(format!("unknown window-control action: {other}")),
            }
            Ok(json!({"ok": true}))
        }
        "hermes:app:version" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "backendVersion": hermes_agent_rs::operations::RELEASE_VERSION,
            "branding": "Hermes by Zeryn Agents",
            "singleBinary": true,
        })),
        "hermes:log-error" => {
            let home = std::path::PathBuf::from(profile_home());
            let _ = std::fs::create_dir_all(&home);
            let log = home.join("desktop-bridge.log");
            // Bounded log: rotate once past 512 KiB so long-running installs cannot grow unbounded.
            if let Ok(metadata) = std::fs::metadata(&log) {
                if metadata.len() > 512 * 1024 {
                    let rotated = home.join("desktop-bridge.log.1");
                    let _ = std::fs::rename(&log, rotated);
                }
            }
            let line = format!("{}\n", payload);
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)
            {
                let _ = file.write_all(line.as_bytes());
            }
            Ok(json!({ "ok": true, "log": log.to_string_lossy() }))
        }
        _ => Err(format!(
            "HERMEX_DESKTOP_UNIMPLEMENTED: bridge channel '{channel}' payload={payload}"
        )),
    }
}

/// Default logical window size; clamped to the monitor's work area (taskbar excluded) on startup
/// so the bottom of the window never lands off-screen on 100%–125% scaled displays.
const DEFAULT_WINDOW_WIDTH: f64 = 1280.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 780.0;
const MIN_WINDOW_WIDTH: f64 = 960.0;
const MIN_WINDOW_HEIGHT: f64 = 620.0;
const WINDOW_EDGE_MARGIN: f64 = 24.0;

fn fit_window_to_work_area(window: &tauri::WebviewWindow) {
    let Ok(Some(monitor)) = window.current_monitor() else {
        return;
    };
    let scale = monitor.scale_factor();
    if !(scale.is_finite() && scale > 0.0) {
        return;
    }
    let work_area = monitor.work_area();
    let work_width = f64::from(work_area.size.width) / scale;
    let work_height = f64::from(work_area.size.height) / scale;
    if !(work_width > 0.0 && work_height > 0.0) {
        return;
    }
    let available_width = (work_width - WINDOW_EDGE_MARGIN * 2.0).max(1.0);
    let available_height = (work_height - WINDOW_EDGE_MARGIN * 2.0).max(1.0);
    let width = DEFAULT_WINDOW_WIDTH
        .min(available_width)
        .max(MIN_WINDOW_WIDTH.min(available_width));
    let height = DEFAULT_WINDOW_HEIGHT
        .min(available_height)
        .max(MIN_WINDOW_HEIGHT.min(available_height));
    let _ = window.set_size(tauri::LogicalSize::new(width, height));
    let _ = window.center();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Start the embedded Hermex services before the window loads so the renderer can connect
    // immediately. A failure is recorded and surfaced to the bridge (connection calls error).
    let _ = backend();
    tauri::Builder::default()
        .setup(|app| {
            use tauri::Manager;
            if let Some(window) = app.get_webview_window("main") {
                fit_window_to_work_area(&window);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![hermes_bridge])
        .run(tauri::generate_context!())
        .expect("error while running Hermex desktop");
}
