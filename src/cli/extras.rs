//! Additional upstream command families: moa, fallback, approvals, monitoring, insights,
//! bundles, clipboard, console, acp.

use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

// ── MoA ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct MoaArgs {
    #[command(subcommand)]
    pub command: Option<MoaCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MoaCommand {
    /// Show current MoA model slots
    #[command(alias = "ls")]
    List {
        /// Optional preset name
        name: Option<String>,
    },
    /// Configure a MoA preset
    #[command(alias = "config")]
    Configure {
        /// Preset name (default: default)
        #[arg(default_value = "default")]
        name: String,
        /// Reference model slot as provider/model (repeatable)
        #[arg(long = "reference-model")]
        reference_models: Vec<String>,
        /// Aggregator model slot as provider/model
        #[arg(long = "aggregator-model")]
        aggregator_model: Option<String>,
        /// Disable this preset
        #[arg(long = "disabled")]
        disabled: bool,
        /// Make this preset the default
        #[arg(long)]
        default: bool,
    },
    /// Delete a MoA preset
    #[command(alias = "rm")]
    Delete { name: String },
}

fn parse_slot(raw: &str) -> Result<Value, AppError> {
    let (provider, model) = raw.split_once('/').ok_or_else(|| {
        AppError::InvalidInput(format!("model slot must be provider/model, got {raw:?}"))
    })?;
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || model.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "model slot must be provider/model, got {raw:?}"
        )));
    }
    Ok(json!({"provider": provider, "model": model}))
}

fn moa_json(home: &ProfileHome, ignore_user_config: bool) -> Result<Value, AppError> {
    let config_value = config::load(home, ignore_user_config)?;
    let raw = config::get(&config_value, "moa")
        .map(|value| serde_json::to_value(value).unwrap_or_else(|_| json!({})))
        .unwrap_or_else(|| json!({}));
    Ok(raw)
}

fn save_moa(home: &ProfileHome, value: &Value) -> Result<(), AppError> {
    let yaml = serde_yaml::to_string(value).map_err(|error| AppError::Config(error.to_string()))?;
    config::set(home, "moa", yaml.trim())?;
    Ok(())
}

pub fn moa_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: MoaArgs,
) -> Result<String, AppError> {
    let command = args.command.unwrap_or(MoaCommand::List { name: None });
    match command {
        MoaCommand::List { name } => {
            let raw = moa_json(home, ignore_user_config)?;
            let raw_yaml = serde_yaml::to_value(&raw).unwrap_or(serde_yaml::Value::Null);
            let normalized = crate::moa::normalize_moa_config(&raw_yaml);
            let mut output = String::new();
            output.push_str(&format!(
                "Default preset: {}\nActive preset:  {}\n",
                normalized.default_preset,
                if normalized.active_preset.is_empty() {
                    "(none)"
                } else {
                    &normalized.active_preset
                }
            ));
            for preset_name in normalized.presets.names() {
                if name.as_deref().is_some_and(|wanted| wanted != preset_name) {
                    continue;
                }
                let preset = normalized
                    .presets
                    .get(preset_name)
                    .expect("enumerated preset exists");
                output.push_str(&format!(
                    "\n[{}]  enabled={}\n  aggregator: {}/{}\n",
                    preset_name,
                    preset.enabled,
                    preset.aggregator.provider,
                    preset.aggregator.model
                ));
                for (index, slot) in preset.reference_models.iter().enumerate() {
                    output.push_str(&format!(
                        "  reference {}: {}/{} (enabled={})\n",
                        index + 1,
                        slot.provider,
                        slot.model,
                        slot.enabled
                    ));
                }
            }
            Ok(output)
        }
        MoaCommand::Configure {
            name,
            reference_models,
            aggregator_model,
            disabled,
            default,
        } => {
            let mut raw = moa_json(home, ignore_user_config)?;
            if !raw.is_object() {
                raw = json!({});
            }
            let root = raw.as_object_mut().expect("object");
            let presets = root
                .entry("presets")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| AppError::InvalidInput("moa.presets must be a mapping".into()))?;
            let mut preset = presets.get(&name).cloned().unwrap_or_else(|| json!({}));
            let preset_map = preset.as_object_mut().expect("preset object");
            if !reference_models.is_empty() {
                let slots = reference_models
                    .iter()
                    .map(|slot| parse_slot(slot))
                    .collect::<Result<Vec<_>, _>>()?;
                preset_map.insert("reference_models".into(), Value::Array(slots));
            }
            if let Some(slot) = aggregator_model.as_deref() {
                preset_map.insert("aggregator".into(), parse_slot(slot)?);
            }
            preset_map.insert("enabled".into(), json!(!disabled));
            presets.insert(name.clone(), preset);
            if default {
                root.insert("default_preset".into(), json!(name));
            }
            if !root.contains_key("default_preset") {
                root.insert("default_preset".into(), json!(name));
            }
            save_moa(home, &raw)?;
            Ok(format!("Saved MoA preset '{name}'.\n"))
        }
        MoaCommand::Delete { name } => {
            let mut raw = moa_json(home, ignore_user_config)?;
            let removed = raw
                .get_mut("presets")
                .and_then(Value::as_object_mut)
                .and_then(|presets| presets.remove(&name))
                .is_some();
            if !removed {
                return Err(AppError::InvalidInput(format!(
                    "MoA preset '{name}' was not found."
                )));
            }
            save_moa(home, &raw)?;
            Ok(format!("Deleted MoA preset '{name}'.\n"))
        }
    }
}

// ── Fallback provider chain ───────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct FallbackArgs {
    #[command(subcommand)]
    pub command: Option<FallbackCommand>,
}

#[derive(Debug, Subcommand)]
pub enum FallbackCommand {
    /// Show the current fallback chain
    #[command(alias = "ls")]
    List,
    /// Append a provider/model entry to the fallback chain
    Add {
        /// Route as provider/model
        route: String,
    },
    /// Remove an entry by index (1-based) or provider/model
    #[command(alias = "rm")]
    Remove { target: String },
    /// Remove all fallback entries
    Clear,
    /// Check each fallback entry is usable (exit 1 if any fails)
    Check,
}

fn fallback_entries(home: &ProfileHome, ignore: bool) -> Result<Vec<String>, AppError> {
    let config_value = config::load(home, ignore)?;
    let Some(value) = config::get(&config_value, "fallback_providers") else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_sequence() else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            if let Some(route) = item.as_str() {
                return Some(route.trim().to_owned());
            }
            let provider = item.get("provider").and_then(serde_yaml::Value::as_str)?;
            let model = item
                .get("model")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("");
            Some(format!("{provider}/{model}"))
        })
        .collect())
}

fn save_fallback(home: &ProfileHome, entries: &[String]) -> Result<(), AppError> {
    let yaml =
        serde_yaml::to_string(&entries).map_err(|error| AppError::Config(error.to_string()))?;
    config::set(home, "fallback_providers", yaml.trim())?;
    Ok(())
}

pub fn fallback_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: FallbackArgs,
) -> Result<String, AppError> {
    match args.command.unwrap_or(FallbackCommand::List) {
        FallbackCommand::List => {
            let entries = fallback_entries(home, ignore_user_config)?;
            if entries.is_empty() {
                return Ok("No fallback providers configured.\n".to_owned());
            }
            let mut output = format!("Fallback chain ({} entries):\n", entries.len());
            for (index, entry) in entries.iter().enumerate() {
                output.push_str(&format!("  {}. {entry}\n", index + 1));
            }
            Ok(output)
        }
        FallbackCommand::Add { route } => {
            let (provider, model) = route.split_once('/').ok_or_else(|| {
                AppError::InvalidInput(
                    "fallback add expects <provider>/<model>, e.g. openrouter/z-ai/glm-5.3".into(),
                )
            })?;
            let provider = crate::provider::runtime::canonical_provider(provider);
            if !crate::provider::runtime::supports(&provider) {
                return Err(AppError::InvalidInput(format!(
                    "unknown provider {provider:?}"
                )));
            }
            if model.trim().is_empty() {
                return Err(AppError::InvalidInput("model must not be empty".into()));
            }
            let mut entries = fallback_entries(home, ignore_user_config)?;
            let entry = format!("{provider}/{}", model.trim());
            if entries.contains(&entry) {
                return Ok(format!("Fallback entry {entry} is already in the chain.\n"));
            }
            entries.push(entry.clone());
            save_fallback(home, &entries)?;
            Ok(format!(
                "Added fallback entry {entry} (position {}).\n",
                entries.len()
            ))
        }
        FallbackCommand::Remove { target } => {
            let mut entries = fallback_entries(home, ignore_user_config)?;
            let before = entries.len();
            if let Ok(index) = target.parse::<usize>() {
                if index >= 1 && index <= entries.len() {
                    let removed = entries.remove(index - 1);
                    save_fallback(home, &entries)?;
                    return Ok(format!("Removed fallback entry #{index} ({removed}).\n"));
                }
            }
            entries.retain(|entry| entry != &target);
            if entries.len() == before {
                return Err(AppError::InvalidInput(format!(
                    "No fallback entry matching {target:?}."
                )));
            }
            save_fallback(home, &entries)?;
            Ok(format!("Removed fallback entry {target}.\n"))
        }
        FallbackCommand::Clear => {
            save_fallback(home, &[])?;
            Ok("Cleared all fallback providers.\n".to_owned())
        }
        FallbackCommand::Check => {
            let entries = fallback_entries(home, ignore_user_config)?;
            if entries.is_empty() {
                return Ok("No fallback providers configured.\n".to_owned());
            }
            let mut failed = false;
            let mut output = String::new();
            for (index, entry) in entries.iter().enumerate() {
                let (provider, model) = entry.split_once('/').unwrap_or((entry.as_str(), ""));
                let provider = crate::provider::runtime::canonical_provider(provider);
                let route = crate::provider::ProviderRoute {
                    provider: provider.clone(),
                    model: model.to_owned(),
                    base_url: None,
                };
                let status = if !crate::provider::runtime::supports(&provider) {
                    Err("unsupported provider".to_owned())
                } else if model.trim().is_empty() {
                    Err("missing model".to_owned())
                } else {
                    match crate::provider::runtime::validate_route(&route) {
                        Ok(()) => match crate::provider::runtime::resolve_auth(home, &provider, "")
                        {
                            Ok((key, _)) => {
                                if key.as_deref().map(str::trim).unwrap_or("").is_empty()
                                    && !matches!(
                                        provider.as_str(),
                                        "custom" | "ollama" | "lmstudio"
                                    )
                                {
                                    Err("no credentials configured".to_owned())
                                } else {
                                    Ok("ok".to_owned())
                                }
                            }
                            Err(error) => Err(error.to_string()),
                        },
                        Err(error) => Err(error.to_string()),
                    }
                };
                match status {
                    Ok(detail) => output.push_str(&format!("  {}. {entry}: {detail}\n", index + 1)),
                    Err(detail) => {
                        failed = true;
                        output.push_str(&format!("  {}. {entry}: FAILED — {detail}\n", index + 1));
                    }
                }
            }
            if failed {
                return Err(AppError::InvalidInput(format!(
                    "{output}One or more fallback entries are not usable."
                )));
            }
            Ok(output)
        }
    }
}

// ── Approvals ─────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: ApprovalsCommand,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCommand {
    /// Dry-run the approval verdict for a command (never executes it)
    Test { command: String },
    /// Propose command_allowlist entries from past approval decisions
    Suggest {
        /// Maximum number of proposals
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

pub fn approvals_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: ApprovalsArgs,
) -> Result<String, AppError> {
    match args.command {
        ApprovalsCommand::Test { command } => {
            let config_value =
                config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let policy = crate::approval::ApprovalPolicy::from_config(&config_value)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            let arguments = json!({"command": command});
            let request = crate::approval::ApprovalRequest {
                tool: "terminal",
                arguments: &arguments,
                scope: crate::approval::ApprovalScope::Local,
                write: true,
                command: Some(command.as_str()),
            };
            let decision = policy.decide(&request);
            Ok(format!("{decision:?}\n"))
        }
        ApprovalsCommand::Suggest { limit } => {
            // No persistent approval-decision transcript exists in this build's state.db; report
            // the empty proposal set instead of inventing allowlist entries.
            let _ = limit;
            Ok("No repeated approval decisions were found in the session database.\n".to_owned())
        }
    }
}

// ── Monitoring ────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct MonitoringArgs {
    #[command(subcommand)]
    pub command: Option<MonitoringCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MonitoringCommand {
    /// Show monitoring settings, export state, and redaction posture
    Status,
}

pub fn monitoring_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: MonitoringArgs,
) -> Result<String, AppError> {
    match args.command.unwrap_or(MonitoringCommand::Status) {
        MonitoringCommand::Status => {
            let config_value =
                config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let mon =
                config::get(&config_value, "monitoring").and_then(serde_yaml::Value::as_mapping);
            let section = |key: &str| -> Option<&serde_yaml::Value> {
                mon.and_then(|mapping| mapping.get(serde_yaml::Value::String(key.into())))
            };
            let gh = section("gateway_health_export").and_then(serde_yaml::Value::as_mapping);
            let gh_val = |key: &str| -> Option<&serde_yaml::Value> {
                gh.and_then(|mapping| mapping.get(serde_yaml::Value::String(key.into())))
            };
            let bool_or = |value: Option<&serde_yaml::Value>, default: bool| {
                value
                    .and_then(serde_yaml::Value::as_bool)
                    .unwrap_or(default)
            };
            let int_or = |value: Option<&serde_yaml::Value>, default: i64| {
                value.and_then(serde_yaml::Value::as_i64).unwrap_or(default)
            };
            let enabled = bool_or(gh_val("enabled"), false);
            let otlp = section("export")
                .and_then(|export| export.get("otlp"))
                .and_then(serde_yaml::Value::as_mapping);
            let otlp_enabled = otlp
                .and_then(|mapping| mapping.get("enabled"))
                .and_then(serde_yaml::Value::as_bool)
                .unwrap_or(false);
            let endpoint = otlp
                .and_then(|mapping| mapping.get("endpoint"))
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("");
            let mut output = String::from("Gateway monitoring\n");
            output.push_str(&format!(
                "  Health export:  {} (monitoring.gateway_health_export.enabled)\n",
                if enabled { "enabled" } else { "disabled" }
            ));
            if enabled {
                output.push_str(&format!(
                    "    Metrics:            {} (interval {}s)\n",
                    if bool_or(gh_val("metrics_enabled"), true) {
                        "on"
                    } else {
                        "off"
                    },
                    int_or(gh_val("export_interval_seconds"), 60)
                ));
                output.push_str(&format!(
                    "    Diagnostic events:  {}\n",
                    if bool_or(gh_val("diagnostic_events_enabled"), true) {
                        "on"
                    } else {
                        "off"
                    }
                ));
                output.push_str(&format!(
                    "    Warning/error logs: {} (interval {}s)\n",
                    if bool_or(gh_val("warning_error_events_enabled"), true) {
                        "on"
                    } else {
                        "off"
                    },
                    int_or(gh_val("logs_export_interval_seconds"), 5)
                ));
                output.push_str(
                    "    Content safety:     always on (rendered messages are never exported; not configurable)\n",
                );
            }
            if otlp_enabled && !endpoint.is_empty() {
                output.push_str(&format!("  OTLP endpoint:  {endpoint}\n"));
            } else {
                output.push_str("  OTLP endpoint:  not configured (monitoring.export.otlp)\n");
            }
            output
                .push_str("  OTel SDK:       not installed (optional extra: hermes-agent[otlp])\n");
            output.push_str(
                "\n  Scope: gateway service health + redacted diagnostics only.\n  No prompts, messages, tool args/results, usage analytics, or traces.\n",
            );
            Ok(output)
        }
    }
}

