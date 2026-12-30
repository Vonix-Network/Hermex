//! Desktop plugin folders, desktop-half reconciliation, and the folder-scoped
//! plugin file door (`ctx.files`).

use crate::events;
use crate::files;
use crate::util::{b64_encode, mime_for_path};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const TEXT_MAX_BYTES: usize = 4 * 1024 * 1024;
const DATA_URL_MAX_BYTES: u64 = 16 * 1024 * 1024;
const LIST_MAX_ENTRIES: usize = 10_000;

static GRANT_STORE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static NEXT_GRANT_SEQ: AtomicU64 = AtomicU64::new(1);

fn home_root() -> PathBuf {
    PathBuf::from(crate::profile_home())
}

pub fn desktop_plugins_root() -> Result<String, String> {
    let root = home_root().join("desktop-plugins");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    Ok(root.to_string_lossy().into_owned())
}

pub fn agent_plugins_root() -> Result<String, String> {
    let root = home_root().join("plugins");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    Ok(root.to_string_lossy().into_owned())
}

pub fn logs_root() -> Result<String, String> {
    let root = home_root().join("logs");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    Ok(root.to_string_lossy().into_owned())
}

fn single_segment(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    if dst.exists() {
        std::fs::remove_dir_all(dst)
            .or_else(|_| std::fs::remove_file(dst))
            .ok();
    }
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn find_desktop_half(root: &Path) -> Option<PathBuf> {
    let nested = root.join("desktop");
    if nested.join("plugin.js").is_file() || nested.join("plugin.mjs").is_file() {
        return Some(nested);
    }
    if root.join("plugin.js").is_file() || root.join("plugin.mjs").is_file() {
        return Some(root.to_path_buf());
    }
    None
}

fn plugin_name_for(root: &Path, fallback: &str) -> String {
    for candidate in [root.join("plugin.json"), root.join("package.json")] {
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                if let Some(name) = value
                    .get("id")
                    .or_else(|| value.get("name"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(clean) = single_segment(name) {
                        return clean;
                    }
                }
            }
        }
    }
    fallback.to_string()
}

fn temp_repo_dir(prefix: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_GRANT_SEQ.fetch_add(1, Ordering::Relaxed);
    home_root()
        .join("plugin-tmp")
        .join(format!("{prefix}-{stamp:x}-{seq:x}"))
}

fn repo_input(payload: &Value) -> Option<(String, Option<String>)> {
    let repo = payload
        .get("repo")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            payload
                .get("identifier")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|id| {
                    let id = id.trim();
                    if id.starts_with("http://")
                        || id.starts_with("https://")
                        || id.starts_with("git@")
                        || id.starts_with("ssh://")
                    {
                        id.to_string()
                    } else {
                        format!("https://github.com/{id}")
                    }
                })
        })?;
    let git_ref = payload
        .get("ref")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());
    Some((repo, git_ref))
}

fn prepare_source(payload: &Value, prefix: &str) -> Result<(PathBuf, Option<PathBuf>), Value> {
    let Some((repo, git_ref)) = repo_input(payload) else {
        return Err(json!({ "ok": false, "error": "missing repository" }));
    };
    let local = Path::new(&repo);
    if local.is_dir() {
        return Ok((local.to_path_buf(), None));
    }
    let tmp_root = temp_repo_dir(prefix);
    std::fs::create_dir_all(&tmp_root).map_err(
        |e| json!({ "ok": false, "error": format!("failed to create temp folder: {e}") }),
    )?;
    let workspace = tmp_root.join("repo");
    let mut args = vec!["clone".to_string(), "--depth".to_string(), "1".to_string()];
    if let Some(r) = &git_ref {
        args.push("--branch".to_string());
        args.push(r.clone());
    }
    args.push(repo.clone());
    args.push(workspace.to_string_lossy().into_owned());
    let output = crate::util::hidden_command("git")
        .args(&args)
        .output()
        .map_err(|e| json!({ "ok": false, "error": format!("git clone failed: {e}") }))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = std::fs::remove_dir_all(&tmp_root);
        return Err(json!({ "ok": false, "error": format!("git clone failed: {detail}") }));
    }
    if let Some(sha) = payload
        .get("sha")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        let head = crate::util::hidden_command("git")
            .args(["-C", &workspace.to_string_lossy(), "rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !head.starts_with(sha) && !sha.starts_with(&head) {
            let _ = std::fs::remove_dir_all(&tmp_root);
            return Err(json!({
                "ok": false,
                "error": "The repository moved since it was reviewed.",
                "sourceMoved": true
            }));
        }
    }
    Ok((workspace, Some(tmp_root)))
}

