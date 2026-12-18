//! Hermex desktop shell (Tauri v2) library.
//!
//! Phase 1 scaffold: a single `hermes_bridge` command is the transport for the renderer's
//! `window.hermesDesktop` compatibility shim. Each upstream preload IPC channel gets a typed
//! handler here (or an explicit unsupported result) as the bridge port lands; see
//! `docs/DESKTOP-IPC-INVENTORY.md`.
use serde_json::{json, Value};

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

/// Transport for `window.hermesDesktop` bridge calls.
#[tauri::command]
fn hermes_bridge(channel: String, payload: Value) -> Result<Value, String> {
    match channel.as_str() {
        // Minimal bootstrap answer so the renderer can paint before the full connection manager
        // is ported. Real local gateway discovery/launch lands in L19-04.
        "hermes:connection" => Ok(json!({
            "mode": "local",
            "profile": "default",
            "baseUrl": "http://127.0.0.1:9120",
            "home": profile_home(),
        })),
        "hermes:app:version" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "backendVersion": hermes_agent_rs::operations::RELEASE_VERSION,
            "branding": "Hermes by Zeryn Agents",
            "singleBinary": true,
        })),
        "hermes:api" => Ok(json!({
            "hermesIpc": "not-found",
            "message": format!(
                "Hermex desktop backend API not wired yet: {}",
                payload.get("path").and_then(|value| value.as_str()).unwrap_or("")
            ),
        })),
        "hermes:log-error" => {
            let home = std::path::PathBuf::from(profile_home());
            let _ = std::fs::create_dir_all(&home);
            let log = home.join("desktop-bridge.log");
            let line = format!("{}\n", payload);
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                let _ = file.write_all(line.as_bytes());
            }
            Ok(json!({ "ok": true, "log": log.to_string_lossy() }))
        }
        _ => Err(format!(
            "HERMEX_DESKTOP_UNIMPLEMENTED: bridge channel '{channel}' payload={payload}"
        )),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![hermes_bridge])
        .run(tauri::generate_context!())
        .expect("error while running Hermex desktop");
}
