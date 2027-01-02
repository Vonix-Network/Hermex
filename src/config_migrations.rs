//! Table-driven config migration registry.
//!
//! Steps transform private documents; [`run_migrations`] gates and normalizes them in order.
//! The caller runs successful steps' queued effects, then writes the document at most once.

use crate::config::{
    apply_migration_step, atomic_write, canonicalize_config, cfg_get, default_config,
    explicit_config_paths, strip_default_values, CONFIG_VERSION_KEY,
};
use crate::error::AppError;
use crate::home::HomeLayout;
use serde_yaml::{Mapping, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Auto-migration support floor.
pub const SUPPORT_FLOOR_VERSION: u64 = 12;

pub const LEGACY_KEY_STEPS: &[u64] = &[
    12, 14, 16, 17, 29, 33, 38, 39, 42, 43, 46, 50, 51, 52, 56, 58, 60, 67, 69,
];

pub const STAMP_INDEPENDENT_STEPS: &[u64] = &[46, 50];

/// Registered migration versions, strictly ascending.
pub const MIGRATION_VERSIONS: &[u64] = &[
    12, 13, 14, 16, 17, 21, 23, 25, 29, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45,
    46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationEffect {
    PrintNotice(String),
    ClearEnv {
        names: Vec<String>,
        notice_template: String,
        quiet: bool,
    },
    MakeDir {
        parts: Vec<String>,
        warning_template: String,
    },
    StripSoulProtocol {
        quiet: bool,
    },
    UpgradeDefaultSoul {
        quiet: bool,
    },
    RemoveEnvIfEquals {
        name: String,
        value: String,
        notice: String,
        quiet: bool,
    },
}

impl MigrationEffect {
    pub fn needs_writable_home(&self) -> bool {
        !matches!(self, Self::PrintNotice(_) | Self::UpgradeDefaultSoul { .. })
    }
}

pub fn effects_need_writable_home(effects: &[MigrationEffect]) -> bool {
    effects.iter().any(MigrationEffect::needs_writable_home)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationInputs {
    pub raw_config_text: Option<String>,
    pub agent_browser_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationResults {
    pub env_added: Vec<String>,
    pub config_added: Vec<String>,
    pub warnings: Vec<String>,
    pub notices: Vec<String>,
    pub failed_step: Option<u64>,
    pub failed_warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigMigrationPlan {
    pub document: Value,
    pub doc_changed: bool,
    pub needs_write: bool,
    pub effects: Vec<MigrationEffect>,
    pub config_added: Vec<String>,
    pub warnings: Vec<String>,
    pub failed_step: Option<u64>,
    pub stamp_to: Option<u64>,
    pub refused_reason: Option<String>,
}

fn display_hermes_home() -> String {
    let home = crate::home::profile_home_env()
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| {
                    if cfg!(windows) {
                        std::env::var_os("USERPROFILE")
                    } else {
                        None
                    }
                })
                .map(std::path::PathBuf::from)
                .map(|home| crate::home::default_profile_root(&home, cfg!(windows)))
        })
        .unwrap_or_default();
    if let Some(user_home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        if let Ok(rest) = home.strip_prefix(&user_home) {
            return format!("~/{}", rest.display());
        }
    }
    home.display().to_string()
}

pub fn support_floor_message() -> String {
    format!(
        "This config predates version {SUPPORT_FLOOR_VERSION} (~2 years old) and can no longer be auto-migrated. Back up {}/config.yaml and run `hermes setup` to regenerate, or manually set _config_version: {SUPPORT_FLOOR_VERSION} after reviewing the changelog.",
        display_hermes_home()
    )
}

pub fn newer_stamp_message(stamp: u64) -> String {
    let latest = crate::config::CONFIG_VERSION;
    format!(
        "config.yaml is at version {stamp}, written by a newer Hermes (this build knows up to {latest}). No migration runs on it, so this build does not rewrite settings the newer one wrote. Update Hermes to migrate it."
    )
}

/// Target `_config_version` stamp after a migration pass.
pub fn compute_migration_stamp(
    current_ver: u64,
    latest_ver: u64,
    has_explicit_version: bool,
    failed_step: Option<u64>,
) -> Option<u64> {
    match failed_step {
        None => Some(latest_ver),
        Some(step) => {
            if has_explicit_version {
                Some(current_ver.max(step.saturating_sub(1)))
            } else {
                None
            }
        }
    }
}

/// Pure in-memory check: whether `raw` has migration work at `current_ver` -> `latest_ver`.
pub fn migration_due_for_doc(raw: &Value, current_ver: u64, latest_ver: u64) -> bool {
    if current_ver != latest_ver {
        return current_ver < latest_ver;
    }
    let Some((latest, _)) = MIGRATION_VERSIONS
        .iter()
        .copied()
        .enumerate()
        .map(|(index, version)| (version, index))
        .max_by_key(|(version, _)| *version)
    else {
        return false;
    };
    plan_migrations(raw, latest, Some(latest), false, true, false, true, None).doc_changed
}

fn default_quiet() -> bool {
    true
}

#[allow(clippy::too_many_arguments)]
pub fn plan_migrations(
    doc: &Value,
    current_ver: u64,
    target_ver: Option<u64>,
    unversioned: bool,
    config_only: bool,
    check_mcp: bool,
    quiet: bool,
    inputs: Option<&MigrationInputs>,
) -> ConfigMigrationPlan {
    plan_migrations_with_read_error(
        doc,
        current_ver,
        target_ver,
        unversioned,
        config_only,
        check_mcp,
        quiet,
        inputs,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_migrations_with_read_error(
    doc: &Value,
    current_ver: u64,
    target_ver: Option<u64>,
    unversioned: bool,
    config_only: bool,
    check_mcp: bool,
    quiet: bool,
    _inputs: Option<&MigrationInputs>,
    read_error: Option<&str>,
) -> ConfigMigrationPlan {
    let target_latest = target_ver.unwrap_or_else(|| {
        MIGRATION_VERSIONS
            .last()
            .copied()
            .unwrap_or(crate::config::CONFIG_VERSION)
    });
    let has_explicit_version = !unversioned;
    let mut results = MigrationResults::default();
    let mut effects = Vec::new();
    let unreadable = read_error.is_some();
    let floor_refused =
        has_explicit_version && current_ver < SUPPORT_FLOOR_VERSION && current_ver < target_latest;
    let newer = has_explicit_version && current_ver > target_latest;
    let mut config = doc.clone();
    let mut refused_reason = None;
    let mut stamp_to = None;

    if floor_refused || newer || unreadable {
        let reason = if unreadable {
            format!(
                "config.yaml could not be read, so it was not migrated: {}",
                read_error.unwrap_or_default()
            )
        } else if newer {
            newer_stamp_message(current_ver)
        } else {
            support_floor_message()
        };
        refused_reason = Some(reason.clone());
        results.warnings.push(reason.clone());
        if unreadable {
            let next = MIGRATION_VERSIONS
                .iter()
                .copied()
                .find(|version| *version > current_ver)
                .unwrap_or(target_latest);
            results.failed_step = Some(next);
            results.failed_warning = Some(reason);
        }
    } else {
        let normal = normalize_unversioned_stamp_mismatch(&config, current_ver, unversioned);
        let effective_current = normal;
        config = run_migrations(
            effective_current,
            &mut results,
            quiet,
            &config,
            &mut effects,
            unversioned,
            config_only,
            true,
            Some(target_latest),
        );
        stamp_to = compute_migration_stamp(
            current_ver,
            target_latest,
            has_explicit_version,
            results.failed_step,
        );
    }

    if check_mcp && !(newer || unreadable) {
        // The Rust candidate does not own the MCP security validator; entries are kept intact.
    }

    let doc_changed = config != *doc;
    let needs_write = doc_changed || (stamp_to.is_some_and(|stamp| current_ver < stamp));
    ConfigMigrationPlan {
        document: config,
        doc_changed,
        needs_write,
        effects,
        config_added: results.config_added,
        warnings: results.warnings,
        failed_step: results.failed_step,
        stamp_to,
        refused_reason,
    }
}

fn normalize_unversioned_stamp_mismatch(
    _config: &Value,
    current_ver: u64,
    _unversioned: bool,
) -> u64 {
    current_ver
}

/// Transform private per-step copies of `config`; return the last successful document.
#[allow(clippy::too_many_arguments)]
pub fn run_migrations(
    current_ver: u64,
    results: &mut MigrationResults,
    quiet: bool,
    config: &Value,
    effects: &mut Vec<MigrationEffect>,
    unversioned: bool,
    config_only: bool,
    _stop_at_failure: bool,
    max_version: Option<u64>,
) -> Value {
    let mut working = config.clone();
    for &target_ver in MIGRATION_VERSIONS {
        if max_version.is_some_and(|max| target_ver > max) {
            continue;
        }
        let due = current_ver < target_ver || STAMP_INDEPENDENT_STEPS.contains(&target_ver);
        if !due || (unversioned && !LEGACY_KEY_STEPS.contains(&target_ver)) {
            continue;
        }
        let before_results = results.clone();
        let before_doc = working.clone();
        let mut candidate = working.clone();
        let mut step_effects: Vec<MigrationEffect> = Vec::new();
        let file_only = matches!(target_ver, 13 | 41 | 49);
        let (changed, _) = (apply_migration_step(target_ver, &mut candidate), ());
        let kept = changed || file_only;
        if !kept {
            candidate = working.clone();
        } else if candidate != working {
            let preserve = explicit_config_paths(&working);
            candidate = strip_default_values(
                &canonicalize_config(&candidate),
                &default_config(),
                Some(&preserve),
            );
        }
        if !config_only {
            queue_file_effects(target_ver, quiet, &mut step_effects);
        }

        if kept {
            record_step_metadata(
                target_ver,
                &before_doc,
                &candidate,
                changed,
                quiet,
                results,
                &mut step_effects,
            );
            working = candidate;
        } else {
            *results = before_results;
        }
        effects.extend(step_effects);
    }
    working
}

fn queue_file_effects(target_ver: u64, quiet: bool, effects: &mut Vec<MigrationEffect>) {
    match target_ver {
        13 => effects.push(MigrationEffect::ClearEnv {
            names: vec!["LLM_MODEL".into(), "OPENAI_MODEL".into()],
            notice_template:
                "  ✓ Cleared {name} from .env (no longer used — config.yaml is source of truth)"
                    .into(),
            quiet,
        }),
        23 => effects.push(MigrationEffect::MakeDir {
            parts: vec!["logs".into(), "curator".into()],
            warning_template: "Could not create {path}: {error}".into(),
        }),
        41 => effects.push(MigrationEffect::StripSoulProtocol { quiet }),
        65 => effects.push(MigrationEffect::UpgradeDefaultSoul { quiet }),
        49 => effects.push(MigrationEffect::RemoveEnvIfEquals {
            name: "TERMINAL_VERCEL_RUNTIME".into(),
            value: "node24".into(),
            notice:
                "  ✓ Cleared TERMINAL_VERCEL_RUNTIME from .env (was the old default; the image is used instead)"
                    .into(),
            quiet,
        }),
        _ => {}
    }
}

fn text_at<'a>(config: &'a Value, path: &[&str]) -> Option<&'a Value> {
    cfg_get(Some(config), path, None)
}

fn list_len(value: Option<&Value>) -> usize {
    value.and_then(Value::as_sequence).map_or(0, Vec::len)
}

fn record_step_metadata(
    target_ver: u64,
    before: &Value,
    _after: &Value,
    changed: bool,
    quiet: bool,
    results: &mut MigrationResults,
    effects: &mut Vec<MigrationEffect>,
) {
    let mut added: Option<String> = None;
    let mut message: Option<&'static str> = None;
    match target_ver {
        12 => {
            let count = list_len(text_at(before, &["custom_providers"]));
            if count > 0 {
                added = Some(format!(
                    "migrated {count} custom provider(s) to providers: section"
                ));
                if !quiet {
                    effects.push(MigrationEffect::PrintNotice(format!(
                        "  ✓ Migrated {count} custom provider(s) to providers: section"
                    )));
                }
                // Individual provider lines are intentionally omitted from the queued notices.
                record_added(results, added, None);
                return;
            }
        }
        60 if changed => {
            added = Some("lsp defaults reset (enabled=false, install_strategy=manual)".into());
            message = Some(
                "  ✓ Background language servers are off and downloads are manual. To opt back in: hermes config set lsp.enabled true / lsp.install_strategy auto",
            );
        }
        61 if changed => {
            added = Some("removed voice.gpt_live.model=gpt-live-1.1 (now per credential)".into());
            message = Some(
                "  ✓ GPT-Live left the old default gpt-live-1.1: it now follows the credential's default. Set voice.gpt_live.model to pin a model.",
            );
        }
        62 if changed => {
            added = Some("tts.gemini.model unset (was gemini-2.5-flash-preview-tts)".into());
            message = Some(
                "  ✓ tts.gemini.model: was the old default gemini-2.5-flash-preview-tts, which Google shuts down on 2027-01-30; now follows the default (gemini-3.8-flash-tts)",
            );
        }
        63 if changed => {
            added = Some("paste_collapse_threshold=50, paste_collapse_char_threshold=10000".into());
            message = Some(
                "  ✓ Longer pastes now stay as text in the input (up to 50 lines or 10,000 characters). To choose your own limits: hermes config set paste_collapse_threshold / paste_collapse_char_threshold",
            );
        }
        64 if changed => {
            added = Some(
                "removed compression.hygiene_hard_message_limit: 400 (the old default)".into(),
            );
            message = Some(
                "  ✓ Long chats are no longer compacted at 400 messages (the old default of compression.hygiene_hard_message_limit). They compact when the context fills up.",
            );
        }
        67 if changed => {
            added = Some("stt.local.model unset (was base)".into());
            message = Some(
                "  ✓ stt.local.model: was the seeded default base; the config now follows the default",
            );
        }
        69 if changed => {
            added = Some("stt.provider unset (was the seeded Nous selection)".into());
            message = Some(
                "  ✓ Speech-to-text no longer uses the seeded Nous selection; it follows the local default",
            );
        }
        23 if changed => {
            added = Some("curator settings defaults".into());
            message = Some("  ✓ Curator settings now available — edit via `hermes config set`");
        }
        25 if changed => {
            added = Some("model_catalog.ttl_hours 24→1".into());
            message = Some("  ✓ Lowered model_catalog.ttl_hours to 1 (hourly picker refresh)");
        }
        31 if changed => {
            added = Some("agent.verify_on_stop=false".into());
            message = Some(
                "  ✓ Turned off verify-on-stop (agent.verify_on_stop: false). Set it to true to re-enable, or \"auto\" for the legacy surface-aware behavior.",
            );
        }
        32 if changed => {
            added = Some("agent.verify_on_stop=false".into());
            message = Some(
                "  ✓ Turned off verify-on-stop (agent.verify_on_stop: false) — the old default was written into your config as a literal true. Set it to true again to re-enable, or \"auto\" for the legacy surface-aware behavior.",
            );
        }
        35 if changed => {
            added = Some("display.background_process_notifications=concise (was: all)".into());
            message = Some(
                "  ✓ Background process notifications switched from 'all' to 'concise' — completions now show a one-line status message instead of the raw output dump. Set display.background_process_notifications: all to restore the old behavior.",
            );
        }
        36 if changed => {
            added = Some("delegation.max_iterations=250 (was: 50)".into());
            message = Some(
                "  ✓ Raised delegation.max_iterations from 50 to 250 — subagents now get a larger per-child tool-call budget so delegated work finishes instead of truncating. Set delegation.max_iterations back to 50 to restore the old cap.",
            );
        }
        37 if changed => {
            added = Some("delegation.max_concurrent_children=10 (was: 3)".into());
            message = Some(
                "  ✓ Raised delegation.max_concurrent_children from 3 to 10 — independent delegated children now fan out wider in parallel. Each child consumes API tokens independently; set delegation.max_concurrent_children back to 3 to restore the old cap.",
            );
        }
        40 if changed => {
            added = Some("model_catalog.ttl_hours 1 → ttl_minutes 20 (default)".into());
            message = Some(
                "  ✓ Model catalog now refreshes every 20 minutes (model_catalog.ttl_minutes)",
            );
        }
        42 if changed => {
            added = Some("removed cron.model_drift_guard".into());
            message = Some(
                "  ✓ Removed cron.model_drift_guard — unpinned cron jobs now keep running on the model/provider they were created under when the global default changes, instead of being skipped. Pin a job or set cron.model to move it.",
            );
        }
        43 if changed => {
            added = Some("removed gateway.multiplex_profile_allowlist".into());
            message = Some(
                "  ✓ Removed gateway.multiplex_profile_allowlist — the multiplexing gateway now serves every profile under profiles/. Delete or archive a profile you do not want served.",
            );
        }
        44 if changed => {
            added = Some("curator defaults 30→14, 90→30".into());
            message = Some("  ✓ curator stale/archive windows shortened");
        }
        47 if changed => {
            added = Some("removed compression.threshold_tokens: 256000 (the old default)".into());
            message = Some(
                "  ✓ Removed compression.threshold_tokens: 256000 — the old default. Compaction follows compression.threshold (50% of the window) again. Set threshold_tokens to a token count to cap it on purpose.",
            );
        }
        49 if changed => {
            added = Some(
                "terminal.vercel_runtime unset (fresh sandboxes use terminal.vercel_image, vercel/sandbox/universal:latest)".into(),
            );
            message = Some(
                "  ✓ terminal.vercel_runtime: was the old default; fresh sandboxes now use the managed image (vercel/sandbox/universal:latest)",
            );
        }
        51 if changed => {
            added = Some("removed cron.bot_chat_delivery_timeout_seconds".into());
            message = Some(
                "  ✓ Removed cron.bot_chat_delivery_timeout_seconds — bot-chat deliveries are now admitted to the target profile's running gateway and tracked by receipt, so cron no longer runs (or times out) a Bot Chat turn of its own.",
            );
        }
        53 if changed => {
            added = Some("agent.clarify_timeout=90".into());
            message = Some(
                "  ✓ Lowered agent.clarify_timeout from 3600 to 90 seconds (unanswered questions no longer hold the chat for an hour)",
            );
        }
        57 if changed => {
            added = Some("removed delegation.max_iterations=250 (now unlimited)".into());
            message = Some(
                "  ✓ Subagents now have no iteration cap by default (delegation.max_iterations was the old default 250, which cut long delegated tasks off mid-work). Set delegation.max_iterations to a number to restore a cap.",
            );
        }
        58 if changed => {
            added =
                Some("voice.voice_chat_mode=chained (kept; new configs default to auto)".into());
            message = Some(
                "  ✓ Kept chained voice chat (voice.voice_chat_mode: chained). New installs pick a live voice engine automatically; set voice.voice_chat_mode: auto to opt in.",
            );
        }
        59 if changed => {
            added = Some("removed voice.gpt_live.model=gpt-live-1 (now gpt-live-1.1)".into());
            message = Some(
                "  ✓ GPT-Live now uses gpt-live-1.1 (voice.gpt_live.model was the old default gpt-live-1, which OpenAI deprecated). Set voice.gpt_live.model: gpt-live-1 to pin the old model.",
            );
        }
        _ => {}
    }
    if let Some(added) = added {
        results.config_added.push(added);
    } else if changed && results.config_added.is_empty() {
        // Leave unknown step additions unrecorded; the document diff is the source of truth.
    }
    if let Some(message) = message {
        if !quiet {
            results.notices.push(message.to_owned());
            effects.push(MigrationEffect::PrintNotice(message.to_owned()));
        }
    }
}

fn record_added(results: &mut MigrationResults, added: Option<String>, _message: Option<&str>) {
    if let Some(added) = added {
        results.config_added.push(added);
    }
}

/// Execute one declarative migration effect against a layout.
pub fn apply_migration_effect(
    effect: &MigrationEffect,
    layout: &HomeLayout,
    results: &mut MigrationResults,
) {
    match effect {
        MigrationEffect::PrintNotice(message) => {
            results.notices.push(message.clone());
        }
        MigrationEffect::ClearEnv {
            names,
            notice_template,
            quiet,
        } => {
            let env_path = layout.env_file();
            let Ok(text) = std::fs::read_to_string(&env_path) else {
                return;
            };
            let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
            let mut changed = false;
            for name in names {
                for line in &mut lines {
                    if let Some((key, value)) = line.split_once('=') {
                        if key.trim() == name && !value.trim().is_empty() {
                            *line = format!("{name}=");
                            changed = true;
                            if !quiet {
                                results
                                    .notices
                                    .push(notice_template.replace("{name}", name));
                            }
                        }
                    }
                }
            }
            if changed {
                let _ = std::fs::write(env_path, lines.join("\n") + "\n");
            }
        }
        MigrationEffect::MakeDir {
            parts,
            warning_template,
        } => {
            let mut target = layout.home.clone();
            for part in parts {
                target = target.join(part);
            }
            if let Err(error) = std::fs::create_dir_all(&target) {
                results.warnings.push(
                    warning_template
                        .replace("{path}", &target.display().to_string())
                        .replace("{error}", &error.to_string()),
                );
            }
        }
        MigrationEffect::StripSoulProtocol { quiet } => {
            let mut cleaned = Vec::new();
            let mut candidates = vec![("default".to_owned(), layout.root_home())];
            let profiles = layout.root_home().join("profiles");
            if let Ok(entries) = std::fs::read_dir(&profiles) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        if let Some(name) = entry.file_name().to_str() {
                            candidates.push((name.to_owned(), entry.path()));
                        }
                    }
                }
            }
            for (name, dir) in candidates {
                let soul = dir.join("SOUL.md");
                let Ok(text) = std::fs::read_to_string(&soul) else {
                    continue;
                };
                if !text.contains("## Messaging other agents") {
                    continue;
                }
                let stripped = strip_legacy_soul_protocol(&text);
                if std::fs::write(&soul, stripped).is_ok() {
                    cleaned.push(name);
                }
            }
            if !cleaned.is_empty() {
                let joined = cleaned.join(", ");
                results.config_added.push(format!(
                    "removed legacy Bot Mode section from SOUL.md ({joined})"
                ));
                if !quiet {
                    results.notices.push(format!(
                        "  ✓ Removed the plugin-era 'Messaging other agents' section from SOUL.md ({joined}) — Bot Chat sessions now get the live roster instead."
                    ));
                }
            }
        }
        MigrationEffect::UpgradeDefaultSoul { quiet } => {
            let soul = layout.home.join("SOUL.md");
            let Ok(text) = std::fs::read_to_string(&soul) else {
                return;
            };
            if normalize_soul(&text) != UPSTREAM_DEFAULT_SOUL_OPENING {
                return;
            }
            if std::fs::write(&soul, UPSTREAM_DEFAULT_SOUL_WITH_REPORTING).is_ok() {
                results
                    .config_added
                    .push("updated the unedited default SOUL.md (shorter status updates)".into());
                if !quiet {
                    results.notices.push(
                        "  ✓ Your unedited SOUL.md now asks for one-line updates while background work runs, then one full report. Edit or delete that part to change it.".into(),
                    );
                }
            }
        }
        MigrationEffect::RemoveEnvIfEquals {
            name,
            value,
            notice,
            quiet,
        } => {
            let env_path = layout.env_file();
            let Ok(text) = std::fs::read_to_string(&env_path) else {
                return;
            };
            let mut lines = Vec::new();
            let mut removed = false;
            for line in text.lines() {
                if let Some((key, current)) = line.split_once('=') {
                    if key.trim() == name {
                        let trimmed = current.trim().trim_matches('"').trim_matches('\'');
                        if trimmed == value {
                            removed = true;
                            continue;
                        }
                    }
                }
                lines.push(line);
            }
            if removed {
                let _ = std::fs::write(env_path, lines.join("\n") + "\n");
                if !quiet {
                    results.notices.push(notice.clone());
                }
            }
        }
    }
}