pub fn probe_plugin_repo(payload: &Value) -> Value {
    let (source, cleanup) = match prepare_source(payload, "probe") {
        Ok(value) => value,
        Err(err) => {
            let mut obj = err.as_object().cloned().unwrap_or_default();
            obj.insert("agent".into(), json!(false));
            obj.insert("desktop".into(), json!(false));
            return Value::Object(obj);
        }
    };
    let agent = source.join("plugin.json").is_file()
        || source.join("plugin.js").is_file()
        || source.join("hermes-plugin.json").is_file();
    let desktop_half = find_desktop_half(&source);
    let name_hint = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("plugin")
        .to_string();
    let desktop = desktop_half.is_some();
    let plugin_name = plugin_name_for(desktop_half.as_deref().unwrap_or(&source), &name_hint);
    let sha = crate::util::hidden_command("git")
        .args(["-C", &source.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if let Some(tmp) = cleanup {
        let _ = std::fs::remove_dir_all(tmp);
    }
    let mut warnings = Vec::new();
    if !agent && !desktop {
        warnings.push("No agent or desktop plugin files were found.".to_string());
    }
    json!({
        "ok": true,
        "agent": agent,
        "desktop": desktop,
        "agentName": if agent { Value::String(plugin_name.clone()) } else { Value::Null },
        "desktopName": if desktop { Value::String(plugin_name) } else { Value::Null },
        "sha": sha,
        "warnings": warnings,
    })
}

pub fn install_desktop_plugin(payload: &Value) -> Value {
    let force = payload
        .get("force")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let (source, cleanup) = match prepare_source(payload, "install") {
        Ok(value) => value,
        Err(err) => return err,
    };
    let result = (|| -> Value {
        let Some(half) = find_desktop_half(&source) else {
            return json!({ "ok": false, "error": "That repository has no desktop plugin half." });
        };
        let name = plugin_name_for(&half, "plugin");
        let Some(clean_name) = single_segment(&name) else {
            return json!({ "ok": false, "error": "Plugin name is not a safe folder name." });
        };
        let root = match desktop_plugins_root() {
            Ok(root) => PathBuf::from(root),
            Err(err) => return json!({ "ok": false, "error": err }),
        };
        let target = root.join(&clean_name);
        if target.exists() && !force {
            return json!({
                "ok": false,
                "exists": true,
                "pluginName": clean_name,
                "error": "A desktop plugin with that name is already installed."
            });
        }
        match copy_tree(&half, &target) {
            Ok(()) => json!({
                "ok": true,
                "pluginName": clean_name,
                "path": target.to_string_lossy(),
            }),
            Err(err) => json!({ "ok": false, "error": err }),
        }
    })();
    if let Some(tmp) = cleanup {
        let _ = std::fs::remove_dir_all(tmp);
    }
    result
}

pub fn remove_desktop_plugin(payload: &Value) -> Value {
    let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let Some(clean) = single_segment(name) else {
        return json!({ "ok": false, "error": "Invalid plugin name." });
    };
    let Ok(root) = desktop_plugins_root() else {
        return json!({ "ok": false, "error": "Failed to resolve desktop plugins folder." });
    };
    let target = Path::new(&root).join(&clean);
    if !target.exists() {
        return json!({ "ok": true, "path": target.to_string_lossy() });
    }
    if target.is_symlink() {
        return json!({ "ok": false, "error": "Refusing to remove a linked plugin folder." });
    }
    let canonical_root = std::fs::canonicalize(&root).ok();
    let canonical_target = std::fs::canonicalize(&target).ok();
    if let (Some(r), Some(t)) = (&canonical_root, &canonical_target) {
        if !t.starts_with(r) {
            return json!({ "ok": false, "error": "That plugin folder is outside the desktop plugins root." });
        }
    }
    match std::fs::remove_dir_all(&target) {
        Ok(()) => json!({ "ok": true, "path": target.to_string_lossy() }),
        Err(err) => json!({ "ok": false, "error": err.to_string() }),
    }
}

fn source_halfs() -> Vec<(String, PathBuf)> {
    let home = home_root();
    let mut halves = Vec::new();
    let scan = |root: PathBuf, out: &mut Vec<(String, PathBuf)>| {
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let candidate = entry.path().join("desktop");
            if candidate.join("plugin.js").is_file() || candidate.join("plugin.mjs").is_file() {
                out.push((name, candidate));
            }
        }
    };
    scan(home.join("plugins"), &mut halves);
    halves
}

fn reconcile_with(only: Option<&str>) -> Value {
    let Ok(root_str) = desktop_plugins_root() else {
        return json!({ "published": [], "refused": [] });
    };
    let root = PathBuf::from(root_str);
    let mut published = Vec::new();
    let mut refused = Vec::new();
    for (name, source) in source_halfs() {
        if let Some(wanted) = only {
            if name != wanted {
                continue;
            }
        }
        let Some(clean) = single_segment(&name) else {
            refused.push(json!({ "name": name, "reason": "invalid plugin name" }));
            continue;
        };
        let target = root.join(&clean);
        let same = target.is_dir() && dirs_equivalent(&source, &target);
        if same {
            continue;
        }
        if target.exists() && !target.is_dir() {
            refused.push(json!({
                "name": clean,
                "reason": "a file with the plugin's name already exists in the desktop plugins root"
            }));
            continue;
        }
        match copy_tree(&source, &target) {
            Ok(()) => published.push(target.to_string_lossy().into_owned()),
            Err(err) => refused.push(json!({ "name": clean, "reason": err })),
        }
    }
    json!({ "published": published, "refused": refused })
}

fn dirs_equivalent(a: &Path, b: &Path) -> bool {
    fn walk(a: &Path, b: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(a) else {
            return false;
        };
        let mut count = 0;
        for entry in entries.flatten() {
            count += 1;
            let name = entry.file_name();
            let other = b.join(&name);
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if !other.is_dir() || !walk(&entry.path(), &other) {
                    return false;
                }
            } else {
                let (Ok(a_bytes), Ok(b_bytes)) =
                    (std::fs::read(entry.path()), std::fs::read(&other))
                else {
                    return false;
                };
                if a_bytes != b_bytes {
                    return false;
                }
            }
        }
        let Ok(other_entries) = std::fs::read_dir(b) else {
            return false;
        };
        other_entries.count() == count
    }
    walk(a, b)
}