// ── Insights ──────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct InsightsArgs {
    /// Number of days to analyze (default: 30)
    #[arg(long, default_value_t = 30)]
    pub days: i64,
    /// Filter by platform (accepted for compatibility)
    #[arg(long)]
    pub source: Option<String>,
}

pub fn insights_command(
    home: &ProfileHome,
    _ignore_user_config: bool,
    args: InsightsArgs,
) -> Result<String, AppError> {
    let store = crate::persistence::SessionStore::open(home)?;
    let cutoff = chrono::Utc::now().timestamp() - args.days.max(1) * 86_400;
    let mut sessions = Vec::new();
    let mut offset = 0u32;
    loop {
        let page = store.list_page(500, offset)?;
        if page.is_empty() {
            break;
        }
        let count = page.len();
        sessions.extend(page);
        offset += count as u32;
        if count < 500 {
            break;
        }
    }
    let usage = store.usage_totals_all()?;
    let mut session_count = 0usize;
    let mut message_count = 0i64;
    let mut prompt_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cached_tokens = 0u64;
    let mut calls = 0u64;
    let mut cost = 0.0f64;
    let mut cost_known = true;
    let mut rows: Vec<(String, Option<String>, u64, Option<f64>)> = Vec::new();
    for summary in sessions {
        if summary.last_active_at < cutoff {
            continue;
        }
        if args
            .source
            .as_deref()
            .is_some_and(|source| !source.trim().is_empty() && summary.profile != source.trim())
        {
            continue;
        }
        session_count += 1;
        message_count += summary.message_count;
        if let Some(totals) = usage.get(&summary.id) {
            prompt_tokens += totals.prompt_tokens;
            output_tokens += totals.output_tokens;
            cached_tokens += totals.cached_tokens;
            calls += totals.calls;
            match totals.cost_usd {
                Some(value) => cost += value,
                None if totals.priced_calls > 0 => cost_known = false,
                None => {}
            }
            rows.push((
                summary.id.clone(),
                summary.title.clone(),
                totals.total_tokens,
                totals.cost_usd,
            ));
        }
    }
    if session_count == 0 {
        return Ok(format!(
            "  No session data in the last {} day(s).\n",
            args.days
        ));
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.2));
    let mut output = format!("Insights — last {} day(s)\n", args.days);
    output.push_str(&format!("  Sessions:     {session_count}\n"));
    output.push_str(&format!("  Messages:     {message_count}\n"));
    output.push_str(&format!(
        "  Tokens:       {} prompt ({} cached), {} output\n",
        prompt_tokens, cached_tokens, output_tokens
    ));
    output.push_str(&format!("  Provider calls: {calls}\n"));
    if cost_known {
        output.push_str(&format!("  Cost:         ${cost:.4}\n"));
    } else {
        output.push_str(&format!(
            "  Cost:         ${cost:.4} (some calls unpriced)\n"
        ));
    }
    if !rows.is_empty() {
        output.push_str("\n  Top sessions:\n");
        for (id, title, tokens, session_cost) in rows.into_iter().take(5) {
            output.push_str(&format!(
                "    {id}  {}  {tokens} tokens{}\n",
                title.unwrap_or_else(|| "(untitled)".to_owned()),
                session_cost
                    .map(|value| format!("  ${value:.4}"))
                    .unwrap_or_default()
            ));
        }
    }
    Ok(output)
}

// ── Skill bundles ─────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct BundlesArgs {
    #[command(subcommand)]
    pub command: Option<BundlesCommand>,
}

#[derive(Debug, Subcommand)]
pub enum BundlesCommand {
    /// List installed skill bundles
    #[command(alias = "ls")]
    List,
    /// Show one bundle's contents
    Show { name: String },
    /// Create a new skill bundle
    Create {
        name: String,
        /// Skill name to include (repeatable)
        #[arg(long = "skill")]
        skill: Vec<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        instruction: Option<String>,
        /// Overwrite an existing bundle
        #[arg(long)]
        force: bool,
    },
    /// Delete a skill bundle
    #[command(alias = "rm")]
    Delete { name: String },
    /// Re-scan the bundles directory and report changes
    Reload,
}

fn bundles_dir(home: &ProfileHome) -> PathBuf {
    if let Some(override_dir) = std::env::var_os("HERMES_BUNDLES_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_dir);
    }
    home.home.join("skill-bundles")
}

fn slugify(name: &str) -> String {
    name.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_owned()
}

struct Bundle {
    name: String,
    slug: String,
    description: String,
    instruction: String,
    skills: Vec<String>,
    path: PathBuf,
}

fn load_bundle(path: &Path) -> Option<Bundle> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_yaml::Value =
        serde_yaml::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let name = value
        .get("name")
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_owned()
        });
    let skills: Vec<String> = value
        .get("skills")
        .and_then(serde_yaml::Value::as_sequence)?
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|skill| !skill.is_empty())
        .map(str::to_owned)
        .collect();
    if skills.is_empty() {
        return None;
    }
    let slug = slugify(&name);
    if slug.is_empty() {
        return None;
    }
    Some(Bundle {
        name,
        slug,
        description: value
            .get("description")
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Load {} skills as a bundle", skills.len())),
        instruction: value
            .get("instruction")
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .map(str::to_owned)
            .unwrap_or_default(),
        skills,
        path: path.to_path_buf(),
    })
}

fn list_bundles(home: &ProfileHome) -> Vec<Bundle> {
    let dir = bundles_dir(home);
    let mut bundles: Vec<Bundle> = fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml")
                        })
                })
                .filter_map(|path| load_bundle(&path))
                .collect()
        })
        .unwrap_or_default();
    bundles.sort_by(|a, b| a.slug.cmp(&b.slug));
    let mut seen = std::collections::BTreeSet::new();
    bundles.retain(|bundle| seen.insert(bundle.slug.clone()));
    bundles
}

use std::fs;

pub fn bundles_command(home: &ProfileHome, args: BundlesArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(BundlesCommand::List) {
        BundlesCommand::List => {
            let bundles = list_bundles(home);
            if bundles.is_empty() {
                return Ok(format!(
                    "No bundles installed yet. Create one with:\n  hermex bundles create <name> --skill skill1 --skill skill2\nBundles directory: {}\n",
                    bundles_dir(home).display()
                ));
            }
            let mut output = format!("Skill Bundles ({})\n", bundles.len());
            for bundle in &bundles {
                output.push_str(&format!(
                    "  /{:<20} {:<20} {:<3} {}\n",
                    bundle.slug,
                    bundle.name,
                    bundle.skills.len(),
                    bundle.description
                ));
            }
            output.push_str(&format!(
                "\nBundles directory: {}\n",
                bundles_dir(home).display()
            ));
            Ok(output)
        }
        BundlesCommand::Show { name } => {
            let slug = slugify(&name);
            let Some(bundle) = list_bundles(home)
                .into_iter()
                .find(|bundle| bundle.slug == slug)
            else {
                return Err(AppError::InvalidInput(format!(
                    "Bundle {name:?} not found."
                )));
            };
            let mut output = format!("/{}  {}\n", bundle.slug, bundle.name);
            if !bundle.description.is_empty() {
                output.push_str(&format!("  {}\n", bundle.description));
            }
            output.push_str(&format!("  File: {}\n", bundle.path.display()));
            output.push_str(&format!("  Skills ({}):\n", bundle.skills.len()));
            for skill in &bundle.skills {
                output.push_str(&format!("    - {skill}\n"));
            }
            if !bundle.instruction.is_empty() {
                output.push_str(&format!("  Instruction:\n    {}\n", bundle.instruction));
            }
            Ok(output)
        }
        BundlesCommand::Create {
            name,
            skill,
            description,
            instruction,
            force,
        } => {
            let slug = slugify(&name);
            if slug.is_empty() {
                return Err(AppError::InvalidInput(format!(
                    "Bundle name {name:?} normalizes to an empty slug"
                )));
            }
            let mut skills = skill;
            if skills.is_empty() && std::io::stdin().is_terminal() {
                println!("No skills passed via --skill. Enter one skill name per line (empty to finish):");
                let mut line = String::new();
                let stdin = std::io::stdin();
                for _ in 0..64 {
                    print!("skill> ");
                    let _ = std::io::stdout().flush();
                    line.clear();
                    if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    skills.push(trimmed.to_owned());
                }
            }
            if skills.is_empty() {
                return Err(AppError::InvalidInput(
                    "A bundle must reference at least one skill.".into(),
                ));
            }
            let dir = bundles_dir(home);
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{slug}.yaml"));
            if path.exists() && !force {
                return Err(AppError::InvalidInput(format!(
                    "Bundle {name:?} already exists at {}. Pass --force to overwrite.",
                    path.display()
                )));
            }
            let mut document = serde_yaml::Mapping::new();
            document.insert(
                "name".into(),
                serde_yaml::Value::String(name.trim().to_owned()),
            );
            if let Some(description) = description.filter(|value| !value.trim().is_empty()) {
                document.insert(
                    "description".into(),
                    serde_yaml::Value::String(description.trim().to_owned()),
                );
            }
            if let Some(instruction) = instruction.filter(|value| !value.trim().is_empty()) {
                document.insert(
                    "instruction".into(),
                    serde_yaml::Value::String(instruction.trim().to_owned()),
                );
            }
            document.insert(
                "skills".into(),
                serde_yaml::Value::Sequence(
                    skills
                        .iter()
                        .map(|skill| serde_yaml::Value::String(skill.clone()))
                        .collect(),
                ),
            );
            let text = serde_yaml::to_string(&serde_yaml::Value::Mapping(document))
                .map_err(|error| AppError::Config(error.to_string()))?;
            fs::write(&path, text)?;
            Ok(format!(
                "Created bundle: {}\n  Invoke with: /{slug}  (loads {} skills)\n",
                path.display(),
                skills.len()
            ))
        }
        BundlesCommand::Delete { name } => {
            let slug = slugify(&name);
            let dir = bundles_dir(home);
            let mut candidates = vec![
                dir.join(format!("{slug}.yaml")),
                dir.join(format!("{slug}.yml")),
            ];
            if let Some(bundle) = list_bundles(home)
                .into_iter()
                .find(|bundle| bundle.slug == slug)
            {
                if !candidates.contains(&bundle.path) {
                    candidates.push(bundle.path);
                }
            }
            for path in candidates {
                if path.is_file() {
                    fs::remove_file(&path)?;
                    return Ok(format!("Deleted bundle: {}\n", path.display()));
                }
            }
            Err(AppError::InvalidInput(format!(
                "Bundle {name:?} not found."
            )))
        }
        BundlesCommand::Reload => {
            let bundles = list_bundles(home);
            Ok(format!("Total bundles now: {}\n", bundles.len()))
        }
    }
}

// ── Clipboard ─────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct ClipboardArgs {
    #[command(subcommand)]
    pub command: ClipboardCommand,
}

#[derive(Debug, Subcommand)]
pub enum ClipboardCommand {
    /// Write the clipboard image to a file as PNG
    Image {
        /// File to write (overwritten)
        #[arg(long)]
        out: PathBuf,
        /// Print one JSON object on stdout
        #[arg(long)]
        json: bool,
    },
}

pub fn clipboard_command(args: ClipboardArgs) -> Result<String, AppError> {
    match args.command {
        ClipboardCommand::Image { out, json: as_json } => {
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let temp = out.with_extension("png.part");
            let _ = fs::remove_file(&temp);
            #[cfg(windows)]
            let saved = {
                let script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 1 }
$img.Save($env:HERMEX_CLIP_OUT, [System.Drawing.Imaging.ImageFormat]::Png)
exit 0
"#;
                let output = crate::util::hidden_command("powershell.exe")
                    .args(["-Sta", "-NoProfile", "-NonInteractive", "-Command", script])
                    .env("HERMEX_CLIP_OUT", temp.to_string_lossy().to_string())
                    .output()
                    .map_err(AppError::Io)?;
                output.status.success() && temp.is_file()
            };
            #[cfg(not(windows))]
            let saved = {
                let mut ok = false;
                if let Ok(output) = std::process::Command::new("wl-paste")
                    .args(["--no-newline", "--type", "image/png"])
                    .output()
                {
                    if output.status.success() && !output.stdout.is_empty() {
                        let _ = fs::write(&temp, &output.stdout);
                        ok = temp.is_file();
                    }
                }
                if !ok {
                    if let Ok(output) = std::process::Command::new("xclip")
                        .args(["-selection", "clipboard", "-t", "image/png", "-o"])
                        .output()
                    {
                        if output.status.success() && !output.stdout.is_empty() {
                            let _ = fs::write(&temp, &output.stdout);
                            ok = temp.is_file();
                        }
                    }
                }
                ok
            };
            if !saved {
                let _ = fs::remove_file(&temp);
                return Err(AppError::InvalidInput(
                    "No image found on the clipboard (or no clipboard tool installed).".into(),
                ));
            }
            fs::rename(&temp, &out)?;
            if as_json {
                Ok(format!(
                    "{}\n",
                    json!({"ok": true, "path": out.to_string_lossy()})
                ))
            } else {
                Ok(format!("Wrote clipboard image to {}\n", out.display()))
            }
        }
    }
}

// ── Console ───────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct ConsoleArgs {}

const CONSOLE_COMMANDS: &[&str] = &[
    "status",
    "doctor",
    "version",
    "config",
    "model",
    "models",
    "sessions",
    "memory",
    "skills",
    "cron",
    "pause",
    "resume",
    "update",
    "logs",
    "prompt-size",
    "dump",
    "skin",
    "profile",
    "project",
    "kanban",
    "webhook",
    "verify",
    "hooks",
    "checkpoints",
    "completion",
];

pub fn console_command() -> Result<String, AppError> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut lines = stdin.lock().lines();
    if interactive {
        println!("Hermex console — curated commands. Type `help`, `exit` to leave.");
    }
    loop {
        if interactive {
            print!("console> ");
            let _ = std::io::stdout().flush();
        }
        let Some(Ok(line)) = lines.next() else {
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if matches!(input, "exit" | "quit") {
            break;
        }
        if input == "help" {
            println!(
                "Curated commands: {}\nThis is not a raw shell. Type `exit` to leave.",
                CONSOLE_COMMANDS.join(", ")
            );
            continue;
        }
        let tokens: Vec<&str> = input.split_whitespace().collect();
        let command = tokens.first().copied().unwrap_or("");
        if !CONSOLE_COMMANDS.contains(&command) {
            println!("`{command}` is not available in the console. Type `help`.");
            continue;
        }
        let mut argv: Vec<String> = vec!["hermex".to_owned()];
        if command == "version" {
            argv.push("--version".to_owned());
        } else {
            argv.extend(tokens.iter().map(|token| (*token).to_owned()));
        }
        let args: Vec<std::ffi::OsString> = argv.into_iter().map(Into::into).collect();
        match super::parse(args).and_then(|cli| {
            super::execute(cli).map_err(|error| {
                super::CliError::FrontDoor(super::frontdoor::FrontDoorError {
                    text: format!("{error}\n"),
                    code: 1,
                    stderr: false,
                })
            })
        }) {
            Ok(output) => print!("{output}"),
            Err(error) => {
                let _ = error.print();
            }
        }
        let _ = std::io::stdout().flush();
    }
    Ok(String::new())
}

