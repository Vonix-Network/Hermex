//! `hermes models` and `hermes model`.
//!
//! The provider registry is the authority for which providers exist, each
//! provider's default model, and whether a route is valid. `model set` writes
//! the validated pair to `config.yaml` in one atomic update, preserving other
//! `model` keys such as a custom provider's `base_url`.

use super::{config_ignored_error, pretty_json, table};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::{self, ProviderRoute};
use clap::{Args, Subcommand};
use serde_json::json;
use serde_yaml::{Mapping, Value};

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
}

#[derive(Debug, Args)]
pub struct ModelArgs {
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
    let json = match &args.command {
        Some(ModelsCommand::List { json }) => *json || args.json,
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
            json!({"provider": name, "default_model": default_model})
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

pub fn model_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: ModelArgs,
) -> Result<String, AppError> {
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
    let names = registry.names();
    if !names.contains(&provider_name) {
        return Err(AppError::InvalidInput(format!(
            "unknown provider {provider_name:?}; available providers: {}",
            names.join(", ")
        )));
    }

    let base_url = match alias_base_url {
        Some(base_url) => Some(base_url),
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
    registry.validate_route(&validated)?;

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
    let serialized = serde_yaml::to_string(&Value::Mapping(model_map))
        .map_err(|error| AppError::Config(error.to_string()))?;
    config::set(home, "model", serialized.trim())?;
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

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}