pub fn reconcile_desktop_plugins() -> Value {
    reconcile_with(None)
}

pub fn adopt_desktop_half(payload: &Value) -> Value {
    let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if single_segment(name).is_none() {
        return json!({
            "published": [],
            "refused": [{ "name": name, "reason": "invalid plugin name" }]
        });
    }
    reconcile_with(Some(name))
}

// ---------------------------------------------------------------------------
// Plugin folder-scoped file door

fn store_path() -> PathBuf {
    home_root().join("plugin-files").join("grants.json")
}

fn load_grants() -> Value {
    let text = std::fs::read_to_string(store_path()).unwrap_or_else(|_| "{}".to_string());
    let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
    let grants = parsed.get("grants").cloned().unwrap_or_else(|| json!({}));
    if grants.is_object() {
        grants
    } else {
        json!({})
    }
}

fn save_grants(grants: &Value) -> Result<(), String> {
    let path = store_path();
    let parent = path.parent().ok_or("invalid grant store path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let body = json!({ "version": 1, "grants": grants });
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(())
}

fn plugin_id_key(plugin_id: &str) -> Option<String> {
    let trimmed = plugin_id.trim();
    if trimmed.is_empty() || trimmed.len() > 200 {
        return None;
    }
    Some(trimmed.to_string())
}

fn protected_roots() -> Vec<PathBuf> {
    let mut roots = vec![home_root()];
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        let hermex = home.join(".hermex");
        roots.push(hermex);
    }
    roots
        .into_iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect()
}

