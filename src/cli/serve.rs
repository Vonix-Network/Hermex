//! `hermex serve` — headless Hermex backend (REST + gateway WebSocket) for remote/desktop use.

use crate::error::AppError;
use crate::gateway::{GatewayConfig, GatewayProviderConfig, GatewayServer};
use crate::home::ProfileHome;
use crate::provider::runtime as provider_runtime;
use crate::web_server::{WebServer, WebServerConfig};
use clap::Args;
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::json;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Port for the headless web/gateway server (0 picks an ephemeral port)
    #[arg(long, default_value_t = 9119)]
    pub port: u16,
    /// Address to bind on (loopback only in this build)
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Disable authentication (accepted for compatibility; loopback only)
    #[arg(long)]
    pub insecure: bool,
    /// Skip building the Webapp bundle (accepted for compatibility)
    #[arg(long = "skip-build")]
    pub skip_build: bool,
    /// Run privately (isolated) without touching a shared gateway
    #[arg(long)]
    pub isolated: bool,
    /// Stop a background `hermex serve` started from this profile
    #[arg(long)]
    pub stop: bool,
    /// Report whether `hermex serve` is running for this profile
    #[arg(long)]
    pub status: bool,
    /// Read the startup access token from this file (SSH attach)
    #[arg(long = "ssh-session-token-file")]
    pub ssh_session_token_file: Option<PathBuf>,
    /// Owning desktop nonce (accepted for SSH attach ownership checks)
    #[arg(long = "ssh-owner-nonce")]
    pub ssh_owner_nonce: Option<String>,
    /// Print one JSON readiness line instead of the human banner (desktop SSH attach)
    #[arg(long, hide = true)]
    pub json: bool,
}

fn serve_state_path(home: &ProfileHome) -> PathBuf {
    home.home.join("serve.json")
}

fn read_state(home: &ProfileHome) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(serve_state_path(home)).ok()?;
    serde_json::from_str(&text).ok()
}

