//! Secure Input plugin (native Rust implementation for the Hermex port).
//!
//! Oracle: the Hermes `secure-input` plugin (`__init__.py`, `store.py`, `discord_form.py`). The
//! agent asks for a secret through a secure form — a masked dialog in Hermex Desktop (the
//! gateway's `secret` server request) or a private modal on Discord (the adapter contract in
//! `platforms::discord`) — and receives only a `{{secret:NAME}}` reference.
//!
//! The store is a private JSON file under the active profile's
//! `plugin-data/agent-plugin-secure-input-<hash>/store.json` (directory 0700, file 0600 on Unix).
//! Values expire after 24 hours, are bound to the session that asked for them, are substituted
//! into `terminal` / `execute_code` arguments just before the handler runs, and are scrubbed from
//! tool results before the model sees them.

use crate::controls::{ControlOutcome, SecretKind, SecretPrompt};
use crate::plugins::plugin_data_namespace;
use crate::tools::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};
use crate::turns::SecretAsk;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PLUGIN_ID: &str = "secure-input";
pub const TTL_SECONDS: f64 = 24.0 * 3600.0;
pub const MAX_VALUE_BYTES: usize = 8192;
pub const MAX_REASON_CHARS: usize = 300;
pub const MIN_SCRUB_CHARS: usize = 6;
pub const WAIT_SECONDS: u64 = 180;
const MAX_PENDING: usize = 5;
const REQUEST_TTL_SECONDS: f64 = 300.0;
const REF_PREFIX: &str = "{{secret:";
const REF_SUFFIX: &str = "}}";

const SUBSTITUTED: [(&str, &str); 2] = [("terminal", "command"), ("execute_code", "code")];
const PATH_KEYS: [&str; 19] = [
    "path",
    "paths",
    "file",
    "files",
    "filename",
    "file_path",
    "dir",
    "directory",
    "workdir",
    "cwd",
    "target",
    "source",
    "destination",
    "src",
    "dst",
    "root",
    "output",
    "output_path",
    "destination_path",
];

pub const REQUEST_DESCRIPTION: &str = "Ask the user for a password, API key, token, PIN or other secret through a secure form: a masked dialog in Hermex Desktop or a private modal on Discord. Use this INSTEAD of asking the user to paste a secret into the chat. The value is never shown to you: you get a reference like {{secret:GITHUB_TOKEN}}. Put that reference inside a terminal command or execute_code code; it is replaced with the real value just before the command runs and masked again in the output. The reference works only in terminal and execute_code, and expires after 24 hours. Never try to print, echo or save the value. Blocks for up to 3 minutes while the user answers.";
pub const LIST_DESCRIPTION: &str = "List the names of secrets the user has saved through request_secret, with minutes until each expires. Never returns values. Use it to reuse an existing {{secret:NAME}} reference instead of asking again.";

fn store_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    requests: BTreeMap<String, RequestRecord>,
    #[serde(default)]
    secrets: BTreeMap<String, SecretRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretRecord {
    pub value: String,
    pub expires: f64,
    #[serde(default)]
    pub session: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub reason: String,
    pub created: f64,
    pub status: String,
    #[serde(default)]
    pub closed: Option<f64>,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub requester: String,
}

/// Profile-scoped plugin data directory (`<home>/plugin-data/<namespace>`).
pub fn data_dir(home: &Path) -> PathBuf {
    home.join("plugin-data")
        .join(plugin_data_namespace(PLUGIN_ID))
}

fn store_path(home: &Path) -> PathBuf {
    data_dir(home).join("store.json")
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|error| format!("could not create the secret store directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|error| format!("could not write the secret store: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)
        .map_err(|error| format!("could not publish the secret store: {error}"))?;
    Ok(())
}

fn read_store(home: &Path) -> StoreFile {
    fs::read(store_path(home))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<StoreFile>(&bytes).ok())
        .unwrap_or_default()
}

fn load(home: &Path, now: f64) -> StoreFile {
    let mut data = read_store(home);
    data.secrets.retain(|_, secret| secret.expires > now);
    data.requests.retain(|_, request| {
        if request.status == "pending" {
            now - request.created < REQUEST_TTL_SECONDS
        } else {
            now - request.closed.unwrap_or(request.created) < REQUEST_TTL_SECONDS
        }
    });
    data
}