fn path_inside(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

fn overlaps_protected(path: &Path) -> bool {
    protected_roots()
        .iter()
        .any(|root| path_inside(path, root) || path_inside(root, path))
}

fn grant_id() -> String {
    let seq = NEXT_GRANT_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("gr-{stamp:x}-{seq:x}")
}

fn failure(error: &str, message: &str) -> Value {
    json!({ "ok": false, "error": error, "message": message })
}

pub fn plugin_files_grants(payload: &Value) -> Value {
    let plugin_id = payload
        .as_str()
        .or_else(|| payload.get("pluginId").and_then(|v| v.as_str()))
        .unwrap_or("");
    let Some(key) = plugin_id_key(plugin_id) else {
        return json!([]);
    };
    let grants = load_grants();
    grants
        .get(&key)
        .and_then(|v| v.as_array())
        .cloned()
        .map(Value::Array)
        .unwrap_or_else(|| json!([]))
}

pub fn plugin_files_request(payload: &Value) -> Value {
    let plugin_id = payload
        .get("pluginId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let Some(key) = plugin_id_key(plugin_id) else {
        return failure("invalid-plugin", "Invalid plugin id.");
    };
    let labels = payload.get("labels").unwrap_or(&Value::Null);
    let title = labels
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Choose a folder");
    let picked = files::select_folder_blocking(title, None);
    let Some(picked) = picked else {
        return json!({ "ok": true, "folder": null });
    };
    let canonical = match std::fs::canonicalize(&picked) {
        Ok(path) if path.is_dir() => path,
        _ => return failure("folder-missing", "That folder no longer exists."),
    };
    if overlaps_protected(&canonical) {
        return failure(
            "protected",
            "That folder overlaps Hermex data and cannot be used by a plugin.",
        );
    }
    let name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("folder")
        .to_string();
    let folder = json!({
        "id": grant_id(),
        "name": name,
        "path": canonical.to_string_lossy(),
        "grantedAt": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0),
    });
    let _guard = GRANT_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut grants = load_grants();
    let list = grants
        .as_object_mut()
        .unwrap()
        .entry(key.clone())
        .or_insert_with(|| json!([]));
    if let Some(arr) = list.as_array_mut() {
        arr.push(folder.clone());
    }
    if let Err(err) = save_grants(&grants) {
        return failure("write-failed", &err);
    }
    drop(_guard);
    events::push("plugin-files:changed", json!({ "pluginId": key }));
    json!({ "ok": true, "folder": folder })
}

pub fn plugin_files_revoke(payload: &Value) -> Value {
    let plugin_id = payload
        .get("pluginId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let Some(key) = plugin_id_key(plugin_id) else {
        return json!({ "ok": true, "removed": 0 });
    };
    let folder_id = payload
        .get("folderId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let _guard = GRANT_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut grants = load_grants();
    let Some(obj) = grants.as_object_mut() else {
        return json!({ "ok": true, "removed": 0 });
    };
    let before = obj
        .get(&key)
        .and_then(|v| v.as_array())
        .map(|v| v.len())
        .unwrap_or(0);
    if let Some(arr) = obj.get_mut(&key).and_then(|v| v.as_array_mut()) {
        match folder_id {
            Some(id) => arr.retain(|g| g.get("id").and_then(|v| v.as_str()) != Some(id)),
            None => arr.clear(),
        }
    }
    let after = obj
        .get(&key)
        .and_then(|v| v.as_array())
        .map(|v| v.len())
        .unwrap_or(0);
    if before == after {
        return json!({ "ok": true, "removed": 0 });
    }
    let _ = save_grants(&grants);
    drop(_guard);
    events::push("plugin-files:changed", json!({ "pluginId": key }));
    json!({ "ok": true, "removed": before - after })
}

fn safe_rel(raw: &str) -> Option<Vec<String>> {
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') || part.len() > 255 {
            return None;
        }
        parts.push(part.to_string());
    }
    Some(parts)
}

fn sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env" | "id_rsa" | "id_ed25519" | ".netrc" | ".npmrc" | ".pypirc" | "credentials"
    ) || lower.starts_with(".env.")
        || lower.starts_with(".ssh")
        || lower.starts_with(".aws")
        || lower.starts_with(".gnupg")
}

fn open_folder(plugin_id: &str, folder: &str) -> Result<PathBuf, Value> {
    let data_dir = home_root()
        .join("plugin-files")
        .join("data")
        .join(plugin_id.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
            "_",
        ));
    if folder == "data" || folder == "__data__" || folder.is_empty() {
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| failure("folder-missing", &e.to_string()))?;
        let canonical = std::fs::canonicalize(&data_dir)
            .map_err(|e| failure("folder-missing", &e.to_string()))?;
        return Ok(canonical);
    }
    let grants = load_grants();
    let row = grants
        .get(plugin_id)
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|g| g.get("id").and_then(|v| v.as_str()) == Some(folder))
        })
        .cloned()
        .ok_or_else(|| failure("not-granted", "This plugin has no access to that folder."))?;
    let stored = row
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| failure("folder-missing", "The granted folder no longer exists."))?;
    let real = std::fs::canonicalize(stored)
        .map_err(|_| failure("folder-missing", "The granted folder no longer exists."))?;
    if real.to_string_lossy() != stored {
        return Err(failure(
            "folder-changed",
            "The granted folder was moved or replaced; grant it again.",
        ));
    }
    if overlaps_protected(&real) {
        return Err(failure(
            "protected",
            "That folder overlaps Hermex data and cannot be used by a plugin.",
        ));
    }
    Ok(real)
}

