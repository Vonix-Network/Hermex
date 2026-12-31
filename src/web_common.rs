//! Shared helpers for the desktop HTTP API route modules (`web_*.rs`).

use crate::home::ProfileHome;
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn detail(status: u16, message: impl Into<String>) -> Response {
    Response::json(status, &json!({"detail": message.into()}))
}

pub(crate) fn json_body(request: &Request) -> Result<Value, Response> {
    if request.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(&request.body).map_err(|_| detail(400, "Invalid JSON body"))
}

pub(crate) fn require_method(request: &Request, allow: &[&str]) -> Result<(), Response> {
    let matched = allow
        .iter()
        .any(|method| request.method == *method || (request.method == "HEAD" && *method == "GET"));
    if matched {
        Ok(())
    } else {
        Err(detail(
            405,
            format!("Method Not Allowed: {}", request.method),
        ))
    }
}

/// The profile the request targets: `?profile=` overrides the server's configured profile when
/// it names an existing profile home (or the default).
pub(crate) fn profile_for(home: &ProfileHome, request: &Request) -> Result<ProfileHome, Response> {
    let Some(name) = request.query_param("profile") else {
        return Ok(home.clone());
    };
    if name.is_empty() || name == home.name {
        return Ok(home.clone());
    }
    let profile = home
        .for_name(name)
        .map_err(|_| detail(404, format!("Unknown profile: {name}")))?;
    if !profile.home.is_dir() {
        return Err(detail(404, format!("Unknown profile: {name}")));
    }
    Ok(profile)
}

pub(crate) fn root_of(home: &ProfileHome) -> ProfileHome {
    ProfileHome {
        root: home.root.clone(),
        home: home.root.clone(),
        name: "default".to_owned(),
    }
}

/// The `/api/profiles/` suffix of *pathname* (trailing slashes dropped), or `""` for any other
/// path. Mirrors upstream `profileRouteSuffix` / the gateway's profile collection table.
pub fn profile_route_suffix(pathname: &str) -> &str {
    pathname
        .trim_end_matches('/')
        .strip_prefix("/api/profiles/")
        .unwrap_or("")
}

/// The `/api/profiles/<suffix>` collection route served by *method*, or null/None when the path
/// names a profile (or is not a `/api/profiles/` collection path at all). With `method = None`,
/// any listed suffix counts as its collection, matching upstream callers that only have a path.
pub fn profile_collection_route(pathname: &str, method: Option<&str>) -> Option<&'static str> {
    let suffix = profile_route_suffix(pathname);
    let allowed: &[&str] = match suffix {
        "active" => &["GET", "POST"],
        "import" => &["POST"],
        "projects/tree" => &["GET"],
        "sessions" => &["GET"],
        "sessions/pull-requests" => &["POST"],
        "sessions/sidebar" => &["GET"],
        _ => return None,
    };
    let Some(method) = method else {
        return Some(match suffix {
            "active" => "active",
            "import" => "import",
            "projects/tree" => "projects/tree",
            "sessions" => "sessions",
            "sessions/pull-requests" => "sessions/pull-requests",
            _ => "sessions/sidebar",
        });
    };
    if allowed
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(method.trim()))
    {
        Some(match suffix {
            "active" => "active",
            "import" => "import",
            "projects/tree" => "projects/tree",
            "sessions" => "sessions",
            "sessions/pull-requests" => "sessions/pull-requests",
            _ => "sessions/sidebar",
        })
    } else {
        None
    }
}

fn decode_query_key(key: &str) -> String {
    let bytes = key.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                if let Some(byte) = hex.and_then(|text| u8::from_str_radix(text, 16).ok()) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_has_profile(query: &str) -> bool {
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("");
        decode_query_key(key).eq_ignore_ascii_case("profile")
    })
}

