//! Dashboard theme and font routes: `GET /api/dashboard/themes`,
//! `PUT /api/dashboard/theme`, `GET /api/dashboard/font`,
//! `PUT /api/dashboard/font`.
//!
//! Built-in themes ship only `{name, label, description}` — the frontend owns
//! the definitions. User themes under `<launch home>/dashboard-themes/*.yaml`
//! are normalised into the wire format `ThemeProvider` expects.

use crate::error::AppError;
use crate::home::ProfileHome;
use serde_json::{json, Map, Value};
use std::path::Path;

pub const BUILTIN_DASHBOARD_THEMES: [(&str, &str, &str); 8] = [
    (
        "default",
        "Hermes Teal",
        "Classic dark teal — the canonical Hermes look",
    ),
    (
        "default-large",
        "Hermes Teal (Large)",
        "Hermes Teal with bigger fonts and roomier spacing",
    ),
    (
        "nous-blue",
        "Nous Blue",
        "Light mode — vivid Nous-blue accents on cream canvas",
    ),
    ("midnight", "Midnight", "Deep blue-violet with cool accents"),
    ("ember", "Ember", "Warm crimson and bronze — forge vibes"),
    ("mono", "Mono", "Clean grayscale — minimal and focused"),
    (
        "cyberpunk",
        "Cyberpunk",
        "Neon green on black — matrix terminal",
    ),
    (
        "rose",
        "Rosé",
        "Soft pink and warm ivory — easy on the eyes",
    ),
];

pub const FONT_DEFAULT_ID: &str = "theme";
pub const FONT_CHOICES: [&str; 14] = [
    "system-sans",
    "system-serif",
    "system-mono",
    "inter",
    "ibm-plex-sans",
    "work-sans",
    "atkinson-hyperlegible",
    "dm-sans",
    "spectral",
    "fraunces",
    "source-serif",
    "jetbrains-mono",
    "ibm-plex-mono",
    "space-mono",
];

pub const THEME_DEFAULT_TYPOGRAPHY_FONT_SANS: &str = "\"Mona Sans\", system-ui, -apple-system, \"Segoe UI\", Roboto, \"Helvetica Neue\", Arial, sans-serif";
pub const THEME_DEFAULT_TYPOGRAPHY_FONT_MONO: &str =
    "ui-monospace, \"SF Mono\", \"Cascadia Mono\", Menlo, Consolas, monospace";
const THEME_DEFAULT_TYPOGRAPHY: [(&str, &str); 5] = [
    ("fontSans", THEME_DEFAULT_TYPOGRAPHY_FONT_SANS),
    ("fontMono", THEME_DEFAULT_TYPOGRAPHY_FONT_MONO),
    ("baseSize", "15px"),
    ("lineHeight", "1.55"),
    ("letterSpacing", "0"),
];
const THEME_DEFAULT_LAYOUT: [(&str, &str); 2] = [("radius", "0.5rem"), ("density", "comfortable")];
const THEME_OVERRIDE_KEYS: [&str; 19] = [
    "card",
    "cardForeground",
    "popover",
    "popoverForeground",
    "primary",
    "primaryForeground",
    "secondary",
    "secondaryForeground",
    "muted",
    "mutedForeground",
    "accent",
    "accentForeground",
    "destructive",
    "destructiveForeground",
    "success",
    "warning",
    "border",
    "input",
    "ring",
];
const THEME_NAMED_ASSET_KEYS: [&str; 6] = ["bg", "hero", "logo", "crest", "sidebar", "header"];
const THEME_COMPONENT_BUCKETS: [&str; 9] = [
    "card", "header", "footer", "sidebar", "tab", "progress", "badge", "backdrop", "page",
];
const THEME_LAYOUT_VARIANTS: [&str; 3] = ["standard", "cockpit", "tiled"];
const THEME_CUSTOM_CSS_MAX: usize = 32 * 1024;

fn mapping(value: &serde_yaml::Value) -> Option<&serde_yaml::Mapping> {
    value.as_mapping()
}

fn field<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    mapping(value)?.get(serde_yaml::Value::String(key.to_owned()))
}

fn dict_field<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Mapping> {
    field(value, key).and_then(mapping)
}

fn nonempty_str(value: Option<&serde_yaml::Value>) -> Option<&str> {
    let text = value?.as_str()?;
    (!text.trim().is_empty()).then_some(text)
}

fn css_ident(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .filter(|ch| *ch != '-' && *ch != '_')
            .all(char::is_alphanumeric)
}

fn yaml_string(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text.clone()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        serde_yaml::Value::Bool(flag) => Some(if *flag { "True" } else { "False" }.to_owned()),
        _ => None,
    }
}