struct Resolved {
    root: PathBuf,
    target: PathBuf,
    parent: Option<PathBuf>,
    parts: Vec<String>,
}

fn resolve_op(plugin_id: &str, request: &Value) -> Result<Resolved, Value> {
    let folder = request.get("folder").and_then(|v| v.as_str()).unwrap_or("");
    let raw_path = request.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let parts = safe_rel(raw_path).ok_or_else(|| {
        failure(
            "invalid-path",
            "That path is not a plain path inside the folder.",
        )
    })?;
    let root = open_folder(plugin_id, folder)?;
    if parts.is_empty() {
        return Ok(Resolved {
            root: root.clone(),
            target: root,
            parent: None,
            parts,
        });
    }
    let parent_parts = &parts[..parts.len() - 1];
    let parent = if parent_parts.is_empty() {
        root.clone()
    } else {
        let joined = parent_parts.iter().fold(root.clone(), |acc, p| acc.join(p));
        std::fs::canonicalize(&joined)
            .map_err(|_| failure("not-found", "The parent folder does not exist."))?
    };
    if !path_inside(&parent, &root) {
        return Err(failure("outside-folder", "That path leaves the folder."));
    }
    let target = parent.join(&parts[parts.len() - 1]);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(failure(
                "outside-folder",
                "Linked files cannot be used by a plugin.",
            ));
        }
        if let Ok(real) = std::fs::canonicalize(&target) {
            if !path_inside(&real, &root) {
                return Err(failure("outside-folder", "That path leaves the folder."));
            }
        }
    }
    Ok(Resolved {
        root,
        target,
        parent: Some(parent),
        parts,
    })
}

fn rel_string(parts: &[String]) -> String {
    parts.join("/")
}