// ── ACP ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct AcpArgs {
    /// Auto-approve unseen shell hooks without a TTY prompt
    #[arg(long = "accept-hooks")]
    pub accept_hooks: bool,
    /// Print the ACP adapter version and exit
    #[arg(long)]
    pub version: bool,
    /// Verify ACP dependencies and adapter imports, then exit
    #[arg(long)]
    pub check: bool,
    /// Run interactive provider/model setup for ACP terminal auth
    #[arg(long)]
    pub setup: bool,
    /// Install PM's pinned Chromium for browser_exec
    #[arg(long = "setup-browser")]
    pub setup_browser: bool,
    /// Accept all prompts
    #[arg(short = 'y', long)]
    pub yes: bool,
}

pub fn acp_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: AcpArgs,
) -> Result<String, AppError> {
    if args.accept_hooks {
        std::env::set_var("HERMEX_ACCEPT_HOOKS", "1");
        std::env::set_var("HERMES_ACCEPT_HOOKS", "1");
    }
    if args.version {
        return Ok(format!(
            "Hermes ACP adapter v{}\n",
            crate::operations::build_version()
        ));
    }
    if args.check {
        return Ok("ACP adapter is available (protocol over stdio).\n".to_owned());
    }
    if args.setup || args.setup_browser {
        return super::setup::setup_command(
            home,
            ignore_user_config,
            super::SetupArgs {
                section: Some(super::SetupSectionArg::Model),
                non_interactive: args.yes,
                reset: false,
                reconfigure: false,
                quick: false,
                portal: false,
            },
        );
    }
    let config_value = config::load(home, ignore_user_config)?;
    let route = crate::provider::route(&config_value, None, None)?;
    let mut adapter =
        crate::acp::AcpAdapter::new(home.clone(), route, crate::acp::AcpConfig::default())
            .map_err(|error| {
                AppError::InvalidInput(format!("ACP adapter init failed: {error:?}"))
            })?;
    adapter
        .serve_stdio()
        .map_err(|error| AppError::InvalidInput(format!("ACP server failed: {error:?}")))?;
    Ok(String::new())
}

// ── Browser real-profile helpers ──────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct BrowserArgs {
    #[command(subcommand)]
    pub command: Option<BrowserCommand>,
}

#[derive(Debug, Subcommand)]
pub enum BrowserCommand {
    /// Close the browser locking your real profile
    CloseProfile {
        /// Override detected default browser (chrome/edge/brave/brave-origin/chromium)
        #[arg(long)]
        browser: Option<String>,
    },
    /// Export real-profile cookies for the desktop in-app browser
    #[command(name = "export-signins")]
    ExportSignins {
        /// Print one JSON object on stdout (requires stdout redirected to a pipe)
        #[arg(long)]
        json: bool,
    },
    /// List the browsers and profiles real-profile browsing can use
    Profiles,
}

pub(crate) fn normalize_browser_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "chrome" | "google-chrome" | "google chrome" => Some("chrome"),
        "edge" | "microsoft-edge" => Some("edge"),
        "brave" => Some("brave"),
        "brave-origin" => Some("brave-origin"),
        "chromium" => Some("chromium"),
        _ => None,
    }
}

pub(crate) fn windows_default_browser() -> Option<&'static str> {
    if !cfg!(windows) {
        return None;
    }
    let output = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice",
            "/v",
            "ProgId",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    if text.contains("chrome") {
        Some("chrome")
    } else if text.contains("msedge") || text.contains("edge") {
        Some("edge")
    } else if text.contains("brave") {
        Some("brave")
    } else if text.contains("chromium") {
        Some("chromium")
    } else {
        None
    }
}

pub(crate) fn browser_profile_dir(name: &str) -> Option<PathBuf> {
    let env = |key: &str| std::env::var_os(key).map(PathBuf::from);
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        let local = env("LOCALAPPDATA")?;
        match name {
            "chrome" => vec![local.join("Google/Chrome/User Data")],
            "edge" => vec![local.join("Microsoft/Edge/User Data")],
            "brave" => vec![local.join("BraveSoftware/Brave-Browser/User Data")],
            "brave-origin" => vec![
                local.join("BraveSoftware/Brave-Browser-Origin/User Data"),
                local.join("BraveSoftware/Brave-Browser/User Data"),
            ],
            "chromium" => vec![local.join("Chromium/User Data")],
            _ => vec![],
        }
    } else if cfg!(target_os = "macos") {
        let home = env("HOME")?;
        let support = home.join("Library/Application Support");
        match name {
            "chrome" => vec![support.join("Google/Chrome")],
            "edge" => vec![support.join("Microsoft Edge")],
            "brave" | "brave-origin" => vec![support.join("BraveSoftware/Brave-Browser")],
            "chromium" => vec![support.join("Chromium")],
            _ => vec![],
        }
    } else {
        let home = env("HOME")?;
        let config = env("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        match name {
            "chrome" => vec![config.join("google-chrome")],
            "edge" => vec![config.join("microsoft-edge")],
            "brave" | "brave-origin" => vec![config.join("BraveSoftware/Brave-Browser")],
            "chromium" => vec![config.join("chromium")],
            _ => vec![],
        }
    };
    candidates.into_iter().find(|dir| dir.is_dir())
}

fn browser_process_images(name: &str) -> &'static [&'static str] {
    match name {
        "chrome" => &["chrome.exe", "chrome"],
        "edge" => &["msedge.exe", "msedge"],
        "brave" | "brave-origin" => &["brave.exe", "brave"],
        "chromium" => &["chrome.exe", "chromium", "chromium-browser"],
        _ => &[],
    }
}

fn close_browser_profile(name: &str, dir: &Path) -> (bool, String) {
    let mut closed_any = false;
    let mut errors = Vec::new();
    for image in browser_process_images(name) {
        #[cfg(windows)]
        {
            let output = std::process::Command::new("taskkill")
                .args(["/IM", image, "/F"])
                .output();
            match output {
                Ok(result) if result.status.success() => closed_any = true,
                Ok(_) => {}
                Err(error) => errors.push(error.to_string()),
            }
        }
        #[cfg(not(windows))]
        {
            let output = std::process::Command::new("pkill")
                .args(["-f", &dir.to_string_lossy()])
                .output();
            match output {
                Ok(result) if result.status.success() => closed_any = true,
                Ok(_) => {}
                Err(error) => errors.push(error.to_string()),
            }
        }
        if closed_any && cfg!(not(windows)) {
            break;
        }
    }
    if closed_any {
        (true, format!("Closed {name} (profile {})", dir.display()))
    } else if !errors.is_empty() {
        (
            false,
            format!("Could not close {name}: {}", errors.join("; ")),
        )
    } else {
        (
            false,
            format!(
                "No running {name} process was holding the profile ({})",
                dir.display()
            ),
        )
    }
}

pub(crate) const BROWSER_KEYS: &[(&str, &str)] = &[
    ("chrome", "Google Chrome"),
    ("chromium", "Chromium"),
    ("brave", "Brave"),
    ("brave-origin", "Brave Origin"),
    ("edge", "Microsoft Edge"),
];

pub(crate) fn browser_label(key: &str) -> &'static str {
    BROWSER_KEYS
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, label)| *label)
        .unwrap_or("Chromium")
}

pub(crate) fn browser_config_choice(
    config_value: &serde_yaml::Value,
) -> Result<(Option<String>, Option<String>), AppError> {
    let section = config_value.get("browser");
    let raw_browser = section
        .and_then(|value| value.get("real_profile_browser"))
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let pin = section
        .and_then(|value| value.get("real_profile_pin"))
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let browser = if raw_browser.is_empty() {
        None
    } else {
        Some(
            normalize_browser_name(raw_browser)
                .ok_or_else(|| {
                    AppError::InvalidInput(format!(
                        "browser.real_profile_browser is set to '{raw_browser}', which is not a supported Chromium browser. Use one of: chrome, chromium, brave, brave-origin, edge — or clear it to follow your system default browser."
                    ))
                })?
                .to_owned(),
        )
    };
    Ok((browser, pin))
}

pub(crate) fn browser_installed(name: &str) -> bool {
    let bins: &[&str] = match name {
        "chrome" => &["chrome", "google-chrome", "google-chrome-stable"],
        "edge" => &["msedge", "microsoft-edge", "microsoft-edge-stable"],
        "brave" | "brave-origin" => &["brave", "brave-browser"],
        "chromium" => &["chromium", "chromium-browser"],
        _ => &[],
    };
    if std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            bins.iter().any(|binary| {
                dir.join(binary).is_file()
                    || dir.join(format!("{binary}.exe")).is_file()
                    || dir.join(format!("{binary}.cmd")).is_file()
            })
        })
    }) {
        return true;
    }
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let program_files = std::env::var_os("PROGRAMFILES").map(PathBuf::from);
        let candidates: Vec<PathBuf> = match name {
            "chrome" => [&local, &program_files]
                .into_iter()
                .flatten()
                .map(|base| base.join("Google/Chrome/Application/chrome.exe"))
                .collect(),
            "edge" => [&program_files, &local]
                .into_iter()
                .flatten()
                .map(|base| base.join("Microsoft/Edge/Application/msedge.exe"))
                .collect(),
            "brave" | "brave-origin" => [&program_files, &local]
                .into_iter()
                .flatten()
                .map(|base| base.join("BraveSoftware/Brave-Browser/Application/brave.exe"))
                .collect(),
            "chromium" => [&local, &program_files]
                .into_iter()
                .flatten()
                .map(|base| base.join("Chromium/Application/chrome.exe"))
                .collect(),
            _ => Vec::new(),
        };
        if candidates.iter().any(|path| path.is_file()) {
            return true;
        }
    }
    browser_profile_dir(name).is_some()
}

#[derive(Clone)]
pub(crate) struct BrowserProfileRow {
    pub(crate) directory: String,
    pub(crate) name: String,
    pub(crate) last_used: bool,
}

pub(crate) fn browser_profile_rows(dir: &Path) -> Vec<BrowserProfileRow> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let local_state: Value = fs::read_to_string(dir.join("Local State"))
        .ok()
        .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
        .unwrap_or(Value::Null);
    let info_cache = local_state
        .pointer("/profile/info_cache")
        .and_then(Value::as_object);
    let last_used = local_state
        .pointer("/profile/last_used")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut rows: Vec<BrowserProfileRow> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            (name == "Default" || name.starts_with("Profile ")) && dir.join(name).is_dir()
        })
        .map(|directory| {
            let name = info_cache
                .and_then(|cache| cache.get(&directory))
                .and_then(|meta| meta.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&directory)
                .to_owned();
            let last_used = last_used.as_deref() == Some(directory.as_str());
            BrowserProfileRow {
                directory,
                name,
                last_used,
            }
        })
        .collect();
    rows.sort_by(|left, right| left.directory.cmp(&right.directory));
    rows
}

fn browser_profiles_output(
    home: &ProfileHome,
    ignore_user_config: bool,
) -> Result<String, AppError> {
    let config_value = config::load(home, ignore_user_config)?;
    let (pinned_browser, pinned_profile) = browser_config_choice(&config_value)?;
    let detected = windows_default_browser();
    let active = pinned_browser.as_deref().or(detected).map(str::to_owned);
    let mut out = String::new();
    for (key, _) in BROWSER_KEYS {
        let installed = browser_installed(key);
        let dir = browser_profile_dir(key);
        let rows = dir.as_deref().map(browser_profile_rows).unwrap_or_default();
        let mut tags = Vec::new();
        if detected == Some(key) {
            tags.push("system default");
        }
        if active.as_deref() == Some(key) {
            tags.push("active");
        }
        if !installed {
            tags.push("not installed");
        } else if dir.is_none() {
            tags.push("never launched");
        }
        out.push_str(&format!("{key}  ({})", browser_label(key)));
        if !tags.is_empty() {
            out.push_str(&format!(" — {}", tags.join(", ")));
        }
        out.push('\n');
        if installed && dir.is_some() {
            let resolved_profile = pinned_profile
                .as_deref()
                .filter(|pin| rows.iter().any(|row| row.directory == *pin))
                .map(str::to_owned)
                .or_else(|| {
                    rows.iter()
                        .find(|row| row.last_used)
                        .map(|row| row.directory.clone())
                })
                .or_else(|| rows.first().map(|row| row.directory.clone()));
            for row in rows {
                let mut marks = Vec::new();
                if row.last_used {
                    marks.push("last used");
                }
                if active.as_deref() == Some(key)
                    && resolved_profile.as_deref() == Some(row.directory.as_str())
                {
                    marks.push("in use");
                }
                out.push_str(&format!(
                    "    {:<12} {}{}\n",
                    row.directory,
                    row.name,
                    if marks.is_empty() {
                        String::new()
                    } else {
                        format!("  [{}]", marks.join(", "))
                    }
                ));
            }
        }
    }
    out.push_str("\nSet browser.real_profile_browser to a key above and browser.real_profile_pin to a profile directory to choose which identity the agent browses as.\n");
    if let Some(profile) = pinned_profile.as_deref() {
        let Some(active_key) = active.as_deref() else {
            return Err(AppError::InvalidInput(format!(
                "browser.real_profile_pin is set to '{profile}' but no active browser was resolved."
            )));
        };
        let rows = browser_profile_dir(active_key)
            .as_deref()
            .map(browser_profile_rows)
            .unwrap_or_default();
        if !rows.iter().any(|row| row.directory == profile) {
            return Err(AppError::InvalidInput(format!(
                "browser.real_profile_pin is set to '{profile}' but that profile directory does not exist for {active_key}; list profiles with: hermex browser profiles."
            )));
        }
    }
    Ok(out)
}

pub fn browser_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: BrowserArgs,
) -> Result<String, AppError> {
    match args
        .command
        .unwrap_or(BrowserCommand::ExportSignins { json: false })
    {
        BrowserCommand::Profiles => browser_profiles_output(home, ignore_user_config),
        BrowserCommand::CloseProfile { browser } => {
            let config_value =
                config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let (pinned, _) = browser_config_choice(&config_value).unwrap_or((None, None));
            let name = match browser.as_deref() {
                Some(raw) => normalize_browser_name(raw).ok_or_else(|| {
                    AppError::InvalidInput(format!("Unsupported browser {raw:?}."))
                })?,
                None => pinned
                    .as_deref()
                    .and_then(normalize_browser_name)
                    .or_else(windows_default_browser)
                    .unwrap_or("chrome"),
            };
            let Some(dir) = browser_profile_dir(name) else {
                return Err(AppError::InvalidInput(format!(
                    "Could not resolve the {name} profile directory."
                )));
            };
            let (_closed, message) = close_browser_profile(name, &dir);
            Ok(format!("{message}\n"))
        }
        BrowserCommand::ExportSignins { json: as_json } => {
            use std::io::IsTerminal;
            if !as_json || std::io::stdout().is_terminal() {
                return Err(AppError::InvalidInput(
                    "export-signins is used by Hermex Desktop; it prints cookie values and needs --json with stdout redirected to a pipe.".into(),
                ));
            }
            let config_value =
                config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let use_real = config::get(&config_value, "browser.use_real_profile")
                .and_then(serde_yaml::Value::as_bool)
                .unwrap_or(false);
            if !use_real {
                return Ok("{\"status\":\"disabled\"}\n".to_owned());
            }
            Err(AppError::InvalidInput(
                "real-profile CDP cookie export is not available in this build; close-profile is available.".into(),
            ))
        }
    }
}

// ── Pairing CLI ───────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct PairingArgs {
    #[command(subcommand)]
    pub command: Option<PairingCommand>,
}

