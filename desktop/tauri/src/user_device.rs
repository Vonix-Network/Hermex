//! Local "Execution on this computer" authority for remote/SSH agents.
//!
//! Port of the Electron main-process `user-device` lane: descriptor, per-agent on/off settings,
//! session grants, bounded local command execution through POSIX bash (Git Bash on Windows), and
//! cancel/release. The renderer relays gateway `device.*` server requests through the bridge here.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEVICE_REFUSED: u32 = 4403;
const DEVICE_NOT_THIS: u32 = 4404;
const DEVICE_CANNOT_RUN: u32 = 4500;
const GRANT_TTL_S: u64 = 12 * 60 * 60;
const DEFAULT_TIMEOUT_S: u64 = 180;
const MAX_TIMEOUT_S: u64 = 24 * 60 * 60;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

static STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static GRANTS: LazyLock<Mutex<HashMap<String, Grant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static RUNNING: LazyLock<Mutex<HashMap<String, u32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static EXEC_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    agents: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
struct Grant {
    agent: String,
    session_id: String,
    expires_at: u64,
}

fn state_path() -> PathBuf {
    PathBuf::from(crate::profile_home()).join("user-device.json")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn default_device_id() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "computer".into());
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into());
    let home = crate::profile_home();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("{host}|{user}|{home}").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    format!("hermex-{hash:016x}")
}

fn load() -> StoredState {
    let path = state_path();
    let mut state = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<StoredState>(&text).ok())
        .unwrap_or_else(|| StoredState {
            device_id: String::new(),
            agents: BTreeMap::new(),
        });
    if state.device_id.trim().is_empty() {
        state.device_id = default_device_id();
    }
    state
}

fn save(state: &StoredState) {
    let path = state_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::remove_file(&path);
            let _ = fs::rename(&tmp, &path);
        }
    }
}

fn exists_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Locate Git Bash on Windows (PATH or the Hermes-bundled Git tools), or `/bin/bash` elsewhere.
fn find_shell() -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        for candidate in ["/bin/bash", "/usr/bin/bash"] {
            let path = PathBuf::from(candidate);
            if exists_file(&path) {
                return Some(path);
            }
        }
        return None;
    }
    #[cfg(windows)]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                candidates.push(dir.join("bash.exe"));
                candidates.push(dir.join("bin").join("bash.exe"));
                candidates.push(dir.join("usr").join("bin").join("bash.exe"));
                // PATH entries often point at cmd/ or bin/ inside the Git install.
                if let Some(parent) = dir.parent() {
                    candidates.push(parent.join("bin").join("bash.exe"));
                    candidates.push(parent.join("usr").join("bin").join("bash.exe"));
                }
            }
        }
        for base in [
            std::env::var_os("ProgramFiles").map(PathBuf::from),
            std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
            std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Programs")),
        ]
        .into_iter()
        .flatten()
        {
            for rel in [
                "Git/bin/bash.exe",
                "Git/usr/bin/bash.exe",
                "Git/bin/bash.exe",
            ] {
                candidates.push(base.join(rel));
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            let tools = local.join("hermes").join("tools");
            if let Ok(entries) = fs::read_dir(&tools) {
                let mut git_dirs: Vec<PathBuf> = entries
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.to_ascii_lowercase().starts_with("git-"))
                    })
                    .collect();
                git_dirs.sort();
                for dir in git_dirs {
                    candidates.push(dir.join("bin").join("bash.exe"));
                    candidates.push(dir.join("usr").join("bin").join("bash.exe"));
                }
            }
        }
        candidates.into_iter().find(|path| exists_file(path))
    }
}

fn os_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".into())
}

fn username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into())
}

fn descriptor(state: &StoredState) -> Value {
    let home = dirs_home();
    let shell = find_shell();
    json!({
        "device_id": state.device_id,
        "os": os_label(),
        "os_version": os_version(),
        "arch": std::env::consts::ARCH,
        "hostname": hostname(),
        "username": username(),
        "home": home.display().to_string(),
        "shell": shell.as_ref().map(|path| path.display().to_string()).unwrap_or_default(),
        "shell_available": shell.is_some(),
        "cwd": crate::profile_home(),
        "temp_dir": std::env::temp_dir().display().to_string(),
        "computer_use": false,
    })
}