fn parse_float(value: &serde_yaml::Value) -> Option<f64> {
    match value {
        serde_yaml::Value::Number(number) => number.as_f64(),
        serde_yaml::Value::String(text) => text.trim().parse().ok(),
        serde_yaml::Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn parse_theme_layer(
    value: Option<&serde_yaml::Value>,
    default_hex: &str,
    default_alpha: f64,
) -> Option<Value> {
    match value {
        None | Some(serde_yaml::Value::Null) => {
            Some(json!({"hex": default_hex, "alpha": default_alpha}))
        }
        Some(serde_yaml::Value::String(text)) => Some(json!({"hex": text, "alpha": default_alpha})),
        Some(serde_yaml::Value::Mapping(map)) => {
            let hex = map
                .get(serde_yaml::Value::String("hex".to_owned()))
                .map(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| Some(default_hex.to_owned()))?;
            let alpha = map
                .get(serde_yaml::Value::String("alpha".to_owned()))
                .and_then(parse_float)
                .unwrap_or(default_alpha)
                .clamp(0.0, 1.0);
            Some(json!({"hex": hex, "alpha": alpha}))
        }
        _ => None,
    }
}

fn nonempty_yaml(value: Option<&serde_yaml::Value>) -> Option<serde_yaml::Value> {
    match value? {
        serde_yaml::Value::Null => None,
        serde_yaml::Value::String(text) if text.is_empty() => None,
        serde_yaml::Value::Sequence(items) if items.is_empty() => None,
        serde_yaml::Value::Mapping(map) if map.is_empty() => None,
        serde_yaml::Value::Bool(false) => None,
        other => Some(other.clone()),
    }
}

/// `_normalise_theme_definition`: `None` when unusable (not a mapping, or no
/// non-empty `name`). Accepts the full schema and the loose top-level `colors`
/// / bare-hex form. `customCSS` is clipped, not sanitised (user-authored YAML).
pub fn normalise_theme_definition(data: &serde_yaml::Value) -> Option<Value> {
    if data.as_mapping().is_none() {
        return None;
    }
    let name = nonempty_str(field(data, "name"))?.to_owned();
    let palette_src = dict_field(data, "palette");
    let colors_src = dict_field(data, "colors");
    let layer = |key: &str, default_hex: &str, default_alpha: f64| {
        let source = palette_src
            .and_then(|map| map.get(serde_yaml::Value::String(key.to_owned())))
            .or_else(|| {
                colors_src.and_then(|map| map.get(serde_yaml::Value::String(key.to_owned())))
            });
        parse_theme_layer(source, default_hex, default_alpha)
            .unwrap_or_else(|| json!({"hex": default_hex, "alpha": default_alpha}))
    };
    let raw_noise = palette_src
        .and_then(|map| map.get(serde_yaml::Value::String("noiseOpacity".to_owned())))
        .or_else(|| field(data, "noiseOpacity"));
    let noise = raw_noise.and_then(parse_float).unwrap_or(1.0);
    let warm_glow = nonempty_yaml(
        palette_src
            .and_then(|map| map.get(serde_yaml::Value::String("warmGlow".to_owned())))
            .or_else(|| field(data, "warmGlow")),
    )
    .and_then(|value| yaml_string(&value))
    .unwrap_or_else(|| "rgba(255, 189, 56, 0.35)".to_owned());
    let palette = json!({
        "background": layer("background", "#041c1c", 1.0),
        "midground": layer("midground", "#ffe6cb", 1.0),
        "foreground": layer("foreground", "#ffffff", 0.0),
        "warmGlow": warm_glow,
        "noiseOpacity": noise,
    });

    let typo_src = dict_field(data, "typography");
    let mut typography = Map::new();
    for (key, default) in THEME_DEFAULT_TYPOGRAPHY {
        typography.insert(key.to_owned(), json!(default));
    }
    for key in [
        "fontSans",
        "fontMono",
        "fontDisplay",
        "fontUrl",
        "baseSize",
        "lineHeight",
        "letterSpacing",
    ] {
        if let Some(value) = nonempty_str(
            typo_src.and_then(|map| map.get(serde_yaml::Value::String(key.to_owned()))),
        ) {
            typography.insert(key.to_owned(), json!(value));
        }
    }

    let layout_src = dict_field(data, "layout");
    let mut layout = Map::new();
    for (key, default) in THEME_DEFAULT_LAYOUT {
        layout.insert(key.to_owned(), json!(default));
    }
    if let Some(radius) = nonempty_str(
        layout_src.and_then(|map| map.get(serde_yaml::Value::String("radius".to_owned()))),
    ) {
        layout.insert("radius".to_owned(), json!(radius));
    }
    if let Some(density) = layout_src
        .and_then(|map| map.get(serde_yaml::Value::String("density".to_owned())))
        .and_then(serde_yaml::Value::as_str)
        .filter(|density| matches!(*density, "compact" | "comfortable" | "spacious"))
    {
        layout.insert("density".to_owned(), json!(density));
    }

    let mut result = Map::new();
    result.insert("name".to_owned(), json!(name));
    let label = nonempty_yaml(field(data, "label"))
        .and_then(|value| yaml_string(&value))
        .unwrap_or_else(|| name.clone());
    result.insert("label".to_owned(), json!(label));
    let description = field(data, "description")
        .and_then(yaml_string)
        .unwrap_or_default();
    result.insert("description".to_owned(), json!(description));
    result.insert("palette".to_owned(), palette);
    result.insert("typography".to_owned(), Value::Object(typography));
    result.insert("layout".to_owned(), Value::Object(layout));
    let layout_variant = field(data, "layoutVariant")
        .and_then(serde_yaml::Value::as_str)
        .filter(|variant| THEME_LAYOUT_VARIANTS.contains(variant))
        .unwrap_or("standard");
    result.insert("layoutVariant".to_owned(), json!(layout_variant));

    let mut color_overrides = Map::new();
    if let Some(source) = dict_field(data, "colorOverrides") {
        for key in THEME_OVERRIDE_KEYS {
            if let Some(value) = nonempty_str(source.get(serde_yaml::Value::String(key.to_owned())))
            {
                color_overrides.insert(key.to_owned(), json!(value));
            }
        }
    }
    if !color_overrides.is_empty() {
        result.insert("colorOverrides".to_owned(), Value::Object(color_overrides));
    }

    let mut assets = Map::new();
    for key in THEME_NAMED_ASSET_KEYS {
        if let Some(value) = nonempty_str(field(data, "assets").and_then(|assets| {
            assets
                .as_mapping()
                .and_then(|map| map.get(serde_yaml::Value::String(key.to_owned())))
        })) {
            assets.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(custom) = dict_field(
        field(data, "assets").unwrap_or(&serde_yaml::Value::Null),
        "custom",
    ) {
        let mut clean = Map::new();
        for (key, value) in custom {
            let Some(key) = key.as_str() else {
                continue;
            };
            if css_ident(key) {
                if let Some(value) = nonempty_str(Some(value)) {
                    clean.insert(key.to_owned(), json!(value));
                }
            }
        }
        if !clean.is_empty() {
            assets.insert("custom".to_owned(), Value::Object(clean));
        }
    }
    if !assets.is_empty() {
        result.insert("assets".to_owned(), Value::Object(assets));
    }

    if let Some(css) = field(data, "customCSS")
        .and_then(serde_yaml::Value::as_str)
        .filter(|css| !css.trim().is_empty())
    {
        let clipped: String = css.chars().take(THEME_CUSTOM_CSS_MAX).collect();
        result.insert("customCSS".to_owned(), json!(clipped));
    }

    let mut component_styles = Map::new();
    if let Some(source) = dict_field(data, "componentStyles") {
        for (bucket_key, props) in source {
            let Some(bucket) = bucket_key.as_str() else {
                continue;
            };
            if !THEME_COMPONENT_BUCKETS.contains(&bucket) {
                continue;
            }
            let Some(props) = mapping(props) else {
                continue;
            };
            let mut clean = Map::new();
            for (prop_key, value) in props {
                let Some(prop) = prop_key.as_str() else {
                    continue;
                };
                if !css_ident(prop) {
                    continue;
                }
                if let Some(text) = yaml_string(value) {
                    if !text.trim().is_empty() {
                        clean.insert(prop.to_owned(), json!(text));
                    }
                }
            }
            if !clean.is_empty() {
                component_styles.insert(bucket.to_owned(), Value::Object(clean));
            }
        }
    }
    if !component_styles.is_empty() {
        result.insert(
            "componentStyles".to_owned(),
            Value::Object(component_styles),
        );
    }
    Some(Value::Object(result))
}

/// `_discover_user_themes`: sorted `*.yaml` under `<launch_home>/dashboard-themes`.
pub fn discover_user_themes(launch_home: &Path) -> Vec<Value> {
    let themes_dir = launch_home.join("dashboard-themes");
    if !themes_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&themes_dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("yaml"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let text = text.trim_start_matches('\u{feff}');
            let data: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
            normalise_theme_definition(&data)
        })
        .collect()
}

fn yaml_config_string(home: &ProfileHome, key: &str) -> Option<String> {
    let config = crate::config::load(home, false).ok()?;
    config
        .get("dashboard")
        .and_then(|dashboard| dashboard.get(key))
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_owned)
}

fn set_dashboard_key(home: &ProfileHome, key: &str, raw_yaml: &str) -> Result<(), AppError> {
    crate::config::set(home, &format!("dashboard.{key}"), raw_yaml)?;
    Ok(())
}

pub fn themes_response(home: &ProfileHome, launch_home: &Path) -> Value {
    let active = yaml_config_string(home, "theme").unwrap_or_else(|| "default".to_owned());
    let mut themes: Vec<Value> = BUILTIN_DASHBOARD_THEMES
        .iter()
        .map(|(name, label, description)| {
            json!({"name": name, "label": label, "description": description})
        })
        .collect();
    let mut seen: std::collections::HashSet<String> = themes
        .iter()
        .filter_map(|theme| theme["name"].as_str().map(str::to_owned))
        .collect();
    for theme in discover_user_themes(launch_home) {
        let Some(name) = theme["name"].as_str().map(str::to_owned) else {
            continue;
        };
        if !seen.insert(name.clone()) {
            continue;
        }
        let label = theme["label"].clone();
        let description = theme["description"].clone();
        themes.push(json!({
            "name": name.clone(),
            "label": label,
            "description": description,
            "definition": theme,
        }));
    }
    json!({"themes": themes, "active": active})
}

pub fn set_theme(home: &ProfileHome, name: &str) -> Result<Value, AppError> {
    let scalar = serde_yaml::to_string(name)
        .map(|rendered| rendered.trim_end().to_owned())
        .unwrap_or_else(|_| format!("\"{name}\""));
    set_dashboard_key(home, "theme", &scalar)?;
    Ok(json!({"ok": true, "theme": name}))
}

pub fn font_response(home: &ProfileHome) -> Value {
    let font = yaml_config_string(home, "font")
        .filter(|font| FONT_CHOICES.contains(&font.as_str()))
        .unwrap_or_else(|| FONT_DEFAULT_ID.to_owned());
    json!({"font": font})
}

pub fn set_font(home: &ProfileHome, requested: &str) -> Result<Value, AppError> {
    let font = if FONT_CHOICES.contains(&requested) {
        requested
    } else {
        FONT_DEFAULT_ID
    };
    set_dashboard_key(home, "font", &format!("\"{font}\""))?;
    Ok(json!({"ok": true, "font": font}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_loose_theme_applies_wire_defaults() {
        let data: serde_yaml::Value = serde_yaml::from_str(
            "name: ocean\ncolors:\n  background: '#001122'\ntypography:\n  baseSize: 17px\nlayout:\n  density: spacious\n",
        )
        .unwrap();
        let theme = normalise_theme_definition(&data).unwrap();
        assert_eq!(theme["name"], json!("ocean"));
        assert_eq!(theme["palette"]["background"]["hex"], json!("#001122"));
        assert_eq!(theme["palette"]["midground"]["hex"], json!("#ffe6cb"));
        assert_eq!(theme["palette"]["foreground"]["alpha"], json!(0.0));
        assert_eq!(
            theme["palette"]["warmGlow"],
            json!("rgba(255, 189, 56, 0.35)")
        );
        assert_eq!(theme["typography"]["baseSize"], json!("17px"));
        assert_eq!(theme["layout"]["density"], json!("spacious"));
        assert_eq!(theme["layoutVariant"], json!("standard"));
    }

    #[test]
    fn theme_layers_clamp_alpha_and_drop_blank_fields() {
        let data: serde_yaml::Value = serde_yaml::from_str(
            "name: x\npalette:\n  background:\n    hex: '#111111'\n    alpha: 4\n  midground: '#222222'\ncolorOverrides:\n  primary: '#ff0000'\n  card: ''\nassets:\n  logo: https://example/logo.png\n  hero: ''\ncustomCSS: 'body{}'\n",
        )
        .unwrap();
        let theme = normalise_theme_definition(&data).unwrap();
        assert_eq!(theme["palette"]["background"]["alpha"], json!(1.0));
        assert_eq!(theme["colorOverrides"], json!({"primary": "#ff0000"}));
        assert_eq!(theme["assets"], json!({"logo": "https://example/logo.png"}));
        assert_eq!(theme["customCSS"], json!("body{}"));
    }

    #[test]
    fn missing_name_is_unusable() {
        let data: serde_yaml::Value = serde_yaml::from_str("description: x\n").unwrap();
        assert!(normalise_theme_definition(&data).is_none());
    }
}