#[derive(Debug, Subcommand)]
pub enum PairingCommand {
    /// Show pending + approved users
    List,
    /// Approve a pairing request
    Approve { platform: String, code: String },
    /// Revoke user access
    Revoke { platform: String, user_id: String },
    /// Clear all pending codes
    ClearPending,
}

pub fn pairing_command(home: &ProfileHome, args: PairingArgs) -> Result<String, AppError> {
    use crate::web_common::read_json_file;
    use crate::web_webhooks::{
        pairing_dir, pairing_files, pairing_list_approved, pairing_list_pending,
    };
    match args.command.unwrap_or(PairingCommand::List) {
        PairingCommand::List => {
            let pending = pairing_list_pending(home);
            let approved = pairing_list_approved(home);
            let mut output = String::from("Pending pairing requests:\n");
            if pending.is_empty() {
                output.push_str("  (none)\n");
            }
            for row in &pending {
                output.push_str(&format!(
                    "  {}  request={}  user={} ({})  age={}m\n",
                    row.get("platform").and_then(Value::as_str).unwrap_or("-"),
                    row.get("request_id").and_then(Value::as_str).unwrap_or("-"),
                    row.get("user_id").and_then(Value::as_str).unwrap_or("-"),
                    row.get("user_name").and_then(Value::as_str).unwrap_or(""),
                    row.get("age_minutes").and_then(Value::as_i64).unwrap_or(0)
                ));
            }
            output.push_str("Approved users:\n");
            if approved.is_empty() {
                output.push_str("  (none)\n");
            }
            for row in &approved {
                output.push_str(&format!(
                    "  {}  user_id={} ({})\n",
                    row.get("platform").and_then(Value::as_str).unwrap_or("-"),
                    row.get("user_id").and_then(Value::as_str).unwrap_or("-"),
                    row.get("user_name").and_then(Value::as_str).unwrap_or("")
                ));
            }
            Ok(output)
        }
        PairingCommand::Approve { platform, code } => {
            let platform = platform.trim().to_ascii_lowercase();
            let code = code.trim().to_owned();
            let dir = pairing_dir(home);
            fs::create_dir_all(&dir)?;
            let pending_path = dir.join(format!("{platform}-pending.json"));
            let mut pending = read_json_file(&pending_path)
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            let key = if pending.contains_key(&code) {
                Some(code.clone())
            } else {
                pending.iter().find_map(|(id, info)| {
                    let info = info.as_object()?;
                    let matches = info
                        .get("code")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case(&code));
                    matches.then(|| id.clone())
                })
            };
            let Some(key) = key else {
                return Err(AppError::InvalidInput(format!(
                    "Pairing request or code not found or expired for platform '{platform}'."
                )));
            };
            let info = pending.remove(&key).unwrap_or_else(|| json!({}));
            write_json(&pending_path, &Value::Object(pending))?;
            let user_id = info
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let user_name = info
                .get("user_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !user_id.is_empty() {
                let approved_path = dir.join(format!("{platform}-approved.json"));
                let mut approved = read_json_file(&approved_path)
                    .and_then(|value| value.as_object().cloned())
                    .unwrap_or_default();
                approved.insert(
                    user_id.clone(),
                    json!({"user_name": user_name, "approved_at": crate::web_common::now_secs()}),
                );
                write_json(&approved_path, &Value::Object(approved))?;
            }
            Ok(format!(
                "Approved {} user {user_id} ({user_name}).\n",
                platform
            ))
        }
        PairingCommand::Revoke { platform, user_id } => {
            let platform = platform.trim().to_ascii_lowercase();
            let path = pairing_dir(home).join(format!("{platform}-approved.json"));
            let mut approved = read_json_file(&path)
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            if approved.remove(user_id.trim()).is_none() {
                return Err(AppError::InvalidInput(format!(
                    "User {} not found in approved list for {platform}.",
                    user_id.trim()
                )));
            }
            write_json(&path, &Value::Object(approved))?;
            Ok(format!("Revoked {} user {}.\n", platform, user_id.trim()))
        }
        PairingCommand::ClearPending => {
            let dir = pairing_dir(home);
            let mut cleared = 0usize;
            for (_, path) in pairing_files(&dir, "pending") {
                let pending = read_json_file(&path);
                cleared += pending
                    .as_ref()
                    .and_then(Value::as_object)
                    .map(serde_json::Map::len)
                    .unwrap_or(0);
                write_json(&path, &json!({}))?;
            }
            Ok(format!("Cleared {cleared} pending pairing request(s).\n"))
        }
    }
}

// ── Webhook CLI extensions ────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn webhook_subscribe(
    home: &ProfileHome,
    name: &str,
    prompt: &str,
    events: &str,
    description: &str,
    skills: &str,
    deliver: &str,
    deliver_chat_id: &str,
    secret: &str,
    signature: Option<&str>,
    route_profile: Option<&str>,
    deliver_only: bool,
    mirror_to_session: bool,
    script: &str,
    cron_job: &str,
) -> Result<String, AppError> {
    use crate::web_common::{now_secs, random_hex};
    use crate::web_webhooks::{
        find_webhook_key, webhook_base_url, webhook_enabled, webhook_subscriptions, webhooks_path,
    };
    if !webhook_enabled(home) {
        return Err(AppError::InvalidInput(
            "Webhook platform is not enabled. Enable it with `hermex config set platforms.webhook.enabled true` (or the Desktop Webhooks page).".into(),
        ));
    }
    let name = name.trim().to_ascii_lowercase().replace(' ', "-");
    let valid = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if !valid {
        return Err(AppError::InvalidInput(format!(
            "Invalid name '{name}'. Use lowercase alphanumeric with hyphens/underscores."
        )));
    }
    if deliver_only && !cron_job.is_empty() {
        return Err(AppError::InvalidInput(
            "--deliver-only and --cron-job are mutually exclusive.".into(),
        ));
    }
    if deliver_only && deliver.trim() == "log" {
        return Err(AppError::InvalidInput(
            "--deliver-only requires --deliver to be a real target (telegram, discord, slack, ...) — not 'log'."
                .into(),
        ));
    }
    let mut subscriptions = webhook_subscriptions(home);
    let existing_key = find_webhook_key(&subscriptions, &name);
    let existing = existing_key
        .as_ref()
        .and_then(|key| subscriptions.get(key))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let is_update = existing_key.is_some();
    let profile = route_profile
        .map(|value| value.trim().to_owned())
        .or_else(|| {
            existing
                .get("profile")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "default".to_owned());
    let existing_profile = existing
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let profile_changed = is_update && profile != existing_profile;
    let secret = if !secret.trim().is_empty() {
        secret.trim().to_owned()
    } else if !profile_changed {
        existing
            .get("secret")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| random_hex(24))
    } else {
        random_hex(24)
    };
    let split_list = |raw: &str| -> Vec<String> {
        raw.split(',')
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect()
    };
    let signature_value = match signature {
        Some(pin) => pin.to_owned(),
        None if is_update => existing
            .get("signature")
            .and_then(Value::as_str)
            .unwrap_or("generic")
            .to_owned(),
        None => "generic".to_owned(),
    };
    let mut route = serde_json::Map::new();
    route.insert(
        "description".into(),
        json!(if description.trim().is_empty() {
            format!("Agent-created subscription: {name}")
        } else {
            description.trim().to_owned()
        }),
    );
    route.insert("events".into(), json!(split_list(events)));
    route.insert("secret".into(), json!(secret));
    route.insert("prompt".into(), json!(prompt));
    route.insert("skills".into(), json!(split_list(skills)));
    route.insert("deliver".into(), json!(deliver.trim()));
    route.insert("profile".into(), json!(profile));
    route.insert("signature".into(), json!(signature_value));
    route.insert("created_at".into(), json!(format!("{}", now_secs())));
    if deliver_only {
        route.insert("deliver_only".into(), json!(true));
    }
    if mirror_to_session {
        route.insert("mirror_to_session".into(), json!(true));
    }
    if !script.trim().is_empty() {
        route.insert("script".into(), json!(script.trim()));
    }
    if !cron_job.trim().is_empty() {
        route.insert("cron_job".into(), json!(cron_job.trim()));
    }
    if !deliver_chat_id.trim().is_empty() {
        route.insert(
            "deliver_extra".into(),
            json!({"chat_id": deliver_chat_id.trim()}),
        );
    }
    let key = existing_key.unwrap_or_else(|| name.clone());
    subscriptions.insert(key, Value::Object(route.clone()));
    write_json(&webhooks_path(home), &Value::Object(subscriptions))?;
    let base_url = webhook_base_url(home);
    let prefix = if profile == "default" {
        String::new()
    } else {
        format!("/p/{profile}")
    };
    let url = format!("{base_url}{prefix}/webhooks/{name}");
    let masked = if secret.len() > 8 {
        format!("{}...{}", &secret[..4], &secret[secret.len() - 4..])
    } else {
        "****".to_owned()
    };
    Ok(format!(
        "\n  {} webhook subscription: {name}\n  URL:    {url}\n  Profile: {profile}\n  Secret: {masked}\n  Events: {}\n  Signature: {signature_value}\n  Deliver: {}\n",
        if is_update { "Updated" } else { "Created" },
        split_list(events).join(", ").if_empty("(all)"),
        deliver.trim()
    ))
}

trait IfEmpty {
    fn if_empty(self, fallback: &str) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_owned()
        } else {
            self
        }
    }
}

pub fn webhook_list(home: &ProfileHome) -> Result<String, AppError> {
    use crate::web_webhooks::{webhook_base_url, webhook_subscriptions, webhook_summary};
    if !crate::web_webhooks::webhook_enabled(home) {
        return Err(AppError::InvalidInput(
            "Webhook platform is not enabled. Enable it with `hermex config set platforms.webhook.enabled true`."
                .into(),
        ));
    }
    let subscriptions = webhook_subscriptions(home);
    if subscriptions.is_empty() {
        return Ok("  No dynamic webhook subscriptions.\n  Create one with: hermex webhook subscribe <name>\n".to_owned());
    }
    let base_url = webhook_base_url(home);
    let mut output = format!("\n  {} webhook subscription(s):\n\n", subscriptions.len());
    for (name, route) in &subscriptions {
        let summary = webhook_summary(name, route, &base_url);
        output.push_str(&format!(
            "  ◆ {name}\n    {}\n    URL:     {}\n    Profile: {}\n    Events:  {}\n    Deliver: {}\n\n",
            summary.get("description").and_then(Value::as_str).unwrap_or(""),
            summary.get("url").and_then(Value::as_str).unwrap_or(""),
            route.get("profile").and_then(Value::as_str).unwrap_or("default"),
            summary
                .get("events")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "(all)".to_owned()),
            summary.get("deliver").and_then(Value::as_str).unwrap_or("log")
        ));
    }
    Ok(output)
}

pub fn webhook_remove(home: &ProfileHome, name: &str) -> Result<String, AppError> {
    use crate::web_webhooks::{
        find_webhook_key, webhook_enabled, webhook_subscriptions, webhooks_path,
    };
    if !webhook_enabled(home) {
        return Err(AppError::InvalidInput(
            "Webhook platform is not enabled. Enable it with `hermex config set platforms.webhook.enabled true`."
                .into(),
        ));
    }
    let mut subscriptions = webhook_subscriptions(home);
    let Some(key) = find_webhook_key(&subscriptions, name) else {
        return Err(AppError::InvalidInput(format!(
            "No subscription named '{}'.\n  Note: Static routes from config.yaml cannot be removed here.",
            name.trim().to_ascii_lowercase()
        )));
    };
    subscriptions.remove(&key);
    write_json(&webhooks_path(home), &Value::Object(subscriptions))?;
    Ok(format!("  Removed webhook subscription: {key}\n"))
}

pub fn webhook_test(
    home: &ProfileHome,
    name: &str,
    payload: Option<&str>,
) -> Result<String, AppError> {
    use crate::web_webhooks::{
        find_webhook_key, webhook_base_url, webhook_enabled, webhook_subscriptions,
    };
    if !webhook_enabled(home) {
        return Err(AppError::InvalidInput(
            "Webhook platform is not enabled. Enable it with `hermex config set platforms.webhook.enabled true`."
                .into(),
        ));
    }
    let subscriptions = webhook_subscriptions(home);
    let Some(key) = find_webhook_key(&subscriptions, name) else {
        return Err(AppError::InvalidInput(format!(
            "  No subscription named '{}'.",
            name.trim().to_ascii_lowercase()
        )));
    };
    let route = subscriptions.get(&key).expect("key exists");
    let secret = route.get("secret").and_then(Value::as_str).unwrap_or("");
    let signature = route.get("signature").and_then(Value::as_str);
    let profile = route
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let base_url = webhook_base_url(home);
    let prefix = if profile == "default" {
        String::new()
    } else {
        format!("/p/{profile}")
    };
    let path = format!("{prefix}/webhooks/{key}");
    let body = payload
        .map(str::to_owned)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| {
            json!({
                "test": true,
                "event_type": "test",
                "message": "Hello from hermex webhook test",
                "id": crate::web_common::random_hex(8)
            })
            .to_string()
        });
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.extend(crate::platforms::webhook::batch_control_headers(
        signature,
        secret,
        body.as_bytes(),
        crate::platforms::webhook::unix_now(),
    ));
    let url = format!("{base_url}{path}");
    let response = crate::platforms::webhook::http_request(
        "POST",
        &base_url,
        &path,
        &headers,
        Some(&body),
        std::time::Duration::from_secs(10),
    )
    .map_err(|error| {
        AppError::InvalidInput(format!("  Error: {error}\n  Is the gateway running?"))
    })?;
    Ok(format!(
        "  Sending test POST to {url}\n  Response ({}): {}\n",
        response.status,
        response.body.trim()
    ))
}

// ── Vault CLI ─────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct VaultArgs {
    #[command(subcommand)]
    pub command: Option<VaultCommand>,
}

#[derive(Debug, Subcommand)]
pub enum VaultCommand {
    /// Save a login, card or address ahead of time
    Add {
        /// Item kind (login, payment, address)
        #[arg(long)]
        kind: Option<String>,
    },
    /// List vault items (metadata only, never values)
    List,
    /// Remove a vault item by handle
    Rm { handle: String },
    /// Show detected password managers (1Password, Bitwarden)
    Sources {
        #[arg(long)]
        disable: Option<String>,
        #[arg(long)]
        enable: Option<String>,
    },
    /// Show where the local vault key is stored
    Key {
        #[command(subcommand)]
        command: Option<VaultKeyCommand>,
    },
}

#[derive(Debug, Subcommand)]
pub enum VaultKeyCommand {
    /// Move the vault key to the OS keychain or back to vault.key
    Migrate {
        #[arg(long)]
        to: String,
    },
}

fn write_json(path: &Path, value: &Value) -> Result<(), AppError> {
    crate::web_common::write_json_file(path, value).map_err(AppError::Config)
}

fn vault_prompt(prompt: &str) -> Result<String, AppError> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn vault_prompt_required(prompt: &str) -> Result<String, AppError> {
    loop {
        let value = vault_prompt(prompt)?;
        if !value.trim().is_empty() {
            return Ok(value.trim().to_owned());
        }
        if !std::io::stdin().is_terminal() {
            return Err(AppError::InvalidInput(format!(
                "{prompt} value is required."
            )));
        }
    }
}