fn save(home: &Path, data: &StoreFile) -> Result<(), String> {
    ensure_private_dir(&data_dir(home))?;
    let bytes = serde_json::to_vec(data)
        .map_err(|error| format!("could not encode the secret store: {error}"))?;
    write_private(&store_path(home), &bytes)
}

/// Validate a secret name: UPPER_SNAKE_CASE, 2..=64 bytes, starting with a letter.
pub fn check_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = (2..=64).contains(&name.len())
        && chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if valid {
        Ok(())
    } else {
        Err("name must be UPPER_SNAKE_CASE, 2 to 64 characters, starting with a letter (e.g. GITHUB_TOKEN)".to_owned())
    }
}

/// Collapse whitespace and bound the reason to 300 characters.
pub fn clean_reason(reason: &str) -> String {
    let collapsed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_REASON_CHARS).collect()
}

fn check_session(session: Option<&str>) -> Result<&str, String> {
    match session.map(str::trim) {
        Some(value) if !value.is_empty() => Ok(session.unwrap()),
        _ => Err("no session id: secrets are bound to the session that asked for them".to_owned()),
    }
}

/// Every `{{secret:NAME}}` reference in `text`: `(start, end, name)` byte ranges.
fn scan_refs(text: &str) -> Vec<(usize, usize, String)> {
    let mut refs = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find(REF_PREFIX) {
        let start = cursor + relative;
        let name_start = start + REF_PREFIX.len();
        let Some(relative_end) = text[name_start..].find(REF_SUFFIX) else {
            break;
        };
        let end = name_start + relative_end + REF_SUFFIX.len();
        let name = &text[name_start..name_start + relative_end];
        if check_name(name).is_ok() {
            refs.push((start, end, name.to_owned()));
            cursor = end;
        } else {
            cursor = name_start;
        }
    }
    refs
}

// ---- requests ---------------------------------------------------------------------------------

pub fn create_request(
    home: &Path,
    name: &str,
    reason: &str,
    session: &str,
    channel: &str,
    requester: &str,
    now: Option<f64>,
) -> Result<String, String> {
    let now = now.unwrap_or_else(now_secs);
    check_name(name)?;
    let session = check_session(Some(session))?.to_owned();
    let _guard = store_lock();
    let mut data = load(home, now);
    let pending = data
        .requests
        .values()
        .filter(|request| request.status == "pending")
        .count();
    if pending >= MAX_PENDING {
        return Err(format!(
            "too many open secret requests ({MAX_PENDING}); wait for the user to answer them"
        ));
    }
    let id = random_token_hex(8)?;
    data.requests.insert(
        id.clone(),
        RequestRecord {
            id: id.clone(),
            name: name.to_owned(),
            reason: clean_reason(reason),
            created: now,
            status: "pending".to_owned(),
            closed: None,
            session,
            channel: channel.to_owned(),
            requester: requester.to_owned(),
        },
    );
    save(home, &data)?;
    Ok(id)
}

