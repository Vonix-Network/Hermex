//! Interactive provider/model picker for `hermes model`.
//!
//! Deterministic on pipes: reads a provider selection (number or slug/alias)
//! followed by a model line from stdin, validates through the same `model set`
//! path, and records the selection in a small profile-local cache.

use super::models::{self, picker_cache_path};
use super::{atomic_json_write, ensure_private_dir};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::{self, catalog};
use serde_json::json;
use std::io::{BufRead, Write};

pub fn run(home: &ProfileHome, ignore_user_config: bool) -> Result<String, AppError> {
    let registry = provider::default_provider_registry();
    let mut entries: Vec<(String, String, String, String)> = Vec::new();
    for entry in catalog::entries() {
        if entry.slug == "mock" {
            continue;
        }
        let default_model = entry.default_model.clone().unwrap_or_default();
        let pricing = entry
            .pricing
            .as_ref()
            .map(models::pricing_display)
            .unwrap_or_else(|| "(not priced)".to_owned());
        entries.push((
            entry.slug.clone(),
            entry.label.clone(),
            default_model,
            pricing,
        ));
    }
    for name in registry.names() {
        if entries.iter().any(|(slug, _, _, _)| slug == &name) {
            continue;
        }
        let label = catalog::find(&name)
            .map(|entry| entry.label.clone())
            .unwrap_or_else(|| name.clone());
        let default_model = registry.default_model(&name).unwrap_or_default().to_owned();
        entries.push((name, label, default_model, "(local)".to_owned()));
    }
    let names: Vec<String> = entries.iter().map(|(slug, _, _, _)| slug.clone()).collect();
    let mut output = String::new();
    output.push_str("Select a provider:\n");
    for (index, (name, label, default_model, pricing)) in entries.iter().enumerate() {
        output.push_str(&format!(
            "  {}. {name} - {label} (default: {default_model}; {pricing})\n",
            index + 1
        ));
    }
    output.push_str("Provider> ");
    write!(std::io::stdout(), "{output}")?;
    std::io::stdout().flush()?;

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let selection = lines
        .next()
        .transpose()?
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .ok_or_else(|| AppError::InvalidInput("no provider selected".to_owned()))?;
    let provider_name = if let Ok(index) = selection.parse::<usize>() {
        names.get(index.saturating_sub(1)).cloned().ok_or_else(|| {
            AppError::InvalidInput(format!(
                "selection {selection:?} is out of range; choose 1..={}",
                names.len()
            ))
        })?
    } else {
        let normalized = selection.trim().to_ascii_lowercase();
        let canonical = catalog::find(&normalized)
            .map(|entry| entry.slug.clone())
            .unwrap_or(normalized);
        if !names.iter().any(|name| name == &canonical) {
            return Err(AppError::InvalidInput(format!(
                "unknown provider {selection:?}; available providers: {}",
                names.join(", ")
            )));
        }
        canonical
    };

    let default_model = registry
        .default_model(&provider_name)
        .ok()
        .map(str::to_owned)
        .or_else(|| catalog::default_model(&provider_name).map(str::to_owned))
        .unwrap_or_default();
    write!(std::io::stdout(), "Model [{default_model}]> ")?;
    std::io::stdout().flush()?;
    let model = lines
        .next()
        .transpose()?
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .unwrap_or_else(|| default_model.clone());
    if model.is_empty() {
        return Err(AppError::InvalidInput(
            "no default model is known for this provider; enter a model name".to_owned(),
        ));
    }

    let result = models::set_route(
        home,
        ignore_user_config,
        &format!("{provider_name}/{model}"),
    )?;
    let cache_path = picker_cache_path(home);
    if let Some(parent) = cache_path.parent() {
        ensure_private_dir(home, parent)?;
    }
    atomic_json_write(
        &cache_path,
        &json!({
            "provider": provider_name,
            "model": model,
            "configured": config::load(home, ignore_user_config)
                .ok()
                .and_then(|value| config::get(&value, "model").cloned())
                .unwrap_or(serde_yaml::Value::Null),
        }),
    )?;
    Ok(format!(
        "{}\nPicker cache: {}\n",
        result.trim_end(),
        cache_path.display()
    ))
}
