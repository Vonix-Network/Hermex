//! Machine-level Desktop/Webapp UI preferences store (`/api/ui-preferences`).
//!
//! One JSON document per machine, beside the ROOT Hermes home:
//! `{"version": 1, "generation": "<hex>", "revision": <int>, "values": {<key>: <string>}}`.
//! Writes merge per key under `<store>.lock` (atomic `mkdir` owned by an `owner` token),
//! preserve a corrupt store aside as `<store>.corrupt-<ms>`, and land via temp + rename.

use crate::home::ProfileHome;
use crate::web_fs::resolve_lexical;
use crate::web_server::{method_not_allowed, Request, Response};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const STORE_NAME: &str = "ui-preferences.json";
const KEY_PREFIXES: [&str; 3] = ["hermes.desktop.", "hermes-desktop-", "hermes-onboarding-"];
const MAX_KEY_CHARS: usize = 256;
const MAX_VALUE_CHARS: usize = 256 * 1024;
const MAX_KEYS: usize = 512;
const MAX_TOTAL_CHARS: usize = 2 * 1024 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_STALE: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub enum PreferencesError {
    Refused(String),
    Busy(String),
}

fn preference_store_path(home: &ProfileHome) -> PathBuf {
    let resolved = resolve_lexical(&home.root);
    let root = if resolved
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("profiles"))
    {
        resolved
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or(resolved)
    } else {
        resolved
    };
    root.join(STORE_NAME)
}

fn sanitize_values(value: Option<&Value>) -> Map<String, Value> {
    match value.and_then(Value::as_object) {
        Some(map) => map
            .iter()
            .filter(|(_, value)| value.is_string())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        None => Map::new(),
    }
}

struct Snapshot {
    exists: bool,
    revision: i64,
    values: Map<String, Value>,
    generation: String,
}

impl Snapshot {
    fn missing() -> Self {
        Self {
            exists: false,
            revision: 0,
            values: Map::new(),
            generation: String::new(),
        }
    }

    fn to_json(&self, include_generation: bool) -> Value {
        let mut object = Map::new();
        object.insert("exists".into(), Value::Bool(self.exists));
        object.insert("revision".into(), Value::from(self.revision));
        object.insert("values".into(), Value::Object(self.values.clone()));
        if include_generation {
            object.insert("generation".into(), Value::String(self.generation.clone()));
        }
        Value::Object(object)
    }
}

fn read_store(path: &Path) -> Result<(Snapshot, bool), PreferencesError> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Snapshot::missing(), false))
        }
        Err(error) => {
            return Err(PreferencesError::Busy(format!(
                "preferences store is unreadable: {error}"
            )))
        }
    };
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    let Some(Value::Object(document)) = parsed else {
        return Ok((Snapshot::missing(), true));
    };
    let revision = document
        .get("revision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let generation = document
        .get("generation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok((
        Snapshot {
            exists: true,
            revision,
            values: sanitize_values(document.get("values")),
            generation,
        },
        false,
    ))
}

fn validate_changes(changes: &Map<String, Value>) -> Result<(), PreferencesError> {
    for (key, value) in changes {
        let supported = KEY_PREFIXES.iter().any(|prefix| key.starts_with(prefix));
        if !supported || key.chars().count() > MAX_KEY_CHARS {
            return Err(PreferencesError::Refused(format!(
                "unsupported preference key: {key:?}"
            )));
        }
        match value {
            Value::Null => {}
            Value::String(text) if text.chars().count() <= MAX_VALUE_CHARS => {}
            _ => {
                return Err(PreferencesError::Refused(format!(
                    "unsupported value for {key}"
                )))
            }
        }
    }
    Ok(())
}

fn random_hex(bytes: usize) -> String {
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u128)
        .unwrap_or(0)
        ^ ((std::process::id() as u128) << 64);
    let mut out = String::with_capacity(bytes * 2);
    for _ in 0..bytes {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push_str(&format!("{:02x}", ((seed >> 56) & 0xff) as u8));
    }
    out
}

