//! `hermes models`, `hermes model`, and `hermes providers`.
//!
//! The provider registry is the authority for which providers exist, each
//! provider's default model, and whether a route is valid. The bundled provider
//! catalog (`assets/provider_catalog.json`) is the authority for labels,
//! capabilities, context windows, and per-million pricing. `model set` writes
//! the validated pair to `config.yaml` in one atomic update, preserving other
//! `model` keys such as a custom provider's `base_url`.

use super::{config_ignored_error, pretty_json, table, ProvidersArgs};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::{self, catalog, ProviderRoute};
use clap::{Args, Subcommand};
use serde_json::json;
use serde_yaml::{Mapping, Value};
use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;

const MAX_MODEL_NAME_CHARS: usize = 256;

#[derive(Debug, Args)]
pub struct ModelsArgs {
    /// Output JSON instead of a table
    #[arg(long)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<ModelsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ModelsCommand {
    /// List configured provider/model routes
    List {
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// List the bundled provider catalog with pricing and capabilities
    Providers {
        /// Optional provider slug or alias to show in detail
        provider: Option<String>,
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct ModelArgs {
    /// Clear the local picker cache and show the refreshed provider catalog
    #[arg(long)]
    pub refresh: bool,
    /// Run the interactive provider/model picker
    #[arg(long)]
    pub pick: bool,
    /// OAuth portal URL for provider login
    #[arg(long = "portal-url")]
    pub portal_url: Option<String>,
    /// OAuth inference URL for provider login
    #[arg(long = "inference-url")]
    pub inference_url: Option<String>,
    /// OAuth client id
    #[arg(long = "client-id")]
    pub client_id: Option<String>,
    /// OAuth scope
    #[arg(long)]
    pub scope: Option<String>,
    /// Do not open a browser for provider login
    #[arg(long = "no-browser")]
    pub no_browser: bool,
    /// Provider login timeout in seconds
    #[arg(long)]
    pub timeout: Option<u64>,
    /// CA bundle path for provider login
    #[arg(long = "ca-bundle")]
    pub ca_bundle: Option<String>,
    /// Disable TLS verification for provider login
    #[arg(long)]
    pub insecure: bool,
    #[command(subcommand)]
    pub command: Option<ModelCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ModelCommand {
    /// Show the current default model and provider
    Show,
    /// Set the default provider and model as <provider>/<model> or an alias
    Set {
        /// Route in <provider>/<model> form or a `model_aliases` name
        route: String,
    },
    /// List configured model aliases
    Aliases,
}

struct Configured {
    provider: String,
    model: String,
    base_url: Option<String>,
}

pub fn models_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: ModelsArgs,
) -> Result<String, AppError> {
    if let Some(ModelsCommand::Providers { provider, json }) = &args.command {
        return providers_command(
            home,
            ignore_user_config,
            ProvidersArgs {
                provider: provider.clone(),
                json: *json || args.json,
            },
        );
    }
    let json = match &args.command {
        Some(ModelsCommand::List { json }) => *json || args.json,
        Some(ModelsCommand::Providers { .. }) => unreachable!(),
        None => args.json,
    };
    let config_value = config::load(home, ignore_user_config)?;
    let configured = configured(&config_value);
    let registry = provider::default_provider_registry();
    let providers = registry
        .names()
        .into_iter()
        .map(|name| {
            let default_model = registry.default_model(&name).unwrap_or_default().to_owned();
            let entry = catalog::find(&name);
            let pricing = entry
                .and_then(|entry| entry.pricing.as_ref())
                .map(pricing_json)
                .unwrap_or(serde_json::Value::Null);
            let pricing_display = entry
                .and_then(|entry| entry.pricing.as_ref())
                .map(pricing_display)
                .unwrap_or_else(|| "(not priced)".to_owned());
            json!({
                "provider": name,
                "default_model": default_model,
                "label": entry.map(|entry| entry.label.clone()),
                "auth_type": entry.map(|entry| entry.auth_type.clone()),
                "api_mode": entry.map(|entry| entry.api_mode.clone()),
                "base_url": entry.map(|entry| entry.base_url.clone()),
                "context_window": entry.and_then(|entry| entry.context_window),
                "capabilities": entry.map(|entry| capabilities_json(entry)),
                "pricing": pricing,
                "pricing_display": pricing_display,
            })
        })
        .collect::<Vec<_>>();
    if json {
        return pretty_json(&json!({
            "configured": {
                "provider": non_empty(&configured.provider),
                "model": non_empty(&configured.model),
            },
            "providers": providers,
        }));
    }
    let mut output = format!(
        "Configured default: {}\n\n",
        configured_display(&configured)
    );
    let rows = providers
        .iter()
        .map(|provider| {
            let name = provider["provider"].as_str().unwrap_or("");
            let marker = if configured.provider == name { "*" } else { "" };
            vec![
                name.to_owned(),
                provider["default_model"].as_str().unwrap_or("").to_owned(),
                marker.to_owned(),
            ]
        })
        .collect::<Vec<_>>();
    output.push_str(&table(&["PROVIDER", "DEFAULT MODEL", "CONFIGURED"], &rows));
    Ok(output)
}

/// `hermes providers` and `hermes models providers`: the catalog with pricing.
pub fn providers_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: ProvidersArgs,
) -> Result<String, AppError> {
    let configured = configured(&config::load(home, ignore_user_config)?);
    if let Some(query) = args.provider.as_deref() {
        let entry = catalog::find(query).ok_or_else(|| {
            AppError::InvalidInput(format!(
                "unknown provider {query:?}; available providers: {}",
                catalog::entries()
                    .iter()
                    .map(|entry| entry.slug.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        if args.json {
            return pretty_json(&entry_json(entry, configured.provider == entry.slug));
        }
        let mut output = String::new();
        output.push_str(&format!("Provider:        {}\n", entry.slug));
        output.push_str(&format!("Label:           {}\n", entry.label));
        output.push_str(&format!("Auth:            {}\n", entry.auth_type));
        output.push_str(&format!("API mode:        {}\n", entry.api_mode));
        output.push_str(&format!("Base URL:        {}\n", entry.base_url));
        output.push_str(&format!(
            "Default model:   {}\n",
            entry.default_model.as_deref().unwrap_or("(not set)")
        ));
        output.push_str(&format!(
            "Context window:  {}\n",
            entry
                .context_window
                .map(|value| value.to_string())
                .unwrap_or_else(|| "(unknown)".to_owned())
        ));
        output.push_str(&format!(
            "Capabilities:    tools={} streaming={} vision={} audio={} reasoning={}\n",
            yes_no(entry.capabilities.tools),
            yes_no(entry.capabilities.streaming),
            optional_yes_no(entry.capabilities.vision),
            optional_yes_no(entry.capabilities.audio),
            optional_yes_no(entry.capabilities.reasoning),
        ));
        output.push_str(&format!(
            "Pricing:         {}\n",
            entry
                .pricing
                .as_ref()
                .map(pricing_display)
                .unwrap_or_else(|| "(not priced in catalog)".to_owned())
        ));
        output.push_str(&format!(
            "Configured:      {}\n",
            yes_no(configured.provider == entry.slug)
        ));
        return Ok(output);
    }
    let providers = catalog::entries();
    if args.json {
        let rows = providers
            .iter()
            .map(|entry| entry_json(entry, configured.provider == entry.slug))
            .collect::<Vec<_>>();
        return pretty_json(&json!({
            "configured": {
                "provider": non_empty(&configured.provider),
                "model": non_empty(&configured.model),
            },
            "providers": rows,
        }));
    }
    let rows = providers
        .iter()
        .map(|entry| {
            vec![
                entry.slug.clone(),
                entry.label.clone(),
                entry.default_model.clone().unwrap_or_default(),
                entry
                    .context_window
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_owned()),
                entry
                    .pricing
                    .as_ref()
                    .map(pricing_display)
                    .unwrap_or_else(|| "(not priced)".to_owned()),
                if configured.provider == entry.slug {
                    "*".to_owned()
                } else {
                    String::new()
                },
            ]
        })
        .collect::<Vec<_>>();
    Ok(table(
        &[
            "PROVIDER",
            "LABEL",
            "DEFAULT MODEL",
            "CONTEXT",
            "PRICING",
            "CONFIGURED",
        ],
        &rows,
    ))
}

pub fn model_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: ModelArgs,
) -> Result<String, AppError> {
    if args.portal_url.is_some()
        || args.inference_url.is_some()
        || args.client_id.is_some()
        || args.scope.is_some()
        || args.no_browser
        || args.timeout.is_some()
        || args.ca_bundle.is_some()
        || args.insecure
    {
        return Err(crate::operations::unsupported_effect(
            "provider OAuth login",
        ));
    }
    let interactive =
        args.refresh && (args.pick || (args.command.is_none() && std::io::stdin().is_terminal()));
    if args.refresh {
        clear_picker_cache(home)?;
    }
    if args.pick || interactive {
        return super::models_picker::run(home, ignore_user_config);
    }
    if args.refresh && args.command.is_none() {
        return providers_command(
            home,
            ignore_user_config,
            ProvidersArgs {
                provider: None,
                json: false,
            },
        );
    }
    match args.command.unwrap_or(ModelCommand::Show) {
        ModelCommand::Show => {
            let configured = configured(&config::load(home, ignore_user_config)?);
            Ok(format!(
                "Current model:    {}\nActive provider:  {}\n",
                if configured.model.is_empty() {
                    "(not set)"
                } else {
                    &configured.model
                },
                if configured.provider.is_empty() {
                    "(not set)"
                } else {
                    &configured.provider
                }
            ))
        }
        ModelCommand::Set { route } => set(home, ignore_user_config, &route),
        ModelCommand::Aliases => {
            let aliases = provider::model_aliases(&config::load(home, ignore_user_config)?);
            if aliases.is_empty() {
                return Ok("No model aliases configured.\n".to_owned());
            }
            let rows = aliases
                .iter()
                .map(|alias| {
                    vec![
                        alias.name.clone(),
                        alias.provider.clone(),
                        alias.model.clone(),
                        alias.base_url.clone().unwrap_or_default(),
                    ]
                })
                .collect::<Vec<_>>();
            Ok(table(&["ALIAS", "PROVIDER", "MODEL", "ENDPOINT"], &rows))
        }
    }
}

pub(super) fn picker_cache_path(home: &ProfileHome) -> PathBuf {
    home.home.join("models_picker_cache.json")
}

/// Remove the local picker cache (never follows or removes a symlink target).
pub fn clear_picker_cache(home: &ProfileHome) -> Result<(), AppError> {
    let path = picker_cache_path(home);
    match fs::symlink_metadata(&path) {
        Ok(_) => fs::remove_file(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(crate) fn set_route(
    home: &ProfileHome,
    ignore_user_config: bool,
    route: &str,
) -> Result<String, AppError> {
    set(home, ignore_user_config, route)
}

fn set(home: &ProfileHome, ignore_user_config: bool, route: &str) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    let loaded = config::load_unexpanded(home, ignore_user_config)?;
    let current = configured(&loaded);
    let alias = (!route.contains('/'))
        .then(|| provider::resolve_alias(&loaded, route))
        .flatten();
    let (provider_name, model_name, alias_base_url) = match alias {
        Some(alias) => (
            alias.provider.trim().to_ascii_lowercase(),
            alias.model,
            alias.base_url,
        ),
        None => {
            let (provider_name, model_name) = route.split_once('/').ok_or_else(|| {
                AppError::InvalidInput(
                    "model set expects <provider>/<model> or a configured alias, e.g. \
                     'ollama/qwen3.5:4b'"
                        .to_owned(),
                )
            })?;
            (
                provider_name.trim().to_ascii_lowercase(),
                model_name.trim().to_owned(),
                None,
            )
        }
    };
    let model_name = model_name.as_str();
    if provider_name.is_empty() || model_name.is_empty() {
        return Err(AppError::InvalidInput(
            "model set expects a non-empty provider and model: <provider>/<model>".to_owned(),
        ));
    }
    if model_name.chars().count() > MAX_MODEL_NAME_CHARS {
        return Err(AppError::InvalidInput(format!(
            "model name exceeds the {MAX_MODEL_NAME_CHARS}-character limit"
        )));
    }
    if model_name.chars().any(char::is_control) {
        return Err(AppError::InvalidInput(
            "model name must not contain control characters".to_owned(),
        ));
    }

    let registry = provider::default_provider_registry();
    let provider_name = provider::runtime::canonical_provider(&provider_name);
    let catalog_known = catalog::find(&provider_name).is_some();
    let custom_entry = crate::custom_endpoints::provider_entry(home, &provider_name);
    if !registry.names().contains(&provider_name)
        && !catalog_known
        && provider_name != "custom"
        && custom_entry.is_none()
    {
        let mut available = provider::catalog::entries()
            .iter()
            .map(|entry| entry.slug.clone())
            .collect::<Vec<_>>();
        available.sort();
        available.extend(registry.names());
        available.sort();
        available.dedup();
        return Err(AppError::InvalidInput(format!(
            "unknown provider {provider_name:?}; available providers: {}",
            available.join(", ")
        )));
    }

    let base_url = match alias_base_url {
        Some(base_url) => Some(base_url),
        None if custom_entry.is_some() => custom_entry
            .as_ref()
            .and_then(|entry| entry.get("base_url").and_then(serde_json::Value::as_str))
            .map(str::to_owned),
        None if provider_name == current.provider || provider_name == "custom" => {
            current.base_url.clone()
        }
        None => None,
    };
    let validated = ProviderRoute {
        provider: provider_name.clone(),
        model: model_name.to_owned(),
        base_url: base_url.clone(),
    };
    if custom_entry.is_some() {
        provider::runtime::validate_custom_endpoint_route(&validated)?;
    } else if catalog_known || provider_name == "custom" {
        provider::runtime::validate_route(&validated)?;
    } else {
        registry.validate_route(&validated)?;
    }

    let mut model_map = config::get(&loaded, "model")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_else(Mapping::new);
    model_map.insert(
        Value::String("provider".to_owned()),
        Value::String(provider_name.clone()),
    );
    model_map.insert(
        Value::String("default".to_owned()),
        Value::String(model_name.to_owned()),
    );
    match base_url {
        Some(base_url) => {
            model_map.insert(
                Value::String("base_url".to_owned()),
                Value::String(base_url),
            );
        }
        None => {
            model_map.remove(Value::String("base_url".to_owned()));
        }
    }
    let switching_from_custom = custom_entry.is_none()
        && provider_name != "custom"
        && (current.provider.eq_ignore_ascii_case("custom")
            || crate::custom_endpoints::provider_entry(home, &current.provider).is_some());
    if let Some(entry) = &custom_entry {
        model_map.remove(Value::String("api_key".to_owned()));
        match entry
            .get("api_mode")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
        {
            Some(mode) => {
                model_map.insert(
                    Value::String("api_mode".to_owned()),
                    Value::String(mode.to_ascii_lowercase()),
                );
            }
            None => {
                model_map.remove(Value::String("api_mode".to_owned()));
            }
        }
        match entry
            .get("key_env")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            Some(name) => {
                model_map.insert(
                    Value::String("key_env".to_owned()),
                    Value::String(name.to_owned()),
                );
            }
            None => {
                model_map.remove(Value::String("key_env".to_owned()));
            }
        }
    } else if switching_from_custom {
        for field in ["api_key", "api_mode", "key_env"] {
            model_map.remove(Value::String(field.to_owned()));
        }
    }
    let serialized = serde_yaml::to_string(&Value::Mapping(model_map))
        .map_err(|error| AppError::Config(error.to_string()))?;
    config::set(home, "model", serialized.trim())?;
    if custom_entry.is_some() && !provider_name.eq_ignore_ascii_case("custom") {
        crate::custom_endpoints::ensure_provider_in_config(home, &provider_name)
            .map_err(AppError::Config)?;
    }
    Ok(format!("Default model set: {provider_name}/{model_name}\n"))
}

fn configured(config_value: &Value) -> Configured {
    let mut configured = Configured {
        provider: String::new(),
        model: String::new(),
        base_url: None,
    };
    match config::get(config_value, "model") {
        Some(Value::String(model)) => configured.model = model.trim().to_owned(),
        Some(Value::Mapping(map)) => {
            configured.provider = map
                .get(Value::String("provider".to_owned()))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            configured.model = map
                .get(Value::String("default".to_owned()))
                .or_else(|| map.get(Value::String("model".to_owned())))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            configured.base_url = map
                .get(Value::String("base_url".to_owned()))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|base_url| !base_url.is_empty())
                .map(str::to_owned);
        }
        _ => {}
    }
    configured
}

fn configured_display(configured: &Configured) -> String {
    match (configured.provider.as_str(), configured.model.as_str()) {
        ("", "") => "(not set)".to_owned(),
        (provider, "") => format!("{provider}/(default not set)"),
        ("", model) => format!("(provider not set)/{model}"),
        (provider, model) => format!("{provider}/{model}"),
    }
}

pub(super) fn pricing_display(pricing: &catalog::Pricing) -> String {
    let mut text = format!(
        "${:.2}/M in, ${:.2}/M out",
        pricing.input_per_million, pricing.output_per_million
    );
    if let Some(cache_read) = pricing.cache_read_per_million {
        text.push_str(&format!(", cache read ${cache_read:.2}/M"));
    }
    if let Some(cache_write) = pricing.cache_write_per_million {
        text.push_str(&format!(", cache write ${cache_write:.2}/M"));
    }
    text
}

fn pricing_json(pricing: &catalog::Pricing) -> serde_json::Value {
    json!({
        "input_per_million": pricing.input_per_million,
        "output_per_million": pricing.output_per_million,
        "cache_read_per_million": pricing.cache_read_per_million,
        "cache_write_per_million": pricing.cache_write_per_million,
        "display": pricing_display(pricing),
    })
}

fn capabilities_json(entry: &catalog::ProviderEntry) -> serde_json::Value {
    json!({
        "tools": entry.capabilities.tools,
        "streaming": entry.capabilities.streaming,
        "vision": entry.capabilities.vision,
        "audio": entry.capabilities.audio,
        "reasoning": entry.capabilities.reasoning,
    })
}

fn entry_json(entry: &catalog::ProviderEntry, is_configured: bool) -> serde_json::Value {
    json!({
        "slug": entry.slug,
        "provider": entry.slug,
        "label": entry.label,
        "auth_type": entry.auth_type,
        "api_mode": entry.api_mode,
        "base_url": entry.base_url,
        "base_url_env_var": entry.base_url_env_var,
        "api_key_env_vars": entry.api_key_env_vars,
        "default_model": entry.default_model,
        "context_window": entry.context_window,
        "capabilities": capabilities_json(entry),
        "pricing": entry.pricing.as_ref().map(pricing_json),
        "pricing_display": entry
            .pricing
            .as_ref()
            .map(pricing_display)
            .unwrap_or_else(|| "(not priced)".to_owned()),
        "source": entry.source,
        "configured": is_configured,
    })
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn optional_yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}