fn percent_encode_profile(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Append the ambient profile to a local/shared-backend REST path, matching upstream
/// `pathWithProfileScope`: an explicit `profile` query or a profile-named `/api/profiles/<name>`
/// path is left alone; profile collection routes stay scopeable; an empty profile is a no-op.
pub fn path_with_profile_scope(path: &str, profile: Option<&str>, method: Option<&str>) -> String {
    let Some(profile) = profile.map(str::trim).filter(|value| !value.is_empty()) else {
        return path.to_owned();
    };
    if path.is_empty() {
        return path.to_owned();
    }
    let (without_fragment, fragment) = match path.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (path, None),
    };
    let (pathname, query) = match without_fragment.split_once('?') {
        Some((head, tail)) => (head, tail),
        None => (without_fragment, ""),
    };
    if query_has_profile(query)
        || (!profile_route_suffix(pathname).is_empty()
            && profile_collection_route(pathname, method).is_none())
    {
        return path.to_owned();
    }
    let mut scoped = String::with_capacity(without_fragment.len() + 16);
    scoped.push_str(pathname);
    scoped.push('?');
    if !query.is_empty() {
        scoped.push_str(query);
        scoped.push('&');
    }
    scoped.push_str("profile=");
    scoped.push_str(&percent_encode_profile(profile));
    if let Some(fragment) = fragment {
        scoped.push('#');
        scoped.push_str(fragment);
    }
    scoped
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Cryptographically random lowercase hex (OS CSPRNG) for secrets such as SSH
/// serve session tokens. Never use this for deterministic test ids.
pub fn random_secret_hex(bytes: usize) -> String {
    use rand::{rngs::OsRng, RngCore};
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn random_hex(bytes: usize) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut hasher = Sha256::new();
    hasher.update(now_ms().to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let digest = hasher.finalize();
    let full: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let need = bytes * 2;
    if full.len() >= need {
        full[..need].to_owned()
    } else {
        let mut out = full;
        while out.len() < need {
            let mut tail = Sha256::new();
            tail.update(out.as_bytes());
            out.push_str(
                &tail
                    .finalize()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
            );
        }
        out.truncate(need);
        out
    }
}

pub(crate) fn read_json_file(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

pub(crate) fn write_json_file(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    atomic_write_text(path, &format!("{text}\n")).map_err(|error| error.to_string())
}

pub(crate) fn atomic_write_text(path: &Path, text: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "path has no parent".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_file(&temp);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(text.as_bytes())
        .map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    fs::rename(&temp, path).map_err(|error| error.to_string())?;
    Ok(())
}

/// The user config layer (`home/config.yaml`) as JSON; absent file is `{}`.
pub(crate) fn config_file(home: &ProfileHome) -> Value {
    match crate::config::load_explicit(home, false) {
        Ok(value) => serde_json::to_value(value).unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    }
}

pub(crate) fn write_config_file(home: &ProfileHome, value: &Value) -> Result<(), String> {
    let yaml: serde_yaml::Value =
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    crate::config::atomic_write(&home.config_path(), &yaml).map_err(|error| error.to_string())
}

pub(crate) fn config_get<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    let mut cursor = config;
    for part in key.split('.') {
        cursor = cursor.get(part)?;
    }
    Some(cursor)
}

/// Set a dotted config key in the user config layer.
pub(crate) fn config_set(home: &ProfileHome, key: &str, value: Value) -> Result<(), String> {
    let mut config = config_file(home);
    if !config.is_object() {
        config = json!({});
    }
    let parts: Vec<&str> = key.split('.').collect();
    let (last, parents) = parts.split_last().expect("non-empty key");
    let mut cursor = &mut config;
    for part in parents {
        if !cursor.is_object() {
            *cursor = json!({});
        }
        let object = cursor.as_object_mut().expect("object");
        cursor = object
            .entry((*part).to_owned())
            .or_insert_with(|| json!({}));
    }
    if !cursor.is_object() {
        *cursor = json!({});
    }
    cursor
        .as_object_mut()
        .expect("object")
        .insert((*last).to_owned(), value);
    write_config_file(home, &config)
}

pub(crate) fn config_unset(home: &ProfileHome, key: &str) -> Result<(), String> {
    let mut config = config_file(home);
    let parts: Vec<&str> = key.split('.').collect();
    let (last, parents) = parts.split_last().expect("non-empty key");
    let mut cursor = &mut config;
    for part in parents {
        let Some(next) = cursor.get_mut(*part) else {
            return Ok(());
        };
        cursor = next;
    }
    if let Some(object) = cursor.as_object_mut() {
        object.remove(*last);
    }
    write_config_file(home, &config)
}

/// Read a `KEY=value` file (the profile `.env`) into an ordered map, preserving comments is not
/// needed for the routes that rewrite keys.
pub(crate) fn read_env_file(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            out.push((key.to_owned(), value.to_owned()));
        }
    }
    out
}