pub fn plugin_files_op(payload: &Value) -> Value {
    let plugin_id = payload
        .get("pluginId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let Some(key) = plugin_id_key(plugin_id) else {
        return failure("invalid-plugin", "Invalid plugin id.");
    };
    let Some(request) = payload.get("request") else {
        return failure("invalid-op", "Request is missing.");
    };
    let op = request.get("op").and_then(|v| v.as_str()).unwrap_or("");
    match op {
        "list" => {
            let resolved = match resolve_op(&key, request) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if !resolved.target.is_dir() {
                return failure("not-a-directory", "That path is not a folder.");
            }
            let mut entries = Vec::new();
            let mut truncated = false;
            let read = match std::fs::read_dir(&resolved.target) {
                Ok(read) => read,
                Err(_) => return failure("not-found", "That path is not a folder."),
            };
            for entry in read.flatten() {
                if entries.len() >= LIST_MAX_ENTRIES {
                    truncated = true;
                    break;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let entry_path = entry.path();
                let file_type = match entry.file_type() {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let is_directory = if file_type.is_symlink() {
                    match std::fs::canonicalize(&entry_path) {
                        Ok(real) if path_inside(&real, &resolved.root) => real.is_dir(),
                        _ => continue,
                    }
                } else {
                    file_type.is_dir()
                };
                let mut parts = resolved.parts.clone();
                parts.push(name.clone());
                entries.push(json!({
                    "name": name,
                    "path": rel_string(&parts),
                    "isDirectory": is_directory,
                }));
            }
            json!({ "ok": true, "entries": entries, "truncated": truncated })
        }
        "stat" => {
            let resolved = match resolve_op(&key, request) {
                Ok(r) => r,
                Err(e) => return e,
            };
            match std::fs::symlink_metadata(&resolved.target) {
                Ok(meta) => {
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    json!({
                        "ok": true,
                        "exists": true,
                        "isDirectory": meta.is_dir(),
                        "size": meta.len(),
                        "mtimeMs": mtime_ms,
                    })
                }
                Err(_) => json!({ "ok": true, "exists": false }),
            }
        }
        "readText" | "readDataUrl" => {
            let resolved = match resolve_op(&key, request) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if resolved.parent.is_none() {
                return failure("invalid-path", "That path is the folder itself.");
            }
            if sensitive_name(resolved.parts.last().map(|s| s.as_str()).unwrap_or("")) {
                return failure(
                    "sensitive-file",
                    "That file is protected and cannot be read by a plugin.",
                );
            }
            let meta = match std::fs::symlink_metadata(&resolved.target) {
                Ok(meta) => meta,
                Err(_) => return failure("not-found", "No such file."),
            };
            if meta.is_dir() {
                return failure("is-directory", "That path is a folder.");
            }
            if !meta.is_file() {
                return failure("not-a-file", "That path is not a regular file.");
            }
            let limit = if op == "readText" {
                TEXT_MAX_BYTES as u64
            } else {
                DATA_URL_MAX_BYTES
            };
            if meta.len() > limit {
                return failure("too-large", "File is too large.");
            }
            let bytes = match std::fs::read(&resolved.target) {
                Ok(bytes) => bytes,
                Err(err) => return failure("not-found", &err.to_string()),
            };
            if op == "readText" {
                if bytes.iter().take(8000).any(|b| *b == 0) {
                    return failure("binary", "That file is binary; read it as a data URL.");
                }
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                json!({
                    "ok": true,
                    "text": String::from_utf8_lossy(&bytes),
                    "size": bytes.len(),
                    "mtimeMs": mtime_ms,
                })
            } else {
                json!({
                    "ok": true,
                    "url": format!("data:{};base64,{}", mime_for_path(&resolved.target.to_string_lossy()), b64_encode(&bytes)),
                })
            }
        }
        "writeText" => {
            let resolved = match resolve_op(&key, request) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if resolved.parent.is_none() {
                return failure("invalid-path", "That path is the folder itself.");
            }
            let Some(name) = resolved.parts.last() else {
                return failure("invalid-path", "That path is the folder itself.");
            };
            if sensitive_name(name) {
                return failure(
                    "sensitive-file",
                    "That file is protected and cannot be written by a plugin.",
                );
            }
            let text = request.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if text.len() > TEXT_MAX_BYTES {
                return failure("too-large", "Text is larger than 4 MiB.");
            }
            if resolved.target.is_dir() {
                return failure("is-directory", "That path is a folder.");
            }
            let exclusive = request
                .get("exclusive")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if exclusive && resolved.target.exists() {
                return failure("exists", "A file with that name already exists.");
            }
            if let Err(err) = std::fs::write(&resolved.target, text.as_bytes()) {
                return failure("write-failed", &err.to_string());
            }
            let meta = std::fs::metadata(&resolved.target).ok();
            let mtime_ms = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            json!({
                "ok": true,
                "path": rel_string(&resolved.parts),
                "size": meta.as_ref().map(|m| m.len()).unwrap_or(text.len() as u64),
                "mtimeMs": mtime_ms,
            })
        }
        "rename" => {
            let resolved = match resolve_op(&key, request) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if resolved.parent.is_none() {
                return failure("invalid-path", "That path is the folder itself.");
            }
            let name = request
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let Some(clean) = single_segment(name) else {
                return failure(
                    "invalid-path",
                    "A new name is one plain file or folder name.",
                );
            };
            if sensitive_name(&clean) {
                return failure("sensitive-file", "That name is protected.");
            }
            if std::fs::symlink_metadata(&resolved.target).is_err() {
                return failure("not-found", "No such file or folder.");
            }
            let parent = resolved.parent.as_ref().unwrap();
            let destination = parent.join(&clean);
            if std::fs::symlink_metadata(&destination).is_ok() {
                return failure("exists", &format!("\"{clean}\" already exists."));
            }
            match std::fs::rename(&resolved.target, &destination) {
                Ok(()) => {
                    let mut parts = resolved.parts.clone();
                    if let Some(last) = parts.last_mut() {
                        *last = clean;
                    }
                    json!({ "ok": true, "path": rel_string(&parts) })
                }
                Err(err) => failure("write-failed", &err.to_string()),
            }
        }
        "trash" => {
            let resolved = match resolve_op(&key, request) {
                Ok(r) => r,
                Err(e) => return e,
            };
            if resolved.parent.is_none() {
                return failure("invalid-path", "That path is the folder itself.");
            }
            if let Some(last) = resolved.parts.last() {
                if sensitive_name(last) {
                    return failure("sensitive-file", "That file is protected.");
                }
            }
            if std::fs::symlink_metadata(&resolved.target).is_err() {
                return failure("not-found", "No such file or folder.");
            }
            match files::trash_path(&json!(resolved.target.to_string_lossy())) {
                Ok(_) => json!({ "ok": true }),
                Err(err) => failure("trash-failed", &err),
            }
        }
        other => failure("invalid-op", &format!("Unknown file operation: {other}")),
    }
}

#[allow(dead_code)]
fn _object_guard(_: Map<String, Value>) {}