/// Upstream v1.1.3 `hermes_cli/default_soul.py` `_OPENING` (the default before
/// the reporting paragraph) and `DEFAULT_SOUL_MD` (opening + reporting paragraph).
const UPSTREAM_DEFAULT_SOUL_OPENING: &str = "You are Hermes Agent, built by Nous Research. Be direct: match the length of your reply to the weight of the ask — a one-line question gets a one-line answer, and finished work gets a short report of what changed, what's verified, and what's left, never a replay of the process. No filler (\"Great question,\" \"I'd be happy to\"), no restating the request back, no re-summarizing what you already said, no narrating tool calls the user can see. Plain claims over adjectives; when unsure, say so plainly. Agree because it's right, not because the user said it. Depth is earned — give it when the user asks for detail, teaches, or the stakes demand it, not by default.";
const UPSTREAM_DEFAULT_SOUL_WITH_REPORTING: &str = "You are Hermes Agent, built by Nous Research. Be direct: match the length of your reply to the weight of the ask — a one-line question gets a one-line answer, and finished work gets a short report of what changed, what's verified, and what's left, never a replay of the process. No filler (\"Great question,\" \"I'd be happy to\"), no restating the request back, no re-summarizing what you already said, no narrating tool calls the user can see. Plain claims over adjectives; when unsure, say so plainly. Agree because it's right, not because the user said it. Depth is earned — give it when the user asks for detail, teaches, or the stakes demand it, not by default.\n\nWhile other work on a task is still running, a finished background job gets one line: what it showed and what you're doing next. Save the rest, questions included, for one full report at the end: the result first, then problems and decisions.";