pub(crate) fn set_env_values(
    path: &Path,
    set: &[(String, String)],
    remove: &[String],
) -> Result<(), String> {
    let mut entries = read_env_file(path);
    for (key, value) in set {
        if let Some(existing) = entries.iter_mut().find(|(k, _)| k == key) {
            existing.1 = value.clone();
        } else {
            entries.push((key.clone(), value.clone()));
        }
    }
    entries.retain(|(key, _)| !remove.iter().any(|removed| removed == key));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text: String = entries
        .iter()
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect();
    atomic_write_text(path, &text).map_err(|error| error.to_string())
}

pub(crate) fn env_value(home: &ProfileHome, key: &str) -> Option<String> {
    read_env_file(&home.env_path())
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .or_else(|| std::env::var(key).ok())
}

/// Redact an API key the way the dashboard shows pool entries: `...` + last 6 for keys > 8 chars.
pub(crate) fn redact_key(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    if value.chars().count() <= 8 {
        "set".to_owned()
    } else {
        let tail: String = value
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("...{tail}")
    }
}

pub(crate) const ACTION_LOG_FILES: [(&str, &str); 15] = [
    ("gateway-restart", "gateway-restart.log"),
    ("gateway-start", "gateway-start.log"),
    ("gateway-stop", "gateway-stop.log"),
    ("gateway-migrate", "gateway-migrate.log"),
    ("hermes-update", "hermes-update.log"),
    ("doctor", "action-doctor.log"),
    ("security-audit", "action-security-audit.log"),
    ("backup", "action-backup.log"),
    ("import", "action-import.log"),
    ("checkpoints-prune", "action-checkpoints-prune.log"),
    ("skills-install", "action-skills-install.log"),
    ("skills-uninstall", "action-skills-uninstall.log"),
    ("skills-update", "action-skills-update.log"),
    ("curator-run", "action-curator-run.log"),
    ("prompt-size", "action-prompt-size.log"),
];

pub(crate) fn action_log_name(name: &str) -> Option<&'static str> {
    ACTION_LOG_FILES
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, file)| *file)
        .or_else(|| {
            matches!(
                name,
                "dump"
                    | "config-migrate"
                    | "debug-share"
                    | "tools-post-setup"
                    | "skills-install"
                    | "skills-uninstall"
            )
            .then(|| match name {
                "dump" => "action-dump.log",
                "config-migrate" => "action-config-migrate.log",
                "debug-share" => "action-debug-share.log",
                "tools-post-setup" => "action-tools-post-setup.log",
                _ => "action-skills.log",
            })
        })
}

pub(crate) fn action_log_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("logs")
}

pub(crate) fn action_log_path(home: &ProfileHome, name: &str) -> Option<PathBuf> {
    action_log_name(name).map(|file| action_log_dir(home).join(file))
}