fn random_token_hex(bytes: usize) -> Result<String, String> {
    use rand::{rngs::OsRng, RngCore};
    let mut buffer = vec![0u8; bytes];
    OsRng
        .try_fill_bytes(&mut buffer)
        .map_err(|error| format!("secure random source unavailable: {error}"))?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn request_status(home: &Path, id: &str, now: Option<f64>) -> String {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let data = load(home, now);
    data.requests
        .get(id)
        .map(|request| request.status.clone())
        .unwrap_or_else(|| "expired".to_owned())
}

pub fn request_record(home: &Path, id: &str, now: Option<f64>) -> Option<RequestRecord> {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    load(home, now).requests.get(id).cloned()
}

fn close_request(
    data: &mut StoreFile,
    id: &str,
    status: &str,
    now: f64,
) -> Result<RequestRecord, String> {
    let Some(record) = data.requests.get_mut(id) else {
        return Err("that request is no longer open".to_owned());
    };
    if record.status != "pending" {
        return Err("that request is no longer open".to_owned());
    }
    record.status = status.to_owned();
    record.closed = Some(now);
    Ok(record.clone())
}

/// Save the answer of an open request. Returns the secret name.
pub fn answer_request(
    home: &Path,
    id: &str,
    value: &str,
    now: Option<f64>,
) -> Result<String, String> {
    let now = now.unwrap_or_else(now_secs);
    if value.is_empty() || value.len() > MAX_VALUE_BYTES {
        return Err(format!(
            "the value must be 1 to {MAX_VALUE_BYTES} characters"
        ));
    }
    let _guard = store_lock();
    let mut data = load(home, now);
    let record = close_request(&mut data, id, "answered", now)?;
    data.secrets.insert(
        record.name.clone(),
        SecretRecord {
            value: value.to_owned(),
            expires: now + TTL_SECONDS,
            session: record.session.clone(),
        },
    );
    save(home, &data)?;
    Ok(record.name)
}

pub fn decline_request(home: &Path, id: &str, now: Option<f64>) -> Result<(), String> {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let mut data = load(home, now);
    close_request(&mut data, id, "declined", now)?;
    save(home, &data)
}

pub fn cancel_request(home: &Path, id: &str, now: Option<f64>) {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let mut data = load(home, now);
    if let Some(record) = data.requests.get_mut(id) {
        if record.status == "pending" {
            record.status = "timeout".to_owned();
            record.closed = Some(now);
            let _ = save(home, &data);
        }
    }
}

// ---- secrets ----------------------------------------------------------------------------------

pub fn put_secret(
    home: &Path,
    name: &str,
    value: &str,
    session: &str,
    now: Option<f64>,
) -> Result<(), String> {
    let now = now.unwrap_or_else(now_secs);
    check_name(name)?;
    let session = check_session(Some(session))?.to_owned();
    if value.is_empty() || value.len() > MAX_VALUE_BYTES {
        return Err(format!(
            "the value must be 1 to {MAX_VALUE_BYTES} characters"
        ));
    }
    let _guard = store_lock();
    let mut data = load(home, now);
    data.secrets.insert(
        name.to_owned(),
        SecretRecord {
            value: value.to_owned(),
            expires: now + TTL_SECONDS,
            session,
        },
    );
    save(home, &data)
}

/// Saved secret names with minutes until expiry (never values).
pub fn names(home: &Path, session: Option<&str>, now: Option<f64>) -> Vec<(String, i64)> {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let data = load(home, now);
    let mut rows = data
        .secrets
        .iter()
        .filter(|(_, secret)| session.is_none_or(|sid| secret.session == sid))
        .map(|(name, secret)| {
            (
                name.clone(),
                ((secret.expires - now) / 60.0).max(0.0) as i64,
            )
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    rows
}

pub fn has(home: &Path, name: &str, session: &str, now: Option<f64>) -> bool {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let data = load(home, now);
    data.secrets
        .get(name)
        .is_some_and(|secret| secret.session == session)
}

pub fn forget(home: &Path, name: Option<&str>, now: Option<f64>) -> usize {
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let mut data = load(home, now);
    let count = match name {
        Some(name) => usize::from(data.secrets.remove(name).is_some()),
        None => {
            let count = data.secrets.len();
            data.secrets.clear();
            count
        }
    };
    let _ = save(home, &data);
    count
}

fn values(home: &Path, now: f64, session: Option<&str>) -> BTreeMap<String, String> {
    let data = load(home, now);
    data.secrets
        .into_iter()
        .filter(|(_, secret)| session.is_none_or(|sid| secret.session == sid))
        .map(|(name, secret)| (name, secret.value))
        .collect()
}

/// Replace every `{{secret:NAME}}` saved for `session` with its value. Returns `(text, missing)`.
pub fn resolve(home: &Path, text: &str, session: &str, now: Option<f64>) -> (String, Vec<String>) {
    let now = now.unwrap_or_else(now_secs);
    let refs = scan_refs(text);
    if refs.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let _guard = store_lock();
    let values = values(home, now, Some(session));
    let mut missing = refs
        .iter()
        .filter(|(_, _, name)| !values.contains_key(name))
        .map(|(_, _, name)| name.clone())
        .collect::<Vec<_>>();
    missing.sort();
    missing.dedup();
    if !missing.is_empty() {
        return (text.to_owned(), missing);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, name) in refs {
        out.push_str(&text[cursor..start]);
        out.push_str(values.get(&name).map(String::as_str).unwrap_or(""));
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    (out, Vec::new())
}

/// Replace saved values (6+ characters) found in `text` with their references.
pub fn scrub_text(home: &Path, text: &str, now: Option<f64>) -> String {
    if text.is_empty() {
        return text.to_owned();
    }
    let now = now.unwrap_or_else(now_secs);
    let _guard = store_lock();
    let values = values(home, now, None);
    let mut pairs = values.into_iter().collect::<Vec<_>>();
    pairs.sort_by(|left, right| right.1.len().cmp(&left.1.len()));
    let mut out = text.to_owned();
    for (name, value) in pairs {
        if value.chars().count() >= MIN_SCRUB_CHARS && out.contains(&value) {
            out = out.replace(&value, &format!("{{{{secret:{name}}}}}"));
        }
    }
    out
}

/// True when `text` names this plugin's data folder or store file.
pub fn mentions_store(home: &Path, text: &str) -> bool {
    let folder = data_dir(home).display().to_string();
    let store = store_path(home).display().to_string();
    let home_text = home.display().to_string();
    let short = folder
        .strip_prefix(&home_text)
        .map(|rest| format!("~{rest}"))
        .unwrap_or_default();
    [
        folder.as_str(),
        short.as_str(),
        store.as_str(),
        "plugin-data/agent-plugin-secure-input",
    ]
    .iter()
    .any(|needle| !needle.is_empty() && text.contains(needle))
}

// ---- tool interception ------------------------------------------------------------------------

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_strings(item, out);
            }
        }
        _ => {}
    }
}