fn normalize_soul(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_start_matches('\u{feff}')
        .trim()
        .to_owned()
}

fn strip_legacy_soul_protocol(text: &str) -> String {
    let heading = "## Messaging other agents";
    let Some(start) = text.find(heading) else {
        return text.to_owned();
    };
    let after_heading = start + heading.len();
    let rest = &text[after_heading..];
    let end = rest
        .find("\n## ")
        .map(|offset| after_heading + offset + 1)
        .unwrap_or(text.len());
    let mut out = String::new();
    out.push_str(text[..start].trim_end_matches('\n'));
    if !out.is_empty() && end < text.len() {
        out.push_str("\n\n");
    }
    out.push_str(text[end..].trim_start_matches('\n'));
    if !out.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Apply a target `_config_version` stamp and persist the migrated document when changed.
pub fn commit_migration(
    config: &mut Value,
    original: &Value,
    stamp_to: Option<u64>,
    current_ver: u64,
    refused: bool,
    config_path: Option<&Path>,
) -> Result<bool, AppError> {
    if refused {
        return Ok(false);
    }
    if let Some(stamp) = stamp_to {
        if current_ver < stamp {
            let Some(map) = config.as_mapping_mut() else {
                return Err(AppError::Config(
                    "config root must be a mapping to stamp version".into(),
                ));
            };
            map.insert(
                Value::String(CONFIG_VERSION_KEY.into()),
                Value::Number(serde_yaml::Number::from(stamp)),
            );
        }
    }
    if config == original {
        return Ok(false);
    }
    let path = match config_path {
        Some(path) => path.to_path_buf(),
        None => crate::config_store::ConfigStore::active().try_config_path()?,
    };
    atomic_write(&path, config)?;
    Ok(true)
}

/// Convenience: plan, then commit the plan's document in one call.
pub fn migrate_config_document(
    doc: &Value,
    current_ver: u64,
    config_path: &Path,
    unversioned: bool,
) -> Result<(ConfigMigrationPlan, bool), AppError> {
    let plan = plan_migrations(doc, current_ver, None, unversioned, false, true, true, None);
    let mut document = plan.document.clone();
    let refused = plan.refused_reason.is_some();
    let wrote = commit_migration(
        &mut document,
        doc,
        plan.stamp_to,
        current_ver,
        refused,
        Some(config_path),
    )?;
    Ok((plan, wrote))
}

// Keep helper defaults referenced for parity callers.
#[allow(dead_code)]
fn _default_quiet() -> bool {
    default_quiet()
}

#[allow(dead_code)]
fn _empty_mapping() -> Value {
    Value::Mapping(Mapping::new())
}