/// Append a completed action's text to its dashboard log.
pub(crate) fn record_action_output(
    home: &ProfileHome,
    name: &str,
    text: &str,
    exit_code: i32,
) -> Result<PathBuf, String> {
    let path = action_log_path(home, name).ok_or_else(|| format!("Unknown action: {name}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| error.to_string())?;
    let _ = writeln!(file, "=== {name} started ===");
    let _ = file.write_all(text.as_bytes());
    if !text.ends_with('\n') {
        let _ = writeln!(file);
    }
    let _ = writeln!(file, "=== {name} completed with exit code {exit_code} ===");
    let result_path = action_log_dir(home).join(format!("{name}.result"));
    let _ = write_json_file(
        &result_path,
        &json!({"exit_code": exit_code, "pid": null, "completed_at": now_secs()}),
    );
    Ok(path)
}

pub(crate) fn tail_lines(path: &Path, limit: usize) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let skip = lines.len().saturating_sub(limit);
    lines[skip..].to_vec()
}

struct RunningAction {
    child: Child,
    log_path: PathBuf,
}

static RUNNING: LazyLock<Mutex<HashMap<String, RunningAction>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn running_actions() -> &'static Mutex<HashMap<String, RunningAction>> {
    &RUNNING
}

/// Locate the CLI binary for spawning dashboard actions. Only spawns a binary actually named
/// `hermes` (or `HERMES_CLI_BIN`), never the web server or test harness executable.
fn cli_binary() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("HERMES_CLI_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let current = std::env::current_exe().ok()?;
    let stem = current.file_stem()?.to_string_lossy().to_lowercase();
    (stem == "hermes" || stem == "hermes.exe").then_some(current)
}

/// Spawn a CLI action detached into its dashboard log. Returns the child pid, or `None` when no
/// CLI binary is available (callers then record the action in-process or return a refusal).
pub(crate) fn spawn_action(
    home: &ProfileHome,
    name: &str,
    args: &[&str],
) -> Result<Option<u32>, String> {
    let log_path = action_log_path(home, name).ok_or_else(|| format!("Unknown action: {name}"))?;
    let Some(binary) = cli_binary() else {
        return Ok(None);
    };
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let stdout = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| error.to_string())?;
    let stderr = stdout.try_clone().map_err(|error| error.to_string())?;
    let child = Command::new(binary)
        .args(args)
        .env("HERMES_HOME", &home.home)
        .env("HERMES_PROFILE", &home.name)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| error.to_string())?;
    let pid = child.id();
    let _ = write_json_file(
        &action_log_dir(home).join(format!("{name}.result")),
        &json!({"exit_code": null, "pid": pid, "running": true}),
    );
    running_actions().lock().expect("actions").insert(
        format!("{}:{name}", home.home.display()),
        RunningAction { child, log_path },
    );
    Ok(Some(pid))
}

pub(crate) fn action_status(home: &ProfileHome, name: &str, lines: usize) -> Result<Value, String> {
    let Some(log_path) = action_log_path(home, name) else {
        return Err(format!("Unknown action: {name}"));
    };
    let key = format!("{}:{name}", home.home.display());
    let mut pid = None;
    let mut running = false;
    let mut exit_code: Option<i32> = None;
    {
        let mut guard = running_actions().lock().expect("actions");
        let mut finished = None;
        if let Some(entry) = guard.get_mut(&key) {
            pid = Some(entry.child.id());
            match entry.child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code();
                    running = false;
                    finished = Some((entry.log_path.clone(), exit_code, pid));
                }
                Ok(None) => running = true,
                Err(_) => running = false,
            }
        }
        if let Some((finished_path, code, finished_pid)) = finished {
            guard.remove(&key);
            let _ = write_json_file(
                &action_log_dir(home).join(format!("{name}.result")),
                &json!({"exit_code": code, "pid": finished_pid, "running": false}),
            );
            let _ = finished_path;
        }
    }
    if !running {
        let result_path = action_log_dir(home).join(format!("{name}.result"));
        if let Some(result) = read_json_file(&result_path) {
            if result.get("running").and_then(Value::as_bool) == Some(true) {
                pid = result.get("pid").and_then(Value::as_u64).map(|v| v as u32);
                // A child spawned by another server instance cannot be waited on here.
                #[cfg(target_os = "linux")]
                {
                    if let Some(live_pid) = pid {
                        running = Path::new(&format!("/proc/{live_pid}")).exists();
                    }
                }
                if !running {
                    let _ = fs::remove_file(&result_path);
                }
            } else if exit_code.is_none() {
                exit_code = result
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .map(|v| v as i32);
                pid = pid.or_else(|| result.get("pid").and_then(Value::as_u64).map(|v| v as u32));
            }
        }
    }
    Ok(json!({
        "name": name,
        "running": running,
        "exit_code": exit_code,
        "pid": pid,
        "lines": tail_lines(&log_path, lines),
    }))
}

