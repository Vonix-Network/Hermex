//! Hermex desktop shell (Tauri v2) library.
//!
//! Single-executable architecture: the Rust backend crate (`hermes-agent-rs`) is linked into this
//! binary. On startup we launch:
//!   * the Hermex web server (loopback, ephemeral port, bearer auth) for the REST/API surface;
//!   * the Hermex gateway runtime (loopback, ephemeral port, ticket-authenticated `/api/ws`).
//! The `hermes_bridge` Tauri command maps the renderer's `window.hermesDesktop` calls onto those
//! in-process services. Closing the app terminates the process (and both services) by default.
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use hermes_agent_rs::gateway::{
    GatewayConfig, GatewayProviderConfig, GatewayServer, TicketPurpose, TicketStore,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::web_server::{DesktopApi, WebServer, WebServerConfig};
use serde_json::{json, Value};

mod events;
mod files;
mod health;
mod instance;
mod native;
mod plugins;
mod remote;
mod shell;
mod ssh;
mod terminal;
mod user_device;
mod util;
mod watchers;

struct BackendInfo {
    home: ProfileHome,
    web_addr: SocketAddr,
    web_api: DesktopApi,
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
    let (web_tx, web_rx) = mpsc::channel::<Result<(SocketAddr, DesktopApi), String>>();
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
            let api = server.desktop_api();
            if web_tx.send(Ok((addr, api))).is_err() {
                return;
            }
            let _ = server.run().await;
        });
    });
    let (web_addr, web_api) = web_rx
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
            // Resolve credentials the same way a live turn will: profile `.env`/`auth.json`,
            // credential pool, and the Codex OAuth resolver (which refreshes expiring tokens).
            let resolved = hermes_agent_rs::provider::runtime::resolve_auth(
                &home,
                &route.provider,
                &base_url,
            );
            let keyless_ok = hermes_agent_rs::custom_endpoints::provider_entry(
                &home,
                &route.provider,
            )
            .is_some()
                || matches!(
                    hermes_agent_rs::provider::runtime::canonical_provider(&route.provider)
                        .as_str(),
                    "custom" | "ollama" | "ollama-cloud" | "lmstudio" | "vertex" | "bedrock"
                );
            let api_key = match resolved {
                Ok((api_key, _)) => api_key,
                Err(error) => {
                    health::append_log(
                        "provider",
                        &format!(
                            "no credentials for configured provider '{}' (model '{}'): {error}; turns will fail fast",
                            route.provider, route.model
                        ),
                    );
                    return None;
                }
            };
            if !keyless_ok && api_key.as_deref().map(str::trim).unwrap_or("").is_empty() {
                // Misconfigured / signed-out provider: keep the gateway providerless so a turn
                // fails immediately with a login instruction instead of waiting on a dead HTTP call.
                health::append_log(
                    "provider",
                    &format!(
                        "no credentials for configured provider '{}' (model '{}'); turns will fail fast",
                        route.provider, route.model
                    ),
                );
                return None;
            }
            Some(
                GatewayProviderConfig::new(base_url, route.model)
                    .with_api_key(api_key)
                    .with_provider(route.provider.clone())
                    .with_profile_home(home.clone())
                    .with_timeouts(
                        std::time::Duration::from_secs(30),
                        std::time::Duration::from_secs(300),
                    ),
            )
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
            // Embedded desktop dials the loopback WebSocket directly and mints tickets in-process;
            // it must not publish an AF_UNIX/named-pipe control endpoint. That endpoint is fixed
            // per profile, so a second desktop window (or an older instance still running after
            // an update) would otherwise fail to start its gateway and every WS dial would close
            // during handshake (code 1006). Loopback transport has no discovery side effects.
            if let Err(error) = server
                .run_until_loopback(std::future::pending::<()>())
                .await
            {
                crate::health::append_log("gateway", &format!("gateway transport exited: {error}"));
            }
        });
    });
    let (gateway_addr, tickets) = gw_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|error| format!("gateway start timeout: {error}"))?
        .map_err(|error| format!("gateway start failed: {error}"))?;

    Ok(BackendInfo {
        home: home.clone(),
        web_addr,
        web_api,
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

fn window_state_value(window: &tauri::WebviewWindow) -> Value {
    json!({
        "customWindowControls": true,
        "darwinMajor": Value::Null,
        "isFullscreen": window.is_fullscreen().unwrap_or(false),
        "isMaximized": window.is_maximized().unwrap_or(false),
        "isMinimized": window.is_minimized().unwrap_or(false),
        "isVisible": window.is_visible().unwrap_or(true),
        "nativeChrome": true,
        "nativeOverlayWidth": 0,
        "windowButtonPosition": Value::Null,
    })
}

fn connection_value(info: &BackendInfo, window: &tauri::WebviewWindow, profile: &str) -> Value {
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
        "profile": profile,
        "connectionId": "local",
        "registryScoped": true,
        "sharedPrimary": true,
        "sharedRemote": false,
    })
}