fn owner_file(lock_dir: &Path) -> PathBuf {
    lock_dir.join("owner")
}

fn owns(lock_dir: &Path, token: &str) -> bool {
    std::fs::read(owner_file(lock_dir))
        .ok()
        .and_then(|raw| String::from_utf8(raw).ok())
        .is_some_and(|owner| owner == token)
}

fn release(lock_dir: &Path, token: &str) {
    if !owns(lock_dir, token) {
        return;
    }
    let _ = std::fs::remove_file(owner_file(lock_dir));
    let _ = std::fs::remove_dir(lock_dir);
}

fn break_if_stale(lock_dir: &Path) {
    let Ok(metadata) = std::fs::metadata(lock_dir) else {
        return;
    };
    let stale = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > LOCK_STALE);
    if !stale {
        return;
    }
    let _ = std::fs::remove_file(owner_file(lock_dir));
    let _ = std::fs::remove_dir(lock_dir);
}

struct StoreLock {
    lock_dir: PathBuf,
    token: String,
}

impl StoreLock {
    fn acquire(path: &Path) -> Result<Self, PreferencesError> {
        let lock_dir = path.with_file_name(format!(
            "{}.lock",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        let token = format!("{}-{}", std::process::id(), random_hex(8));
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match std::fs::create_dir(&lock_dir) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    break_if_stale(&lock_dir);
                    if Instant::now() > deadline {
                        return Err(PreferencesError::Busy("preferences store is busy".into()));
                    }
                    std::thread::sleep(LOCK_POLL);
                }
                Err(error) => {
                    return Err(PreferencesError::Busy(format!(
                        "preferences store is busy: {error}"
                    )))
                }
            }
        }
        let _ = std::fs::write(owner_file(&lock_dir), &token);
        Ok(Self { lock_dir, token })
    }

    fn still_ours(&self) -> bool {
        owns(&self.lock_dir, &self.token)
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        release(&self.lock_dir, &self.token);
    }
}

fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

enum JsonSide {
    Absent,
    Container(Value),
    Unmergeable,
}

fn parse_json_container(raw: Option<&str>) -> JsonSide {
    let Some(raw) = raw else {
        return JsonSide::Absent;
    };
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) | Ok(value @ Value::Array(_)) => JsonSide::Container(value),
        _ => JsonSide::Unmergeable,
    }
}

fn rebase_list(base: &[Value], theirs: &[Value], mine: &[Value]) -> Vec<Value> {
    let base_keys: Vec<String> = base.iter().map(canonical_json).collect();
    let theirs_keys: Vec<String> = theirs.iter().map(canonical_json).collect();
    let mine_keys: Vec<String> = mine.iter().map(canonical_json).collect();
    let base_set: HashSet<&String> = base_keys.iter().collect();
    let theirs_set: HashSet<&String> = theirs_keys.iter().collect();
    let mine_set: HashSet<&String> = mine_keys.iter().collect();
    let reordered = |keys: &[String], set: &HashSet<&String>| -> bool {
        let filtered: Vec<&String> = keys.iter().filter(|key| base_set.contains(*key)).collect();
        let base_filtered: Vec<&String> =
            base_keys.iter().filter(|key| set.contains(*key)).collect();
        filtered != base_filtered
    };
    let (first, first_keys, second, second_keys) =
        if reordered(&theirs_keys, &theirs_set) && !reordered(&mine_keys, &mine_set) {
            (theirs, &theirs_keys, mine, &mine_keys)
        } else {
            (mine, &mine_keys, theirs, &theirs_keys)
        };
    let removed: HashSet<String> = base_keys
        .iter()
        .filter(|key| !theirs_set.contains(*key) || !mine_set.contains(*key))
        .cloned()
        .collect();
    let mut merged: Vec<Value> = Vec::new();
    let mut merged_set: HashSet<String> = HashSet::new();
    for (item, key) in first.iter().zip(first_keys) {
        if !removed.contains(key) {
            merged.push(item.clone());
            merged_set.insert(key.clone());
        }
    }
    for (item, key) in second.iter().zip(second_keys) {
        if !merged_set.contains(key) && !base_set.contains(key) {
            merged.push(item.clone());
        }
    }
    merged
}