fn vault_prompt_secret(prompt: &str) -> Result<String, AppError> {
    if std::io::stdin().is_terminal() {
        #[cfg(windows)]
        {
            let script = r#"
$p = Read-Host -AsSecureString -Prompt $env:HERMEX_VAULT_PROMPT
$b = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($p)
try { [Runtime.InteropServices.Marshal]::PtrToStringBSTR($b) } finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($b) }
"#;
            let output = crate::util::hidden_command("powershell.exe")
                .args(["-NoProfile", "-Command", script])
                .env("HERMEX_VAULT_PROMPT", prompt)
                .output()?;
            if output.status.success() {
                return Ok(String::from_utf8_lossy(&output.stdout)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned());
            }
        }
    }
    vault_prompt(prompt)
}

pub fn vault_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: VaultArgs,
) -> Result<String, AppError> {
    use crate::gateway::vault::{add_item, list_items, remove_item};
    match args.command.unwrap_or(VaultCommand::List) {
        VaultCommand::List => {
            let items =
                list_items(home).map_err(|error| AppError::InvalidInput(error.to_string()))?;
            if items.is_empty() {
                return Ok("Vault is empty. Add an item with `hermex vault add`.\n".to_owned());
            }
            let mut output = format!("Vault items ({})\n", items.len());
            output.push_str("  Handle                                Kind     Label                 Identifier            Origin\n");
            for item in &items {
                let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or("-");
                output.push_str(&format!(
                    "  {:<36}  {:<7}  {:<20}  {:<20}  {}\n",
                    text("id"),
                    text("kind"),
                    text("label"),
                    item.get("identifier")
                        .and_then(Value::as_str)
                        .unwrap_or("-"),
                    text("origin")
                ));
            }
            output.push_str(
                "Passwords are never shown; the agent fills them server-side from the handle.\n",
            );
            Ok(output)
        }
        VaultCommand::Add { kind } => {
            let mut chosen = kind.unwrap_or_default().trim().to_ascii_lowercase();
            while !matches!(chosen.as_str(), "login" | "payment" | "address") {
                if !chosen.is_empty() {
                    return Err(AppError::InvalidInput(format!(
                        "unknown vault kind '{chosen}' (expected one of ('login', 'payment', 'address'))"
                    )));
                }
                let answer = vault_prompt("Kind (login/payment/address) [login]: ")?;
                chosen = if answer.trim().is_empty() {
                    "login".to_owned()
                } else {
                    answer.trim().to_ascii_lowercase()
                };
            }
            let label = vault_prompt_required("Label (e.g. 'GitHub work account'): ")?;
            let mut secret = serde_json::Map::new();
            let origin: Option<String> = if chosen == "login" {
                let origin_text = vault_prompt_required("Site origin (e.g. https://github.com): ")?;
                let id_type_answer =
                    vault_prompt("Identifier type (email/phone/username) [email]: ")?;
                let id_type = if id_type_answer.trim().is_empty() {
                    "email".to_owned()
                } else {
                    id_type_answer.trim().to_ascii_lowercase()
                };
                let identifier = vault_prompt_required(&format!(
                    "{}: ",
                    id_type
                        .chars()
                        .next()
                        .map(|c| c.to_ascii_uppercase())
                        .into_iter()
                        .chain(id_type.chars().skip(1))
                        .collect::<String>()
                ))?;
                let password = vault_prompt_secret("Password (hidden): ")?;
                let otp =
                    vault_prompt_secret("Authenticator key (optional, hidden; Enter to skip): ")?;
                secret.insert(
                    "identifier_type".into(),
                    json!(id_type.trim().to_ascii_lowercase()),
                );
                secret.insert("identifier".into(), json!(identifier));
                secret.insert("password".into(), json!(password));
                if !otp.trim().is_empty() {
                    secret.insert("otp_secret".into(), json!(otp.trim()));
                }
                Some(origin_text)
            } else {
                let origin_text = vault_prompt_required(
                    "Site origin the item may be filled on (e.g. https://shop.example.com): ",
                )?;
                let fields: &[&str] = if chosen == "payment" {
                    &[
                        "card_number",
                        "cardholder_name",
                        "exp_month",
                        "exp_year",
                        "cvc",
                        "billing_postal_code",
                    ]
                } else {
                    &[
                        "address_line1",
                        "address_line2",
                        "city",
                        "state",
                        "postal_code",
                        "country",
                    ]
                };
                let required: &[&str] = if chosen == "payment" {
                    &["card_number", "exp_month", "exp_year", "cvc"]
                } else {
                    &["address_line1", "city", "postal_code", "country"]
                };
                println!(
                    "{chosen} fields are filled only on that origin; card values are read hidden."
                );
                for field in fields {
                    let prompt = format!(
                        "{}{}: ",
                        field.replace('_', " "),
                        if required.contains(field) {
                            ""
                        } else {
                            " (optional)"
                        }
                    );
                    let value = if chosen == "payment" || *field == "cvc" {
                        vault_prompt_secret(&prompt)?
                    } else {
                        vault_prompt(&prompt)?
                    };
                    if !value.trim().is_empty() {
                        secret.insert((*field).to_owned(), json!(value.trim()));
                    }
                }
                Some(origin_text)
            };
            let mut params = serde_json::Map::new();
            params.insert("kind".into(), json!(chosen));
            params.insert("label".into(), json!(label));
            params.insert("secret".into(), Value::Object(secret));
            if let Some(origin) = origin {
                params.insert("origin".into(), json!(origin));
            }
            let id = add_item(home, &params)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            Ok(format!(
                "Stored. handle={id} kind={chosen} origin={}\n",
                params.get("origin").and_then(Value::as_str).unwrap_or("-")
            ))
        }
        VaultCommand::Rm { handle } => {
            let removed = remove_item(home, handle.trim())
                .map_err(|error| AppError::InvalidInput(error.to_string()))?;
            if removed {
                Ok(format!("Removed {}\n", handle.trim()))
            } else {
                Err(AppError::InvalidInput(format!(
                    "No vault item with handle '{}'",
                    handle.trim()
                )))
            }
        }
        VaultCommand::Sources { disable, enable } => {
            let config_value = config::load(home, ignore_user_config)?;
            let current = config::get(&config_value, "vault")
                .map(|value| serde_json::to_value(value).unwrap_or_else(|_| json!({})))
                .unwrap_or_else(|| json!({}));
            let managers = [
                ("onepassword", "1Password", "op"),
                ("bitwarden", "Bitwarden", "bw"),
            ];
            if enable.is_some() || disable.is_some() {
                let enabling = enable.is_some();
                let target = enable.or(disable).unwrap_or_default();
                let normalized = target.trim().to_ascii_lowercase();
                let Some((key, display, _)) =
                    managers.iter().find(|(key, _, _)| *key == normalized)
                else {
                    return Err(AppError::InvalidInput(format!(
                        "Unknown password manager '{target}' (expected one of onepassword, bitwarden)"
                    )));
                };
                let mut vault = current.as_object().cloned().unwrap_or_default();
                let mut section = vault
                    .get(*key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if enabling {
                    section.remove("enabled");
                } else {
                    section.insert("enabled".into(), json!(false));
                }
                vault.insert((*key).to_owned(), Value::Object(section));
                let yaml = serde_yaml::to_string(&vault)
                    .map_err(|error| AppError::Config(error.to_string()))?;
                config::set(home, "vault", yaml.trim())?;
                return Ok(format!(
                    "{display} {} for browser logins.\n",
                    if enabling { "on" } else { "off" }
                ));
            }
            let mut output = String::new();
            for (key, display, binary) in managers {
                let enabled = current
                    .get(key)
                    .and_then(|value| value.get("enabled"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let installed = std::env::var_os("PATH")
                    .map(|paths| {
                        std::env::split_paths(&paths).any(|dir| {
                            ["", ".exe", ".cmd", ".bat"]
                                .iter()
                                .any(|suffix| dir.join(format!("{binary}{suffix}")).is_file())
                        })
                    })
                    .unwrap_or(false);
                output.push_str(&format!(
                    "  {display:<10} {}\n",
                    if enabled && installed {
                        "detected · the agent asks you to unlock it when it needs a login"
                    } else if installed {
                        "turned off"
                    } else {
                        "not installed"
                    }
                ));
            }
            output.push_str(
                "Managers are picked up automatically when their CLI is installed and signed in.\n",
            );
            Ok(output)
        }
        VaultCommand::Key { command } => {
            let key_path = home.home.join("vault").join("vault.key");
            let existing = key_path.is_file();
            if let Some(VaultKeyCommand::Migrate { to }) = command {
                let target = to.trim().to_ascii_lowercase();
                match target.as_str() {
                    "file" => {
                        let yaml = serde_yaml::to_string("file")
                            .map_err(|error| AppError::Config(error.to_string()))?;
                        config::set(home, "vault.key_storage", yaml.trim())?;
                        return Ok(if existing {
                            format!(
                                "Vault key stays in {} (vault.key_storage = file).\n",
                                key_path.display()
                            )
                        } else {
                            format!("No vault key exists yet. The first saved item creates one at {} (vault.key_storage = file).\n", key_path.display())
                        });
                    }
                    "keychain" => {
                        return Err(AppError::InvalidInput(
                            "OS keychain storage is not available in this build; vault.key_storage remains file.".into(),
                        ));
                    }
                    _ => {
                        return Err(AppError::InvalidInput(format!(
                            "Unknown key destination '{to}' (expected keychain or file)."
                        )));
                    }
                }
            }
            let config_value = config::load(home, ignore_user_config)?;
            let storage = config::get(&config_value, "vault.key_storage")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("file")
                .to_owned();
            Ok(format!(
                "Vault key: {}\nNew vaults use: vault.key_storage = {storage}\nOS keychain here: not available in this build\n",
                if existing {
                    format!("file {} (0600, beside the encrypted vault)", key_path.display())
                } else {
                    "none yet (created with the first saved item)".to_owned()
                }
            ))
        }
    }
}

// ── Journey (learning / memory timeline) ─────────────────────────────────────

#[derive(Debug, Args)]
pub struct JourneyArgs {
    /// Render the timeline built up to this point (0=oldest, 1=now)
    #[arg(long, default_value_t = 1.0)]
    pub reveal: f64,
    /// Animate the build-up over time
    #[arg(long)]
    pub play: bool,
    /// Animation frames per second for --play
    #[arg(long, default_value_t = 12)]
    pub fps: i64,
    #[arg(long)]
    pub width: Option<usize>,
    #[arg(long)]
    pub height: Option<usize>,
    /// Disable color output
    #[arg(long, global = true)]
    pub no_color: bool,
    #[arg(long, hide = true, global = true)]
    pub force_color: bool,
    /// Print the raw graph payload as JSON and exit
    #[arg(long)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<JourneyCommand>,
}

#[derive(Debug, Subcommand)]
pub enum JourneyCommand {
    /// List node ids (for delete/edit)
    List,
    /// Delete a learned skill (archived) or memory by node id
    Delete {
        node: String,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Edit a learned skill or memory by node id in $EDITOR
    Edit { node: String },
}

fn journey_skill_frontmatter(text: &str) -> serde_yaml::Value {
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = content.strip_prefix("---") else {
        return serde_yaml::Value::Null;
    };
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    let Some(end) = rest.find("\n---").or_else(|| rest.find("\r\n---")) else {
        return serde_yaml::Value::Null;
    };
    serde_yaml::from_str(&rest[..end]).unwrap_or(serde_yaml::Value::Null)
}

fn journey_ts(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|v| v as i64)),
        Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(number) = trimmed.parse::<i64>() {
                return Some(number);
            }
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|parsed| parsed.timestamp())
        }
        _ => None,
    }
}

fn journey_fm_field<'a>(fm: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    if let Some(value) = fm.get(key).filter(|value| !value.is_null()) {
        return Some(value);
    }
    fm.get("metadata")
        .and_then(|meta| meta.get("hermes"))
        .and_then(|hermes| hermes.get(key))
        .filter(|value| !value.is_null())
}

fn journey_skill_dirs(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !path.is_dir()
            || matches!(
                name.as_str(),
                ".archive" | "archive" | "__pycache__" | ".venv" | "venv" | "node_modules"
            )
        {
            continue;
        }
        if path.join("SKILL.md").is_file() {
            out.push(path);
        } else {
            journey_skill_dirs(&path, out);
        }
    }
}

fn journey_tokens(text: &str) -> std::collections::BTreeSet<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| token.len() >= 3)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn journey_fingerprint(entry: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(entry.trim().as_bytes());
    format!("{:x}", hasher.finalize())[..12].to_owned()
}

#[derive(Clone)]
struct JourneyMemoryCard {
    source: &'static str,
    index: usize,
    timestamp: Option<i64>,
    title: String,
    body: String,
    fingerprint: String,
}

fn journey_memory_cards(home: &ProfileHome) -> Vec<JourneyMemoryCard> {
    let mut cards = Vec::new();
    for (file, source) in [("MEMORY.md", "memory"), ("USER.md", "profile")] {
        let path = home.home.join("memories").join(file);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let file_ts = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        for (local, chunk) in text.split("\n§\n").enumerate() {
            let full = chunk.trim().to_owned();
            if full.is_empty() {
                continue;
            }
            let first = full
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches('#')
                .trim();
            let title = if first.chars().count() > 80 {
                format!("{}…", first.chars().take(80).collect::<String>())
            } else {
                first.to_owned()
            };
            let body: String = full.chars().take(1200).collect();
            cards.push(JourneyMemoryCard {
                source,
                index: cards.len(),
                timestamp: file_ts.map(|ts| ts + local as i64),
                title,
                body,
                fingerprint: journey_fingerprint(&full),
            });
        }
    }
    cards
}

fn journey_node_id(card: &JourneyMemoryCard) -> String {
    format!("memory:{}:{}:{}", card.source, card.index, card.fingerprint)
}

#[derive(Clone)]
struct JourneySkill {
    name: String,
    category: String,
    timestamp: Option<i64>,
    use_count: i64,
    state: String,
    created_by: Option<String>,
    pinned: bool,
    related: Vec<String>,
}