fn requested_profile(payload: &Value) -> Option<String> {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("profile").and_then(Value::as_str))?;
    Some(raw.trim().to_owned()).filter(|value| !value.is_empty())
}

fn requested_or_primary_profile(info: &BackendInfo, payload: &Value) -> String {
    requested_profile(payload).unwrap_or_else(|| info.home.name.clone())
}

fn profile_get_value(info: &BackendInfo) -> Result<Value, String> {
    let profile = info
        .home
        .active_profile()
        .map_err(|error| error.to_string())?;
    Ok(json!({ "profile": profile }))
}

fn profile_remember_value(info: &BackendInfo, payload: &Value) -> Result<Value, String> {
    let raw = payload
        .as_str()
        .or_else(|| payload.get("profile").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match raw {
        None => {
            hermes_agent_rs::home::set_active_profile(&info.home.root, "default")
                .map_err(|error| error.to_string())?;
            Ok(json!({ "profile": Value::Null }))
        }
        Some(name) => {
            let profile = info
                .home
                .for_name(name)
                .map_err(|error| error.to_string())?;
            if !profile.is_default() && !profile.home.is_dir() {
                return Err(format!("Profile not found: {}", profile.name));
            }
            let canonical = hermes_agent_rs::home::set_active_profile(&info.home.root, &profile.name)
                .map_err(|error| error.to_string())?;
            Ok(json!({ "profile": canonical }))
        }
    }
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

async fn blocking_bridge(
    run: impl FnOnce() -> Result<Value, String> + Send + 'static,
) -> Result<Value, String> {
    tokio::task::spawn_blocking(run)
        .await
        .map_err(|error| format!("bridge task failed: {error}"))?
}

fn version_payload() -> Value {
    let mut version = hermes_agent_rs::operations::build_version();
    if version.is_empty() {
        version = "1.1.2";
    }
    let skew = hermes_agent_rs::operations::current_version_skew();
    let skew_message = skew.guidance();
    let platform = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    json!({
        "version": version,
        "appVersion": version,
        "clientVersion": version,
        "backendVersion": version,
        "branding": "Hermex by Zeryn Agents",
        "singleBinary": true,
        "channel": "stable",
        "electronVersion": "",
        "nodeVersion": "",
        "platform": platform,
        "hermesRoot": profile_home(),
        "updateMechanism": "external",
        "distribution": "desktop-app",
        "source": "local",
        "runningVersion": skew.running,
        "installedVersion": skew.on_disk,
        "bundleSwapPending": skew.swap_pending,
        "bundleOutOfSync": skew.out_of_sync,
        "versionSkewMessage": skew_message,
    })
}

fn log_error(payload: &Value) -> Value {
    let home = std::path::PathBuf::from(profile_home());
    let _ = std::fs::create_dir_all(&home);
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("log");
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let at = payload.get("at").and_then(Value::as_str);
    if let Ok(logger) = hermes_agent_rs::logging::init(&home) {
        let correlation = hermes_agent_rs::logging::Correlation::new().request(
            payload
                .get("request_id")
                .or_else(|| payload.get("requestId"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let level = match kind {
            "error" | "rejection" | "console.error" | "panic" => {
                hermes_agent_rs::logging::LogLevel::Error
            }
            "slow-api" => hermes_agent_rs::logging::LogLevel::Warn,
            _ => hermes_agent_rs::logging::LogLevel::Info,
        };
        let fields = vec![
            ("kind", json!(kind)),
            ("at", json!(at.unwrap_or(""))),
            ("source", json!("renderer")),
        ];
        logger.log_with("frontend", level, message, &fields, &correlation);
    }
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
    json!({ "ok": true, "log": log.to_string_lossy() })
}

fn requested_remote(payload: &Value) -> bool {
    payload
        .get("connectionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|id| !id.is_empty() && id != "local")
}

/// Transport for `window.hermesDesktop` bridge calls.
#[tauri::command]
async fn hermes_bridge(
    channel: String,
    payload: Value,
    window: tauri::WebviewWindow,
) -> Result<Value, String> {
    match channel.as_str() {
        "hermes:connection" | "hermes:connection:for" | "hermes:connection:revalidate" => {
            if requested_remote(&payload) {
                return Err(
                    "Remote connections are not supported by this local Hermex Desktop build."
                        .into(),
                );
            }
            let info = backend()?;
            let profile = requested_or_primary_profile(info, &payload);
            Ok(connection_value(info, &window, &profile))
        }
        "hermes:gateway:ws-url" | "hermes:gateway:ws-url-for" => {
            if requested_remote(&payload) {
                return Err(
                    "Remote connections are not supported by this local Hermex Desktop build."
                        .into(),
                );
            }
            let info = backend()?;
            Ok(json!({ "ok": true, "wsUrl": mint_ws_url(info)? }))
        }
        "hermes:api" => {
            if requested_remote(&payload) {
                return Err(
                    "Remote connections are not supported by this local Hermex Desktop build."
                        .into(),
                );
            }
            let info = backend()?;
            let target = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or("api request missing path")?;
            let method = payload
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("GET");
            let scoped = hermes_agent_rs::web_common::path_with_profile_scope(
                target,
                requested_profile(&payload).as_deref(),
                Some(method),
            );
            info.web_api
                .request(method, &scoped, payload.get("body"))
                .await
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
        "hermes:app:version" => blocking_bridge(move || Ok(version_payload())).await,
        "hermes:app:relaunch" => {
            use tauri::Manager as _;
            let handle = window.app_handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                handle.restart();
            });
            Ok(json!({"ok": true}))
        }
        "hermes:profile:get" => {
            let info = backend()?;
            profile_get_value(info)
        }
        "hermes:profile:remember" | "hermes:profile:set" => {
            let info = backend()?;
            profile_remember_value(info, &payload)
        }
        "hermes:events:drain" => Ok(json!(events::drain())),
        "hermes:ssh:probe" => blocking_bridge(move || Ok(json!(ssh::probe(&payload)))).await,
        "hermes:remote:connection" => blocking_bridge(move || remote::connection(&payload)).await,
        "hermes:remote:ws-url" => blocking_bridge(move || remote::ws_url(&payload)).await,
        "hermes:remote:api" => blocking_bridge(move || remote::api(&payload)).await,
        "hermes:remote:roster" => blocking_bridge(move || remote::roster(&payload)).await,
        "hermes:remote:disconnect" => blocking_bridge(move || remote::disconnect(&payload)).await,
        "hermes:remote:update-managed" => {
            blocking_bridge(move || remote::update_managed(&payload)).await
        }
        "hermes:user-device:state" => {
            blocking_bridge(move || Ok(user_device::state(&payload))).await
        }
        "hermes:user-device:set-mode" => {
            blocking_bridge(move || Ok(user_device::set_mode(&payload))).await
        }
        "hermes:user-device:forget-agent" => {
            blocking_bridge(move || Ok(user_device::forget_agent(&payload))).await
        }
        "hermes:user-device:authorize" => {
            blocking_bridge(move || Ok(user_device::authorize(&payload))).await
        }
        "hermes:user-device:exec" => blocking_bridge(move || Ok(user_device::exec(&payload))).await,
        "hermes:user-device:cancel" => {
            blocking_bridge(move || Ok(user_device::cancel(&payload))).await
        }
        "hermes:user-device:release" => {
            blocking_bridge(move || Ok(user_device::release(&payload))).await
        }
        "hermes:open-external" => {
            let payload = payload.clone();
            blocking_bridge(move || shell::open_external(&payload)).await
        }
        "hermes:notify" => blocking_bridge(move || Ok(json!(shell::notify(&payload)))).await,
        "hermes:notify:supported" => Ok(json!(shell::notify_supported())),
        "hermes:clipboard:write" => {
            blocking_bridge(move || Ok(json!(shell::write_clipboard(&payload)))).await
        }
        "hermes:clipboard:read" => blocking_bridge(move || Ok(json!(shell::read_clipboard()))).await,
        "hermes:clipboard:save-image" => {
            blocking_bridge(move || Ok(json!(shell::save_clipboard_image()))).await
        }
        "hermes:shell:save-image-from-url" => {
            let payload = payload.clone();
            blocking_bridge(move || shell::save_image_from_url(&payload).map(|saved| json!(saved)))
                .await
        }
        "hermes:shell:fetch-link-title" => {
            let payload = payload.clone();
            blocking_bridge(move || Ok(json!(shell::fetch_link_title(&payload)))).await
        }
        "hermes:shell:resolve-favicon" => {
            let payload = payload.clone();
            blocking_bridge(move || Ok(json!(shell::resolve_favicon(&payload)))).await
        }
        "hermes:shell:normalize-preview-target" => Ok(shell::normalize_preview_target(&payload)),
        "hermes:shell:sanitize-workspace-cwd" => Ok(shell::sanitize_workspace_cwd(&payload)),
        "hermes:shell:request-microphone-access" => Ok(json!(true)),
        "hermes:shell:watch-preview-file" => Ok(watchers::watch_preview_file(&payload)),
        "hermes:shell:watch-directory" => Ok(watchers::watch_directory(&payload)),
        "hermes:shell:stop-preview-watch" => Ok(json!(watchers::stop_preview_file_watch(&payload))),
        "hermes:shell:reveal-path" => {
            blocking_bridge(move || Ok(shell::reveal_path(&payload))).await
        }
        "hermes:shell:open-dir" => blocking_bridge(move || Ok(shell::open_dir(&payload))).await,
        "hermes:shell:git-root" => blocking_bridge(move || Ok(shell::git_root(&payload))).await,
        "hermes:updates:check" => blocking_bridge(move || Ok(native::updates_status())).await,
        "hermes:updates:apply" => blocking_bridge(move || Ok(shell::updates_apply())).await,
        "hermes:updates:status" => blocking_bridge(move || Ok(native::updates_status())).await,
        "hermes:logs:recent" => blocking_bridge(move || Ok(native::logs_recent())).await,
        "hermes:logs:reveal" => blocking_bridge(move || Ok(native::logs_reveal())).await,
        "hermes:diagnostics:export" => {
            let payload = payload.clone();
            blocking_bridge(move || {
                let home = std::path::PathBuf::from(profile_home());
                let out = payload
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(std::path::PathBuf::from);
                let frontend_version = payload
                    .get("frontend_version")
                    .or_else(|| payload.get("frontendVersion"))
                    .and_then(Value::as_str);
                match hermes_agent_rs::logging::diagnostics::export_bundle(
                    &home,
                    out.as_deref(),
                    frontend_version,
                ) {
                    Ok(path) => Ok(json!({"ok": true, "path": path.to_string_lossy()})),
                    Err(error) => Err(error.to_string()),
                }
            })
            .await
        }
        "hermes:setting:defaultProjectDir:get" => {
            blocking_bridge(move || Ok(native::default_project_dir_get())).await
        }
        "hermes:setting:defaultProjectDir:set" => {
            blocking_bridge(move || native::default_project_dir_set(&payload)).await
        }
        "hermes:setting:defaultProjectDir:pick" => {
            blocking_bridge(move || Ok(native::default_project_dir_pick())).await
        }
        "hermes:deep-link-ready" => Ok(instance::mark_deep_link_ready()),
        "hermes:files:read-data-url" => {
            blocking_bridge(move || Ok(files::read_data_url(&payload, false))).await
        }
        "hermes:files:read-data-url-attach" => {
            blocking_bridge(move || Ok(files::read_data_url(&payload, true))).await
        }
        "hermes:files:read-text" => blocking_bridge(move || Ok(files::read_text(&payload))).await,
        "hermes:files:read-dir" => blocking_bridge(move || Ok(files::read_dir(&payload))).await,
        "hermes:files:select-paths" => {
            blocking_bridge(move || Ok(files::select_paths(&payload))).await
        }
        "hermes:files:select-save-path" => {
            blocking_bridge(move || Ok(files::select_save_path(&payload))).await
        }
        "hermes:files:save-text-as" => {
            blocking_bridge(move || files::save_text_file_as(&payload)).await
        }
        "hermes:files:rename" => blocking_bridge(move || files::rename_path(&payload)).await,
        "hermes:files:write-text" => {
            blocking_bridge(move || files::write_text_file(&payload)).await
        }
        "hermes:files:trash" => blocking_bridge(move || files::trash_path(&payload)).await,
        "hermes:files:save-image-buffer" => {
            blocking_bridge(move || files::save_image_buffer(&payload)).await
        }
        "hermes:files:save-pasted-text" => {
            blocking_bridge(move || {
                files::save_pasted_text(&payload).map(|path| json!(path.as_str().unwrap_or("")))
            })
            .await
        }
        "hermes:files:stage-buffer" => {
            blocking_bridge(move || {
                files::save_buffer(&payload).map(|path| json!(path.as_str().unwrap_or("")))
            })
            .await
        }
        "hermes:files:stage" => {
            blocking_bridge(move || {
                files::stage_any(&payload)
                    .map(|upload| json!(upload.get("path").and_then(Value::as_str).unwrap_or("")))
            })
            .await
        }
        "hermes:files:staged-info" => {
            blocking_bridge(move || Ok(files::staged_upload_for_path(&payload))).await
        }
        "hermes:files:staged-display-name" => {
            blocking_bridge(move || Ok(json!(files::staged_display_name(&payload)))).await
        }
        "hermes:files:staged-media-mime" => {
            blocking_bridge(move || Ok(json!(files::staged_media_mime(&payload)))).await
        }
        "hermes:files:save-gateway-file" => {
            blocking_bridge(move || shell::save_gateway_file(&payload)).await
        }
        "hermes:files:gateway-stream-url" => {
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            if std::path::Path::new(path).is_file() {
                Ok(json!(watchers::file_url(std::path::Path::new(path), 0)))
            } else {
                Ok(json!(""))
            }
        }
        "hermes:files:root-dir" => Ok(json!(profile_home())),
        "hermes:files:logs-root" => plugins::logs_root().map(|p| json!(p)),
        "hermes:files:desktop-plugins-root" => plugins::desktop_plugins_root().map(|p| json!(p)),
        "hermes:files:agent-plugins-root" => plugins::agent_plugins_root().map(|p| json!(p)),
        "hermes:plugin-files:request" => Ok(plugins::plugin_files_request(&payload)),
        "hermes:plugin-files:grants" => Ok(plugins::plugin_files_grants(&payload)),
        "hermes:plugin-files:revoke" => Ok(plugins::plugin_files_revoke(&payload)),
        "hermes:plugin-files:op" => Ok(plugins::plugin_files_op(&payload)),
        "hermes:plugin:probe" => {
            let payload = payload.clone();
            blocking_bridge(move || Ok(plugins::probe_plugin_repo(&payload))).await
        }
        "hermes:plugin:install" => {
            let payload = payload.clone();
            blocking_bridge(move || Ok(plugins::install_desktop_plugin(&payload))).await
        }
        "hermes:plugin:remove" => {
            let payload = payload.clone();
            blocking_bridge(move || Ok(plugins::remove_desktop_plugin(&payload))).await
        }
        "hermes:plugin:reconcile" => {
            blocking_bridge(move || Ok(plugins::reconcile_desktop_plugins())).await
        }
        "hermes:plugin:adopt" => {
            let payload = payload.clone();
            blocking_bridge(move || Ok(plugins::adopt_desktop_half(&payload))).await
        }
        "hermes:terminal:start" => blocking_bridge(move || terminal::start(&payload)).await,
        "hermes:terminal:attach" => {
            let id = payload
                .as_str()
                .or_else(|| payload.get("id").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned();
            blocking_bridge(move || Ok(json!(terminal::attach(&id)))).await
        }
        "hermes:terminal:write" => {
            let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
            let data = payload.get("data").and_then(Value::as_str).unwrap_or("");
            terminal::write(id, data).map(|written| json!(written))
        }
        "hermes:terminal:resize" => {
            let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
            let size = payload.get("size").cloned().unwrap_or(Value::Null);
            let cols = payload
                .get("cols")
                .or_else(|| size.get("cols"))
                .and_then(Value::as_u64)
                .unwrap_or(80) as u16;
            let rows = payload
                .get("rows")
                .or_else(|| size.get("rows"))
                .and_then(Value::as_u64)
                .unwrap_or(24) as u16;
            terminal::resize(id, cols, rows);
            Ok(json!(true))
        }
        "hermes:terminal:dispose" => {
            let id = payload
                .as_str()
                .or_else(|| payload.get("id").and_then(Value::as_str))
                .unwrap_or("");
            Ok(json!(terminal::dispose(id)))
        }
        "hermes:terminal:cwd" => {
            let id = payload
                .as_str()
                .or_else(|| payload.get("id").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned();
            blocking_bridge(move || {
                Ok(match terminal::cwd(&id) {
                    Some(cwd) => json!(cwd),
                    None => Value::Null,
                })
            })
            .await
        }
        "hermes:terminal:reconcile" => {
            let ids: Vec<String> = payload
                .get("ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(terminal::reconcile(&ids))
        }
        "hermes:log-error" => blocking_bridge(move || Ok(log_error(&payload))).await,
        "hermes:health:heartbeat" | "hermes:heartbeat" => Ok(health::heartbeat(&payload)),
        "hermes:health:status" => Ok(health::status()),
        _ => Err("HERMEX_DESKTOP_UNIMPLEMENTED: unknown bridge channel".into()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_skew_marks_restart_or_repair_in_app_version_shape() {
        let swapped = hermes_agent_rs::operations::version_skew("1.1.2-p2-rs", Some("1.1.2-p3-rs"));
        assert!(swapped.swap_pending);
        assert!(!swapped.out_of_sync);
        assert!(swapped.guidance().unwrap().contains("Restart Hermex"));
        let stale = hermes_agent_rs::operations::version_skew("1.1.2-p3-rs", Some("1.1.2-p2-rs"));
        assert!(!stale.swap_pending);
        assert!(stale.out_of_sync);
        assert!(stale.guidance().unwrap().contains("Reinstall or repair"));
    }

    #[test]
    fn profile_scope_matches_upstream_collection_rules() {
        use hermes_agent_rs::web_common::path_with_profile_scope;
        assert_eq!(
            path_with_profile_scope("/api/sessions", Some("work"), Some("GET")),
            "/api/sessions?profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/config?include_defaults=false", Some("work"), Some("GET")),
            "/api/config?include_defaults=false&profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions/search?q=hi&profile=other", Some("work"), Some("GET")),
            "/api/sessions/search?q=hi&profile=other"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/work", Some("default"), Some("GET")),
            "/api/profiles/work"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/sessions", Some("work"), Some("GET")),
            "/api/profiles/sessions?profile=work"
        );
        assert_eq!(
            path_with_profile_scope(
                "/api/profiles/sessions/sidebar?recents_profile=all",
                Some("work"),
                Some("GET")
            ),
            "/api/profiles/sessions/sidebar?recents_profile=all&profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/sessions/abc", Some("work"), Some("GET")),
            "/api/profiles/sessions/abc"
        );
        // `sessions/active` is not a profile collection route (only `/api/profiles/active` and
        // `/api/profiles/sessions[/sidebar|/pull-requests]`); it passes through unscoped.
        assert_eq!(
            path_with_profile_scope("/api/profiles/sessions/active", Some("work"), Some("GET")),
            "/api/profiles/sessions/active"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/active", Some("work"), Some("GET")),
            "/api/profiles/active?profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/import", Some("work"), Some("POST")),
            "/api/profiles/import?profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/import", Some("work"), Some("GET")),
            "/api/profiles/import"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions", None, Some("GET")),
            "/api/sessions"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions", Some("  "), Some("GET")),
            "/api/sessions"
        );
    }

    #[test]
    fn requested_profile_reads_string_and_object_payloads() {
        assert_eq!(requested_profile(&json!("work")), Some("work".into()));
        assert_eq!(
            requested_profile(&json!({"profile": " murphy "})),
            Some("murphy".into())
        );
        assert_eq!(requested_profile(&json!({"profile": ""})), None);
        assert_eq!(requested_profile(&Value::Null), None);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    hermes_agent_rs::brand::bridge_env_aliases();
    // A second launch hands its deep link to the running instance and exits.
    if matches!(instance::acquire(), instance::InstanceRole::Forwarded) {
        return;
    }
    // Start the embedded Hermex services before the window loads so the renderer can connect
    // immediately. A failure is recorded and surfaced to the bridge (connection calls error).
    if let Err(error) = backend() {
        health::append_log("backend", &format!("backend startup failed: {error}"));
    }
    tauri::Builder::default()
        .setup(|app| {
            use tauri::Manager;
            events::set_emitter(app.handle().clone());
            instance::set_app(app.handle().clone());
            instance::register_protocol();
            instance::deliver_initial_deep_link();
            if let Some(window) = app.get_webview_window("main") {
                fit_window_to_work_area(&window);
                // Harness runs create the window hidden (tauri.conf.json visible=false) and never
                // show or focus it, so automated CDP checks cannot cover or steal focus from an
                // operator's own Hermex window.
                if std::env::var_os("HERMEX_HARNESS_HIDDEN").is_none() {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
                let tracked = window.clone();
                window.on_window_event(move |event| match event {
                    tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::Moved(_)
                    | tauri::WindowEvent::Focused(_)
                    | tauri::WindowEvent::ScaleFactorChanged { .. } => {
                        events::push("window-state-changed", window_state_value(&tracked));
                    }
                    tauri::WindowEvent::CloseRequested { .. } => {
                        terminal::dispose_all();
                        remote::disconnect_all();
                    }
                    _ => {}
                });
            }
            health::start_watchdog(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![hermes_bridge])
        .run(tauri::generate_context!())
        .expect("error while running Hermex desktop");
}