fn process_alive(pid: u64) -> bool {
    #[cfg(windows)]
    {
        let mut cmd = crate::util::hidden_command("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/NH"]);
        if let Ok(output) = cmd.output() {
            return String::from_utf8_lossy(&output.stdout).contains(&pid.to_string());
        }
        false
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

fn stop_serve(home: &ProfileHome) -> Result<String, AppError> {
    let state = read_state(home).ok_or_else(|| {
        AppError::InvalidInput("Hermex is not running in serve mode for this profile.".into())
    })?;
    let pid = state
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if pid == 0 || !process_alive(pid) {
        let _ = std::fs::remove_file(serve_state_path(home));
        return Ok("No running Hermex serve process was found (stale state removed).\n".to_owned());
    }
    #[cfg(windows)]
    {
        let status = crate::util::hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()
            .map_err(AppError::Io)?;
        if !status.status.success() {
            return Err(AppError::InvalidInput(format!(
                "failed to stop serve pid {pid}: {}",
                String::from_utf8_lossy(&status.stderr).trim()
            )));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
    let _ = std::fs::remove_file(serve_state_path(home));
    Ok(format!("Stopped Hermex serve (pid {pid}).\n"))
}

fn status_serve(home: &ProfileHome) -> Result<String, AppError> {
    let Some(state) = read_state(home) else {
        return Ok("Hermex serve is not running for this profile.\n".to_owned());
    };
    let pid = state
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if pid == 0 || !process_alive(pid) {
        let _ = std::fs::remove_file(serve_state_path(home));
        return Ok("Hermex serve is not running for this profile.\n".to_owned());
    }
    let host = state
        .get("host")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("127.0.0.1");
    let port = state
        .get("web_port")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let gateway_port = state
        .get("gateway_port")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    Ok(format!(
        "Hermex serve is running (pid {pid}).\nWeb API: http://{host}:{port}\nGateway WS: ws://127.0.0.1:{gateway_port}/api/ws\n"
    ))
}

fn generate_token() -> String {
    use base64::Engine as _;
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn gateway_provider_for(home: &ProfileHome) -> Option<GatewayProviderConfig> {
    let route = crate::web_server::configured_provider_route(home)?;
    let base_url = route.base_url.clone()?;
    if base_url.trim().is_empty() || route.model.trim().is_empty() {
        return None;
    }
    let canonical = provider_runtime::canonical_provider(&route.provider);
    let named_custom = crate::custom_endpoints::provider_entry(home, &route.provider).is_some();
    let keyless_ok = named_custom
        || matches!(
            canonical.as_str(),
            "custom" | "ollama" | "ollama-cloud" | "lmstudio" | "vertex" | "bedrock"
        );
    let api_key = match provider_runtime::resolve_auth(home, &canonical, &base_url) {
        Ok((key, _)) => key,
        Err(_) if keyless_ok => None,
        Err(_) => return None,
    };
    if !keyless_ok && api_key.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return None;
    }
    Some(
        GatewayProviderConfig::new(base_url, route.model)
            .with_api_key(api_key)
            .with_provider(route.provider.clone())
            .with_profile_home(home.clone())
            .with_timeouts(Duration::from_secs(30), Duration::from_secs(300)),
    )
}

pub fn serve_command(home: &ProfileHome, args: ServeArgs) -> Result<String, AppError> {
    if args.stop {
        return stop_serve(home);
    }
    if args.status {
        return status_serve(home);
    }
    let host: IpAddr = args
        .host
        .parse()
        .map_err(|_| AppError::InvalidInput(format!("invalid --host address: {}", args.host)))?;
    if !host.is_loopback() {
        return Err(AppError::InvalidInput(
            "hermex serve binds loopback only in this build (use 127.0.0.1 or ::1)".into(),
        ));
    }
    let web_port = if args.port == 0 { 0 } else { args.port };
    let web_addr = SocketAddr::new(host, web_port);
    let token = match args.ssh_session_token_file.as_ref() {
        Some(path) => {
            let value = std::fs::read_to_string(path)?;
            let trimmed = value.trim().to_owned();
            if trimmed.is_empty() {
                return Err(AppError::InvalidInput(
                    "--ssh-session-token-file is empty".into(),
                ));
            }
            trimmed
        }
        None => generate_token(),
    };
    home.ensure()?;
    let gw_dir = home.home.join("serve-gateway");
    std::fs::create_dir_all(&gw_dir)?;
    let gw_config = GatewayConfig {
        bind_addr: "127.0.0.1:0".parse().expect("loopback ephemeral address"),
        instance_id: "hermex-serve".to_owned(),
        profile_id: home.name.clone(),
        profile_home: home.home.clone(),
        control_socket_path: gw_dir.join("control.sock"),
        control_pointer_path: gw_dir.join("control.path"),
        readiness_path: gw_dir.join("readiness.json"),
        provider: gateway_provider_for(home),
    };
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::Gateway(format!("runtime initialization failed: {error}")))?;
    let result = runtime.block_on(async move {
        let gateway = GatewayServer::new(gw_config)
            .bind()
            .await
            .map_err(|error| AppError::Gateway(error.to_string()))?;
        let gateway_addr = gateway
            .local_addr()
            .map_err(|error| AppError::Gateway(error.to_string()))?;
        let tickets = gateway.ticket_store();
        let mut web_config = WebServerConfig::new(home.clone());
        web_config.bind_addr = web_addr;
        web_config.token = Some(token.clone());
        if args.json {
            web_config.quiet_startup = true;
        }
        let _ = args.insecure;
        web_config.remote_tickets = Some(tickets);
        let web = WebServer::new(web_config);
        let web_runtime = web
            .bind()
            .await
            .map_err(|error| AppError::Gateway(error.to_string()))?;
        let web_addr = web_runtime.local_addr();
        let readiness = json!({
            "pid": std::process::id(),
            "host": web_addr.ip().to_string(),
            "web_port": web_addr.port(),
            "gateway_port": gateway_addr.port(),
            "profile": home.name,
            "version": crate::operations::build_version(),
            "token": token,
            "started_at": chrono::Utc::now().to_rfc3339(),
        });
        let mut persisted = readiness.clone();
        if let Some(object) = persisted.as_object_mut() {
            object.remove("token");
        }
        let _ = crate::cli::atomic_text_write(&serve_state_path(home), &persisted.to_string());
        if args.json {
            println!("{}", readiness);
        } else {
            println!(
                "Hermex serve listening on http://{} (profile {}); access token: {}",
                web_addr, home.name, token
            );
            println!("Gateway WebSocket: ws://{}/api/ws", gateway_addr);
        }
        let _ = std::io::stdout().flush();
        tokio::select! {
            outcome = web_runtime.run() => {
                let _ = std::fs::remove_file(serve_state_path(home));
                outcome.map_err(|error| AppError::Gateway(error.to_string()))?;
            }
            outcome = gateway.run_until_loopback(std::future::pending::<()>()) => {
                let _ = std::fs::remove_file(serve_state_path(home));
                outcome.map_err(|error| AppError::Gateway(error.to_string()))?;
            }
            _ = tokio::signal::ctrl_c() => {
                let _ = std::fs::remove_file(serve_state_path(home));
            }
        }
        Ok::<(), AppError>(())
    });
    result?;
    Ok(String::new())
}
