//! Native capabilities owned by the Tauri shell: persisted desktop settings, bounded desktop
//! logs, and the updater status wire shape the upstream renderer expects.

use serde_json::{json, Map, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn settings_path() -> PathBuf {
    PathBuf::from(crate::profile_home()).join("desktop-settings.json")
}

fn read_settings() -> Map<String, Value> {
    let text = std::fs::read_to_string(settings_path()).unwrap_or_default();
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn write_settings(settings: &Map<String, Value>) -> Result<(), String> {
    let path = settings_path();
    let parent = path.parent().ok_or("invalid desktop settings path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let body = Value::Object(settings.clone());
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(())
}

fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_default()
}

fn stored_project_dir() -> Option<String> {
    read_settings()
        .get("defaultProjectDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub fn default_project_dir_get() -> Value {
    let dir = stored_project_dir();
    let home = home_dir();
    json!({
        "dir": dir,
        "defaultLabel": home,
        "resolvedCwd": dir.clone().unwrap_or_else(|| home.clone()),
    })
}

pub fn default_project_dir_set(payload: &Value) -> Result<Value, String> {
    let dir = payload
        .get("dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(target) = &dir {
        std::fs::create_dir_all(target)
            .map_err(|error| format!("Could not create directory: {error}"))?;
    }
    let mut settings = read_settings();
    match &dir {
        Some(target) => {
            settings.insert("defaultProjectDir".into(), json!(target));
        }
        None => {
            settings.remove("defaultProjectDir");
        }
    }
    write_settings(&settings)?;
    Ok(json!({ "dir": dir }))
}

pub fn default_project_dir_pick() -> Value {
    let default_path = stored_project_dir().unwrap_or_else(home_dir);
    let options = json!({
        "title": "Choose default project directory",
        "defaultPath": default_path,
        "directories": true,
        "multiple": false,
    });
    let picked = crate::files::select_paths(&options);
    let dir = picked
        .as_array()
        .and_then(|paths| paths.first())
        .and_then(Value::as_str)
        .map(str::to_owned);
    match dir {
        Some(dir) => json!({ "canceled": false, "dir": dir }),
        None => json!({ "canceled": true, "dir": null }),
    }
}

fn desktop_log_path() -> PathBuf {
    PathBuf::from(crate::profile_home()).join("desktop-bridge.log")
}

pub fn logs_recent() -> Value {
    let path = desktop_log_path();
    let path_string = path.to_string_lossy().into_owned();
    let Ok(mut file) = std::fs::File::open(&path) else {
        return json!({ "path": path_string, "lines": [] });
    };
    let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    const TAIL_BYTES: u64 = 1024 * 1024;
    if length > TAIL_BYTES {
        let _ = file.seek(SeekFrom::Start(length - TAIL_BYTES));
    }
    let mut bytes = Vec::new();
    let _ = file.take(TAIL_BYTES).read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text
        .lines()
        .rev()
        .take(200)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(str::to_owned)
        .collect();
    json!({ "path": path_string, "lines": lines })
}

pub fn logs_reveal() -> Value {
    let path = desktop_log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !path.exists() {
        let _ = std::fs::File::create(&path);
    }
    let path_string = path.to_string_lossy().into_owned();
    let result = crate::shell::reveal_path(&json!({ "path": path_string }));
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mut value = json!({ "ok": ok, "path": path_string });
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        value["error"] = json!(error);
    }
    value
}

pub fn updates_status() -> Value {
    let mut value = crate::shell::updates_check();
    let skew = hermes_agent_rs::operations::current_version_skew();
    let skew_guidance = skew.guidance();
    let fetched_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("fetchedAt".into(), json!(fetched_at));
        obj.insert("runningVersion".into(), json!(skew.running));
        obj.insert("installedVersion".into(), json!(skew.on_disk));
        obj.insert("bundleSwapPending".into(), json!(skew.swap_pending));
        obj.insert("bundleOutOfSync".into(), json!(skew.out_of_sync));
        if let Some(guidance) = skew_guidance {
            obj.insert("skewMessage".into(), json!(guidance));
        }
        obj.insert("mechanism".into(), json!("external"));
        obj.insert("branch".into(), json!("stable"));
        obj.insert("channel".into(), json!("stable"));
        obj.insert("channelSelectable".into(), json!(false));
        obj.insert("prestageSupported".into(), json!(false));
        obj.insert("prestageStatus".into(), json!("idle"));
        if obj.get("ok").and_then(Value::as_bool) == Some(false) {
            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("check-failed");
            obj.insert(
                "error".into(),
                json!(if reason == "offline" {
                    "offline"
                } else {
                    "check-failed"
                }),
            );
        }
    }
    value
}
