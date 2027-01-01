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

const HEARTBEAT_TICK: Duration = Duration::from_secs(2);
const BOOT_GRACE: Duration = Duration::from_secs(45);
const STATUS_LOG_EVERY: Duration = Duration::from_secs(300);
const MAX_STALL_RELOADS: u32 = 2;
const RELOAD_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
struct WatchdogDecision {
    message: String,
    reload: bool,
}

#[derive(Debug)]
struct HealthState {
    started: Instant,
    first_heartbeat: Option<Instant>,
    last_heartbeat: Option<Instant>,
    heartbeat_seq: u64,
    heartbeat_phase: String,
    reloads: u32,
    stalls: u32,
    last_status_log: Option<Instant>,
    last_reload: Option<Instant>,
    boot_timeout_logged: bool,
    stall_logged: bool,
    budget_logged: bool,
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
            stalls: 0,
            last_status_log: Some(now),
            last_reload: None,
            boot_timeout_logged: false,
            stall_logged: false,
            budget_logged: false,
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
    if let Ok(logger) = hermes_agent_rs::logging::init(&home) {
        let level = match kind {
            "watchdog" | "watchdog-status" | "remote" | "update" => {
                hermes_agent_rs::logging::LogLevel::Warn
            }
            "provider" | "backend" | "gateway" => hermes_agent_rs::logging::LogLevel::Error,
            _ => hermes_agent_rs::logging::LogLevel::Info,
        };
        let fields = vec![("kind", serde_json::json!(kind))];
        logger.log("desktop", level, message, &fields);
    }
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

fn heartbeat_at(state: &mut HealthState, now: Instant, phase: Option<&str>) {
    if state.first_heartbeat.is_none() {
        state.first_heartbeat = Some(now);
    }
    state.last_heartbeat = Some(now);
    state.heartbeat_seq = state.heartbeat_seq.saturating_add(1);
    state.stall_logged = false;
    state.budget_logged = false;
    if let Some(phase) = phase {
        state.heartbeat_phase = phase.chars().take(64).collect();
    }
}

pub fn heartbeat(payload: &Value) -> Value {
    let now = Instant::now();
    let mut state = health().lock().unwrap_or_else(|poison| poison.into_inner());
    heartbeat_at(
        &mut state,
        now,
        payload.get("phase").and_then(Value::as_str),
    );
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

fn evaluate(now: Instant, state: &mut HealthState, timeout: Duration) -> Option<WatchdogDecision> {
    // State-safe recovery: reload only after a positive stall (boot grace passed and a heartbeat
    // had been seen), never while the renderer reports hidden/background, never twice inside the
    // backoff window, and at most MAX_STALL_RELOADS per app session. A late heartbeat resets the
    // stall latch so the next genuine freeze can be handled. Boot timeouts stay diagnostics-only.
    if state.first_heartbeat.is_none() {
        let since_start = now.saturating_duration_since(state.started);
        if since_start < BOOT_GRACE || state.boot_timeout_logged {
            return None;
        }
        state.boot_timeout_logged = true;
        state.stalls = state.stalls.saturating_add(1);
        return Some(WatchdogDecision {
            message: format!(
                "renderer boot timeout: no heartbeat {}ms after start; diagnostics only (reload skipped during boot)",
                since_start.as_millis()
            ),
            reload: false,
        });
    }
    let age = now.saturating_duration_since(state.last_heartbeat.unwrap_or(now));
    if age < timeout {
        state.stall_logged = false;
        return None;
    }
    let newly_stalled = !state.stall_logged;
    if newly_stalled {
        state.stall_logged = true;
        state.stalls = state.stalls.saturating_add(1);
    }
    let hidden = state.heartbeat_phase == "hidden";
    let budget_left = state.reloads < MAX_STALL_RELOADS;
    let backoff_clear = state
        .last_reload
        .is_none_or(|at| now.saturating_duration_since(at) >= RELOAD_BACKOFF);
    if hidden {
        if !newly_stalled {
            return None;
        }
        return Some(WatchdogDecision {
            message: format!(
                "renderer heartbeat stalled {}ms (seq={}, phase={:?}); renderer hidden; reload skipped",
                age.as_millis(),
                state.heartbeat_seq,
                state.heartbeat_phase
            ),
            reload: false,
        });
    }
    if budget_left && backoff_clear {
        state.reloads = state.reloads.saturating_add(1);
        state.last_reload = Some(now);
        return Some(WatchdogDecision {
            message: format!(
                "renderer heartbeat stalled {}ms (seq={}, phase={:?}); reloading webview ({}/{})",
                age.as_millis(),
                state.heartbeat_seq,
                state.heartbeat_phase,
                state.reloads,
                MAX_STALL_RELOADS
            ),
            reload: true,
        });
    }
    if !budget_left && backoff_clear {
        if state.budget_logged {
            return None;
        }
        state.budget_logged = true;
        return Some(WatchdogDecision {
            message: format!(
                "renderer heartbeat stalled {}ms (seq={}, phase={:?}); reload budget exhausted ({}/{}); diagnostics only",
                age.as_millis(),
                state.heartbeat_seq,
                state.heartbeat_phase,
                state.reloads,
                MAX_STALL_RELOADS
            ),
            reload: false,
        });
    }
    if newly_stalled {
        return Some(WatchdogDecision {
            message: format!(
                "renderer heartbeat stalled {}ms (seq={}, phase={:?}); reload backoff active; diagnostics only",
                age.as_millis(),
                state.heartbeat_seq,
                state.heartbeat_phase
            ),
            reload: false,
        });
    }
    None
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
        if let Some(decision) = action {
            append_log("watchdog", &decision.message);
            if decision.reload {
                if let Some(window) = {
                    use tauri::Manager as _;
                    app.get_webview_window("main")
                } {
                    if let Err(error) = window.reload() {
                        append_log("watchdog", &format!("webview reload failed: {error}"));
                    }
                }
            }
            let state = health().lock().unwrap_or_else(|poison| poison.into_inner());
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
        let mut state = HealthState::new();
        let start = state.started;
        assert!(evaluate(start + Duration::from_secs(10), &mut state, timeout).is_none());
        let boot = evaluate(start + BOOT_GRACE, &mut state, timeout).expect("boot timeout");
        assert!(boot.message.contains("boot timeout"), "{}", boot.message);
        assert!(!boot.reload, "boot timeout must not reload");
        heartbeat_at(&mut state, start, Some("visible"));
        assert!(evaluate(start + Duration::from_secs(5), &mut state, timeout).is_none());
        let stall = evaluate(start + Duration::from_secs(30), &mut state, timeout).expect("stall");
        assert!(stall.message.contains("stalled"), "{}", stall.message);
        assert!(stall.reload, "positive visible stall reloads");
        assert_eq!(state.reloads, 1);
        // A second evaluation inside the backoff window neither logs nor reloads again.
        assert!(evaluate(start + Duration::from_secs(32), &mut state, timeout).is_none());
        assert!(evaluate(start + Duration::from_secs(60), &mut state, timeout).is_none());
        // Backoff expiry allows a second bounded reload even if no heartbeat arrived.
        let second = evaluate(
            start + Duration::from_secs(30) + RELOAD_BACKOFF,
            &mut state,
            timeout,
        )
        .expect("second stall");
        assert!(second.reload, "second reload inside budget");
        assert_eq!(state.reloads, 2);
        assert!(evaluate(start + Duration::from_secs(92), &mut state, timeout).is_none());
        let exhausted = evaluate(
            start + Duration::from_secs(30) + RELOAD_BACKOFF * 2,
            &mut state,
            timeout,
        )
        .expect("exhausted stall");
        assert!(!exhausted.reload, "reload budget caps recovery");
        assert!(
            exhausted.message.contains("budget exhausted"),
            "{}",
            exhausted.message
        );
        // A heartbeat resets both latches; another stall still cannot exceed the budget.
        heartbeat_at(
            &mut state,
            start + Duration::from_secs(200),
            Some("visible"),
        );
        assert!(evaluate(start + Duration::from_secs(201), &mut state, timeout).is_none());
        let later = evaluate(start + Duration::from_secs(230), &mut state, timeout)
            .expect("later stall");
        assert!(!later.reload);
        assert!(later.message.contains("budget exhausted"), "{}", later.message);
    }

    #[test]
    fn hidden_renderer_never_reloads_on_stall() {
        let timeout = Duration::from_secs(20);
        let mut state = HealthState::new();
        let start = state.started;
        heartbeat_at(&mut state, start, Some("hidden"));
        let stall = evaluate(start + Duration::from_secs(30), &mut state, timeout).expect("stall");
        assert!(!stall.reload, "hidden tab must not be reloaded");
        assert!(stall.message.contains("hidden"), "{}", stall.message);
        assert_eq!(state.reloads, 0);
    }

    #[test]
    fn heartbeat_marks_healthy_and_records_phase() {
        let _ = heartbeat(&json!({"phase": "visible"}));
        let value = status();
        assert_eq!(value["ok"], true);
        assert_eq!(value["healthy"], true);
    }
}
