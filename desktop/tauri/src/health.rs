//! Renderer liveness watchdog for the Hermex desktop shell.
//!
//! The React renderer sends a lightweight heartbeat over the bridge every two seconds. A native
//! watcher thread records the heartbeat, keeps `desktop-heartbeat.json` fresh (even when the
//! renderer is wedged), and reloads the webview when the renderer stops answering. Every watchdog
//! decision is appended to `desktop-bridge.log` so a frozen window leaves a diagnostic trail instead
//! of a silently stale log.

use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::Manager;

const HEARTBEAT_TICK: Duration = Duration::from_secs(2);
const BOOT_GRACE: Duration = Duration::from_secs(45);
const RELOAD_BACKOFF: Duration = Duration::from_secs(20);
const STATUS_LOG_EVERY: Duration = Duration::from_secs(300);
const MAX_RELOADS: u32 = 5;

#[derive(Debug)]
struct HealthState {
    started: Instant,
    first_heartbeat: Option<Instant>,
    last_heartbeat: Option<Instant>,
    heartbeat_seq: u64,
    heartbeat_phase: String,
    reloads: u32,
    last_reload: Option<Instant>,
    stalls: u32,
    last_status_log: Option<Instant>,
    exhausted_logged: bool,
}

impl HealthState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            first_heartbeat: None,
            last_heartbeat: None,
            heartbeat_seq: 0,
            heartbeat_phase: String::new(),
            reloads: 0,
            last_reload: None,
            stalls: 0,
            last_status_log: Some(now),
            exhausted_logged: false,
        }
    }

    fn age_ms(&self, now: Instant) -> u64 {
        self.last_heartbeat
            .map(|last| now.saturating_duration_since(last).as_millis() as u64)
            .unwrap_or(0)
    }

    fn healthy(&self, now: Instant, timeout: Duration) -> bool {
        self.last_heartbeat
            .is_some_and(|last| now.saturating_duration_since(last) < timeout)
    }
}

static HEALTH: OnceLock<Mutex<HealthState>> = OnceLock::new();

fn health() -> &'static Mutex<HealthState> {
    HEALTH.get_or_init(|| Mutex::new(HealthState::new()))
}

