//! Skin engine and `hermes skin` command.
//!
//! Ported from the pinned oracle's `hermes_cli/skin_engine.py` and
//! `hermes_cli/skin_cmd.py`: nine builtin skins, user skins under
//! `<HERMES_HOME>/skins/*.yaml`, the merged runtime skin config, and the
//! `list` / `use` / `set` CLI surface including fork-to-`<name>-custom.yaml`
//! when a builtin is tweaked.

use crate::error::AppError;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const BUILTIN_SKINS_JSON: &str = include_str!("skins_builtin.json");

/// Oracle `_BUILTIN_SKINS` insertion order (`serde_json::Map` is a `BTreeMap`
/// without `preserve_order`, so listing must use this explicit order).
pub const BUILTIN_SKIN_NAMES: [&str; 9] = [
    "default",
    "ares",
    "mono",
    "slate",
    "daylight",
    "warm-lightmode",
    "poseidon",
    "sisyphus",
    "charizard",
];

/// Resolved runtime skin config (oracle `_build_skin_config`).
#[derive(Clone, Debug, PartialEq)]
pub struct SkinConfig {
    pub name: String,
    pub description: String,
    pub colors: serde_json::Map<String, serde_json::Value>,
    pub spinner: serde_json::Value,
    pub branding: serde_json::Value,
    pub light_colors: serde_json::Value,
    pub dark_colors: serde_json::Value,
    pub tool_prefix: String,
    pub tool_emojis: serde_json::Value,
    pub banner_logo: String,
    pub banner_hero: String,
    pub custom_css: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkinEntry {
    pub name: String,
    pub description: String,
    pub source: &'static str,
}

static BUILTINS: LazyLock<serde_json::Map<String, serde_json::Value>> = LazyLock::new(|| {
    serde_json::from_str::<serde_json::Value>(BUILTIN_SKINS_JSON)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
});

fn builtin_map() -> &'static serde_json::Map<String, serde_json::Value> {
    &BUILTINS
}

fn yaml_to_json(value: &serde_yaml::Value) -> Option<serde_json::Value> {
    // Round-trip through serde_json so numbers/strings/bools/maps/lists keep
    // their JSON representation and non-string keys fail cleanly.
    let text = serde_json::to_string(&YamlJsonRef(value)).ok()?;
    serde_json::from_str(&text).ok()
}

struct YamlJsonRef<'a>(&'a serde_yaml::Value);

impl serde::Serialize for YamlJsonRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            serde_yaml::Value::Null => serializer.serialize_unit(),
            serde_yaml::Value::Bool(value) => serializer.serialize_bool(*value),
            serde_yaml::Value::Number(value) => {
                if let Some(int) = value.as_i64() {
                    serializer.serialize_i64(int)
                } else if let Some(int) = value.as_u64() {
                    serializer.serialize_u64(int)
                } else if let Some(float) = value.as_f64() {
                    serializer.serialize_f64(float)
                } else {
                    serializer.serialize_unit()
                }
            }
            serde_yaml::Value::String(value) => serializer.serialize_str(value),
            serde_yaml::Value::Sequence(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&YamlJsonRef(item))?;
                }
                seq.end()
            }
            serde_yaml::Value::Mapping(mapping) => {
                let mut map = serializer.serialize_map(Some(mapping.len()))?;
                for (key, value) in mapping {
                    let key = match key {
                        serde_yaml::Value::String(value) => value.clone(),
                        other => serde_yaml::to_string(other)
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                    };
                    map.serialize_entry(&key, &YamlJsonRef(value))?;
                }
                map.end()
            }
            serde_yaml::Value::Tagged(tagged) => YamlJsonRef(&tagged.value).serialize(serializer),
        }
    }
}

/// Load one user YAML skin. Returns `None` when missing, unreadable, not a
/// mapping, or missing a string `name` (matching `_load_skin_from_yaml`).
fn load_skin_from_yaml(path: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    let raw = raw.trim_start_matches('\u{feff}');
    let parsed: serde_yaml::Value = serde_yaml::from_str(raw).ok()?;
    if !parsed.is_mapping() {
        return None;
    }
    let data = yaml_to_json(&parsed)?;
    data.get("name").and_then(serde_json::Value::as_str)?;
    Some(data)
}

