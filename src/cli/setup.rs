//! `hermes setup` — first-run wizard, section configuration, reset/reconfigure.
//!
//! Bare `setup --non-interactive` keeps the pinned deterministic preflight JSON
//! (`operations::setup_preflight`). Explicit configuration mutations
//! (`--reset`, `--reconfigure`, `--quick`, or a named section) apply local
//! defaults to `config.yaml` atomically; no network or external effect runs.

use super::{config_ignored_error, setup_section_name, SetupArgs, SetupSectionArg};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::operations;
use serde_yaml::Value;
use std::io::{BufRead, IsTerminal, Write};

const SECTIONS: &[SetupSectionArg] = &[
    SetupSectionArg::Model,
    SetupSectionArg::Tts,
    SetupSectionArg::Terminal,
    SetupSectionArg::Gateway,
    SetupSectionArg::Tools,
    SetupSectionArg::Telemetry,
    SetupSectionArg::Agent,
];

pub fn setup_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: SetupArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    if args.portal {
        return super::extras::portal_command(
            home,
            ignore_user_config,
            super::extras::PortalArgs {
                command: Some(super::extras::PortalCommand::Login),
            },
        );
    }
    let section = setup_section_name(args.section);
    let mutating_flags = args.reset || args.reconfigure || args.quick || section.is_some();
    if !args.non_interactive && !std::io::stdin().is_terminal() && !mutating_flags {
        return Err(operations::unsupported_effect("interactive setup"));
    }
    if args.reset {
        let mut defaults = config::default_config();
        ensure_mapping(&mut defaults)?;
        config::atomic_write(&home.config_path(), &defaults)?;
        return Ok(format!(
            "Setup reset: wrote default configuration to {}\n",
            home.config_path().display()
        ));
    }
    if args.quick {
        let merged = reconfigured_config(home)?;
        config::atomic_write(&home.config_path(), &merged)?;
        return Ok(format!(
            "Quick setup complete: wrote defaults to {}\n",
            home.config_path().display()
        ));
    }
    if args.reconfigure {
        let merged = reconfigured_config(home)?;
        config::atomic_write(&home.config_path(), &merged)?;
        return Ok(format!(
            "Setup reconfigured: preserved existing values in {}\n",
            home.config_path().display()
        ));
    }
    if let Some(section_name) = section {
        if args.non_interactive || !std::io::stdin().is_terminal() {
            if !args.non_interactive {
                return Err(operations::unsupported_effect("interactive setup"));
            }
            return apply_section(home, section_name, true);
        }
        return interactive_wizard(home, Some(section_name));
    }
    if args.non_interactive {
        return operations::setup_preflight(home, None, ignore_user_config);
    }
    interactive_wizard(home, None)
}

fn reconfigured_config(home: &ProfileHome) -> Result<Value, AppError> {
    let mut merged = config::load_explicit(home, false)?;
    ensure_mapping(&mut merged)?;
    let defaults = config::default_config();
    let defaults_map = defaults
        .as_mapping()
        .ok_or_else(|| AppError::Config("default configuration is not a mapping".to_owned()))?;
    let map = merged
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("configuration root is not a mapping".to_owned()))?;
    for (key, value) in defaults_map {
        if !map.contains_key(key) {
            map.insert(key.clone(), value.clone());
        }
    }
    Ok(merged)
}

fn ensure_mapping(value: &mut Value) -> Result<(), AppError> {
    if value.is_mapping() {
        Ok(())
    } else {
        Err(AppError::Config(
            "configuration root must be a mapping".to_owned(),
        ))
    }
}

fn apply_section(
    home: &ProfileHome,
    section_name: &str,
    non_interactive: bool,
) -> Result<String, AppError> {
    let mut existing = config::load_explicit(home, false)?;
    ensure_mapping(&mut existing)?;
    let defaults = config::default_config();
    let default_section = config::get(&defaults, section_name)
        .cloned()
        .ok_or_else(|| AppError::InvalidInput(format!("unknown setup section: {section_name}")))?;
    let map = existing
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("configuration root is not a mapping".to_owned()))?;
    let placeholder = default_section
        .as_str()
        .is_some_and(|value| value.trim().is_empty());
    let key = Value::String(section_name.to_owned());
    if !(placeholder && map.contains_key(&key)) {
        map.insert(key, default_section);
    }
    config::atomic_write(&home.config_path(), &existing)?;
    Ok(format!(
        "Setup section {section_name}: configured ({})\nConfig: {}\n",
        if non_interactive {
            "non-interactive defaults"
        } else {
            "interactive"
        },
        home.config_path().display()
    ))
}

fn interactive_wizard(
    home: &ProfileHome,
    only_section: Option<&'static str>,
) -> Result<String, AppError> {
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let mut output = String::new();
    output.push_str("Hermes setup wizard\n");
    let mut configured = Vec::new();
    let candidates: Vec<&'static str> = match only_section {
        Some(section) => vec![section],
        None => SECTIONS
            .iter()
            .filter_map(|section| setup_section_name(Some(*section)))
            .collect(),
    };
    for section in candidates {
        if only_section.is_none() && section == "model" {
            write!(
                std::io::stdout(),
                "Choose an inference provider now (leave blank to skip):\n"
            )?;
            let entries = crate::provider::catalog::entries();
            for (index, entry) in entries.iter().enumerate() {
                std::io::stdout().write_all(
                    format!(
                        "  {}. {} - {} ({})\n",
                        index + 1,
                        entry.slug,
                        entry.label,
                        entry.default_model.as_deref().unwrap_or("no default")
                    )
                    .as_bytes(),
                )?;
            }
            write!(std::io::stdout(), "Provider [name or number]: ")?;
            std::io::stdout().flush()?;
            let selection = lines
                .next()
                .transpose()?
                .map(|line| line.trim().to_owned())
                .unwrap_or_default();
            if !selection.is_empty() {
                let provider_slug = if let Ok(index) = selection.parse::<usize>() {
                    entries
                        .get(index.saturating_sub(1))
                        .map(|entry| entry.slug.clone())
                } else {
                    crate::provider::catalog::find(&selection)
                        .map(|entry| entry.slug.clone())
                        .or(Some(selection.clone()))
                };
                if let Some(slug) = provider_slug {
                    let default_model = crate::provider::catalog::default_model(&slug)
                        .unwrap_or("")
                        .to_owned();
                    write!(std::io::stdout(), "Model [{default_model}]: ")?;
                    std::io::stdout().flush()?;
                    let model = lines
                        .next()
                        .transpose()?
                        .map(|line| line.trim().to_owned())
                        .filter(|line| !line.is_empty())
                        .unwrap_or(default_model);
                    if !model.is_empty() {
                        super::models::set_route(home, false, &format!("{slug}/{model}"))?;
                        configured.push("model");
                    }
                }
            }
            continue;
        }
        write!(std::io::stdout(), "Configure {section}? [Y/n] ")?;
        std::io::stdout().flush()?;
        let answer = lines
            .next()
            .transpose()?
            .map(|line| line.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(answer.as_str(), "n" | "no") {
            continue;
        }
        apply_section(home, section, false)?;
        configured.push(section);
    }
    output.push_str(&format!(
        "Setup complete: configured {}\nConfig: {}\n",
        if configured.is_empty() {
            "(no sections changed)".to_owned()
        } else {
            configured.join(", ")
        },
        home.config_path().display()
    ));
    Ok(output)
}