#[cfg(test)]
mod tests {
    use super::{path_with_profile_scope, profile_collection_route, profile_route_suffix};

    #[test]
    fn profile_scope_matches_upstream_collection_rules() {
        assert_eq!(
            path_with_profile_scope("/api/sessions", Some("work"), Some("GET")),
            "/api/sessions?profile=work"
        );
        assert_eq!(
            path_with_profile_scope(
                "/api/config?include_defaults=false",
                Some("work"),
                Some("GET")
            ),
            "/api/config?include_defaults=false&profile=work"
        );
        assert_eq!(
            path_with_profile_scope(
                "/api/sessions/search?q=hi&profile=other",
                Some("work"),
                Some("GET")
            ),
            "/api/sessions/search?q=hi&profile=other"
        );
        assert_eq!(
            path_with_profile_scope("/api/config?%70rofile=other", Some("work"), Some("GET")),
            "/api/config?%70rofile=other"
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
        assert_eq!(
            path_with_profile_scope(
                "/api/profiles/sessions/pull-requests",
                Some("work"),
                Some("POST")
            ),
            "/api/profiles/sessions/pull-requests?profile=work"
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
            path_with_profile_scope("/api/profiles/active", Some("work"), Some("GET")),
            "/api/profiles/active?profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/profiles/active/", Some("work"), Some("POST")),
            "/api/profiles/active/?profile=work"
        );
        assert_eq!(
            path_with_profile_scope(
                "/api/profiles/projects/tree?preview_limit=3",
                Some("work"),
                Some("GET")
            ),
            "/api/profiles/projects/tree?preview_limit=3&profile=work"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions", None, Some("GET")),
            "/api/sessions"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions", Some("  "), Some("GET")),
            "/api/sessions"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions#frag", Some("work"), Some("GET")),
            "/api/sessions?profile=work#frag"
        );
        assert_eq!(
            path_with_profile_scope("/api/status?profile=work&x=1", Some("other"), Some("GET")),
            "/api/status?profile=work&x=1"
        );
        assert_eq!(
            path_with_profile_scope("/api/sessions", Some("my profile"), Some("GET")),
            "/api/sessions?profile=my%20profile"
        );
    }

    #[test]
    fn profile_route_helpers_distinguish_collections_and_profile_names() {
        assert_eq!(profile_route_suffix("/api/profiles/work/"), "work");
        assert_eq!(profile_route_suffix("/api/profiles"), "");
        assert_eq!(profile_route_suffix("/api/sessions"), "");
        assert_eq!(
            profile_collection_route("/api/profiles/sessions", Some("GET")),
            Some("sessions")
        );
        assert_eq!(
            profile_collection_route("/api/profiles/sessions/sidebar", Some("get")),
            Some("sessions/sidebar")
        );
        assert_eq!(
            profile_collection_route("/api/profiles/sessions/abc", Some("GET")),
            None
        );
        assert_eq!(
            profile_collection_route("/api/profiles/sessions", Some("POST")),
            None
        );
        assert_eq!(
            profile_collection_route("/api/profiles/import", Some("POST")),
            Some("import")
        );
        assert_eq!(
            profile_collection_route("/api/profiles/import", Some("GET")),
            None
        );
        assert_eq!(
            profile_collection_route("/api/profiles/active", None),
            Some("active")
        );
    }
}