/// Oracle `_build_skin_config`: merge `colors`, `spinner`, `branding` over the
/// default skin; `light_colors`/`dark_colors` are taken as-is (never merged).
pub fn build_skin_config(data: &serde_json::Value) -> SkinConfig {
    let builtins = builtin_map();
    let default = builtins
        .get("default")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let mut colors = default
        .get("colors")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(overrides) = data.get("colors").and_then(serde_json::Value::as_object) {
        for (key, value) in overrides {
            colors.insert(key.clone(), value.clone());
        }
    }
    let merge = |key: &str| -> serde_json::Value {
        let mut base = default
            .get(key)
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(overrides) = data.get(key).and_then(serde_json::Value::as_object) {
            for (name, value) in overrides {
                base.insert(name.clone(), value.clone());
            }
        }
        serde_json::Value::Object(base)
    };
    let section = |key: &str| -> serde_json::Value {
        serde_json::Value::Object(
            data.get(key)
                .and_then(serde_json::Value::as_object)
                .cloned()
                .unwrap_or_default(),
        )
    };
    let spinner = merge("spinner");
    let branding = merge("branding");
    let tool_emojis = section("tool_emojis");
    let tool_prefix = data
        .get("tool_prefix")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            default
                .get("tool_prefix")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("┊")
        .to_owned();
    let text = |key: &str| -> String {
        data.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let mut custom_css: String = match data.get("customCSS") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    custom_css = custom_css.trim().chars().take(32 * 1024).collect();
    SkinConfig {
        name: data
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_owned(),
        description: text("description"),
        colors,
        spinner,
        branding,
        light_colors: section("light_colors"),
        dark_colors: section("dark_colors"),
        tool_prefix,
        tool_emojis,
        banner_logo: text("banner_logo"),
        banner_hero: text("banner_hero"),
        custom_css,
    }
}

/// All skins: builtins in oracle order, then user skins sorted by file name.
pub fn list_skins(home: &Path) -> Vec<SkinEntry> {
    let mut entries: Vec<SkinEntry> = BUILTIN_SKIN_NAMES
        .iter()
        .filter_map(|name| builtin_map().get(*name).map(|data| (*name, data)))
        .map(|(name, data)| SkinEntry {
            name: name.to_owned(),
            description: data
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            source: "builtin",
        })
        .collect();
    let dir = home.join("skins");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("yaml")
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    for path in files {
        let Some(data) = load_skin_from_yaml(&path) else {
            continue;
        };
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let name = data
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| stem.clone());
        if entries.iter().any(|entry| entry.name == name) {
            continue;
        }
        entries.push(SkinEntry {
            name,
            description: data
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            source: "user",
        });
    }
    entries
}

fn user_skin_path(home: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return None;
    }
    Some(home.join("skins").join(format!("{name}.yaml")))
}

/// Resolve a named skin: user YAML first, then builtin, then `default`.
pub fn load_skin(home: &Path, name: &str) -> SkinConfig {
    if let Some(path) = user_skin_path(home, name) {
        if path.is_file() {
            if let Some(data) = load_skin_from_yaml(&path) {
                return build_skin_config(&data);
            }
        }
    }
    if let Some(data) = builtin_map().get(name) {
        return build_skin_config(data);
    }
    build_skin_config(
        builtin_map()
            .get("default")
            .unwrap_or(&serde_json::Value::Null),
    )
}

/// Configured active skin name (`display.skin`), defaulting to `"default"`.
pub fn configured_skin_name(config: &serde_yaml::Value) -> String {
    config
        .get("display")
        .and_then(|display| display.get("skin"))
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("default")
        .to_owned()
}

fn display_home(home: &Path) -> String {
    match std::env::var_os("HOME") {
        Some(user_home) if !user_home.is_empty() => {
            let user_home = PathBuf::from(user_home);
            match home.strip_prefix(&user_home) {
                Ok(relative) => format!("~/{}", relative.to_string_lossy().replace('\\', "/")),
                Err(_) => home.to_string_lossy().into_owned(),
            }
        }
        _ => home.to_string_lossy().into_owned(),
    }
}

fn write_yaml_atomic(path: &Path, data: &serde_json::Value) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_yaml::to_string(data)
        .map_err(|error| AppError::Config(format!("failed to serialise skin: {error}")))?;
    let temp = path.with_extension(format!("yaml.tmp-{}", std::process::id()));
    std::fs::write(&temp, body)?;
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error.into())
        }
    }
}

pub enum SkinCommand {
    List,
    Use {
        name: String,
    },
    Set {
        key: String,
        value: String,
        skin: Option<String>,
    },
}

fn yaml_scalar(text: &str) -> String {
    serde_yaml::to_string(text)
        .map(|rendered| rendered.trim_end().to_owned())
        .unwrap_or_else(|_| format!("\"{text}\""))
}