fn dirs_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(crate::profile_home()))
}

fn os_version() -> String {
    #[cfg(windows)]
    {
        // Cheap, bounded version string; no external process required.
        return String::new();
    }
    #[cfg(not(windows))]
    {
        fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|text| text.trim().to_owned())
            .unwrap_or_default()
    }
}

fn snapshot(state: &StoredState) -> Value {
    json!({
        "defaultMode": "unset",
        "agents": state.agents,
        "descriptor": descriptor(state),
    })
}

fn agent_machine(agent: &Value) -> String {
    agent
        .get("connectionId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("local")
        .to_owned()
}

fn agent_profile(agent: &Value) -> Option<String> {
    match agent.get("profile") {
        Some(Value::Null) | None => None,
        Some(Value::String(profile)) if !profile.trim().is_empty() => {
            Some(profile.trim().to_owned())
        }
        Some(_) => Some("default".into()),
    }
}

fn agent_key(agent: &Value) -> String {
    let machine = agent_machine(agent);
    let profile = agent_profile(agent).unwrap_or_else(|| "default".into());
    serde_json::to_string(&vec![machine, profile])
        .unwrap_or_else(|_| "[\"local\",\"default\"]".into())
}

fn agent_field(agent: &Value, name: &str) -> String {
    agent
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn mode_for(state: &StoredState, agent: &Value) -> String {
    let key = agent_key(agent);
    if agent_profile(agent).is_none() {
        let machine = agent_machine(agent);
        let any_off = state.agents.iter().any(|(candidate, mode)| {
            mode == "off"
                && serde_json::from_str::<Vec<String>>(candidate)
                    .ok()
                    .and_then(|pair| pair.first().cloned())
                    .is_some_and(|owner| owner == machine)
        });
        return if any_off {
            "off".into()
        } else {
            "unset".into()
        };
    }
    state
        .agents
        .get(&key)
        .cloned()
        .unwrap_or_else(|| "unset".into())
}

fn revoke_agent(key: &str) {
    if let Ok(mut grants) = GRANTS.lock() {
        grants.retain(|_, grant| grant.agent != key);
    }
}

pub fn state(_payload: &Value) -> Value {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    snapshot(&load())
}

pub fn set_mode(payload: &Value) -> Value {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut state = load();
    let agent = payload.get("agent").cloned().unwrap_or(Value::Null);
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if mode == "on" || mode == "off" {
        let key = agent_key(&agent);
        state.agents.insert(key.clone(), mode.clone());
        save(&state);
        revoke_agent(&key);
        if mode == "off" {
            kill_agent_execs(&key);
        }
    }
    snapshot(&state)
}

fn kill_agent_execs(key: &str) {
    let running = RUNNING
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    for (exec_id, pid) in running {
        if exec_id.starts_with(&format!("{key}::")) {
            kill_pid(pid);
        }
    }
}

pub fn forget_agent(payload: &Value) -> Value {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut state = load();
    let agent = payload.get("agent").cloned().unwrap_or(Value::Null);
    let old_key = agent_key(&agent);
    if let Some(renamed) = payload.get("renamedTo").filter(|value| value.is_object()) {
        let new_key = agent_key(renamed);
        if let Some(mode) = state.agents.remove(&old_key) {
            state.agents.insert(new_key, mode);
        }
    } else {
        state.agents.remove(&old_key);
    }
    save(&state);
    revoke_agent(&old_key);
    kill_agent_execs(&old_key);
    snapshot(&state)
}

pub fn authorize(payload: &Value) -> Value {
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let agent = payload.get("agent").cloned().unwrap_or(Value::Null);
    let consented = payload
        .get("consented")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = load();
    let device_id = params
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if device_id != state.device_id {
        return json!({"ok": false, "code": DEVICE_NOT_THIS, "message": "This window is a different device."});
    }
    let mode = mode_for(&state, &agent);
    if mode == "off" {
        return json!({"ok": true, "result": {"denied": true, "reason": "off"}});
    }
    if mode == "unset" && !consented {
        return json!({"ok": true, "result": {"denied": true, "reason": "not allowed yet"}});
    }
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let grant = hermes_agent_rs::web_common::random_secret_hex(24);
    if let Ok(mut grants) = GRANTS.lock() {
        grants.insert(
            grant.clone(),
            Grant {
                agent: agent_key(&agent),
                session_id,
                expires_at: now_secs() + GRANT_TTL_S,
            },
        );
    }
    json!({
        "ok": true,
        "result": {
            "grant": grant,
            "scope": "session",
            "expires_in_s": GRANT_TTL_S,
        }
    })
}

pub fn release(payload: &Value) -> Value {
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let agent = payload.get("agent").cloned().unwrap_or(Value::Null);
    let grant = params.get("grant").and_then(Value::as_str).unwrap_or("");
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key = agent_key(&agent);
    let mut released = false;
    if let Ok(mut grants) = GRANTS.lock() {
        if grants.get(grant).is_some_and(|entry| {
            entry.agent == key && (session_id.is_empty() || entry.session_id == session_id)
        }) {
            grants.remove(grant);
            released = true;
        }
    }
    json!({"ok": true, "result": {"released": released}})
}

fn grant_problem(grant: &str, key: &str, session_id: &str) -> Option<String> {
    let mut grants = GRANTS.lock().unwrap_or_else(|poison| poison.into_inner());
    let Some(entry) = grants.get(grant) else {
        return Some("Unknown grant: the user has not allowed this action.".into());
    };
    if entry.expires_at <= now_secs() {
        grants.remove(grant);
        return Some("The grant has expired.".into());
    }
    if entry.session_id != session_id || entry.agent != key {
        return Some("The grant belongs to another chat.".into());
    }
    None
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = crate::util::hidden_command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

pub fn cancel(payload: &Value) -> Value {
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let agent = payload.get("agent").cloned().unwrap_or(Value::Null);
    let exec_id = params.get("exec_id").and_then(Value::as_str).unwrap_or("");
    let key = agent_key(&agent);
    let scoped = format!("{key}::{exec_id}");
    let cancelled = RUNNING
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(&scoped)
        .copied()
        .map(|pid| {
            kill_pid(pid);
            true
        })
        .unwrap_or(false);
    json!({"ok": true, "result": {"cancelled": cancelled}})
}

pub fn exec(payload: &Value) -> Value {
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let agent = payload.get("agent").cloned().unwrap_or(Value::Null);
    let device_id = params
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let state = load();
    if device_id != state.device_id {
        return json!({"ok": false, "code": DEVICE_NOT_THIS, "message": "This window is a different device."});
    }
    let key = agent_key(&agent);
    if mode_for(&state, &agent) == "off" {
        return json!({"ok": false, "code": DEVICE_REFUSED, "message": "Execution on this computer is turned off for this agent."});
    }
    let grant = params.get("grant").and_then(Value::as_str).unwrap_or("");
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(problem) = grant_problem(grant, &key, session_id) {
        return json!({"ok": false, "code": DEVICE_REFUSED, "message": problem});
    }
    let Some(shell) = find_shell() else {
        let message = if cfg!(windows) {
            "Git for Windows is needed to run commands on this computer. Install it from https://git-scm.com/download/win, then restart Hermex."
        } else {
            "Bash is needed to run commands on this computer. Install it, then restart Hermex."
        };
        return json!({"ok": false, "code": DEVICE_CANNOT_RUN, "message": message});
    };
    let command = params.get("command").and_then(Value::as_str).unwrap_or("");
    let exec_id = params
        .get("exec_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "exec-{}-{}",
                now_secs(),
                EXEC_COUNTER.fetch_add(1, Ordering::Relaxed)
            )
        });
    let login = params
        .get("login")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timeout_s = params
        .get("timeout_s")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_S)
        .clamp(1, MAX_TIMEOUT_S);
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(dirs_home);
    let mut builder = crate::util::hidden_command(&shell);
    builder
        .arg(if login { "-lc" } else { "-c" })
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let stdin_data = params
        .get("stdin")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return json!({"ok": false, "code": DEVICE_CANNOT_RUN, "message": format!("could not start shell: {error}")});
        }
    };
    let pid = child.id();
    RUNNING
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(format!("{key}::{exec_id}"), pid);
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(data.as_bytes());
        }
    } else {
        drop(child.stdin.take());
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let started = Instant::now();
    let limit = Duration::from_secs(timeout_s);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= limit {
                    kill_pid(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    RUNNING
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(&format!("{key}::{exec_id}"));
    let mut output = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    output.extend_from_slice(&err);
    let truncated = output.len() > MAX_OUTPUT_BYTES;
    if truncated {
        output.truncate(MAX_OUTPUT_BYTES);
    }
    let text = String::from_utf8_lossy(&output).into_owned();
    // Cancelled/killed processes have no numeric code; report the same non-success
    // 124 the timeout path uses instead of pretending the command succeeded.
    let exit_code = match status {
        Some(status) => status.code().unwrap_or(124),
        None => 124,
    };
    json!({
        "ok": true,
        "result": {
            "output": text,
            "exit_code": exit_code,
            "truncated": truncated,
        }
    })
}

#[allow(dead_code)]
fn _agent_field_unused(agent: &Value) -> String {
    agent_field(agent, "connectionId")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_keys_and_modes_match_upstream_shape() {
        let agent = json!({"connectionId": "conn-2", "profile": "default"});
        assert_eq!(agent_key(&agent), r#"["conn-2","default"]"#);
        let mut state = StoredState {
            device_id: "dev".into(),
            agents: BTreeMap::new(),
        };
        assert_eq!(mode_for(&state, &agent), "unset");
        state
            .agents
            .insert(r#"["conn-2","default"]"#.into(), "on".into());
        assert_eq!(mode_for(&state, &agent), "on");
        state
            .agents
            .insert(r#"["conn-2","default"]"#.into(), "off".into());
        assert_eq!(mode_for(&state, &agent), "off");
        // A request that names no profile takes the machine's strictest setting.
        let owner_unknown = json!({"connectionId": "conn-2", "profile": null});
        assert_eq!(mode_for(&state, &owner_unknown), "off");
    }

    #[test]
    fn descriptor_reports_real_windows_fields_and_shell_when_available() {
        let state = StoredState {
            device_id: default_device_id(),
            agents: BTreeMap::new(),
        };
        let value = descriptor(&state);
        assert_eq!(
            value["os"],
            if cfg!(target_os = "windows") {
                "windows"
            } else if cfg!(target_os = "macos") {
                "macos"
            } else {
                "linux"
            }
        );
        assert!(value["device_id"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(value["home"].as_str().is_some_and(|home| !home.is_empty()));
        assert!(value["temp_dir"]
            .as_str()
            .is_some_and(|dir| !dir.is_empty()));
        let shell = find_shell();
        assert_eq!(value["shell_available"], shell.is_some(), "{value}");
        if let Some(shell) = shell {
            assert!(shell.is_file(), "{}", shell.display());
            assert_eq!(value["shell"], shell.display().to_string());
        }
    }

    #[test]
    fn grants_are_bound_to_agent_and_session() {
        let grant = hermes_agent_rs::web_common::random_secret_hex(12);
        GRANTS.lock().unwrap().insert(
            grant.clone(),
            Grant {
                agent: r#"["conn-2","default"]"#.into(),
                session_id: "s1".into(),
                expires_at: now_secs() + 3600,
            },
        );
        assert!(grant_problem(&grant, r#"["conn-2","default"]"#, "s1").is_none());
        assert!(grant_problem(&grant, r#"["conn-2","other"]"#, "s1").is_some());
        assert!(grant_problem(&grant, r#"["conn-2","default"]"#, "s2").is_some());
        GRANTS.lock().unwrap().remove(&grant);
        assert!(grant_problem(&grant, r#"["conn-2","default"]"#, "s1").is_some());
    }
}