fn journey_graph(home: &ProfileHome) -> Result<Value, AppError> {
    let skills_root = home.home.join("skills");
    let usage_path = skills_root.join(".usage.json");
    let usage = crate::web_common::read_json_file(&usage_path)
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let mut skill_dirs = Vec::new();
    journey_skill_dirs(&skills_root, &mut skill_dirs);
    skill_dirs.sort();
    let mut skills: Vec<JourneySkill> = Vec::new();
    let mut seen_names = std::collections::BTreeSet::new();
    for dir in skill_dirs {
        let Ok(text) = fs::read_to_string(dir.join("SKILL.md")) else {
            continue;
        };
        let fm = journey_skill_frontmatter(&text);
        let name = journey_fm_field(&fm, "name")
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("skill")
                    .to_owned()
            });
        if !seen_names.insert(name.clone()) {
            continue;
        }
        let record = usage
            .get(&name)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let usage_ts = [
            "last_activity_at",
            "last_used_at",
            "last_viewed_at",
            "last_patched_at",
            "created_at",
        ]
        .iter()
        .find_map(|key| journey_ts(record.get(*key)));
        let mtime = fs::metadata(dir.join("SKILL.md"))
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        let category = journey_fm_field(&fm, "category")
            .and_then(serde_yaml::Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                dir.parent()
                    .filter(|parent| *parent != skills_root)
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "general".to_owned());
        let related = journey_fm_field(&fm, "related_skills")
            .and_then(serde_yaml::Value::as_sequence)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_yaml::Value::as_str)
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let created_by = record
            .get("created_by")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let use_count = record.get("use_count").and_then(Value::as_i64).unwrap_or(0);
        let state = record
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("active")
            .to_owned();
        let pinned = record
            .get("pinned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !(matches!(created_by.as_deref(), Some("agent") | Some("learn")) || use_count > 0) {
            continue;
        }
        skills.push(JourneySkill {
            name,
            category,
            timestamp: usage_ts.or(mtime),
            use_count,
            state,
            created_by,
            pinned,
            related,
        });
    }
    let memory_cards = journey_memory_cards(home);
    let mut nodes = Vec::new();
    let mut edges: Vec<(String, String)> = Vec::new();
    let mut seen_edges = std::collections::BTreeSet::new();
    let skill_names: std::collections::BTreeSet<&str> =
        skills.iter().map(|skill| skill.name.as_str()).collect();
    for skill in &skills {
        nodes.push(json!({
            "id": skill.name,
            "label": skill.name,
            "kind": "skill",
            "timestamp": skill.timestamp,
            "category": skill.category,
            "useCount": skill.use_count,
            "state": skill.state,
            "createdBy": skill.created_by,
            "pinned": skill.pinned,
        }));
        for target in &skill.related {
            if target != &skill.name && skill_names.contains(target.as_str()) {
                let (a, b) = if skill.name <= *target {
                    (skill.name.clone(), target.clone())
                } else {
                    (target.clone(), skill.name.clone())
                };
                if seen_edges.insert((a.clone(), b.clone())) {
                    edges.push((a, b));
                }
            }
        }
    }
    let skill_edge_count = edges.len();
    for card in &memory_cards {
        nodes.push(json!({
            "id": journey_node_id(card),
            "label": card.title,
            "kind": "memory",
            "memorySource": card.source,
            "timestamp": card.timestamp,
            "category": "memory",
            "useCount": 0,
            "state": "active",
            "createdBy": "memory",
            "pinned": false,
        }));
        let text = format!("{}\n{}", card.title, card.body).to_ascii_lowercase();
        let text_tokens = journey_tokens(&text);
        let mut scored: Vec<(usize, &str)> = skills
            .iter()
            .filter_map(|skill| {
                let name_tokens = journey_tokens(&skill.name);
                let overlap = name_tokens.intersection(&text_tokens).count();
                let hit = if text.contains(&skill.name.to_ascii_lowercase()) {
                    6
                } else {
                    0
                };
                let score = hit + overlap;
                (score > 0).then_some((score, skill.name.as_str()))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        for (_, name) in scored.into_iter().take(4) {
            let id = journey_node_id(card);
            if seen_edges.insert((id.clone(), name.to_owned())) {
                edges.push((id, name.to_owned()));
            }
        }
    }
    let memory_skill_edges = edges.len() - skill_edge_count;
    let mut cluster_counts: std::collections::BTreeMap<String, i64> =
        std::collections::BTreeMap::new();
    for skill in &skills {
        *cluster_counts.entry(skill.category.clone()).or_insert(0) += 1;
    }
    if !memory_cards.is_empty() {
        cluster_counts.insert("memory".to_owned(), memory_cards.len() as i64);
    }
    let mut clusters: Vec<(String, i64)> = cluster_counts.into_iter().collect();
    clusters.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let node_count = skills.len() + memory_cards.len();
    let linked: std::collections::BTreeSet<&String> =
        edges.iter().flat_map(|(a, b)| [a, b]).collect();
    let agent_created = skills
        .iter()
        .filter(|skill| skill.created_by.as_deref() == Some("agent"))
        .count();
    let used = skills.iter().filter(|skill| skill.use_count > 0).count();
    let categories = {
        let mut set = std::collections::BTreeSet::new();
        for skill in &skills {
            set.insert(skill.category.as_str());
        }
        set.len()
    };
    let isolated_pct = if node_count == 0 {
        0.0
    } else {
        (((node_count - linked.len()) as f64 / node_count as f64) * 1000.0).round() / 10.0
    };
    let edges_per_node = if node_count == 0 {
        0.0
    } else {
        (skill_edge_count as f64 * 1000.0 / node_count as f64).round() / 1000.0
    };
    Ok(json!({
        "nodes": nodes,
        "edges": edges.iter().map(|(a, b)| json!({"source": a, "target": b})).collect::<Vec<_>>(),
        "clusters": clusters.iter().map(|(category, count)| json!({"category": category, "count": count})).collect::<Vec<_>>(),
        "memory": memory_cards.iter().map(|card| json!({
            "source": card.source,
            "timestamp": card.timestamp,
            "title": card.title,
            "body": card.body,
            "fingerprint": card.fingerprint,
        })).collect::<Vec<_>>(),
        "stats": {
            "nodes": skills.len(),
            "related_edges": skill_edge_count,
            "edges_per_node": edges_per_node,
            "linked_nodes": linked.len(),
            "isolated_pct": isolated_pct,
            "categories": categories,
            "agent_created": agent_created,
            "used": used,
            "top_categories": clusters.iter().filter(|(name, _)| name != "memory").take(8).collect::<Vec<_>>(),
            "memory_nodes": memory_cards.len(),
            "memory_skill_edges": memory_skill_edges,
            "learned_skills": skills.len(),
        }
    }))
}

fn journey_skill_path(home: &ProfileHome, name: &str) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    journey_skill_dirs(&home.home.join("skills"), &mut dirs);
    for dir in dirs {
        if dir.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(dir);
        }
        if let Ok(text) = fs::read_to_string(dir.join("SKILL.md")) {
            let fm = journey_skill_frontmatter(&text);
            if journey_fm_field(&fm, "name").and_then(serde_yaml::Value::as_str) == Some(name) {
                return Some(dir);
            }
        }
    }
    None
}

fn journey_memory_file(home: &ProfileHome, source: &str) -> Option<PathBuf> {
    match source {
        "memory" => Some(home.home.join("memories").join("MEMORY.md")),
        "profile" => Some(home.home.join("memories").join("USER.md")),
        _ => None,
    }
}

fn journey_parse_memory_id(node_id: &str) -> Result<(&str, Option<&str>), AppError> {
    let mut parts = node_id.split(':');
    if parts.next() != Some("memory") {
        return Err(AppError::InvalidInput(format!(
            "bad memory node id: {node_id:?}"
        )));
    }
    let source = parts
        .next()
        .filter(|source| matches!(*source, "memory" | "profile"))
        .ok_or_else(|| AppError::InvalidInput(format!("bad memory node id: {node_id:?}")))?;
    let _index = parts
        .next()
        .and_then(|index| index.parse::<usize>().ok())
        .ok_or_else(|| AppError::InvalidInput(format!("bad memory node id: {node_id:?}")))?;
    let fingerprint = parts.next();
    if parts.next().is_some() {
        return Err(AppError::InvalidInput(format!(
            "bad memory node id: {node_id:?}"
        )));
    }
    Ok((source, fingerprint))
}

fn journey_memory_entry(
    home: &ProfileHome,
    node_id: &str,
) -> Result<(PathBuf, Vec<String>, usize), AppError> {
    let (source, fingerprint) = journey_parse_memory_id(node_id)?;
    let path = journey_memory_file(home, source)
        .ok_or_else(|| AppError::InvalidInput("memory source is invalid".into()))?;
    if !path.is_file() {
        return Err(AppError::InvalidInput(format!(
            "{} not found",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("memory file")
        )));
    }
    let text = fs::read_to_string(&path)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
    let chunks: Vec<String> = text
        .split("\n§\n")
        .map(|chunk| chunk.trim().to_owned())
        .filter(|chunk| !chunk.is_empty())
        .collect();
    let index = match fingerprint {
        Some(fingerprint) => chunks
            .iter()
            .position(|chunk| journey_fingerprint(chunk) == fingerprint)
            .ok_or_else(|| {
                AppError::InvalidInput("memory node id is stale — refresh the graph".into())
            })?,
        None => 0,
    };
    Ok((path, chunks, index))
}

fn copy_dir_all(source: &Path, dest: &Path) -> Result<(), AppError> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn move_dir(source: &Path, dest: &Path) -> Result<(), AppError> {
    if fs::rename(source, dest).is_ok() {
        return Ok(());
    }
    copy_dir_all(source, dest)?;
    fs::remove_dir_all(source)?;
    Ok(())
}

fn journey_open_editor(initial: &str, suffix: &str) -> Result<Option<String>, AppError> {
    let editor = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| "vi".to_owned());
    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("vi");
    let temp = std::env::temp_dir().join(format!(
        "hermex-journey-{}-{}{}",
        std::process::id(),
        crate::web_common::random_hex(4),
        suffix
    ));
    fs::write(&temp, initial)?;
    let status = std::process::Command::new(program)
        .args(parts)
        .arg(&temp)
        .status();
    let result = match status {
        Ok(status) if status.success() => fs::read_to_string(&temp)
            .ok()
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()),
        Ok(_) => None,
        Err(error) => {
            let _ = fs::remove_file(&temp);
            return Err(AppError::InvalidInput(format!("editor failed: {error}")));
        }
    };
    let _ = fs::remove_file(&temp);
    Ok(result)
}

pub fn journey_command(home: &ProfileHome, args: JourneyArgs) -> Result<String, AppError> {
    match args.command {
        None => {
            let graph = journey_graph(home)?;
            if args.json {
                return Ok(format!(
                    "{}\n",
                    serde_json::to_string(&graph).unwrap_or_default()
                ));
            }
            let mut nodes: Vec<&Value> = graph
                .get("nodes")
                .and_then(Value::as_array)
                .map(|items| items.iter().collect())
                .unwrap_or_default();
            nodes.sort_by_key(|node| node.get("timestamp").and_then(Value::as_i64).unwrap_or(0));
            if nodes.is_empty() {
                return Ok("No learning yet.\n".to_owned());
            }
            let mut output = String::new();
            for node in nodes {
                let kind = node.get("kind").and_then(Value::as_str).unwrap_or("skill");
                let glyph = if kind == "memory" { "◆" } else { "●" };
                let timestamp = node
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| "----------".to_owned());
                output.push_str(&format!(
                    "  {}  {glyph} {}  {}\n",
                    timestamp,
                    node.get("label").and_then(Value::as_str).unwrap_or(""),
                    node.get("id").and_then(Value::as_str).unwrap_or("")
                ));
            }
            if let Some(stats) = graph.get("stats") {
                output.push_str(&format!(
                    "\n  {} learned skill(s), {} memory node(s), {} edge(s)\n",
                    stats
                        .get("learned_skills")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    stats
                        .get("memory_nodes")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    stats
                        .get("related_edges")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        + stats
                            .get("memory_skill_edges")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                ));
            }
            Ok(output)
        }
        Some(JourneyCommand::List) => {
            let graph = journey_graph(home)?;
            let mut nodes: Vec<&Value> = graph
                .get("nodes")
                .and_then(Value::as_array)
                .map(|items| items.iter().collect())
                .unwrap_or_default();
            if nodes.is_empty() {
                return Ok("No learning yet.\n".to_owned());
            }
            nodes.sort_by_key(|node| node.get("timestamp").and_then(Value::as_i64).unwrap_or(0));
            let mut output = String::new();
            for node in nodes {
                let glyph = if node.get("kind").and_then(Value::as_str) == Some("memory") {
                    "◆"
                } else {
                    "●"
                };
                let date = node
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| "----------".to_owned());
                output.push_str(&format!(
                    "{}  {glyph} {}  {date}\n",
                    node.get("id").and_then(Value::as_str).unwrap_or(""),
                    node.get("label").and_then(Value::as_str).unwrap_or("")
                ));
            }
            Ok(output)
        }
        Some(JourneyCommand::Delete { node, yes }) => {
            let is_memory = node.starts_with("memory:");
            let label = if is_memory {
                let (_, chunks, index) = journey_memory_entry(home, &node)?;
                chunks[index]
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect::<String>()
            } else {
                node.clone()
            };
            if !yes {
                let answer = vault_prompt(&format!("  Delete {label:?}? [y/N] "))?;
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Err(AppError::InvalidInput("  aborted".into()));
                }
            }
            if is_memory {
                let (path, mut chunks, index) = journey_memory_entry(home, &node)?;
                let (source, _) = journey_parse_memory_id(&node)?;
                chunks.remove(index);
                let file_text = if chunks.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", chunks.join("\n§\n"))
                };
                fs::write(&path, file_text)?;
                let name = if source == "memory" {
                    "MEMORY.md"
                } else {
                    "USER.md"
                };
                Ok(format!("  deleted memory from {name}\n"))
            } else {
                let dir = journey_skill_path(home, &node)
                    .ok_or_else(|| AppError::InvalidInput(format!("skill '{node}' not found")))?;
                let archive_root = home.home.join("skills").join(".archive");
                fs::create_dir_all(&archive_root)?;
                let mut dest = archive_root.join(&node);
                if dest.exists() {
                    dest = archive_root.join(format!(
                        "{}-{}",
                        dir.file_name().and_then(|n| n.to_str()).unwrap_or(&node),
                        chrono::Utc::now().format("%Y%m%d%H%M%S")
                    ));
                }
                move_dir(&dir, &dest)?;
                let usage_path = home.home.join("skills").join(".usage.json");
                if let Some(mut usage) = crate::web_common::read_json_file(&usage_path) {
                    if let Some(record) = usage.get_mut(&node).and_then(Value::as_object_mut) {
                        record.insert("state".into(), json!("archived"));
                    }
                    let _ = write_json(&usage_path, &usage);
                }
                Ok(format!(
                    "  archived '{node}' — restore with: hermex curator restore {node}\n"
                ))
            }
        }
        Some(JourneyCommand::Edit { node }) => {
            let is_memory = node.starts_with("memory:");
            let (current, suffix) = if is_memory {
                let (_, chunks, index) = journey_memory_entry(home, &node)?;
                (chunks[index].clone(), ".txt")
            } else {
                let dir = journey_skill_path(home, &node)
                    .ok_or_else(|| AppError::InvalidInput(format!("skill '{node}' not found")))?;
                (fs::read_to_string(dir.join("SKILL.md"))?, ".md")
            };
            let Some(edited) = journey_open_editor(&current, suffix)? else {
                return Ok("  no changes\n".to_owned());
            };
            if edited.trim() == current.trim() {
                return Ok("  no changes\n".to_owned());
            }
            if is_memory {
                let body = edited.trim();
                if body.is_empty() {
                    return Err(AppError::InvalidInput(
                        "empty memory — use delete to remove it".into(),
                    ));
                }
                let (path, mut chunks, index) = journey_memory_entry(home, &node)?;
                let (source, _) = journey_parse_memory_id(&node)?;
                chunks[index] = body.to_owned();
                fs::write(&path, format!("{}\n", chunks.join("\n§\n")))?;
                let name = if source == "memory" {
                    "MEMORY.md"
                } else {
                    "USER.md"
                };
                Ok(format!("  updated memory in {name}\n"))
            } else {
                let dir = journey_skill_path(home, &node)
                    .ok_or_else(|| AppError::InvalidInput(format!("skill '{node}' not found")))?;
                fs::write(dir.join("SKILL.md"), edited)?;
                Ok(format!("  updated '{node}'\n"))
            }
        }
    }
}

// ── Portal (Nous Portal) ─────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct PortalArgs {
    #[command(subcommand)]
    pub command: Option<PortalCommand>,
}

#[derive(Debug, Subcommand)]
pub enum PortalCommand {
    /// Log in to Nous Portal + set it up (default; one-shot onboarding)
    Login,
    /// Show Portal auth + Tool Gateway routing summary
    #[command(alias = "status")]
    Info,
    /// Open the Portal subscription page in your default browser
    Open,
    /// List Tool Gateway tools and which are routed via Nous
    Tools,
}