fn rebase_record(
    base: &Map<String, Value>,
    theirs: &Map<String, Value>,
    mine: &Map<String, Value>,
) -> Map<String, Value> {
    let mut result = theirs.clone();
    let mut names: Vec<&String> = Vec::new();
    for name in base.keys().chain(mine.keys()) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for name in names {
        let in_base = base.contains_key(name);
        let in_mine = mine.contains_key(name);
        if in_base != in_mine
            || (in_base && canonical_json(&base[name]) != canonical_json(&mine[name]))
        {
            if in_mine {
                result.insert(name.clone(), mine[name].clone());
            } else {
                result.remove(name);
            }
        }
    }
    result
}

fn rebase_write(base: Option<&str>, theirs: Option<&str>, mine: Option<&str>) -> Option<String> {
    if theirs == base {
        return mine.map(str::to_owned);
    }
    let sides = [
        parse_json_container(base),
        parse_json_container(theirs),
        parse_json_container(mine),
    ];
    if sides
        .iter()
        .any(|side| matches!(side, JsonSide::Unmergeable))
    {
        return mine.map(str::to_owned);
    }
    let shape_object = sides.iter().find_map(|side| match side {
        JsonSide::Container(Value::Object(_)) => Some(true),
        JsonSide::Container(Value::Array(_)) => Some(false),
        _ => None,
    });
    let Some(shape_object) = shape_object else {
        return mine.map(str::to_owned);
    };
    for side in &sides {
        if let JsonSide::Container(value) = side {
            if matches!(value, Value::Object(_)) != shape_object {
                return mine.map(str::to_owned);
            }
        }
    }
    let rebased = if shape_object {
        let to_map = |side: &JsonSide| match side {
            JsonSide::Container(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        Value::Object(rebase_record(
            &to_map(&sides[0]),
            &to_map(&sides[1]),
            &to_map(&sides[2]),
        ))
    } else {
        let to_vec = |side: &JsonSide| match side {
            JsonSide::Container(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        Value::Array(rebase_list(
            &to_vec(&sides[0]),
            &to_vec(&sides[1]),
            &to_vec(&sides[2]),
        ))
    };
    let empty = match &rebased {
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    if mine.is_none() && empty {
        return None;
    }
    Some(canonical_json(&rebased))
}

fn merge_values(
    current: &Map<String, Value>,
    changes: &Map<String, Value>,
    seed: bool,
    bases: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, PreferencesError> {
    let mut values = current.clone();
    for (key, value) in changes {
        if seed {
            if !value.is_null() && !values.contains_key(key) {
                values.insert(key.clone(), value.clone());
            }
            continue;
        }
        if value.is_null() {
            values.remove(key);
            continue;
        }
        let has_base = bases.is_some_and(|map| map.contains_key(key));
        let base_opt = bases.and_then(|map| map.get(key)).and_then(Value::as_str);
        let theirs = values.get(key).and_then(Value::as_str);
        let mine = value.as_str();
        let next = if has_base {
            rebase_write(base_opt, theirs, mine)
        } else {
            mine.map(str::to_owned)
        };
        match next {
            None => {
                values.remove(key);
            }
            Some(text) => {
                if text.chars().count() > MAX_VALUE_CHARS {
                    return Err(PreferencesError::Refused(format!(
                        "unsupported value for {key}"
                    )));
                }
                values.insert(key.clone(), Value::String(text));
            }
        }
    }
    Ok(values)
}

fn atomic_json_write(path: &Path, document: &Value) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_NAME.to_owned());
    let temp = parent.join(format!(".{name}.{}.tmp", random_hex(6)));
    let bytes = serde_json::to_vec(document).unwrap_or_else(|_| b"{}".to_vec());
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(&bytes)?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

pub fn read_preferences(home: &ProfileHome) -> Result<Value, PreferencesError> {
    let path = preference_store_path(home);
    let (snapshot, corrupt) = read_store(&path)?;
    let _ = corrupt;
    Ok(snapshot.to_json(snapshot.exists))
}

pub fn write_preferences(
    home: &ProfileHome,
    changes: &Map<String, Value>,
    seed: bool,
    bases: Option<&Map<String, Value>>,
) -> Result<Value, PreferencesError> {
    validate_changes(changes)?;
    if let Some(bases) = bases {
        validate_changes(bases)?;
    }
    let path = preference_store_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            PreferencesError::Busy(format!("preferences store is unreadable: {error}"))
        })?;
    }
    let lock = StoreLock::acquire(&path)?;
    let (current, corrupt) = read_store(&path)?;
    let values = merge_values(&current.values, changes, seed, bases)?;
    if values.len() > MAX_KEYS {
        return Err(PreferencesError::Refused(
            "preferences store is full".into(),
        ));
    }
    let total: usize = values
        .iter()
        .map(|(key, value)| {
            key.chars().count() + value.as_str().map(|text| text.chars().count()).unwrap_or(0)
        })
        .sum();
    if total > MAX_TOTAL_CHARS {
        return Err(PreferencesError::Refused(
            "preferences store is full".into(),
        ));
    }
    if values == current.values && (current.exists || values.is_empty()) {
        return Ok(current.to_json(current.exists));
    }
    let revision = current.revision + 1;
    let generation = if current.generation.is_empty() {
        random_hex(8)
    } else {
        current.generation.clone()
    };
    if !lock.still_ours() {
        return Err(PreferencesError::Busy(
            "preferences store lock was taken over".into(),
        ));
    }
    if corrupt && path.exists() {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let backup = path.with_file_name(format!(
            "{}.corrupt-{millis}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        let _ = std::fs::copy(&path, &backup);
    }
    let document = json!({
        "version": 1,
        "generation": generation,
        "revision": revision,
        "values": values,
    });
    atomic_json_write(&path, &document).map_err(|error| {
        PreferencesError::Busy(format!("preferences store is unwritable: {error}"))
    })?;
    Ok(json!({
        "exists": true,
        "revision": revision,
        "values": values,
        "generation": generation,
    }))
}

fn parse_patch(
    body: &[u8],
) -> Result<(Map<String, Value>, Option<Map<String, Value>>, bool), Response> {
    let payload: Value = serde_json::from_slice(body)
        .map_err(|_| Response::json(400, &json!({"detail": "invalid JSON body"})))?;
    let object = payload
        .as_object()
        .ok_or_else(|| Response::json(400, &json!({"detail": "invalid JSON body"})))?;
    let values = match object.get("values") {
        Some(Value::Object(values)) => values.clone(),
        Some(Value::Null) | None => Map::new(),
        _ => {
            return Err(Response::json(
                400,
                &json!({"detail": "values must be an object"}),
            ))
        }
    };
    let bases = match object.get("bases") {
        Some(Value::Object(map)) if !map.is_empty() => Some(map.clone()),
        Some(Value::Object(_)) | Some(Value::Null) | None => None,
        _ => {
            return Err(Response::json(
                400,
                &json!({"detail": "bases must be an object"}),
            ))
        }
    };
    let seed = match object.get("seed") {
        Some(Value::Bool(seed)) => *seed,
        Some(Value::Null) | None => false,
        _ => {
            return Err(Response::json(
                400,
                &json!({"detail": "seed must be a boolean"}),
            ))
        }
    };
    Ok((values, bases, seed))
}

pub fn handle(request: &Request, home: &ProfileHome) -> Response {
    if request.path != "/api/ui-preferences" {
        return Response::error(404, "not found");
    }
    let response = match request.method.as_str() {
        "GET" | "HEAD" => match read_preferences(home) {
            Ok(snapshot) => Response::json(200, &snapshot),
            Err(PreferencesError::Refused(message)) => {
                Response::json(400, &json!({"detail": message}))
            }
            Err(PreferencesError::Busy(message)) => {
                Response::json(503, &json!({"detail": message}))
            }
        },
        "PATCH" => {
            let (values, bases, seed) = match parse_patch(&request.body) {
                Ok(parsed) => parsed,
                Err(response) => return response,
            };
            match write_preferences(home, &values, seed, bases.as_ref()) {
                Ok(snapshot) => Response::json(200, &snapshot),
                Err(PreferencesError::Refused(message)) => {
                    Response::json(400, &json!({"detail": message}))
                }
                Err(PreferencesError::Busy(message)) => {
                    Response::json(503, &json!({"detail": message}))
                }
            }
        }
        _ => method_not_allowed(&request.method, "GET, PATCH"),
    };
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_home(root: PathBuf) -> ProfileHome {
        ProfileHome {
            home: root.clone(),
            root,
            name: "default".into(),
        }
    }

    #[test]
    fn merges_deletes_and_validates_keys() {
        let current = Map::new();
        let mut changes = Map::new();
        changes.insert("hermes.desktop.theme".into(), Value::String("dark".into()));
        let merged = merge_values(&current, &changes, false, None).unwrap();
        assert_eq!(merged["hermes.desktop.theme"], Value::String("dark".into()));

        let mut deletion = Map::new();
        deletion.insert("hermes.desktop.theme".into(), Value::Null);
        let after = merge_values(&merged, &deletion, false, None).unwrap();
        assert!(after.is_empty());

        let mut bad = Map::new();
        bad.insert("other.key".into(), Value::String("x".into()));
        assert!(matches!(
            validate_changes(&bad),
            Err(PreferencesError::Refused(_))
        ));
    }

    #[test]
    fn seeds_only_missing_keys() {
        let mut current = Map::new();
        current.insert("hermes.desktop.a".into(), Value::String("keep".into()));
        let mut changes = Map::new();
        changes.insert("hermes.desktop.a".into(), Value::String("new".into()));
        changes.insert("hermes.desktop.b".into(), Value::String("fill".into()));
        let merged = merge_values(&current, &changes, true, None).unwrap();
        assert_eq!(merged["hermes.desktop.a"], Value::String("keep".into()));
        assert_eq!(merged["hermes.desktop.b"], Value::String("fill".into()));
    }

    #[test]
    fn rebase_record_merges_non_overlapping_mine_changes() {
        let base: Map<String, Value> = serde_json::from_str(r#"{"a":1,"b":2}"#).unwrap();
        let theirs: Map<String, Value> = serde_json::from_str(r#"{"a":1,"b":2,"c":3}"#).unwrap();
        let mine: Map<String, Value> = serde_json::from_str(r#"{"a":9,"b":2}"#).unwrap();
        let result = rebase_record(&base, &theirs, &mine);
        assert_eq!(result["a"], Value::from(9));
        assert_eq!(result["c"], Value::from(3));
    }

    #[test]
    fn writes_under_lock_and_returns_snapshot() {
        let unique = std::env::temp_dir().join(format!(
            "hermes-ui-prefs-{}-{}",
            std::process::id(),
            random_hex(4)
        ));
        std::fs::create_dir_all(&unique).unwrap();
        let home = test_home(unique.clone());
        let mut changes = Map::new();
        changes.insert("hermes.desktop.font".into(), Value::String("serif".into()));
        let snapshot = write_preferences(&home, &changes, false, None).unwrap();
        assert_eq!(snapshot["revision"], Value::from(1));
        assert_eq!(
            snapshot["values"]["hermes.desktop.font"],
            Value::String("serif".into())
        );
        let read = read_preferences(&home).unwrap();
        assert_eq!(read["exists"], Value::Bool(true));
        assert_eq!(
            read["values"]["hermes.desktop.font"],
            Value::String("serif".into())
        );
        let _ = std::fs::remove_dir_all(&unique);
    }
}