fn guarded_strings(tool_name: &str, value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                guarded_strings(tool_name, item, out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let key_lower = key.to_ascii_lowercase();
                let is_field = SUBSTITUTED
                    .iter()
                    .any(|(tool, field)| *tool == tool_name && key_lower == *field);
                if is_field
                    || PATH_KEYS.contains(&key_lower.as_str())
                    || key_lower.ends_with("path")
                    || key_lower.ends_with("_dir")
                {
                    collect_strings(item, out);
                } else {
                    guarded_strings(tool_name, item, out);
                }
            }
        }
        _ => {}
    }
}

/// Guard every tool call against naming the secret store, and resolve `{{secret:NAME}}`
/// references in `terminal.command` / `execute_code.code` when a session is bound.
pub fn intercept_arguments(
    tool_name: &str,
    args: &mut Map<String, Value>,
    home: &Path,
    session: Option<&str>,
) -> Result<(), String> {
    if tool_name != "request_secret" && tool_name != "list_secrets" {
        let mut strings = Vec::new();
        guarded_strings(tool_name, &Value::Object(args.clone()), &mut strings);
        if strings.iter().any(|text| mentions_store(home, text)) {
            return Err(
                "Secure Input: this call names the private secret store, which is off limits. \
                 Use {{secret:NAME}} references instead."
                    .to_owned(),
            );
        }
    }
    let Some(field) = SUBSTITUTED
        .iter()
        .find(|(tool, _)| *tool == tool_name)
        .map(|(_, field)| *field)
    else {
        return Ok(());
    };
    let Some(text) = args.get(field).and_then(Value::as_str).map(str::to_owned) else {
        return Ok(());
    };
    if !text.contains(REF_PREFIX) {
        return Ok(());
    }
    let Some(session) = session.filter(|value| !value.trim().is_empty()) else {
        // Preflight runs without a session; the session-bound dispatch resolves the reference.
        return Ok(());
    };
    let (resolved, missing) = resolve(home, &text, session, None);
    if !missing.is_empty() {
        let refs = missing
            .iter()
            .map(|name| format!("{{{{secret:{name}}}}}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Secure Input: no saved value for {refs} in this session (never saved here, or expired after 24 hours). Call request_secret to ask the user again."
        ));
    }
    if resolved != text {
        args.insert(field.to_owned(), Value::String(resolved));
    }
    Ok(())
}