fn is_hex_color(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn skin_command(
    home: &crate::home::ProfileHome,
    ignore_user_config: bool,
    command: SkinCommand,
) -> Result<String, AppError> {
    let config = crate::config::load(home, ignore_user_config)?;
    let active = configured_skin_name(&config);
    match command {
        SkinCommand::List => {
            let mut out = String::new();
            for entry in list_skins(&home.home) {
                let mark = if entry.name == active { "*" } else { " " };
                out.push_str(&format!(
                    "{} {:<16} {:<8} {}\n",
                    mark, entry.name, entry.source, entry.description
                ));
            }
            Ok(out)
        }
        SkinCommand::Use { name } => {
            if ignore_user_config {
                return Err(crate::cli::config_ignored_error());
            }
            crate::config::set(home, "display.skin", &yaml_scalar(&name))?;
            Ok(format!("✓ active skin → {name} (live within ~1s)\n"))
        }
        SkinCommand::Set { key, value, skin } => {
            if ignore_user_config {
                return Err(crate::cli::config_ignored_error());
            }
            if !is_hex_color(&value) {
                return Err(AppError::OracleFailure(format!(
                    "✗ '{value}' is not a #rrggbb hex color"
                )));
            }
            let requested = skin.unwrap_or_else(|| active.clone());
            let mut target = requested.clone();
            let mut data = match user_skin_path(&home.home, &target) {
                Some(path) if path.is_file() => load_skin_from_yaml(&path).unwrap_or_else(|| {
                    let mut map = serde_json::Map::new();
                    map.insert("name".to_owned(), serde_json::json!(target));
                    serde_json::Value::Object(map)
                }),
                _ => {
                    let resolved = load_skin(&home.home, &target);
                    target = format!("{target}-custom");
                    let mut map = serde_json::Map::new();
                    map.insert("name".to_owned(), serde_json::json!(target));
                    map.insert(
                        "description".to_owned(),
                        serde_json::json!(format!("{requested} + custom {key}")),
                    );
                    map.insert(
                        "colors".to_owned(),
                        serde_json::Value::Object(resolved.colors.clone()),
                    );
                    map.insert("branding".to_owned(), resolved.branding.clone());
                    map.insert(
                        "tool_prefix".to_owned(),
                        serde_json::json!(resolved.tool_prefix),
                    );
                    serde_json::Value::Object(map)
                }
            };
            let object = data
                .as_object_mut()
                .ok_or_else(|| AppError::Config("skin data is not a mapping".to_owned()))?;
            object
                .entry("name".to_owned())
                .or_insert_with(|| serde_json::json!(target));
            let colors = object
                .entry("colors".to_owned())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(colors) = colors.as_object_mut() {
                colors.insert(key.clone(), serde_json::json!(value));
            }
            let path = user_skin_path(&home.home, &target)
                .ok_or_else(|| AppError::InvalidInput(format!("invalid skin name '{target}'")))?;
            write_yaml_atomic(&path, &data)?;
            if target != requested {
                crate::config::set(home, "display.skin", &yaml_scalar(&target))?;
            }
            Ok(format!(
                "✓ {key} = {value} in {}/skins/{target}.yaml (live within ~1s)\n",
                display_home(&home.home)
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_skins_load_with_default_merge() {
        assert_eq!(builtin_map().len(), 9);
        let ares = load_skin(Path::new("/nonexistent-home"), "ares");
        assert_eq!(ares.name, "ares");
        assert!(ares.colors.contains_key("ui_accent"));
        assert_eq!(ares.tool_prefix, "╎");
        let missing = load_skin(Path::new("/nonexistent-home"), "nope");
        assert_eq!(missing.name, "default");
    }

    #[test]
    fn user_skin_listed_and_loaded_before_builtin() {
        let home = std::env::temp_dir().join(format!("hermes-skin-test-{}", std::process::id()));
        let skins = home.join("skins");
        std::fs::create_dir_all(&skins).unwrap();
        std::fs::write(
            skins.join("ocean.yaml"),
            "name: ocean\ndescription: blue\ncolors:\n  primary: '#112233'\n",
        )
        .unwrap();
        let listed = list_skins(&home);
        assert!(listed
            .iter()
            .any(|entry| entry.name == "ocean" && entry.source == "user"));
        let loaded = load_skin(&home, "ocean");
        assert_eq!(loaded.description, "blue");
        assert_eq!(
            loaded.colors.get("primary"),
            Some(&serde_json::json!("#112233"))
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn configured_skin_name_defaults() {
        assert_eq!(configured_skin_name(&serde_yaml::Value::Null), "default");
        let config: serde_yaml::Value =
            serde_yaml::from_str("display:\n  skin: ' ares '\n").unwrap();
        assert_eq!(configured_skin_name(&config), "ares");
    }
}