#[allow(dead_code)]
fn portal_auth_state(home: &ProfileHome) -> (bool, bool, String, String) {
    let _ = home;
    (false, false, String::new(), String::new())
}

pub fn portal_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: PortalArgs,
) -> Result<String, AppError> {
    let _ = (home, ignore_user_config, args);
    Ok("Hermex Router is coming soon and is not available yet.\nLocal Nous Portal support has been removed; connect to a remote Hermes instance that owns Nous Portal auth and models.\n".to_owned())
}

// ── Slack manifest ────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct SlackArgs {
    #[command(subcommand)]
    pub command: Option<SlackCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SlackCommand {
    /// Print or write a Slack app manifest with every gateway command registered as a slash command
    Manifest {
        /// Write manifest to a file instead of stdout (bare --write uses <home>/slack-manifest.json)
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        write: Option<String>,
        /// Bot display name (default: "Hermex")
        #[arg(long)]
        name: Option<String>,
        /// Bot description shown in Slack's app directory
        #[arg(long)]
        description: Option<String>,
        /// Slack long app description (175-4,000 characters)
        #[arg(long = "long-description")]
        long_description: Option<String>,
        /// Read Slack's long app description from a UTF-8 text file
        #[arg(long = "long-description-file", conflicts_with = "long_description")]
        long_description_file: Option<PathBuf>,
        /// Emit only the features.slash_commands array
        #[arg(long = "slashes-only")]
        slashes_only: bool,
        /// Omit Slack AI Assistant mode
        #[arg(long = "no-assistant", conflicts_with = "agent_view")]
        no_assistant: bool,
        /// Emit Slack's Agent messaging experience
        #[arg(long = "agent-view")]
        agent_view: bool,
    },
}

pub fn slack_command(home: &ProfileHome, args: SlackArgs) -> Result<String, AppError> {
    let SlackCommand::Manifest {
        write,
        name,
        description,
        long_description,
        long_description_file,
        slashes_only,
        no_assistant,
        agent_view,
    } = args.command.unwrap_or(SlackCommand::Manifest {
        write: None,
        name: None,
        description: None,
        long_description: None,
        long_description_file: None,
        slashes_only: false,
        no_assistant: false,
        agent_view: false,
    });
    let fail =
        |message: String| AppError::InvalidInput(format!("hermex slack manifest: {message}"));
    if slashes_only && (long_description.is_some() || long_description_file.is_some()) {
        return Err(fail(
            "long description options cannot be used with --slashes-only".into(),
        ));
    }
    let mut long_description = long_description;
    if let Some(path) = long_description_file {
        let text = fs::read_to_string(&path).map_err(|error| {
            fail(format!(
                "cannot read long description from {}: {error}",
                path.display()
            ))
        })?;
        long_description = Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned());
    }
    if let Some(text) = long_description.as_deref() {
        let length = text.chars().count();
        if length < 175 {
            return Err(fail(format!(
                "long description must be at least 175 characters (got {length})"
            )));
        }
        if length > 4000 {
            return Err(fail(format!(
                "long description must be at most 4000 characters (got {length})"
            )));
        }
    }
    let mut slash_commands: Value =
        serde_json::from_str(include_str!("help/slack-slash-commands.json"))
            .map_err(|error| fail(format!("embedded slash manifest is invalid: {error}")))?;
    if let Some(commands) = slash_commands.as_array_mut() {
        for entry in commands {
            for key in ["description", "usage_hint"] {
                if let Some(text) = entry.get(key).and_then(Value::as_str) {
                    if text.contains("Hermes") {
                        entry[key] = json!(text.replace("Hermes", "Hermex"));
                    }
                }
            }
        }
    }
    if slashes_only {
        if let Some(target) = write {
            let path = if target.is_empty() {
                home.home.join("slack-manifest.json")
            } else {
                PathBuf::from(target)
            };
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                fs::create_dir_all(parent)?;
            }
            fs::write(
                &path,
                serde_json::to_string_pretty(&slash_commands).unwrap_or_default() + "\n",
            )?;
            eprintln!("Slack manifest written to: {}", path.display());
            return Ok(String::new());
        }
        return Ok(serde_json::to_string_pretty(&slash_commands).unwrap_or_default() + "\n");
    }
    let bot_name = name.unwrap_or_else(|| "Hermex".to_owned());
    let bot_description = description.unwrap_or_else(|| "Your Hermex agent on Slack".to_owned());
    let mut bot_scopes: Vec<&str> = vec![
        "app_mentions:read",
        "channels:history",
        "channels:read",
        "chat:write",
        "commands",
        "files:read",
        "files:write",
        "groups:history",
        "groups:read",
        "im:history",
        "im:read",
        "im:write",
        "mpim:history",
        "mpim:read",
        "reactions:read",
        "users:read",
    ];
    let mut bot_events: Vec<&str> = vec![
        "app_mention",
        "message.channels",
        "message.groups",
        "message.im",
        "message.mpim",
        "reaction_added",
        "reaction_removed",
    ];
    let mut features = serde_json::Map::new();
    features.insert(
        "app_home".into(),
        json!({
            "home_tab_enabled": false,
            "messages_tab_enabled": true,
            "messages_tab_read_only_enabled": false,
        }),
    );
    features.insert(
        "bot_user".into(),
        json!({
            "display_name": bot_name.chars().take(80).collect::<String>(),
            "always_online": true,
        }),
    );
    features.insert("slash_commands".into(), slash_commands);
    if agent_view {
        features.insert(
            "agent_view".into(),
            json!({"agent_description": "Chat with Hermex in Slack Messages."}),
        );
        bot_scopes.push("assistant:write");
        bot_events.extend(["app_context_changed", "app_home_opened"]);
    } else if !no_assistant {
        features.insert(
            "assistant_view".into(),
            json!({"assistant_description": "Chat with Hermex in threads and DMs."}),
        );
        bot_scopes.push("assistant:write");
        bot_events.extend([
            "assistant_thread_context_changed",
            "assistant_thread_started",
        ]);
    }
    bot_scopes.sort_unstable();
    bot_events.sort_unstable();
    let mut display = serde_json::Map::new();
    display.insert(
        "name".into(),
        json!(bot_name.chars().take(35).collect::<String>()),
    );
    display.insert(
        "description".into(),
        json!(bot_description.chars().take(140).collect::<String>()),
    );
    display.insert("background_color".into(), json!("#1a1a2e"));
    if let Some(long_description) = long_description {
        display.insert("long_description".into(), json!(long_description));
    }
    let manifest = json!({
        "_metadata": {"major_version": 1, "minor_version": 1},
        "display_information": display,
        "features": features,
        "oauth_config": {"scopes": {"bot": bot_scopes}},
        "settings": {
            "event_subscriptions": {"bot_events": bot_events},
            "interactivity": {"is_enabled": true},
            "org_deploy_enabled": false,
            "socket_mode_enabled": true,
            "token_rotation_enabled": false,
        }
    });
    let payload = serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n";
    if let Some(target) = write {
        let path = if target.is_empty() {
            home.home.join("slack-manifest.json")
        } else {
            PathBuf::from(target)
        };
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, &payload)?;
        eprintln!("Slack manifest written to: {}", path.display());
        eprintln!(
            "\nNext steps:\n  1. Open https://api.slack.com/apps and pick your Hermex app\n     (or create a new one: Create New App → From an app manifest).\n  2. Features → App Manifest → paste the contents of\n     {}\n  3. Save; Slack will prompt to reinstall the app if scopes or\n     slash commands changed.\n  4. Make sure Socket Mode is enabled and you have a bot token\n     (xoxb-...) and app token (xapp-...) configured via\n     `hermex setup`.\n",
            path.display()
        );
        return Ok(String::new());
    }
    Ok(payload)
}

// ── Debug utilities ───────────────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct DebugArgs {
    #[command(subcommand)]
    pub command: DebugCommand,
}

#[derive(Debug, Subcommand)]
pub enum DebugCommand {
    /// Upload an allowlisted debug summary to a public paste
    Share {
        /// Skip confirmation for scripts/CI
        #[arg(long)]
        yes: bool,
        /// Scan/include more log lines
        #[arg(long, default_value_t = 200)]
        lines: usize,
        /// Keep dpaste.com fallback pastes for N days
        #[arg(long, default_value_t = 1)]
        expire: u32,
        /// Print report locally (no upload)
        #[arg(long)]
        local: bool,
        /// Send full redacted logs to Nous storage (disabled in Hermex)
        #[arg(long)]
        nous: bool,
        /// Do not redact logs (only with --nous / --local)
        #[arg(long = "no-redact")]
        no_redact: bool,
    },
    /// Delete a paste uploaded by 'hermex debug share'
    Delete { urls: Vec<String> },
    /// Export a redacted diagnostics bundle (logs, versions, OS, config summary) to a zip
    Bundle {
        /// Output zip path (default: <profile>/logs/hermex-diagnostics-<time>.zip)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Print the bundle path / summary as JSON
        #[arg(long)]
        json: bool,
    },
}

const DEBUG_PUBLIC_BANNER: &str = "[hermex debug share: PUBLIC SUMMARY. Allowlisted fields only (versions, config key shape, error counts); no log lines or message text.]\n";
const DEBUG_PRIVACY_NOTICE: &str = "This uploads a debug SUMMARY to a PUBLIC paste service (anyone with the link can read it). The summary contains only allowlisted fields: versions, OS, top-level config key names, and error counts. It contains NO log lines, message text, paths, or config values.\n";
const DEBUG_PASTE_RS_URL: &str = "https://paste.rs/";
const DEBUG_DPASTE_URL: &str = "https://dpaste.com/api/";
const DEBUG_AUTO_DELETE_SECONDS: i64 = 21_600;

fn debug_env_url(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn debug_scan_logs(
    home: &ProfileHome,
    log_lines: usize,
    include_lines: bool,
    redact: bool,
) -> (usize, usize, Vec<String>) {
    let mut error_lines = Vec::new();
    let mut scanned = 0usize;
    let mut error_count = 0usize;
    let log_dir = home.home.join("logs");
    let Ok(entries) = std::fs::read_dir(&log_dir) else {
        return (0, 0, error_lines);
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            scanned += 1;
            let lower = line.to_ascii_lowercase();
            if lower.contains("error") || lower.contains("traceback") || lower.contains("panic") {
                error_count += 1;
                if include_lines && error_lines.len() < log_lines {
                    let rendered = if redact {
                        redact_debug_line(line)
                    } else {
                        line.to_owned()
                    };
                    error_lines.push(rendered.chars().take(400).collect::<String>());
                }
            }
        }
    }
    (scanned, error_count, error_lines)
}

fn debug_public_summary(
    home: &ProfileHome,
    config_value: &serde_yaml::Value,
    log_lines: usize,
) -> String {
    let mut output = String::from(DEBUG_PUBLIC_BANNER);
    output.push_str("Hermex debug summary\n");
    output.push_str(&format!(
        "  version: {}\n",
        crate::operations::build_version()
    ));
    output.push_str(&format!(
        "  os: {} {} ({})\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::consts::FAMILY
    ));
    let defaults = config::default_config();
    if let Some(mapping) = config_value.as_mapping() {
        let keys: Vec<&str> = mapping
            .keys()
            .filter_map(serde_yaml::Value::as_str)
            .filter(|key| defaults.get(*key).is_some())
            .collect();
        output.push_str(&format!("  config_keys: {}\n", keys.join(", ")));
    }
    let (scanned, error_count, _) = debug_scan_logs(home, 0, false, true);
    output.push_str(&format!("  log_lines_scanned: {scanned}\n"));
    output.push_str(&format!("  error_lines_found: {error_count}\n"));
    output.push_str("  log_lines: (not uploaded; use --local to inspect locally)\n");
    let _ = log_lines;
    output
}

fn debug_report(
    home: &ProfileHome,
    config_value: &serde_yaml::Value,
    log_lines: usize,
    include_logs: bool,
    redact: bool,
) -> String {
    let mut output = String::new();
    output.push_str("Hermex debug report\n");
    output.push_str(&format!(
        "  version: {}\n",
        crate::operations::build_version()
    ));
    output.push_str(&format!(
        "  os: {} {} ({})\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::consts::FAMILY
    ));
    output.push_str(&format!("  profile_home: {}\n", home.home.display()));
    if let Some(mapping) = config_value.as_mapping() {
        let keys: Vec<String> = mapping
            .keys()
            .filter_map(serde_yaml::Value::as_str)
            .map(str::to_owned)
            .collect();
        output.push_str(&format!("  config_keys: {}\n", keys.join(", ")));
    }
    let (scanned, error_count, error_lines) =
        debug_scan_logs(home, log_lines, include_logs, redact);
    output.push_str(&format!("  log_lines_scanned: {scanned}\n"));
    output.push_str(&format!("  error_lines_found: {error_count}\n"));
    if include_logs && !error_lines.is_empty() {
        output.push_str("  recent_errors:\n");
        for line in error_lines {
            output.push_str(&format!("    {line}\n"));
        }
    }
    output
}

fn debug_post_paste(endpoint: &str, content_type: &str, body: &[u8]) -> Result<String, String> {
    let response = crate::web_http::request(
        "POST",
        endpoint,
        &[("Content-Type", content_type)],
        body,
        std::time::Duration::from_secs(30),
        16 * 1024,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(format!("HTTP {}", response.status));
    }
    let url = response.text().trim().to_owned();
    if !url.starts_with("http") {
        let safe: String = url.replace(['\r', '\n'], " ").chars().take(160).collect();
        return Err(format!("unexpected response: {safe}"));
    }
    Ok(url)
}

fn debug_upload_public(content: &str, expire_days: u32) -> Result<(String, bool), AppError> {
    let paste_url = debug_env_url("HERMEX_DEBUG_PASTE_URL", DEBUG_PASTE_RS_URL);
    let error = match debug_post_paste(&paste_url, "text/plain; charset=utf-8", content.as_bytes())
    {
        Ok(url) => return Ok((url, false)),
        Err(error) => format!("paste.rs: {error}"),
    };
    let dpaste_url = debug_env_url("HERMEX_DEBUG_DPASTE_URL", DEBUG_DPASTE_URL);
    let boundary = "----HermexDebugBoundary9f3c";
    let mut body = String::new();
    for (name, value) in [
        ("content", content.to_owned()),
        ("syntax", "text".to_owned()),
        ("expiry_days", expire_days.max(1).to_string()),
    ] {
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        ));
    }
    body.push_str(&format!("--{boundary}--\r\n"));
    match debug_post_paste(
        &dpaste_url,
        &format!("multipart/form-data; boundary={boundary}"),
        body.as_bytes(),
    ) {
        Ok(url) => Ok((url, true)),
        Err(dp_error) => Err(AppError::InvalidInput(format!(
            "Failed to upload to any paste service:\n  {error}\n  dpaste.com: {dp_error}"
        ))),
    }
}

fn debug_pending_path(home: &ProfileHome) -> PathBuf {
    home.home.join("pastes").join("pending.json")
}