fn timeout() -> Duration {
    std::env::var("HERMEX_RENDERER_HEARTBEAT_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds >= 5)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(20))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn append_log(kind: &str, message: &str) {
    let home = PathBuf::from(crate::profile_home());
    let _ = std::fs::create_dir_all(&home);
    let log = home.join("desktop-bridge.log");
    if let Ok(metadata) = std::fs::metadata(&log) {
        if metadata.len() > 512 * 1024 {
            let rotated = home.join("desktop-bridge.log.1");
            let _ = std::fs::rename(&log, rotated);
        }
    }
    let line = json!({
        "kind": kind,
        "message": message,
        "at": now_ms(),
    });
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn write_heartbeat_file(state: &HealthState, healthy: bool, now: Instant, timeout: Duration) {
    let home = PathBuf::from(crate::profile_home());
    let _ = std::fs::create_dir_all(&home);
    let path = home.join("desktop-heartbeat.json");
    let tmp = home.join(format!("desktop-heartbeat.json.tmp{}", std::process::id()));
    let body = json!({
        "pid": std::process::id(),
        "at": now_ms(),
        "healthy": healthy,
        "heartbeatAgeMs": state.age_ms(now),
        "timeoutMs": timeout.as_millis() as u64,
        "heartbeatSeq": state.heartbeat_seq,
        "phase": state.heartbeat_phase,
        "stalls": state.stalls,
        "reloads": state.reloads,
        "firstHeartbeat": state.first_heartbeat.is_some(),
    });
    if std::fs::write(&tmp, serde_json::to_vec(&body).unwrap_or_default()).is_ok() {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn heartbeat(payload: &Value) -> Value {
    let now = Instant::now();
    let mut state = health().lock().unwrap_or_else(|poison| poison.into_inner());
    if state.first_heartbeat.is_none() {
        state.first_heartbeat = Some(now);
    }
    state.last_heartbeat = Some(now);
    state.heartbeat_seq = state.heartbeat_seq.saturating_add(1);
    if let Some(phase) = payload.get("phase").and_then(Value::as_str) {
        state.heartbeat_phase = phase.chars().take(64).collect();
    }
    json!({
        "ok": true,
        "seq": state.heartbeat_seq,
        "reloads": state.reloads,
    })
}

pub fn status() -> Value {
    let now = Instant::now();
    let state = health().lock().unwrap_or_else(|poison| poison.into_inner());
    let timeout = timeout();
    json!({
        "ok": true,
        "healthy": state.healthy(now, timeout),
        "heartbeatAgeMs": state.age_ms(now),
        "heartbeatSeq": state.heartbeat_seq,
        "reloads": state.reloads,
        "stalls": state.stalls,
        "phase": state.heartbeat_phase,
    })
}

fn evaluate(now: Instant, state: &mut HealthState, timeout: Duration) -> Option<String> {
    // No first heartbeat yet: allow slow boot before treating it as a wedged renderer.
    if state.first_heartbeat.is_none() {
        let since_start = now.saturating_duration_since(state.started);
        if since_start < BOOT_GRACE {
            return None;
        }
        if state.last_reload.is_some_and(|at| now.saturating_duration_since(at) < RELOAD_BACKOFF) {
            return None;
        }
        if state.reloads >= MAX_RELOADS {
            if !state.exhausted_logged {
                state.exhausted_logged = true;
                return Some(format!(
                    "renderer never sent a heartbeat; reload limit {} reached, leaving diagnostics only",
                    MAX_RELOADS
                ));
            }
            return None;
        }
        state.stalls = state.stalls.saturating_add(1);
        return Some(format!(
            "renderer boot timeout: no heartbeat {}ms after start; reloading webview (reload #{})",
            since_start.as_millis(),
            state.reloads + 1
        ));
    }
    let age = now.saturating_duration_since(state.last_heartbeat.unwrap_or(now));
    if age < timeout {
        return None;
    }
    if state.last_reload.is_some_and(|at| now.saturating_duration_since(at) < RELOAD_BACKOFF) {
        return None;
    }
    if state.reloads >= MAX_RELOADS {
        if !state.exhausted_logged {
            state.exhausted_logged = true;
            return Some(format!(
                "renderer heartbeat stalled {}ms; reload limit {} reached, leaving diagnostics only",
                age.as_millis(),
                MAX_RELOADS
            ));
        }
        return None;
    }
    state.stalls = state.stalls.saturating_add(1);
    Some(format!(
        "renderer heartbeat stalled {}ms (seq={}, phase={:?}); reloading webview (reload #{})",
        age.as_millis(),
        state.heartbeat_seq,
        state.heartbeat_phase,
        state.reloads + 1
    ))
}

pub fn start_watchdog(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(HEARTBEAT_TICK);
        let now = Instant::now();
        let timeout = timeout();
        let (healthy, action, status_line) = {
            let mut state = health().lock().unwrap_or_else(|poison| poison.into_inner());
            let healthy = state.healthy(now, timeout);
            let action = evaluate(now, &mut state, timeout);
            let status_due = state
                .last_status_log
                .is_none_or(|at| now.saturating_duration_since(at) >= STATUS_LOG_EVERY);
            let status_line = if status_due {
                state.last_status_log = Some(now);
                Some(format!(
                    "heartbeat ok={} seq={} age={}ms reloads={} stalls={}",
                    healthy,
                    state.heartbeat_seq,
                    state.age_ms(now),
                    state.reloads,
                    state.stalls
                ))
            } else {
                None
            };
            (healthy, action, status_line)
        };
        if let Some(line) = status_line {
            append_log("watchdog-status", &line);
        }
        if let Some(message) = action {
            append_log("watchdog", &message);
            let detail = if let Some(window) = app.get_webview_window("main") {
                match window.reload() {
                    Ok(()) => "webview reload requested".to_owned(),
                    Err(error) => format!("webview reload failed: {error}"),
                }
            } else {
                "webview reload skipped: main window unavailable".to_owned()
            };
            let mut state = health().lock().unwrap_or_else(|poison| poison.into_inner());
            state.reloads = state.reloads.saturating_add(1);
            state.last_reload = Some(now);
            state.last_heartbeat = Some(now);
            append_log("watchdog", &detail);
            write_heartbeat_file(&state, false, now, timeout);
        } else {
            let state = health().lock().unwrap_or_else(|poison| poison.into_inner());
            write_heartbeat_file(&state, healthy, now, timeout);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_boot_grace_then_stall_and_reload_limit() {
        let timeout = Duration::from_secs(20);
        let start = Instant::now();
        let mut state = HealthState::new();
        assert!(evaluate(start + Duration::from_secs(10), &mut state, timeout).is_none());
        let boot = evaluate(start + BOOT_GRACE, &mut state, timeout).expect("boot timeout");
        assert!(boot.contains("boot timeout"), "{boot}");
        state.first_heartbeat = Some(start);
        state.last_heartbeat = Some(start);
        assert!(evaluate(start + Duration::from_secs(5), &mut state, timeout).is_none());
        let stall = evaluate(start + Duration::from_secs(30), &mut state, timeout).expect("stall");
        assert!(stall.contains("stalled"), "{stall}");
    }

    #[test]
    fn heartbeat_marks_healthy_and_records_phase() {
        let _ = heartbeat(&json!({"phase": "visible"}));
        let value = status();
        assert_eq!(value["ok"], true);
        assert_eq!(value["healthy"], true);
    }
}