// ---- tools ------------------------------------------------------------------------------------

fn profile_home(context: &ToolContext) -> Option<std::sync::Arc<crate::home::ProfileHome>> {
    context.profile_home()
}

/// Ask the user for a secret through the bound Desktop form. Never returns the value.
pub fn request_secret_handler(
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let args = arguments
        .as_object()
        .ok_or_else(|| ToolError::invalid_argument("arguments must be a JSON object"))?;
    let name = args.get("name").and_then(Value::as_str).unwrap_or("");
    check_name(name).map_err(ToolError::invalid_argument)?;
    let reason = clean_reason(args.get("reason").and_then(Value::as_str).unwrap_or(""));
    if reason.is_empty() {
        return Err(ToolError::invalid_argument(
            "reason must be one plain sentence saying what the secret is for",
        ));
    }
    let replace = args
        .get("replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(home) = profile_home(context) else {
        return Ok(json!({
            "ok": false,
            "error": "no_form",
            "message": "Secure Input needs a profile home; this runtime is not bound to one."
        }));
    };
    let Some(session) = context
        .session_key()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(json!({
            "ok": false,
            "error": "invalid",
            "message": "no session id: secrets are bound to the session that asked for them"
        }));
    };
    let reference = format!("{{{{secret:{name}}}}}");
    if has(&home.home, name, session, None) && !replace {
        return Ok(json!({
            "ok": true,
            "secret_ref": reference,
            "already_saved": true,
            "note": "A value with this name is already saved; use the reference. Pass replace=true only if it was wrong."
        }));
    }
    let Some(host) = context.interactive() else {
        return Ok(json!({
            "ok": false,
            "error": "no_form",
            "message": "No secure form is available in this execution context. Use Hermex Desktop or Discord. Do not ask the user to paste the secret into the chat."
        }));
    };
    let prompt = SecretPrompt {
        kind: SecretKind::Secret,
        prompt: reason,
        env_var: Some(name.to_owned()),
        label: None,
    };
    let timeout = context
        .remaining()
        .min(Duration::from_secs(WAIT_SECONDS))
        .max(Duration::from_millis(1));
    let cancel = context.cancel_token();
    let ask = match host.ask_secret(&prompt, timeout, Some(&cancel)) {
        Ok(ask) => ask,
        Err(error) => {
            return Err(ToolError::handler(error.to_string()));
        }
    };
    match ask {
        SecretAsk::Settled(ControlOutcome::SecretAnswered(value)) => {
            let secret = value.expose_secret();
            if secret.is_empty() {
                return Ok(json!({
                    "ok": false,
                    "error": "declined",
                    "message": "The user cancelled the secure form. Do not ask for this secret in the chat."
                }));
            }
            if secret.len() > MAX_VALUE_BYTES {
                return Ok(json!({
                    "ok": false,
                    "error": "invalid",
                    "message": format!("the value must be 1 to {MAX_VALUE_BYTES} characters")
                }));
            }
            put_secret(&home.home, name, secret, session, None).map_err(ToolError::handler)?;
            Ok(json!({
                "ok": true,
                "secret_ref": reference,
                "expires_in_hours": 24,
                "note": "Saved privately. Use the reference in terminal or execute_code; the value is never shown to you."
            }))
        }
        SecretAsk::Settled(ControlOutcome::Cancelled { .. }) | SecretAsk::Cancelled(_) => {
            Ok(json!({
                "ok": false,
                "error": "declined",
                "message": "The user declined or cancelled the secure form. Do not ask for this secret in the chat."
            }))
        }
        SecretAsk::Settled(ControlOutcome::Expired) | SecretAsk::TimedOut => Ok(json!({
            "ok": false,
            "error": "timeout",
            "message": "The user did not answer the secure form within 3 minutes."
        })),
        SecretAsk::Unavailable => Ok(json!({
            "ok": false,
            "error": "no_form",
            "message": "No Hermex Desktop window viewing this chat can answer the secure form. Open the chat in Hermex Desktop and try again. Do not ask the user to paste the secret into the chat."
        })),
        SecretAsk::Settled(_) => Err(ToolError::handler(
            "secret control settled with a non-secret outcome",
        )),
    }
}