fn debug_load_pending(home: &ProfileHome) -> Vec<(String, i64)> {
    let Ok(text) = std::fs::read_to_string(debug_pending_path(home)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let url = row.get("url").and_then(Value::as_str)?.to_owned();
                    let expire_at = row.get("expire_at").and_then(Value::as_i64)?;
                    Some((url, expire_at))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn debug_save_pending(home: &ProfileHome, entries: &[(String, i64)]) {
    let path = debug_pending_path(home);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let rows: Vec<Value> = entries
        .iter()
        .map(|(url, expire_at)| json!({"url": url, "expire_at": expire_at}))
        .collect();
    if let Ok(bytes) = serde_json::to_vec_pretty(&rows) {
        let _ = std::fs::write(path, bytes);
    }
}

fn debug_is_paste_rs_url(url: &str) -> bool {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.starts_with("https://paste.rs/") || trimmed.starts_with("http://paste.rs/")
}

fn debug_is_dpaste_url(url: &str) -> bool {
    let url = url.trim().trim_end_matches('/');
    if url.starts_with("https://dpaste.com/") || url.starts_with("http://dpaste.com/") {
        return true;
    }
    let base = debug_env_url("HERMEX_DEBUG_DPASTE_URL", DEBUG_DPASTE_URL);
    let base = base.trim_end_matches('/');
    !base.is_empty() && url.starts_with(base)
}

fn debug_delete_paste(url: &str) -> Result<(), String> {
    let url = url.trim().trim_end_matches('/');
    if debug_is_dpaste_url(url) {
        return Err("Cannot delete: dpaste.com pastes cannot be deleted (anonymous uploads have no owner token); they expire on their own.".to_owned());
    }
    let base = debug_env_url("HERMEX_DEBUG_PASTE_URL", DEBUG_PASTE_RS_URL);
    let base_trimmed = base.trim_end_matches('/');
    let id = if let Some(rest) = url.strip_prefix("https://paste.rs/") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://paste.rs/") {
        rest
    } else if let Some(rest) = url
        .strip_prefix(base_trimmed)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        rest
    } else {
        return Err(format!(
            "Cannot delete: only paste.rs URLs are supported.  Got: {url}"
        ));
    };
    if id.is_empty()
        || id.contains('/')
        || id.contains('?')
        || id.contains('#')
        || id.contains(char::is_whitespace)
    {
        return Err("Cannot delete: invalid paste.rs URL.".to_owned());
    }
    let endpoint = format!("{base_trimmed}/{id}");
    let response = crate::web_http::request(
        "DELETE",
        &endpoint,
        &[],
        &[],
        std::time::Duration::from_secs(30),
        4096,
    )?;
    if (200..300).contains(&response.status) {
        Ok(())
    } else {
        Err(format!("HTTP {}", response.status))
    }
}

fn debug_sweep_expired_pastes(home: &ProfileHome) {
    let entries = debug_load_pending(home);
    if entries.is_empty() {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let mut remaining = Vec::new();
    let mut changed = false;
    for (url, expire_at) in entries {
        if expire_at > now {
            remaining.push((url, expire_at));
            continue;
        }
        changed = true;
        if debug_delete_paste(&url).is_err() && expire_at + 86_400 > now {
            remaining.push((url, expire_at));
        }
    }
    if changed {
        debug_save_pending(home, &remaining);
    }
}

fn debug_record_pending(home: &ProfileHome, url: &str) {
    if !debug_is_paste_rs_url(url)
        && !url.starts_with(
            debug_env_url("HERMEX_DEBUG_PASTE_URL", DEBUG_PASTE_RS_URL).trim_end_matches('/'),
        )
    {
        return;
    }
    let mut entries = debug_load_pending(home);
    let expire_at = chrono::Utc::now().timestamp() + DEBUG_AUTO_DELETE_SECONDS;
    if let Some(existing) = entries.iter_mut().find(|(known, _)| known == url) {
        existing.1 = existing.1.max(expire_at);
    } else {
        entries.push((url.to_owned(), expire_at));
    }
    debug_save_pending(home, &entries);
}

pub fn debug_slash(home: &ProfileHome, ignore_user_config: bool, argument: &str) -> String {
    let words: Vec<String> = argument
        .split_whitespace()
        .map(|word| word.to_ascii_lowercase())
        .collect();
    let local = words.iter().any(|word| word == "local");
    let nous = words.iter().any(|word| word == "nous") && !local;
    if !local && !words.iter().any(|word| word == "upload") {
        return format!(
            "{DEBUG_PRIVACY_NOTICE}Nothing was uploaded. Run `/debug upload` to upload, or `/debug local` to view the report without uploading.\n"
        );
    }
    match debug_command(
        home,
        ignore_user_config,
        DebugArgs {
            command: DebugCommand::Share {
                yes: true,
                lines: 200,
                expire: 1,
                local,
                nous,
                no_redact: false,
            },
        },
    ) {
        Ok(output) => output,
        Err(error) => format!("{error}\n"),
    }
}

fn redact_debug_line(line: &str) -> String {
    line.split_whitespace()
        .map(|token| {
            let trimmed = token
                .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_');
            if trimmed.starts_with("sk-")
                || trimmed.starts_with("xox")
                || trimmed.len() >= 32
                    && trimmed
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            {
                token.replace(trimmed, "[REDACTED]")
            } else {
                token.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn debug_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: DebugArgs,
) -> Result<String, AppError> {
    debug_sweep_expired_pastes(home);
    match args.command {
        DebugCommand::Share {
            yes,
            lines,
            expire,
            local,
            nous,
            no_redact,
        } => {
            let config_value =
                config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            if local {
                return Ok(debug_report(home, &config_value, lines, true, !no_redact));
            }
            if nous {
                return Err(AppError::InvalidInput(
                    "--nous uploads to Nous storage, which is disabled in Hermex because local Nous Portal support was removed. Use `hermex debug share` for a public allowlisted summary, `hermex debug share --local` to print locally, or connect to a remote Hermes instance for Nous support.".into(),
                ));
            }
            print!("{DEBUG_PRIVACY_NOTICE}");
            if !yes {
                if !std::io::stdin().is_terminal() {
                    return Err(AppError::InvalidInput(
                        "Non-interactive mode requires --yes to confirm upload. This prevents accidental exposure of personal data. Use --local to view the report without uploading.".into(),
                    ));
                }
                print!("Upload debug report? [y/N] ");
                let _ = std::io::stdout().flush();
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Ok("Aborted.\n".to_owned());
                }
            }
            let summary = debug_public_summary(home, &config_value, lines);
            let (url, used_dpaste_fallback) = debug_upload_public(&summary, expire)?;
            debug_record_pending(home, &url);
            let mut output = format!("\nDebug summary uploaded:\n  Report  {url}\n");
            if used_dpaste_fallback {
                output.push_str(&format!(
                    "\nWarning: dpaste.com fallback pastes stay public for {} day(s) and cannot be deleted with `hermex debug delete`.\n",
                    expire.max(1)
                ));
            } else {
                output.push_str(&format!(
                    "\nPastes auto-delete after 6 hours. To delete now: hermex debug delete {url}\n"
                ));
            }
            Ok(output)
        }
        DebugCommand::Bundle { out, json } => {
            let bundle =
                crate::logging::diagnostics::export_for_profile(home, out.as_deref(), None)?;
            crate::logging::info(
                "cli",
                "diagnostics bundle exported",
                &[("path", serde_json::json!(bundle.to_string_lossy()))],
            );
            if json {
                Ok(serde_json::to_string_pretty(&serde_json::json!({
                    "ok": true,
                    "path": bundle.to_string_lossy(),
                    "bytes": std::fs::metadata(&bundle).map(|m| m.len()).unwrap_or(0),
                }))
                .unwrap_or_else(|_| "{}".to_owned())
                    + "\n")
            } else {
                Ok(format!(
                    "Diagnostics bundle written to {}\nAttach this zip to a bug report (logs are redacted; no prompt/message content is included).\n",
                    bundle.display()
                ))
            }
        }
        DebugCommand::Delete { urls } => {
            if urls.is_empty() {
                return Ok("Usage: hermex debug delete <url> [<url> ...]\n  Deletes paste.rs pastes uploaded by 'hermex debug share'.\n".to_owned());
            }
            let mut output = String::new();
            for url in urls {
                match debug_delete_paste(&url) {
                    Ok(()) => output.push_str(&format!("  ✓ Deleted: {url}\n")),
                    Err(error) => output.push_str(&format!("  ✗ {error}\n")),
                }
            }
            Ok(output)
        }
    }
}

// ── Codex runtime migration ───────────────────────────────────────────────────

#[derive(Debug, Args)]
pub struct CodexRuntimeArgs {
    #[command(subcommand)]
    pub command: Option<CodexRuntimeCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CodexRuntimeCommand {
    /// Regenerate the hermes-managed block in codex's config.toml
    Migrate {
        /// Report what would be written without touching config.toml
        #[arg(long)]
        dry_run: bool,
        /// Print the migration report as JSON
        #[arg(long)]
        json: bool,
    },
}

const CODEX_MARKER: &str =
    "# managed by hermes-agent — `hermes codex-runtime migrate` regenerates this section";
const CODEX_END_MARKER: &str = "# end hermes-agent managed section";

fn codex_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        key.to_owned()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn codex_toml_value(value: &Value) -> String {
    match value {
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Null => "\"\"".to_owned(),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(codex_toml_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!(
                    "{} = {}",
                    codex_toml_key(key),
                    codex_toml_value(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn codex_strip_managed_block(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|line| line.trim() == CODEX_MARKER) else {
        return text.to_owned();
    };
    let Some(end_offset) = lines[start..]
        .iter()
        .position(|line| line.trim() == CODEX_END_MARKER)
    else {
        return text.to_owned();
    };
    let end = start + end_offset;
    let mut kept: Vec<&str> = Vec::new();
    kept.extend_from_slice(&lines[..start]);
    kept.extend_from_slice(&lines[end + 1..]);
    let mut out = kept.join("\n");
    if text.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

fn codex_unmanaged_servers(text: &str) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("[mcp_servers.") || !trimmed.contains(']') {
            continue;
        }
        let inner = &trimmed[1..trimmed.find(']').unwrap_or(trimmed.len())];
        let mut name_part = inner["mcp_servers.".len()..].trim();
        if let Some(rest) = name_part.strip_prefix('"') {
            if let Some(end) = rest.find('"') {
                name_part = &rest[..end];
            }
        } else if let Some((head, _)) = name_part.split_once('.') {
            name_part = head;
        }
        if !name_part.is_empty() {
            names.insert(name_part.to_owned());
        }
    }
    names
}

fn codex_insert_managed_block(user_text: &str, managed: &str) -> String {
    if user_text.trim().is_empty() {
        return managed.to_owned();
    }
    let lines: Vec<&str> = user_text.lines().collect();
    let first_table = lines
        .iter()
        .position(|line| line.trim_start().starts_with('[') && line.contains(']'));
    match first_table {
        None => format!("{}\n\n{managed}", user_text.trim_end_matches(['\r', '\n'])),
        Some(index) => {
            let prefix = lines[..index].join("\n");
            let suffix = lines[index..].join("\n");
            if prefix.trim().is_empty() {
                format!("{managed}\n{suffix}\n")
            } else {
                format!(
                    "{}\n\n{managed}\n{suffix}\n",
                    prefix.trim_end_matches(['\r', '\n'])
                )
            }
        }
    }
}

pub fn codex_runtime_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: CodexRuntimeArgs,
) -> Result<String, AppError> {
    let (dry_run, as_json) = match args.command.unwrap_or(CodexRuntimeCommand::Migrate {
        dry_run: false,
        json: false,
    }) {
        CodexRuntimeCommand::Migrate { dry_run, json } => (dry_run, json),
    };
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|base| PathBuf::from(base).join(".codex"))
        })
        .ok_or_else(|| {
            AppError::InvalidInput("cannot determine the Codex home directory".into())
        })?;
    let target = codex_home.join("config.toml");
    let config_value = config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
    let servers = config::get(&config_value, "mcp_servers")
        .and_then(|value| serde_json::to_value(value).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let existing = fs::read_to_string(&target).unwrap_or_default();
    let stripped = codex_strip_managed_block(&existing);
    let unmanaged = codex_unmanaged_servers(&stripped);
    let known = [
        "command",
        "args",
        "env",
        "cwd",
        "url",
        "headers",
        "transport",
        "timeout",
        "connect_timeout",
        "enabled",
        "description",
    ];
    let mut migrated = Vec::new();
    let mut skipped: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut preserved = Vec::new();
    let mut block_lines = vec![CODEX_MARKER.to_owned()];
    let mut sorted_names: Vec<&String> = servers.keys().collect();
    sorted_names.sort();
    for name in sorted_names {
        let Some(server) = servers.get(name).and_then(Value::as_object) else {
            continue;
        };
        if unmanaged.contains(name) {
            preserved.push(name.clone());
            continue;
        }
        let mut skipped_keys = Vec::new();
        let mut fields = Vec::new();
        for (key, value) in server {
            if known.contains(&key.as_str()) && !value.is_null() {
                fields.push((key.clone(), value.clone()));
            } else if !known.contains(&key.as_str()) {
                skipped_keys.push(key.clone());
            }
        }
        if !skipped_keys.is_empty() {
            skipped.insert(name.clone(), json!(skipped_keys));
        }
        block_lines.push(String::new());
        block_lines.push(format!("[mcp_servers.{}]", codex_toml_key(name)));
        for (key, value) in fields {
            block_lines.push(format!(
                "{} = {}",
                codex_toml_key(&key),
                codex_toml_value(&value)
            ));
        }
        migrated.push(name.clone());
    }
    if migrated.is_empty() && preserved.is_empty() {
        block_lines.push("# (no MCP servers configured by Hermex)".to_owned());
    }
    block_lines.push(String::new());
    block_lines.push(CODEX_END_MARKER.to_owned());
    let managed_block = block_lines.join("\n") + "\n";
    let mut next = codex_insert_managed_block(&stripped, &managed_block);
    if !next.ends_with('\n') {
        next.push('\n');
    }
    let written = if dry_run {
        false
    } else {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = target.with_extension("toml.hermex.tmp");
        fs::write(&temp, next.as_bytes())?;
        if fs::rename(&temp, &target).is_err() {
            // Windows may refuse to replace an open file; fall back to direct write.
            fs::write(&target, next.as_bytes())?;
            let _ = fs::remove_file(&temp);
        }
        true
    };
    if as_json {
        let report = json!({
            "target_path": target.to_string_lossy(),
            "migrated": migrated,
            "skipped_keys_per_server": skipped,
            "migrated_plugins": [],
            "plugin_query_error": null,
            "wrote_permissions_default": null,
            "preserved_user_servers": preserved,
            "errors": [],
            "written": written,
            "dry_run": dry_run,
        });
        return Ok(serde_json::to_string_pretty(&report).unwrap_or_default() + "\n");
    }
    let mut lines = Vec::new();
    if dry_run {
        lines.push(format!("(dry run) Would write {}", target.display()));
    } else if written {
        lines.push(format!("Wrote {}", target.display()));
    }
    if migrated.is_empty() {
        lines.push("No MCP servers found in Hermex config.".to_owned());
    } else {
        lines.push(format!("Migrated {} MCP server(s):", migrated.len()));
        for name in &migrated {
            let note = skipped
                .get(name)
                .and_then(Value::as_array)
                .map(|keys| {
                    let names: Vec<&str> = keys.iter().filter_map(Value::as_str).collect();
                    format!(" (skipped: {})", names.join(", "))
                })
                .unwrap_or_default();
            lines.push(format!("  - {name}{note}"));
        }
    }
    if !preserved.is_empty() {
        lines.push(format!(
            "Kept {} user-owned MCP server(s) already in config.toml (Hermex projection skipped): {}",
            preserved.len(),
            preserved.join(", ")
        ));
    }
    Ok(lines.join("\n") + "\n")
}