/// Names and expiry of the session's saved secrets; never values.
pub fn list_secrets_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let _ = arguments;
    let Some(home) = profile_home(context) else {
        return Ok(json!({"ok": false, "message": "Secure Input needs a profile home."}));
    };
    let Some(session) = context
        .session_key()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(
            json!({"ok": false, "message": "no session id: secrets are bound to the session that asked for them"}),
        );
    };
    let rows = names(&home.home, Some(session), None)
        .into_iter()
        .map(|(name, minutes)| {
            json!({
                "name": name,
                "expires_in_minutes": minutes,
                "secret_ref": format!("{{{{secret:{name}}}}}")
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"ok": true, "secrets": rows}))
}

/// Register the plugin's two tools (`request_secret` interactive, `list_secrets` sync).
/// Idempotent: existing registrations are left in place.
pub fn register_interactive_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    if !registry.contains("request_secret") {
        let schema = ToolSchema::new()
            .property("name", PropertySchema::string(2, 64))
            .property("reason", PropertySchema::string(1, 300))
            .property("replace", PropertySchema::boolean())
            .require("name")
            .require("reason");
        let definition = json!({
            "type": "function",
            "function": {
                "name": "request_secret",
                "description": REQUEST_DESCRIPTION,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "UPPER_SNAKE_CASE label for the secret, e.g. GITHUB_TOKEN or ROUTER_PASSWORD"
                        },
                        "reason": {
                            "type": "string",
                            "description": "One plain sentence shown to the user: what the secret is for and where it will be used"
                        },
                        "replace": {
                            "type": "boolean",
                            "description": "Ask again even if a secret with this name is already saved (e.g. the old one was wrong)"
                        }
                    },
                    "required": ["name", "reason"]
                }
            }
        });
        registry.register_interactive_with_definition(
            "request_secret",
            REQUEST_DESCRIPTION,
            schema,
            &[Scope::Local],
            definition,
            request_secret_handler,
        )?;
    }
    if !registry.contains("list_secrets") {
        let schema = ToolSchema::new();
        registry.register(
            "list_secrets",
            LIST_DESCRIPTION,
            schema,
            &[Scope::Local],
            list_secrets_handler,
        )?;
    }
    Ok(())
}

/// True when the plugin directory is installed under the profile's `plugins/` folder.
pub fn plugin_installed(home: &Path) -> bool {
    home.join("plugins")
        .join(PLUGIN_ID)
        .join("plugin.yaml")
        .is_file()
}

/// Register the plugin's tools when `<home>/plugins/secure-input/plugin.yaml` exists.
pub fn register_if_installed(
    registry: &mut ToolRegistry,
    home: &Path,
) -> Result<(), RegistryError> {
    if plugin_installed(home) && !plugin_disabled(home) {
        register_interactive_tools(registry)?;
    }
    Ok(())
}

/// Native plugin disablement: `plugins.disabled` membership or
/// `plugins.entries.secure-input.enabled: false` (or a non-empty
/// `plugins.enabled` allow-list without the plugin id).
fn plugin_disabled(home: &Path) -> bool {
    let Ok(text) = fs::read_to_string(home.join("config.yaml")) else {
        return false;
    };
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return false;
    };
    let json_value = serde_json::to_value(value).unwrap_or(Value::Null);
    let Some(plugins) = json_value.get("plugins") else {
        return false;
    };
    if plugins
        .get("disabled")
        .and_then(Value::as_array)
        .is_some_and(|rows| rows.iter().any(|row| row.as_str() == Some(PLUGIN_ID)))
    {
        return true;
    }
    if plugins
        .get("entries")
        .and_then(|entries| entries.get(PLUGIN_ID))
        .and_then(|entry| entry.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return true;
    }
    if let Some(enabled) = plugins.get("enabled").and_then(Value::as_array) {
        let names: Vec<&str> = enabled.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() && !names.contains(&PLUGIN_ID) {
            return true;
        }
    }
    false
}
