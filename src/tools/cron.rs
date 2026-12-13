//! `cronjob_manage`: bounded, profile-local cron job persistence.
//!
//! Ported from the pinned oracle's `tools/cronjob_tools.py` action contract and
//! `cron/jobs.py` store semantics for the safe offline actions only:
//! `create`, `list`, `update`, `pause`, `resume`, and `remove`.
//!
//! Every record lives in `<profile HERMES_HOME>/cron/jobs.json`; the profile
//! root and cron directory are checked private (`0700`, owned), the store file
//! is checked private and symlink-free, and writes are staged in the same
//! directory, fsynced, parsed back, and atomically renamed.
//!
//! Schedules are limited to the forms this candidate can validate without a
//! running scheduler: recurring intervals (`30m`, `2h`, `every hour`),
//! one-shot durations (`in 30m`, `in 2h`), and ISO-8601 timestamps. Cron
//! expressions and natural day/time phrases fail closed. `run`, `run_now`,
//! `run`, `run_now`, and `trigger` return `not_implemented` and never mutate the store;
//! `cancel` implements the oracle's no-live-run no-op result because this lane
//! has no scheduler or in-flight execution registry. No agent, provider,
//! network, process, or messaging path exists in this lane.

use super::profile::{bound_home, read_bounded_text};
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use crate::home::ProfileHome;
use chrono::{
    DateTime, Duration as ChronoDuration, Local, LocalResult, NaiveDate, NaiveDateTime,
    SecondsFormat, TimeZone, Utc,
};
use chrono_tz::Tz;
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

const MAX_STORE_BYTES: usize = 4 * 1024 * 1024;
const MAX_JOB_NAME_CHARS: usize = 50;
const MAX_PROMPT_PREVIEW_CHARS: usize = 100;
const ONESHOT_GRACE_SECONDS: i64 = 120;
const STORED_ONLY_WARNING: &str =
    "This candidate stores cron jobs but has no scheduler, so the job will not fire.";
const STORED_ONLY_WARNING_PLURAL: &str =
    "This candidate stores cron jobs but has no scheduler, so these jobs will not fire.";
const EMPTY_PAYLOAD_ERROR: &str =
    "Cron job has nothing to run: the prompt is blank and no script or \
skill(s) are set. Provide a prompt, a script, or at least one skill.";
const NO_AGENT_WITHOUT_SCRIPT_ERROR: &str =
    "no_agent=True requires a script — with no agent and no \
script there is nothing for the job to run.";
const INVALID_SCHEDULE_MESSAGE: &str = "Use:\n  - Interval: '30m', 'every 30m', 'every 2h' (recurring)\n  \
- One-shot delay: 'in 30m', 'in 2h' (fires once)\n  - Weekly/daily: 'every monday 9am', 'weekdays at 9am' \
(recurring)\n  - Cron: '0 9 * * *' (cron expression)\n  - Timestamp: '2026-02-03T14:00:00' (one-shot at time)";
const UNSUPPORTED_SCHEDULE_PREFIX: &str =
    "This bounded local cronjob candidate supports intervals ('30m', 'every 2h', 'every hour'), \
one-shot delays ('in 30m', 'in 2h'), and ISO timestamps ('2026-06-01T09:00:00'); \
cron expressions and natural day/time phrases are not implemented. No job was stored.";

/// Per-home store locks: unrelated profile homes never serialize behind one
/// other, while every mutation of one store stays single-writer in-process.
/// One mutex is leaked per distinct home path; a process serves a bounded set
/// of profiles, so this is a small fixed cost, not a per-call allocation.
static STORE_LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, &'static Mutex<()>>>> = OnceLock::new();
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const CRONJOB_DESCRIPTION: &str = "Schedule recurring or one-off agent tasks (cron jobs): create, list, edit, run. action='create' schedules a job from a prompt and/or skills; 'list' inspects jobs; 'update'/'pause'/'resume'/'remove' manage one by job_id (always list first — never guess job IDs); 'run' fires a job immediately in the BACKGROUND (returns a handle at once, outcome re-enters the conversation when done — do not wait or poll; optional 'prompt' adds transient context for that fire only); 'cancel' stops a job's LIVE run without touching its schedule (a no-op when nothing is in flight).\n\nJobs run in a fresh session with no current-chat context, so prompts must be self-contained, and the agent's FINAL RESPONSE is what gets delivered — cron runs are autonomous and cannot ask questions. Jobs run on the main agent model (whatever `hermes model` is set to when they fire) unless the user pins one. Prefer updating an existing job over creating near-duplicates.";
const DESC_ACTION: &str = "One of: create, list, update, pause, resume, remove, run, cancel. When action=create, the 'schedule' and 'prompt' fields are REQUIRED.";
const DESC_JOB_ID: &str = "Required for update/pause/resume/remove/run/cancel.";
const DESC_PROMPT: &str = "For create/update: the full self-contained prompt (when it runs goes in 'schedule'; data windows like 'since yesterday' stay here; paired with any skills as the task instruction). For run: optional transient context for that single fire (never persisted).";
const DESC_SCHEDULE: &str = "REQUIRED for create. Schedule forms: (1) recurring interval — '30m', 'every 2h', 'every hour' (EVERY 30 minutes / 2 hours / hour, forever by default); (2) explicit one-shot by duration — 'in 30m', 'in 2h' (fires ONCE that far from now; use this for 'remind me in N minutes' — do NOT hand-compute an absolute timestamp); (3) natural day/time — 'every monday 9am', 'weekdays at 9am', 'every day at 9am' (recurring weekly/daily); (4) cron syntax — '0 9 * * *' (daily 9am); (5) absolute one-shot — ISO timestamp '2026-06-01T09:00:00'.";
const DESC_NAME: &str = "Optional human-friendly name";
const DESC_REPEAT: &str =
    "Optional repeat count. Omit for defaults (once for one-shot, forever for recurring).";
const DESC_DELIVER: &str = "Where the job's output is POSTED as a one-way message (the job itself always runs in a fresh session with no chat context). Omit to address the chat/topic this job was created from. Otherwise: 'local' (save only, no delivery), 'all' (every connected home channel, resolved at fire time), 'bot-chat' or 'bot-chat:<profile>' (inject into a Bot Chat as a real message), 'room:<room_id>' (post into a Bot Mode Group Chat; it starts a round only for members the output @mentions), 'inbox' (file the run into the Desktop/Web Inbox, where the user can reply to it), or platform:chat_id:thread_id (e.g. 'telegram:-1001234567890:17585'). Comma-combine like 'origin,all'. From a CLI or TUI chat the default writes the result into that chat's history as a note, seen when the chat is reopened and by its next turn, not as a live message; from a Desktop/Web chat (not Bot Chat) the default is 'inbox'.";
const DESC_FAILURE_DELIVER: &str = "Optional override target for FAILURE notices only (same grammar as deliver). When set, engine failure/interruption notices go here instead of the deliver target; 'local' suppresses them entirely (state still recorded in cron list/run history). Use for jobs delivering into shared channels where failure noise is unwanted. Omit = failures follow deliver (default). On update, '' clears.";
const DESC_SKILLS: &str =
    "Optional ordered skill names loaded before the cron prompt. On update, [] clears.";
const DESC_CATCH_UP: &str = "Runs missed while the machine was off: true = run once on return, false = skip. Omit for the default (recurring run once, one-shots skip).";
const DESC_WRAP_RESPONSE: &str = "Per-job override for the 'Cronjob Response: <name>' header and 'To stop or manage this job...' footer around delivered output. 'on' wraps; 'off' delivers the raw output verbatim (useful for briefings meant to read clean); 'inherit' removes an override so the job follows the global cron.wrap_response again. Omit to leave it unchanged (a new job inherits).";
const DESC_SCRIPT: &str = "Optional script run each tick; stdout is injected into the agent's prompt as context (with no_agent=True the script IS the job). Relative paths resolve under the profile HERMES_HOME/scripts/; .sh/.bash via bash, else Python. On update, '' clears.";
const DESC_MONITOR: &str = "Optional change-detector that gates the agent: an http(s) URL (fetched each tick) or a script path (same rules as `script`, run each tick) — cheap, no LLM. Output identical to the previous tick skips the agent run entirely; changed output wakes the agent with a diff injected into the prompt. First tick always runs (baseline). Output must be deterministic (no timestamps) or every tick looks changed. Incompatible with no_agent. On update, '' clears.";
const DESC_NO_AGENT: &str = "True = no LLM: the scheduler runs `script` (required) on schedule and delivers its stdout verbatim; empty stdout sends nothing (watchdog pattern). Use for script-only pings with fixed output; keep False for anything needing reasoning.";
const DESC_CONTEXT_FROM: &str = "Optional job ID(s) whose most recent completed output is injected as context each run — chains jobs (A collects, B processes). For a job's OWN previous output prefer `continuity`. On update, [] clears.";
const DESC_CONTINUITY: &str = "True = each run sees the job's own previous output, so it can dedupe and continue where it left off (scouts, monitors, incremental digests). Default false. On update, false turns it off.";
const DESC_ENABLED_TOOLSETS: &str = "Optional toolset names to restrict the job's agent to (e.g. [\"web\", \"terminal\"]) — cuts token overhead. Infer from the prompt. Omit for all default tools. [] = an explicit zero-tool allowlist (the job's agent gets no toolsets, MCP servers included unless named); it is preserved as [], never widened back to the default.";
const DESC_WORKDIR: &str = "Optional absolute existing path to run the job from: injects that directory's AGENTS.md/context files and anchors terminal/file tools there. On update, '' clears.";
const DESC_TIMEZONE: &str = "Optional IANA zone (e.g. 'America/New_York') the cron expression is read in, instead of the profile's. On update, '' clears.";
const DESC_ATTACH_TO_SESSION: &str = "True = the job's delivery is CONTINUABLE — the user can reply and the agent has the brief in context (threads on thread-capable platforms, mirrored into the DM elsewhere). Use for conversational recurring jobs (briefings); leave unset for fire-and-forget alerts. Scope: the job's own conversation only — the origin chat, the home-channel fallback when deliver='origin' captured no origin (script-created jobs), a user-written bare platform target (deliver='slack' — that platform's home channel), or the job's single explicit platform:chat target (this flag is the only way to attach an explicit target). Broadcast targets are never attached; no effect when deliver='local'.";
const DESC_PAUSED: &str = "Create only: persist disabled atomically. Resume to schedule; explicit run remains available. Default false.";
const DESC_PAUSED_REASON: &str = "Create only: auditable reason; requires paused=true.";
const DESC_PINNED: &str = "For create/update. ONLY set when the user explicitly asks to pin (or unpin) a job's model. pinned=true locks the CURRENT main agent model (and its provider) onto the job so later `hermes model` / `/model` changes never touch it; pinned=false releases the lock so the job follows the main agent model again. Never set it on your own initiative: by default jobs follow the main model.";

pub(super) fn register_cronjob_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    // The store path performs staged fsync + read-back before install, so give
    // it the runtime's full per-call ceiling rather than the 2s default.
    registry.register_with_timeout(
        "cronjob_manage",
        CRONJOB_DESCRIPTION,
        cronjob_schema(),
        &[Scope::Local],
        cronjob_handler,
        Some(super::MAX_TOOL_TIMEOUT),
    )
}

fn cronjob_schema() -> ToolSchema {
    ToolSchema::new()
        .property_default(
            "paused",
            PropertySchema::boolean(),
            DESC_PAUSED,
            json!(false),
        )
        .property_documented(
            "paused_reason",
            PropertySchema::plain_string(),
            DESC_PAUSED_REASON,
        )
        .property_documented("action", PropertySchema::plain_string(), DESC_ACTION)
        .property_documented("job_id", PropertySchema::plain_string(), DESC_JOB_ID)
        .property_documented("pinned", PropertySchema::boolean(), DESC_PINNED)
        .property_documented("prompt", PropertySchema::plain_string(), DESC_PROMPT)
        .property_documented("schedule", PropertySchema::plain_string(), DESC_SCHEDULE)
        .property_documented("name", PropertySchema::plain_string(), DESC_NAME)
        .property_documented("repeat", PropertySchema::integer_unbounded(), DESC_REPEAT)
        .property_documented("deliver", PropertySchema::plain_string(), DESC_DELIVER)
        .property_documented(
            "failure_deliver",
            PropertySchema::plain_string(),
            DESC_FAILURE_DELIVER,
        )
        .property_documented("skills", PropertySchema::string_array(64, 256), DESC_SKILLS)
        .property_documented("catch_up", PropertySchema::boolean(), DESC_CATCH_UP)
        .property_documented(
            "wrap_response",
            PropertySchema::plain_string_enum(&["on", "off", "inherit"]),
            DESC_WRAP_RESPONSE,
        )
        .property_documented("script", PropertySchema::plain_string(), DESC_SCRIPT)
        .property_documented("monitor", PropertySchema::plain_string(), DESC_MONITOR)
        .property_default(
            "no_agent",
            PropertySchema::boolean(),
            DESC_NO_AGENT,
            json!(false),
        )
        .property_documented(
            "context_from",
            PropertySchema::string_array(64, 256),
            DESC_CONTEXT_FROM,
        )
        .property_documented("continuity", PropertySchema::boolean(), DESC_CONTINUITY)
        .property_documented(
            "enabled_toolsets",
            PropertySchema::string_array(64, 256),
            DESC_ENABLED_TOOLSETS,
        )
        .property_documented("workdir", PropertySchema::plain_string(), DESC_WORKDIR)
        .property_documented("timezone", PropertySchema::plain_string(), DESC_TIMEZONE)
        .property_documented(
            "attach_to_session",
            PropertySchema::boolean(),
            DESC_ATTACH_TO_SESSION,
        )
        .require("action")
}

fn cronjob_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    home.ensure().map_err(|error| {
        ToolError::handler(format!(
            "cron profile home is not private or usable: {error}"
        ))
    })?;

    let action_raw = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    let action = action_raw.trim().to_ascii_lowercase();
    match action.as_str() {
        "create" => return create_action(&home, arguments),
        "list" => return list_action(&home),
        _ => {}
    }

    let job_reference = arguments
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if job_reference.is_empty() {
        return Ok(cron_error(format!(
            "job_id is required for action '{action}'"
        )));
    }

    let _guard = store_guard(&home)?;
    let mut jobs = read_jobs(&home)?;
    let index = match resolve_index(&jobs, job_reference) {
        Ok(index) => index,
        Err(error) => return Ok(error),
    };

    match action.as_str() {
        "update" => update_action(&home, &mut jobs, index, arguments),
        "pause" => pause_action(&home, &mut jobs, index, arguments),
        "resume" => resume_action(&home, &mut jobs, index),
        "remove" => remove_action(&home, &mut jobs, index),
        "cancel" => Ok(json!({
            "success": true,
            "job": format_job(&jobs[index]),
            "cancelled": false,
            "execution_id": null,
            "detail": "No run of this job is in flight — nothing to cancel.",
        })),
        "run" | "run_now" | "trigger" => Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            format!(
                "cron action '{action}' is not implemented in this offline candidate; \
                 no job state was changed"
            ),
        )),
        _ => Ok(cron_error(format!("Unknown cron action '{action_raw}'"))),
    }
}

fn cron_error(message: impl Into<String>) -> Value {
    json!({"success": false, "error": message.into()})
}

fn store_guard(home: &ProfileHome) -> Result<MutexGuard<'static, ()>, ToolError> {
    let locks = STORE_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut map = locks
        .lock()
        .map_err(|_| ToolError::handler("cron store lock registry is poisoned"))?;
    let key = home.home.clone();
    let lock = match map.get(&key) {
        Some(lock) => *lock,
        None => {
            let lock: &'static Mutex<()> = Box::leak(Box::new(Mutex::new(())));
            map.insert(key, lock);
            lock
        }
    };
    drop(map);
    lock.lock()
        .map_err(|_| ToolError::handler("cron store lock is poisoned"))
}

// ── Actions ────────────────────────────────────────────────────────────────

fn create_action(home: &ProfileHome, arguments: &Value) -> Result<Value, ToolError> {
    let schedule_raw = arguments
        .get("schedule")
        .and_then(Value::as_str)
        .unwrap_or("");
    if schedule_raw.is_empty() {
        return Ok(cron_error("schedule is required for create"));
    }
    let prompt = arguments
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let skills = canonical_strings(arguments.get("skills"));
    let no_agent = arguments
        .get("no_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let script = optional_trimmed(arguments, "script");

    if no_agent {
        if script.is_none() {
            return Ok(cron_error(
                "create with no_agent=True requires a script — \
                 the script is the job. In no_agent mode the LLM is \
                 skipped entirely: prompt and skills are ignored, \
                 non-empty stdout is delivered verbatim, empty stdout \
                 sends nothing (watchdog pattern), and a non-zero exit or timeout sends an error alert.",
            ));
        }
    } else if prompt.is_empty() && skills.is_empty() {
        return Ok(cron_error(
            "create requires either prompt or at least one skill",
        ));
    }

    if let Some(path) = &script {
        if let Err(error) = validate_script_path(home, path)? {
            return Ok(cron_error(error));
        }
    }
    let monitor = optional_trimmed(arguments, "monitor");
    let (monitor_script, monitor_url) = split_monitor(monitor.as_deref());
    if let Some(path) = &monitor_script {
        if let Err(error) = validate_script_path(home, path)? {
            return Ok(cron_error(error));
        }
    }

    let deliver = normalize_deliver(arguments.get("deliver"));
    let failure_deliver = normalize_deliver(arguments.get("failure_deliver"));
    if let Some(error) =
        inbox_script_error(no_agent, deliver.as_deref(), failure_deliver.as_deref())
    {
        return Ok(cron_error(error));
    }

    // The oracle's action layer validates context_from refs before the
    // create_job pause/timezone/schedule phase. Load under the store lock so
    // the validated refs cannot go stale before this create saves.
    let mut context_from = canonical_strings(arguments.get("context_from"));
    let continuity = arguments.get("continuity").and_then(Value::as_bool);
    let _guard = store_guard(home)?;
    let mut jobs = read_jobs(home)?;
    if let Some(error) = validate_context_refs(&jobs, &context_from) {
        return Ok(cron_error(error));
    }
    context_from = apply_continuity(context_from, continuity);

    if arguments.get("pinned").and_then(Value::as_bool) == Some(true) {
        return Ok(cron_error(
            "pinned=true is not supported in this offline candidate: there is no \
             main-agent model resolution here. Omit pinned or pass pinned=false; no job was stored.",
        ));
    }

    let paused = arguments
        .get("paused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let paused_reason = arguments
        .get("paused_reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if paused_reason.is_some() && !paused {
        return Ok(cron_error("paused_reason requires paused=True."));
    }

    let timezone_raw = arguments
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_owned);
    let timezone = match normalize_timezone(timezone_raw.as_deref()) {
        Ok(value) => value,
        Err(error) => return Ok(cron_error(error)),
    };
    let job_zone = match timezone.as_deref() {
        Some(name) => Zone::Named(match name.parse::<Tz>() {
            Ok(zone) => zone,
            Err(_) => return Ok(cron_error(format!("Unknown timezone {name:?}."))),
        }),
        None => profile_zone(home),
    };
    let parsed_schedule = match parse_schedule(schedule_raw, &job_zone, &profile_zone(home)) {
        Ok(parsed) => parsed,
        Err(error) => return Ok(cron_error(error)),
    };

    let mut repeat = arguments.get("repeat").and_then(Value::as_i64);
    repeat = normalize_repeat(repeat);
    if parsed_schedule.is_once() && repeat.is_none() {
        repeat = Some(1);
    }

    let workdir = match normalize_workdir(arguments.get("workdir").and_then(Value::as_str)) {
        Ok(value) => value,
        Err(error) => return Ok(cron_error(error)),
    };

    if let Some(error) = validate_mode_invariants(
        monitor_script.as_deref(),
        monitor_url.as_deref(),
        no_agent,
        script.as_deref(),
    ) {
        return Ok(cron_error(error));
    }

    if !no_agent && prompt.is_empty() && skills.is_empty() && script.is_none() {
        return Ok(cron_error(EMPTY_PAYLOAD_ERROR));
    }

    let next_run_at = if paused {
        if let Err(error) = parsed_schedule.reject_past_oneshot() {
            return Ok(cron_error(error));
        }
        None
    } else {
        match parsed_schedule.next_run_at(home) {
            Ok(next) => Some(next),
            Err(error) => return Ok(cron_error(error)),
        }
    };

    let name_input = arguments.get("name").and_then(Value::as_str).unwrap_or("");
    let name = if name_input.is_empty() {
        default_name(&prompt, &skills, script.as_deref())
    } else {
        name_input.to_owned()
    };
    let id = fresh_job_id(&jobs);
    let now = profile_zone(home).now_iso();
    let paused_reason = if paused {
        Some(
            paused_reason
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("Created paused; awaiting operator approval.")
                .to_owned(),
        )
    } else {
        None
    };
    let deliver = deliver.unwrap_or_else(|| "local".to_owned());

    let mut job = Map::new();
    job.insert("id".to_owned(), json!(id));
    job.insert("name".to_owned(), json!(name));
    job.insert("prompt".to_owned(), json!(prompt));
    job.insert("skills".to_owned(), json!(skills));
    job.insert(
        "skill".to_owned(),
        skills.first().map_or(Value::Null, |skill| json!(skill)),
    );
    job.insert("model".to_owned(), Value::Null);
    job.insert("provider".to_owned(), Value::Null);
    job.insert("base_url".to_owned(), Value::Null);
    job.insert(
        "script".to_owned(),
        script.map_or(Value::Null, |value| json!(value)),
    );
    job.insert("no_agent".to_owned(), json!(no_agent));
    job.insert(
        "monitor_script".to_owned(),
        monitor_script.map_or(Value::Null, |value| json!(value)),
    );
    job.insert(
        "monitor_url".to_owned(),
        monitor_url.map_or(Value::Null, |value| json!(value)),
    );
    job.insert("monitor_state".to_owned(), Value::Null);
    job.insert(
        "context_from".to_owned(),
        if context_from.is_empty() {
            Value::Null
        } else {
            json!(context_from)
        },
    );
    job.insert("schedule".to_owned(), parsed_schedule.to_value());
    job.insert(
        "schedule_display".to_owned(),
        json!(parsed_schedule.display),
    );
    job.insert(
        "repeat".to_owned(),
        json!({"times": repeat, "completed": 0}),
    );
    job.insert("enabled".to_owned(), json!(!paused));
    job.insert(
        "state".to_owned(),
        json!(if paused { "paused" } else { "scheduled" }),
    );
    job.insert(
        "paused_at".to_owned(),
        if paused { json!(now) } else { Value::Null },
    );
    job.insert(
        "paused_reason".to_owned(),
        paused_reason.map_or(Value::Null, |reason| json!(reason)),
    );
    job.insert("created_at".to_owned(), json!(now));
    job.insert(
        "next_run_at".to_owned(),
        next_run_at
            .as_ref()
            .map_or(Value::Null, |value| json!(value)),
    );
    job.insert("last_run_at".to_owned(), Value::Null);
    job.insert("last_status".to_owned(), Value::Null);
    job.insert("last_error".to_owned(), Value::Null);
    job.insert("last_delivery_error".to_owned(), Value::Null);
    job.insert("last_delivery_unverified".to_owned(), Value::Null);
    job.insert("last_failure".to_owned(), Value::Null);
    job.insert("failure_streak".to_owned(), json!(0));
    job.insert("deliver".to_owned(), json!(deliver));
    job.insert("origin".to_owned(), Value::Null);
    let enabled_toolsets = string_list(arguments.get("enabled_toolsets"));
    job.insert(
        "enabled_toolsets".to_owned(),
        enabled_toolsets.map_or(Value::Null, |values| json!(values)),
    );
    job.insert(
        "workdir".to_owned(),
        workdir.map_or(Value::Null, |value| json!(value)),
    );
    if let Some(value) = arguments.get("attach_to_session").and_then(Value::as_bool) {
        job.insert("attach_to_session".to_owned(), json!(value));
    }
    if let Some(value) = failure_deliver {
        job.insert("failure_deliver".to_owned(), json!(value));
    }
    if let Some(value) = timezone {
        job.insert("timezone".to_owned(), json!(value));
    }
    if let Some(value) = arguments.get("catch_up").and_then(Value::as_bool) {
        job.insert("catch_up".to_owned(), json!(value));
    }
    if let Some(value) = wrap_response_value(arguments) {
        job.insert(
            "wrap_response".to_owned(),
            value.map_or(Value::Null, |value| json!(value)),
        );
    }

    let created_job = job.clone();
    jobs.push(job);
    save_jobs(home, &jobs)?;

    let repeat_text = repeat_display(&created_job);
    let deliver = field_str(&created_job, "deliver").to_owned();
    let mut result = json!({
        "success": true,
        "job_id": field_str(&created_job, "id"),
        "name": field_str(&created_job, "name"),
        "skill": skills.first(),
        "skills": skills,
        "schedule": parsed_schedule.display,
        "repeat": repeat_text,
        "deliver": deliver,
        "next_run_at": next_run_at,
        "job": format_job(&created_job),
        "message": create_message(field_str(&created_job, "name"), paused),
        "scheduler_running": false,
        "warning": STORED_ONLY_WARNING,
    });
    result["success"] = json!(true);
    Ok(result)
}

fn create_message(name: &str, paused: bool) -> String {
    let mut message = format!("Cron job '{name}' created.");
    if paused {
        message.push_str(" Created PAUSED — resume to schedule, or explicitly run now.");
    }
    message
}

fn list_action(home: &ProfileHome) -> Result<Value, ToolError> {
    let _guard = store_guard(home)?;
    let jobs = read_jobs(home)?;
    let formatted = jobs
        .iter()
        .map(format_job)
        .collect::<Vec<Map<String, Value>>>();
    let mut result = json!({
        "success": true,
        "count": formatted.len(),
        "jobs": formatted,
    });
    if !jobs.is_empty() {
        result["scheduler_running"] = json!(false);
        result["warning"] = json!(STORED_ONLY_WARNING_PLURAL);
    }
    Ok(result)
}

// Removing an entry needs Vec::remove; a slice cannot shrink.
#[allow(clippy::ptr_arg)]
fn remove_action(
    home: &ProfileHome,
    jobs: &mut Vec<Map<String, Value>>,
    index: usize,
) -> Result<Value, ToolError> {
    let removed = jobs.remove(index);
    save_jobs(home, jobs)?;
    Ok(json!({
        "success": true,
        "message": format!("Cron job '{}' removed.", field_str(&removed, "name")),
        "removed_job": {
            "id": field_str(&removed, "id"),
            "name": field_str(&removed, "name"),
            "schedule": schedule_display(&removed),
        },
    }))
}

fn pause_action(
    home: &ProfileHome,
    jobs: &mut [Map<String, Value>],
    index: usize,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let state = field_str(&jobs[index], "state");
    let kind = jobs[index]
        .get("schedule")
        .and_then(Value::as_object)
        .and_then(|schedule| schedule.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let recoverable_error = state == "error" && matches!(kind, "interval" | "cron");
    if state == "completed" || (state == "error" && !recoverable_error) {
        return Ok(cron_error(format!(
            "Cannot pause '{}': it has finished and has no scheduled runs left.",
            field_str(&jobs[index], "name")
        )));
    }
    let reason = arguments
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let job = &mut jobs[index];
    job.insert("enabled".to_owned(), json!(false));
    job.insert("state".to_owned(), json!("paused"));
    job.insert("paused_at".to_owned(), json!(profile_zone(home).now_iso()));
    job.insert(
        "paused_reason".to_owned(),
        reason.map_or(Value::Null, |value| json!(value)),
    );
    let formatted = format_job(job);
    save_jobs(home, jobs)?;
    Ok(json!({"success": true, "job": formatted}))
}

fn resume_action(
    home: &ProfileHome,
    jobs: &mut [Map<String, Value>],
    index: usize,
) -> Result<Value, ToolError> {
    let job = &jobs[index];
    let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
    let kind = schedule.get("kind").and_then(Value::as_str).unwrap_or("");
    let state = field_str(job, "state");
    let recoverable_error = state == "error" && matches!(kind, "interval" | "cron");
    if state == "completed" || (state == "error" && !recoverable_error) {
        return Ok(cron_error(format!(
            "Cannot resume '{}': it is terminal; create a new occurrence instead.",
            field_str(job, "name")
        )));
    }
    let next_run_at = match kind {
        "interval" => {
            let stored = field_opt_str(job, "next_run_at").map(str::to_owned);
            let stored_is_due = stored
                .as_deref()
                .and_then(|value| parse_stored_iso(value, &zone_for_job(home, job)).ok())
                .is_some_and(|instant| instant <= Utc::now());
            if stored_is_due {
                stored
            } else {
                match compute_next_run(home, job) {
                    Ok(next) => Some(next),
                    Err(error) => return Ok(cron_error(error)),
                }
            }
        }
        "once" => {
            let run_at = schedule
                .get("run_at")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let instant = match parse_stored_iso(run_at, &zone_for_job(home, job)) {
                Ok(instant) => instant,
                Err(error) => return Ok(cron_error(error)),
            };
            if Utc::now().signed_duration_since(instant)
                > ChronoDuration::seconds(ONESHOT_GRACE_SECONDS)
            {
                return Ok(cron_error(format!(
                    "Cannot resume: one-shot time {run_at} is in the past \
                     (grace window: {ONESHOT_GRACE_SECONDS}s) and will never fire."
                )));
            }
            Some(run_at.to_owned())
        }
        _ => return Ok(cron_error(
            "Cannot resume: this job's schedule kind is not supported by this offline candidate.",
        )),
    };
    let Some(next_run_at) = next_run_at else {
        return Ok(cron_error(
            "Cannot resume: this job has no next occurrence to schedule.",
        ));
    };
    let job = &mut jobs[index];
    job.insert("enabled".to_owned(), json!(true));
    job.insert("state".to_owned(), json!("scheduled"));
    job.insert("paused_at".to_owned(), Value::Null);
    job.insert("paused_reason".to_owned(), Value::Null);
    job.insert("next_run_at".to_owned(), json!(next_run_at));
    let formatted = format_job(job);
    save_jobs(home, jobs)?;
    Ok(json!({"success": true, "job": formatted}))
}

fn update_action(
    home: &ProfileHome,
    jobs: &mut [Map<String, Value>],
    index: usize,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let original = jobs[index].clone();
    let mut updated = original.clone();
    let mut changed = false;

    // Validation order follows the oracle's _UPDATE_STEPS: core, script,
    // context, then run fields. First failing field wins.
    if let Some(prompt) = arguments.get("prompt").and_then(Value::as_str) {
        updated.insert("prompt".to_owned(), json!(prompt));
        changed = true;
    }
    if let Some(name) = arguments.get("name").and_then(Value::as_str) {
        if !name.trim().is_empty() {
            updated.insert("name".to_owned(), json!(name));
            changed = true;
        }
    }
    if arguments.get("deliver").is_some() {
        let deliver = normalize_deliver(arguments.get("deliver"));
        updated.insert(
            "deliver".to_owned(),
            deliver.map_or(Value::Null, |value| json!(value)),
        );
        changed = true;
    }
    if arguments.get("failure_deliver").is_some() {
        let deliver = normalize_deliver(arguments.get("failure_deliver"));
        updated.insert(
            "failure_deliver".to_owned(),
            deliver.map_or(Value::Null, |value| json!(value)),
        );
        changed = true;
    }
    if let Some(value) = arguments.get("catch_up").and_then(Value::as_bool) {
        updated.insert("catch_up".to_owned(), json!(value));
        changed = true;
    }
    if let Some(value) = wrap_response_value(arguments) {
        updated.insert(
            "wrap_response".to_owned(),
            value.map_or(Value::Null, |value| json!(value)),
        );
        changed = true;
    }
    if arguments.get("skills").is_some() {
        let skills = canonical_strings(arguments.get("skills"));
        updated.insert(
            "skill".to_owned(),
            skills.first().map_or(Value::Null, |skill| json!(skill)),
        );
        updated.insert("skills".to_owned(), json!(skills));
        changed = true;
    }
    if let Some(pinned) = arguments.get("pinned").and_then(Value::as_bool) {
        if pinned {
            return Ok(cron_error(
                "pinned=true is not supported in this offline candidate: there is no \
                 main-agent model resolution here; no update was stored.",
            ));
        }
        updated.insert("provider".to_owned(), Value::Null);
        updated.insert("model".to_owned(), Value::Null);
        changed = true;
    }

    if arguments.get("script").is_some() {
        let script = optional_trimmed(arguments, "script");
        if let Some(path) = &script {
            if let Err(error) = validate_script_path(home, path)? {
                return Ok(cron_error(error));
            }
        }
        updated.insert(
            "script".to_owned(),
            script.map_or(Value::Null, |value| json!(value)),
        );
        changed = true;
    }
    if arguments.get("monitor").is_some() {
        let monitor = optional_trimmed(arguments, "monitor");
        let (monitor_script, monitor_url) = split_monitor(monitor.as_deref());
        if let Some(path) = &monitor_script {
            if let Err(error) = validate_script_path(home, path)? {
                return Ok(cron_error(error));
            }
        }
        updated.insert(
            "monitor_script".to_owned(),
            monitor_script.map_or(Value::Null, |value| json!(value)),
        );
        updated.insert(
            "monitor_url".to_owned(),
            monitor_url.map_or(Value::Null, |value| json!(value)),
        );
        changed = true;
    }
    if let Some(error) = validate_monitor_exclusion(&updated) {
        return Ok(cron_error(error));
    }

    let context_from_present = arguments.get("context_from").is_some();
    let continuity = arguments.get("continuity").and_then(Value::as_bool);
    if context_from_present || continuity.is_some() {
        let mut refs = if context_from_present {
            canonical_strings(arguments.get("context_from"))
        } else {
            canonical_strings(original.get("context_from"))
        };
        refs = apply_continuity(refs, continuity);
        if let Some(error) = validate_context_refs(jobs, &refs) {
            return Ok(cron_error(error));
        }
        updated.insert(
            "context_from".to_owned(),
            if refs.is_empty() {
                Value::Null
            } else {
                json!(refs)
            },
        );
        changed = true;
    }

    if arguments.get("enabled_toolsets").is_some() {
        let values = canonical_strings(arguments.get("enabled_toolsets"));
        updated.insert("enabled_toolsets".to_owned(), json!(values));
        changed = true;
    }
    if let Some(value) = arguments.get("attach_to_session").and_then(Value::as_bool) {
        updated.insert("attach_to_session".to_owned(), json!(value));
        changed = true;
    }
    if arguments.get("workdir").is_some() {
        match normalize_workdir(arguments.get("workdir").and_then(Value::as_str)) {
            Ok(value) => {
                updated.insert(
                    "workdir".to_owned(),
                    value.map_or(Value::Null, |value| json!(value)),
                );
                changed = true;
            }
            Err(error) => return Ok(cron_error(error)),
        }
    }
    if let Some(no_agent) = arguments.get("no_agent").and_then(Value::as_bool) {
        if no_agent && field_str(&updated, "script").trim().is_empty() {
            return Ok(cron_error(
                "Cannot set no_agent=True on a job without a script. \
                 Set `script` in the same update, or on the job first.",
            ));
        }
        updated.insert("no_agent".to_owned(), json!(no_agent));
        changed = true;
    }
    if let Some(repeat) = arguments.get("repeat").and_then(Value::as_i64) {
        let completed = updated
            .get("repeat")
            .and_then(Value::as_object)
            .and_then(|repeat| repeat.get("completed"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        updated.insert(
            "repeat".to_owned(),
            json!({"times": normalize_repeat(Some(repeat)), "completed": completed}),
        );
        changed = true;
    }

    let timezone_present = arguments.get("timezone").is_some();
    let timezone_raw = arguments
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_owned);

    let schedule_present = arguments.get("schedule").is_some();
    let parsed_schedule = if schedule_present {
        let schedule_raw = arguments
            .get("schedule")
            .and_then(Value::as_str)
            .unwrap_or("");
        let effective_zone_name = timezone_raw
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| field_opt_str(&original, "timezone"));
        let schedule_zone = match effective_zone_name.and_then(|name| name.parse::<Tz>().ok()) {
            Some(zone) => Zone::Named(zone),
            None => profile_zone(home),
        };
        match parse_schedule(schedule_raw, &schedule_zone, &profile_zone(home)) {
            Ok(parsed) => Some(parsed),
            Err(error) => return Ok(cron_error(error)),
        }
    } else {
        None
    };
    if timezone_present || schedule_present {
        changed = true;
    }

    if !changed {
        return Ok(cron_error("No updates provided."));
    }

    let effective_no_agent = updated
        .get("no_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(error) = inbox_script_error(
        effective_no_agent,
        field_opt_str(&updated, "deliver"),
        field_opt_str(&updated, "failure_deliver"),
    ) {
        return Ok(cron_error(error));
    }

    if timezone_present {
        let timezone = match normalize_timezone(timezone_raw.as_deref()) {
            Ok(value) => value,
            Err(error) => return Ok(cron_error(error)),
        };
        match timezone {
            Some(value) => {
                updated.insert("timezone".to_owned(), json!(value));
            }
            None => {
                updated.remove("timezone");
            }
        }
    }

    if let Some(error) = validate_mode_invariants(
        field_opt_str(&updated, "monitor_script"),
        field_opt_str(&updated, "monitor_url"),
        effective_no_agent,
        field_opt_str(&updated, "script"),
    ) {
        return Ok(cron_error(error));
    }
    if payload_field_updated(arguments) && job_payload_is_empty(&updated) {
        return Ok(cron_error(EMPTY_PAYLOAD_ERROR));
    }

    if let Some(parsed) = &parsed_schedule {
        if arguments.get("repeat").is_none() {
            let old_kind = original
                .get("schedule")
                .and_then(Value::as_object)
                .and_then(|schedule| schedule.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let new_kind = parsed.kind_str();
            if old_kind != new_kind {
                let mut repeat = updated
                    .get("repeat")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let times = repeat.get("times").and_then(Value::as_i64);
                if new_kind == "once" && times.is_none() {
                    repeat.insert("times".to_owned(), json!(1));
                } else if new_kind != "once" && old_kind == "once" && times == Some(1) {
                    repeat.insert("times".to_owned(), Value::Null);
                }
                repeat
                    .entry("completed".to_owned())
                    .or_insert_with(|| json!(0));
                updated.insert("repeat".to_owned(), Value::Object(repeat));
            }
        }
        updated.insert("schedule".to_owned(), parsed.to_value());
        updated.insert("schedule_display".to_owned(), json!(parsed.display));
        if field_str(&original, "state") != "paused" {
            match parsed.next_run_at(home) {
                Ok(next) => {
                    updated.insert("enabled".to_owned(), json!(true));
                    updated.insert("state".to_owned(), json!("scheduled"));
                    updated.insert("next_run_at".to_owned(), json!(next));
                }
                Err(error) => return Ok(cron_error(error)),
            }
        }
    } else if timezone_present && field_str(&original, "state") != "paused" {
        if let Ok(next) = compute_next_run(home, &updated) {
            updated.insert("next_run_at".to_owned(), json!(next));
        }
    }

    if updated.get("enabled").and_then(Value::as_bool) == Some(true)
        && field_str(&updated, "state") != "paused"
        && field_opt_str(&updated, "next_run_at").is_none()
    {
        match compute_next_run(home, &updated) {
            Ok(next) => {
                updated.insert("next_run_at".to_owned(), json!(next));
            }
            Err(error) => return Ok(cron_error(error)),
        }
    }

    if terminal_activation_blocked(&original, &updated) {
        return Ok(cron_error(format!(
            "Cannot activate terminal cron job '{}' through update; use cron resume --run-now or --at.",
            field_str(&original, "name")
        )));
    }

    let formatted = format_job(&updated);
    jobs[index] = updated;
    save_jobs(home, jobs)?;
    Ok(json!({"success": true, "job": formatted}))
}

fn terminal_activation_blocked(
    original: &Map<String, Value>,
    updated: &Map<String, Value>,
) -> bool {
    let state = field_str(original, "state");
    if state != "completed" && state != "error" {
        return false;
    }
    let kind = original
        .get("schedule")
        .and_then(Value::as_object)
        .and_then(|schedule| schedule.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if state == "error" && matches!(kind, "interval" | "cron") {
        return false;
    }
    let next_state = field_str(updated, "state");
    next_state != "completed" && next_state != "error"
        || updated.get("enabled").and_then(Value::as_bool) == Some(true)
        || updated
            .get("next_run_at")
            .is_some_and(|value| !value.is_null())
}

fn payload_field_updated(arguments: &Value) -> bool {
    ["prompt", "script", "skills", "no_agent"]
        .iter()
        .any(|field| arguments.get(*field).is_some())
}

fn job_payload_is_empty(job: &Map<String, Value>) -> bool {
    if !field_str(job, "prompt").trim().is_empty() || !field_str(job, "script").trim().is_empty() {
        return false;
    }
    if !canonical_skills(job).is_empty() {
        return false;
    }
    ["prompt", "script", "skill", "skills"]
        .iter()
        .any(|field| job.contains_key(*field))
}

// ── Store ──────────────────────────────────────────────────────────────────

fn cron_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("cron")
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let uid = current_uid()?;
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!(
                        "{} exists but is not a real directory; refusing",
                        path.display()
                    ));
                }
                if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
                    return Err(format!(
                        "cron directory {} is not private (owned by uid {} mode {:o}); refusing",
                        path.display(),
                        metadata.uid(),
                        metadata.mode() & 0o777
                    ));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(path).map_err(|error| {
                    format!("cannot create directory {}: {error}", path.display())
                })?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
                    format!("cannot set permissions on {}: {error}", path.display())
                })?;
                let metadata = fs::symlink_metadata(path).map_err(|error| {
                    format!(
                        "cannot stat newly created directory {}: {error}",
                        path.display()
                    )
                })?;
                if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
                    return Err(format!(
                        "cron directory {} is not private after creation; refusing",
                        path.display()
                    ));
                }
                Ok(())
            }
            Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("cron persistence requires a Unix private-directory check".to_owned())
    }
}

#[cfg(unix)]
fn current_uid() -> Result<u32, String> {
    let status = fs::read_to_string("/proc/self/status")
        .map_err(|error| format!("cannot read effective UID: {error}"))?;
    let line = status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .ok_or_else(|| "effective UID is unavailable".to_owned())?;
    line.split_whitespace()
        .nth(2)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| "effective UID is unavailable".to_owned())
}

fn validate_private_store_file(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "refusing to follow symlinked cron store {}",
                path.display()
            ));
        }
        if !metadata.is_file() {
            return Err(format!(
                "cron store {} is not a regular file",
                path.display()
            ));
        }
        let uid = current_uid()?;
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "cron store {} is not private (owned by uid {} mode {:o}); refusing",
                path.display(),
                metadata.uid(),
                metadata.mode() & 0o777
            ));
        }
        if metadata.len() > MAX_STORE_BYTES as u64 {
            return Err(format!(
                "cron store {} exceeds the {} byte limit",
                path.display(),
                MAX_STORE_BYTES
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("cron persistence requires a Unix private-file check".to_owned())
    }
}

fn read_jobs(home: &ProfileHome) -> Result<Vec<Map<String, Value>>, ToolError> {
    let dir = cron_dir(home);
    ensure_private_dir(&dir).map_err(ToolError::handler)?;
    let path = dir.join("jobs.json");
    let text = read_bounded_text(&path, MAX_STORE_BYTES).map_err(ToolError::handler)?;
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    validate_private_store_file(&path).map_err(ToolError::handler)?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| ToolError::handler(format!("cron store is not valid JSON: {error}")))?;
    let object = root.as_object().ok_or_else(|| {
        ToolError::handler("cron store root must be a JSON object; refusing to overwrite it")
    })?;
    let jobs = object
        .get("jobs")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ToolError::handler("cron store has no jobs array; refusing to overwrite it")
        })?;
    let mut result = Vec::with_capacity(jobs.len());
    let mut ids = std::collections::BTreeSet::new();
    for (index, job) in jobs.iter().enumerate() {
        let object = job.as_object().ok_or_else(|| {
            ToolError::handler(format!("cron store job {index} is not an object"))
        })?;
        let id = object.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(ToolError::handler(format!(
                "cron store job {index} has no stable id"
            )));
        }
        if !ids.insert(id.to_owned()) {
            return Err(ToolError::handler(format!(
                "cron store has duplicate job id '{id}'"
            )));
        }
        result.push(object.clone());
    }
    Ok(result)
}

fn save_jobs(home: &ProfileHome, jobs: &[Map<String, Value>]) -> Result<(), ToolError> {
    let dir = cron_dir(home);
    ensure_private_dir(&dir).map_err(ToolError::handler)?;
    let path = dir.join("jobs.json");
    let payload = json!({
        "jobs": jobs,
        "updated_at": profile_zone(home).now_iso(),
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|error| ToolError::handler(format!("cannot encode cron store: {error}")))?;

    let stamp = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = dir.join(format!(".jobs.json.tmp-{}-{stamp}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path).map_err(|error| {
            format!(
                "cannot create cron staging file {}: {error}",
                temp_path.display()
            )
        })?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("cannot write cron staging file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync cron staging file: {error}"))?;
        drop(file);

        // Read the staged bytes back before installing them: a torn or
        // unparseable payload never replaces the live store.
        let staged = fs::read_to_string(&temp_path)
            .map_err(|error| format!("cannot read back cron staging file: {error}"))?;
        let staged_root: Value = serde_json::from_str(&staged).map_err(|error| {
            format!("cron staging file did not read back as valid JSON: {error}")
        })?;
        if staged_root.get("jobs") != payload.get("jobs") {
            return Err("cron staging file did not read back faithfully".to_owned());
        }

        if path.exists() || fs::symlink_metadata(&path).is_ok() {
            validate_private_store_file(&path)?;
        }
        fs::rename(&temp_path, &path)
            .map_err(|error| format!("cannot install cron store {}: {error}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot set cron store permissions: {error}"))?;
            if let Ok(directory) = File::open(&dir) {
                let _ = directory.sync_all();
            }
        }
        let installed = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read back installed cron store: {error}"))?;
        let installed_root: Value = serde_json::from_str(&installed).map_err(|error| {
            format!("installed cron store did not read back as valid JSON: {error}")
        })?;
        if installed_root.get("jobs") != payload.get("jobs") {
            return Err("installed cron store did not read back faithfully".to_owned());
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result.map_err(ToolError::handler)
}

// ── Lookup and formatting ───────────────────────────────────────────────────

fn resolve_index(jobs: &[Map<String, Value>], reference: &str) -> Result<usize, Value> {
    if reference.is_empty() {
        return Err(missing_job_error(reference));
    }
    if let Some(index) = jobs
        .iter()
        .position(|job| field_str(job, "id") == reference)
    {
        return Ok(index);
    }
    let lower = reference.to_lowercase();
    let matches = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| field_str(job, "name").to_lowercase() == lower)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(missing_job_error(reference)),
        [index] => Ok(*index),
        _ => {
            let ids = matches
                .iter()
                .map(|index| field_str(&jobs[*index], "id"))
                .collect::<Vec<_>>();
            let details = matches
                .iter()
                .map(|index| {
                    let job = &jobs[*index];
                    json!({
                        "id": field_str(job, "id"),
                        "name": field_str(job, "name"),
                        "schedule": schedule_display(job),
                        "next_run_at": field_str(job, "next_run_at"),
                    })
                })
                .collect::<Vec<_>>();
            Err(json!({
                "success": false,
                "error": format!(
                    "Job name '{reference}' is ambiguous — matches {} jobs: {}. Use the job ID instead.",
                    matches.len(),
                    ids.join(", ")
                ),
                "matches": details,
            }))
        }
    }
}

fn missing_job_error(reference: &str) -> Value {
    json!({
        "success": false,
        "error": format!(
            "Job with ID or name '{reference}' not found. Use cronjob(action='list') to inspect jobs."
        ),
    })
}

fn format_job(job: &Map<String, Value>) -> Map<String, Value> {
    let prompt = field_str(job, "prompt").to_owned();
    let skills = canonical_skills(job);
    let name = {
        let stored = field_str(job, "name").trim();
        if !stored.is_empty() {
            stored.to_owned()
        } else {
            default_name(&prompt, &skills, field_opt_str(job, "script"))
        }
    };
    let mut result = Map::new();
    result.insert("job_id".to_owned(), json!(field_str(job, "id")));
    result.insert("name".to_owned(), json!(name));
    result.insert(
        "skill".to_owned(),
        skills.first().map_or(Value::Null, |skill| json!(skill)),
    );
    result.insert("skills".to_owned(), json!(skills));
    result.insert("prompt_preview".to_owned(), json!(prompt_preview(&prompt)));
    result.insert(
        "model".to_owned(),
        field_opt_str(job, "model").map_or(Value::Null, |value| json!(value)),
    );
    result.insert(
        "provider".to_owned(),
        field_opt_str(job, "provider").map_or(Value::Null, |value| json!(value)),
    );
    result.insert(
        "pinned".to_owned(),
        json!(!field_str(job, "model").trim().is_empty()),
    );
    result.insert(
        "base_url".to_owned(),
        field_opt_str(job, "base_url").map_or(Value::Null, |value| json!(value)),
    );
    result.insert("schedule".to_owned(), json!(schedule_display(job)));
    result.insert("repeat".to_owned(), json!(repeat_display(job)));
    result.insert(
        "deliver".to_owned(),
        json!(field_opt_str(job, "deliver").unwrap_or("local")),
    );
    result.insert(
        "next_run_at".to_owned(),
        field_opt_str(job, "next_run_at").map_or(Value::Null, |value| json!(value)),
    );
    result.insert(
        "last_run_at".to_owned(),
        field_opt_str(job, "last_run_at").map_or(Value::Null, |value| json!(value)),
    );
    result.insert(
        "last_status".to_owned(),
        field_opt_str(job, "last_status").map_or(Value::Null, |value| json!(value)),
    );
    for (key, output) in [
        ("last_delivery_error", "last_delivery_error"),
        ("last_delivery_unverified", "last_delivery_unverified"),
        ("last_fire_error", "last_fire_error"),
        ("last_error", "last_error"),
    ] {
        let value = job.get(key).cloned().unwrap_or(Value::Null);
        result.insert(output.to_owned(), value);
    }
    result.insert(
        "enabled".to_owned(),
        json!(job.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
    );
    result.insert("state".to_owned(), json!(effective_state(job)));
    result.insert(
        "paused_at".to_owned(),
        field_opt_str(job, "paused_at").map_or(Value::Null, |value| json!(value)),
    );
    result.insert(
        "paused_reason".to_owned(),
        field_opt_str(job, "paused_reason").map_or(Value::Null, |value| json!(value)),
    );
    for key in [
        "script",
        "reasoning_effort",
        "monitor_script",
        "monitor_url",
        "monitor_state",
    ] {
        if let Some(value) = job.get(key).filter(|value| truthy(value)) {
            result.insert(key.to_owned(), value.clone());
        }
    }
    if job
        .get("no_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        result.insert("no_agent".to_owned(), json!(true));
    }
    for key in ["enabled_toolsets", "workdir", "interpreter", "timezone"] {
        if let Some(value) = job.get(key).filter(|value| truthy(value)) {
            result.insert(key.to_owned(), value.clone());
        }
    }
    let stored_refs = canonical_strings(job.get("context_from"));
    let job_id = field_str(job, "id");
    let is_self =
        |reference: &String| reference.eq_ignore_ascii_case("self") || reference == job_id;
    if stored_refs.iter().any(is_self) {
        result.insert("continuity".to_owned(), json!(true));
    }
    let external = stored_refs
        .iter()
        .filter(|reference| !is_self(reference))
        .cloned()
        .collect::<Vec<_>>();
    if !external.is_empty() {
        result.insert("context_from".to_owned(), json!(external));
    }
    if let Some(value) = job.get("attach_to_session").and_then(Value::as_bool) {
        result.insert("attach_to_session".to_owned(), json!(value));
    }
    result
}

fn prompt_preview(prompt: &str) -> String {
    if prompt.chars().count() > MAX_PROMPT_PREVIEW_CHARS {
        let mut preview = prompt
            .chars()
            .take(MAX_PROMPT_PREVIEW_CHARS)
            .collect::<String>();
        preview.push_str("...");
        preview
    } else {
        prompt.to_owned()
    }
}

fn default_name(prompt: &str, skills: &[String], script: Option<&str>) -> String {
    let source = if !prompt.is_empty() {
        prompt
    } else if let Some(skill) = skills.first() {
        skill
    } else {
        script.unwrap_or("")
    };
    let name = source
        .chars()
        .take(MAX_JOB_NAME_CHARS)
        .collect::<String>()
        .trim()
        .to_owned();
    if name.is_empty() {
        "cron job".to_owned()
    } else {
        name
    }
}

fn schedule_display(job: &Map<String, Value>) -> String {
    let display = field_str(job, "schedule_display").trim();
    if !display.is_empty() {
        return display.to_owned();
    }
    let Some(schedule) = job.get("schedule").and_then(Value::as_object) else {
        return "?".to_owned();
    };
    for key in ["display", "value", "expr", "run_at"] {
        let text = schedule
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !text.is_empty() {
            return text.to_owned();
        }
    }
    "?".to_owned()
}

fn repeat_display(job: &Map<String, Value>) -> String {
    let repeat = job.get("repeat").and_then(Value::as_object);
    let times = repeat
        .and_then(|repeat| repeat.get("times"))
        .and_then(Value::as_i64);
    let completed = repeat
        .and_then(|repeat| repeat.get("completed"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    match times {
        None => "forever".to_owned(),
        Some(1) if completed == 0 => "once".to_owned(),
        Some(1) => "1/1".to_owned(),
        Some(times) if completed > 0 => format!("{completed}/{times}"),
        Some(times) => format!("{times} times"),
    }
}

fn effective_state(job: &Map<String, Value>) -> String {
    let stored = field_str(job, "state").trim();
    if stored == "completed" || stored == "error" {
        return stored.to_owned();
    }
    let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let has_pause_marker = stored == "paused" || !field_str(job, "paused_at").trim().is_empty();
    if !enabled {
        if has_pause_marker || stored == "paused" {
            return "paused".to_owned();
        }
        return if stored.is_empty() {
            "paused".to_owned()
        } else {
            stored.to_owned()
        };
    }
    if stored == "paused" || !field_str(job, "paused_at").trim().is_empty() {
        return "scheduled".to_owned();
    }
    if stored.is_empty() {
        "scheduled".to_owned()
    } else {
        stored.to_owned()
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
        Value::Number(_) => true,
    }
}

fn field_str<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

fn field_opt_str<'a>(job: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    job.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn canonical_skills(job: &Map<String, Value>) -> Vec<String> {
    match job.get("skills") {
        Some(Value::Array(_)) => canonical_strings(job.get("skills")),
        _ => canonical_strings(job.get("skill")),
    }
}

fn canonical_strings(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        value => vec![value],
    };
    let mut result: Vec<String> = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        let text = text.trim().to_owned();
        if !text.is_empty() && !result.contains(&text) {
            result.push(text);
        }
    }
    result
}

fn string_list(value: Option<&Value>) -> Option<Vec<String>> {
    let value = value?;
    if !value.is_array() {
        return None;
    }
    Some(canonical_strings(Some(value)))
}

fn normalize_repeat(repeat: Option<i64>) -> Option<i64> {
    repeat.filter(|value| *value > 0)
}

fn optional_trimmed(arguments: &Value, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn normalize_deliver(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::Null => None,
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_owned())
            }
        }
        Value::Array(items) => {
            let values = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            if values.is_empty() {
                None
            } else {
                Some(values.join(","))
            }
        }
        _ => None,
    }
}

fn wrap_response_value(arguments: &Value) -> Option<Option<bool>> {
    let value = arguments.get("wrap_response")?.as_str()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "on" => Some(Some(true)),
        "off" => Some(Some(false)),
        "inherit" => Some(None),
        _ => None,
    }
}

fn split_monitor(monitor: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(value) = monitor else {
        return (None, None);
    };
    let value = value.trim();
    if value.is_empty() {
        return (None, None);
    }
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        (None, Some(value.to_owned()))
    } else {
        (Some(value.to_owned()), None)
    }
}

fn validate_script_path(home: &ProfileHome, script: &str) -> Result<Result<(), String>, ToolError> {
    let raw = script.trim();
    if raw.is_empty() {
        return Ok(Ok(()));
    }
    let scripts_dir = home.home.join("scripts");
    if raw.starts_with('/') || raw.starts_with('~') || raw.as_bytes().get(1) == Some(&b':') {
        return Ok(Err(format!(
            "Script path must be relative to {}/. Got absolute or home-relative path: {raw:?}. \
             Place scripts in {}/ and use just the filename.",
            scripts_dir.display(),
            scripts_dir.display()
        )));
    }
    if raw.contains('\\') || raw.chars().any(char::is_control) {
        return Ok(Err(format!(
            "Script path escapes the scripts directory via traversal: {raw:?}"
        )));
    }
    let path = Path::new(raw);
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) || path
        .components()
        .any(|component| matches!(component, Component::CurDir))
    {
        return Ok(Err(format!(
            "Script path escapes the scripts directory via traversal: {raw:?}"
        )));
    }
    if scripts_dir.exists() {
        let metadata = fs::symlink_metadata(&scripts_dir).map_err(|error| {
            ToolError::handler(format!("cannot stat scripts directory: {error}"))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Ok(Err(format!(
                "scripts directory {} is not a real directory; refusing",
                scripts_dir.display()
            )));
        }
    } else {
        fs::create_dir(&scripts_dir).map_err(|error| {
            ToolError::handler(format!("cannot create scripts directory: {error}"))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&scripts_dir, fs::Permissions::from_mode(0o700));
        }
    }
    let resolved = scripts_dir.join(raw);
    let canonical_root = scripts_dir.canonicalize().map_err(|error| {
        ToolError::handler(format!("cannot resolve scripts directory: {error}"))
    })?;
    let canonical_file = match resolved.canonicalize() {
        Ok(path) => path,
        Err(_) => {
            return Ok(Err(format!(
                "Script file not found: {}. Create it in {}/ first.",
                resolved.display(),
                scripts_dir.display()
            )))
        }
    };
    if !canonical_file.starts_with(&canonical_root) {
        return Ok(Err(format!(
            "Script path escapes the scripts directory via traversal: {raw:?}"
        )));
    }
    if !canonical_file.is_file() {
        return Ok(Err(format!(
            "Script file not found: {}. Create it in {}/ first.",
            resolved.display(),
            scripts_dir.display()
        )));
    }
    Ok(Ok(()))
}

fn normalize_workdir(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let expanded = if raw == "~" {
        env::var("HOME").map_err(|_| "Cron workdir cannot expand '~': HOME is unset.".to_owned())?
    } else if let Some(rest) = raw.strip_prefix("~/") {
        let home = env::var("HOME")
            .map_err(|_| "Cron workdir cannot expand '~': HOME is unset.".to_owned())?;
        Path::new(&home).join(rest).to_string_lossy().into_owned()
    } else {
        raw.to_owned()
    };
    let path = Path::new(&expanded);
    if !path.is_absolute() {
        return Err(format!(
            "Cron workdir must be an absolute path (got {raw:?}). \
             Cron jobs run detached from any shell cwd, so relative paths are ambiguous."
        ));
    }
    let resolved = path
        .canonicalize()
        .map_err(|_| format!("Cron workdir does not exist: {}", path.display()))?;
    if !resolved.is_dir() {
        return Err(format!(
            "Cron workdir is not a directory: {}",
            resolved.display()
        ));
    }
    Ok(Some(resolved.to_string_lossy().into_owned()))
}

fn validate_context_refs(jobs: &[Map<String, Value>], refs: &[String]) -> Option<String> {
    let ids = jobs
        .iter()
        .map(|job| field_str(job, "id"))
        .collect::<std::collections::BTreeSet<_>>();
    for reference in refs {
        if reference.eq_ignore_ascii_case("self") {
            continue;
        }
        if !ids.contains(reference.as_str()) {
            return Some(format!(
                "context_from job '{reference}' not found. \
                 Use cronjob(action='list') to see available jobs."
            ));
        }
    }
    None
}

fn apply_continuity(refs: Vec<String>, continuity: Option<bool>) -> Vec<String> {
    let Some(continuity) = continuity else {
        return refs;
    };
    let mut refs = refs;
    let has_self = refs
        .iter()
        .any(|reference| reference.eq_ignore_ascii_case("self"));
    if continuity && !has_self {
        refs.push("self".to_owned());
    } else if !continuity && has_self {
        refs.retain(|reference| !reference.eq_ignore_ascii_case("self"));
    }
    refs
}

fn validate_monitor_exclusion(job: &Map<String, Value>) -> Option<String> {
    if field_opt_str(job, "monitor_script").is_some() && field_opt_str(job, "monitor_url").is_some()
    {
        return Some(
            "monitor_script and monitor_url are mutually exclusive — \
             a job can only have one monitor source."
                .to_owned(),
        );
    }
    None
}

fn validate_mode_invariants(
    monitor_script: Option<&str>,
    monitor_url: Option<&str>,
    no_agent: bool,
    script: Option<&str>,
) -> Option<String> {
    if monitor_script.is_some() && monitor_url.is_some() {
        return Some(
            "monitor_script and monitor_url are mutually exclusive — \
             a job can only have one monitor source."
                .to_owned(),
        );
    }
    if (monitor_script.is_some() || monitor_url.is_some()) && no_agent {
        return Some(
            "monitor_script/monitor_url cannot be combined with no_agent=True — \
             the whole point of a monitor job is to suppress or wake the AGENT \
             based on source changes. Use a plain no_agent script job instead."
                .to_owned(),
        );
    }
    if no_agent && script.is_none() {
        return Some(NO_AGENT_WITHOUT_SCRIPT_ERROR.to_owned());
    }
    None
}

fn inbox_script_error(
    no_agent: bool,
    deliver: Option<&str>,
    failure: Option<&str>,
) -> Option<String> {
    if !no_agent {
        return None;
    }
    let has_inbox = |value: Option<&str>| {
        value.is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("inbox"))
        })
    };
    if has_inbox(deliver) || has_inbox(failure) {
        return Some(
            "deliver 'inbox' needs an agent run: a no_agent (script-only) job writes no run session \
             for the Inbox to file, so every fire would fail delivery. Use 'local', 'origin' or a \
             platform target instead."
                .to_owned(),
        );
    }
    None
}

fn fresh_job_id(jobs: &[Map<String, Value>]) -> String {
    let mut rng = OsRng;
    loop {
        let mut bytes = [0u8; 6];
        rng.fill_bytes(&mut bytes);
        let id = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if !jobs.iter().any(|job| field_str(job, "id") == id) {
            return id;
        }
    }
}

// ── Time and schedules ─────────────────────────────────────────────────────

#[derive(Clone)]
enum Zone {
    Named(Tz),
    Local,
}

impl Zone {
    fn now_iso(&self) -> String {
        self.format_iso(Utc::now())
    }

    fn format_iso(&self, instant: DateTime<Utc>) -> String {
        match self {
            Self::Named(zone) => instant
                .with_timezone(zone)
                .to_rfc3339_opts(SecondsFormat::Micros, false),
            Self::Local => instant
                .with_timezone(&Local)
                .to_rfc3339_opts(SecondsFormat::Micros, false),
        }
    }

    fn format_display(&self, instant: DateTime<Utc>) -> String {
        match self {
            Self::Named(zone) => instant
                .with_timezone(zone)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            Self::Local => instant
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
        }
    }

    fn local_to_utc(&self, naive: NaiveDateTime) -> Result<DateTime<Utc>, String> {
        match self {
            Self::Named(zone) => match zone.from_local_datetime(&naive) {
                LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
                LocalResult::Ambiguous(first, _second) => Ok(first.with_timezone(&Utc)),
                LocalResult::None => {
                    Err("that local wall time does not exist in the pinned timezone".to_owned())
                }
            },
            Self::Local => match Local.from_local_datetime(&naive) {
                LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
                LocalResult::Ambiguous(first, _second) => Ok(first.with_timezone(&Utc)),
                LocalResult::None => {
                    Err("that local wall time does not exist in the profile timezone".to_owned())
                }
            },
        }
    }
}

fn profile_zone(home: &ProfileHome) -> Zone {
    if let Ok(name) = env::var("HERMES_TIMEZONE") {
        let name = name.trim();
        if !name.is_empty() {
            if let Ok(zone) = name.parse::<Tz>() {
                return Zone::Named(zone);
            }
        }
    }
    if let Ok(text) = fs::read_to_string(home.config_path()) {
        if let Ok(serde_yaml::Value::Mapping(map)) =
            serde_yaml::from_str::<serde_yaml::Value>(&text)
        {
            if let Some(serde_yaml::Value::String(name)) =
                map.get(serde_yaml::Value::String("timezone".to_owned()))
            {
                let name = name.trim();
                if !name.is_empty() {
                    if let Ok(zone) = name.parse::<Tz>() {
                        return Zone::Named(zone);
                    }
                }
            }
        }
    }
    Zone::Local
}

fn zone_for_job(home: &ProfileHome, job: &Map<String, Value>) -> Zone {
    if let Some(name) = field_opt_str(job, "timezone") {
        if let Ok(zone) = name.parse::<Tz>() {
            return Zone::Named(zone);
        }
    }
    profile_zone(home)
}

fn normalize_timezone(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let name = value.trim();
    if name.is_empty() {
        return Ok(None);
    }
    match name.parse::<Tz>() {
        Ok(zone) => Ok(Some(zone.to_string())),
        Err(_) => Err(format!(
            "Unknown timezone {name:?}. Use an IANA key such as 'Asia/Hong_Kong'."
        )),
    }
}

#[derive(Clone)]
struct ParsedSchedule {
    kind: ScheduleKind,
    minutes: Option<i64>,
    run_at: Option<ParsedInstant>,
    display: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScheduleKind {
    Once,
    Interval,
}

#[derive(Clone)]
struct ParsedInstant {
    instant: DateTime<Utc>,
    formatted: String,
    display: String,
}

impl ParsedSchedule {
    fn is_once(&self) -> bool {
        self.kind == ScheduleKind::Once
    }

    fn kind_str(&self) -> &'static str {
        match self.kind {
            ScheduleKind::Once => "once",
            ScheduleKind::Interval => "interval",
        }
    }

    fn to_value(&self) -> Value {
        match self.kind {
            ScheduleKind::Once => json!({
                "kind": "once",
                "run_at": self.run_at.as_ref().map(|value| value.formatted.clone()),
                "display": self.display,
            }),
            ScheduleKind::Interval => json!({
                "kind": "interval",
                "minutes": self.minutes,
                "display": self.display,
            }),
        }
    }

    fn reject_past_oneshot(&self) -> Result<(), String> {
        let Some(run_at) = &self.run_at else {
            return Ok(());
        };
        if Utc::now().signed_duration_since(run_at.instant)
            > ChronoDuration::seconds(ONESHOT_GRACE_SECONDS)
        {
            return Err(format!(
                "Requested one-shot time {} is more than {}s in the past and cannot be scheduled.",
                run_at.formatted, ONESHOT_GRACE_SECONDS
            ));
        }
        Ok(())
    }

    fn next_run_at(&self, home: &ProfileHome) -> Result<String, String> {
        match self.kind {
            ScheduleKind::Once => {
                self.reject_past_oneshot()?;
                let run_at = self
                    .run_at
                    .as_ref()
                    .ok_or_else(|| "one-shot schedule has no run time".to_owned())?;
                Ok(run_at.formatted.clone())
            }
            ScheduleKind::Interval => {
                let minutes = self
                    .minutes
                    .ok_or_else(|| "interval schedule has no minute count".to_owned())?;
                let duration = ChronoDuration::try_minutes(minutes)
                    .ok_or_else(|| "interval is too large".to_owned())?;
                let next = Utc::now()
                    .checked_add_signed(duration)
                    .ok_or_else(|| "interval is too large".to_owned())?;
                Ok(profile_zone(home).format_iso(next))
            }
        }
    }
}

fn parse_schedule(
    schedule: &str,
    naive_zone: &Zone,
    profile_zone: &Zone,
) -> Result<ParsedSchedule, String> {
    let schedule = schedule.trim();
    let original = schedule;
    let lower = schedule.to_ascii_lowercase();
    let is_every = lower.starts_with("every ");
    let rest = if is_every {
        schedule[6..].trim()
    } else {
        schedule
    };

    if looks_like_natural_phrase(rest) {
        return Err(format!(
            "Invalid schedule '{original}'. {UNSUPPORTED_SCHEDULE_PREFIX}"
        ));
    }
    if is_every {
        let minutes = parse_duration(rest).map_err(|error| {
            if looks_like_natural_phrase(rest) {
                format!("Invalid schedule '{original}'. {UNSUPPORTED_SCHEDULE_PREFIX}")
            } else {
                error
            }
        })?;
        return Ok(interval_schedule(minutes));
    }

    let parts = schedule.split_whitespace().collect::<Vec<_>>();
    if parts.len() >= 5 && parts.iter().take(5).all(|part| is_cron_field(part)) {
        return Err(format!(
            "Invalid schedule '{original}'. {UNSUPPORTED_SCHEDULE_PREFIX}"
        ));
    }

    if schedule.contains('T') || looks_like_date_prefix(schedule) {
        return parse_iso_schedule(schedule, naive_zone)
            .map_err(|error| format!("Invalid timestamp '{schedule}': {error}"));
    }

    if lower.starts_with("in ") {
        let duration = schedule[3..].trim();
        let minutes = parse_duration(duration).map_err(|_| {
            format!("Invalid duration '{duration}' after 'in '. Use e.g. 'in 30m', 'in 2h'.")
        })?;
        let duration_clock = ChronoDuration::try_minutes(minutes)
            .ok_or_else(|| format!("Invalid duration '{duration}' after 'in '."))?;
        let instant = Utc::now()
            .checked_add_signed(duration_clock)
            .ok_or_else(|| format!("Invalid duration '{duration}' after 'in '."))?;
        let formatted = profile_zone.format_iso(instant);
        return Ok(ParsedSchedule {
            kind: ScheduleKind::Once,
            minutes: None,
            display: format!("once in {duration}"),
            run_at: Some(ParsedInstant {
                instant,
                display: profile_zone.format_display(instant),
                formatted,
            }),
        });
    }

    if let Ok(minutes) = parse_duration(schedule) {
        return Ok(interval_schedule(minutes));
    }

    Err(format!(
        "Invalid schedule '{original}'. {INVALID_SCHEDULE_MESSAGE}"
    ))
}

fn interval_schedule(minutes: i64) -> ParsedSchedule {
    ParsedSchedule {
        kind: ScheduleKind::Interval,
        minutes: Some(minutes),
        run_at: None,
        display: format!("every {minutes}m"),
    }
}

fn parse_iso_schedule(schedule: &str, zone: &Zone) -> Result<ParsedSchedule, String> {
    let parsed = parse_iso_instant(schedule, zone)?;
    Ok(ParsedSchedule {
        kind: ScheduleKind::Once,
        minutes: None,
        display: format!("once at {}", parsed.display),
        run_at: Some(parsed),
    })
}

fn parse_iso_instant(schedule: &str, zone: &Zone) -> Result<ParsedInstant, String> {
    if let Some(parsed) = parse_offset_datetime(schedule) {
        let formatted = parsed.to_rfc3339_opts(SecondsFormat::AutoSi, false);
        return Ok(ParsedInstant {
            instant: parsed.with_timezone(&Utc),
            display: parsed.format("%Y-%m-%d %H:%M").to_string(),
            formatted,
        });
    }
    if let Some(naive) = parse_naive_datetime(schedule) {
        let instant = zone.local_to_utc(naive)?;
        let formatted = zone.format_iso(instant);
        return Ok(ParsedInstant {
            instant,
            display: zone.format_display(instant),
            formatted,
        });
    }
    Err("input is not a recognized ISO-8601 timestamp".to_owned())
}

fn parse_offset_datetime(text: &str) -> Option<DateTime<chrono::FixedOffset>> {
    let normalized = normalize_offset_text(text);
    const FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M%:z",
    ];
    for format in FORMATS {
        if let Ok(parsed) = DateTime::parse_from_str(&normalized, format) {
            return Some(parsed);
        }
    }
    None
}

fn parse_naive_datetime(text: &str) -> Option<NaiveDateTime> {
    const FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ];
    for format in FORMATS {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed);
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
}

fn normalize_offset_text(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(prefix) = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix('z'))
    {
        return format!("{prefix}+00:00");
    }
    let bytes = trimmed.as_bytes();
    let mut position = None;
    for index in (11..bytes.len()).rev() {
        if bytes[index] == b'+' || bytes[index] == b'-' {
            position = Some(index);
            break;
        }
    }
    let Some(position) = position else {
        return trimmed.to_owned();
    };
    let (head, offset) = trimmed.split_at(position);
    let sign = &offset[..1];
    let mut digits = offset[1..].replace(':', "");
    match digits.len() {
        2 => digits.push_str(":00"),
        4 => digits.insert(2, ':'),
        _ => return trimmed.to_owned(),
    }
    format!("{head}{sign}{digits}")
}

fn parse_stored_iso(value: &str, zone: &Zone) -> Result<DateTime<Utc>, String> {
    parse_iso_instant(value, zone).map(|parsed| parsed.instant)
}

fn parse_duration(text: &str) -> Result<i64, String> {
    let text = text.trim().to_ascii_lowercase();
    let digit_end = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let digits = &text[..digit_end];
    let unit = text[digit_end..].trim_start();
    let value = if digits.is_empty() {
        1
    } else {
        digits
            .parse::<i64>()
            .map_err(|_| format!("Invalid duration: '{text}'."))?
    };
    let multiplier = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60,
        "d" | "day" | "days" => 1440,
        _ => {
            return Err(format!(
                "Invalid duration: '{text}'. Use format like '30m', '2h', '1d', \
                 or a bare unit like 'hour' (defaults to 1)."
            ))
        }
    };
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("Invalid duration: '{text}'."))
}

fn is_cron_field(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b',' | b'-' | b'/'))
}

fn looks_like_date_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn looks_like_natural_phrase(rest: &str) -> bool {
    const DAY_SPECS: &[&str] = &[
        "day", "daily", "everyday", "weekday", "weekdays", "weekend", "weekends",
    ];
    const WEEKDAYS: &[&str] = &[
        "sunday",
        "sun",
        "monday",
        "mon",
        "tuesday",
        "tue",
        "tues",
        "wednesday",
        "wed",
        "weds",
        "thursday",
        "thu",
        "thur",
        "thurs",
        "friday",
        "fri",
        "saturday",
        "sat",
    ];
    let first = rest
        .trim()
        .to_ascii_lowercase()
        .split(|character: char| character.is_whitespace() || character == ',')
        .next()
        .unwrap_or("")
        .to_owned();
    if DAY_SPECS.contains(&first.as_str()) {
        return true;
    }
    if !WEEKDAYS.contains(&first.as_str()) {
        return false;
    }
    // A weekday phrase only becomes a natural schedule when a clock time
    // follows it; "monday" alone is not an interval either, but the natural
    // path in the oracle also declines it.
    rest.to_ascii_lowercase()
        .split_whitespace()
        .skip(1)
        .any(|part| {
            part.contains(':')
                || part.ends_with("am")
                || part.ends_with("pm")
                || part == "noon"
                || part == "midnight"
        })
}

fn compute_next_run(home: &ProfileHome, job: &Map<String, Value>) -> Result<String, String> {
    let schedule = job
        .get("schedule")
        .and_then(Value::as_object)
        .ok_or_else(|| "job has no stored schedule".to_owned())?;
    let kind = schedule.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "once" => {
            let run_at = schedule
                .get("run_at")
                .and_then(Value::as_str)
                .ok_or_else(|| "one-shot schedule has no run_at".to_owned())?;
            let zone = zone_for_job(home, job);
            let instant = parse_stored_iso(run_at, &zone)?;
            if Utc::now().signed_duration_since(instant)
                > ChronoDuration::seconds(ONESHOT_GRACE_SECONDS)
            {
                return Err(format!(
                    "Requested one-shot time {run_at} is more than {ONESHOT_GRACE_SECONDS}s \
                     in the past and cannot be scheduled."
                ));
            }
            Ok(run_at.to_owned())
        }
        "interval" => {
            let minutes = schedule
                .get("minutes")
                .and_then(Value::as_i64)
                .ok_or_else(|| "interval schedule has no minutes".to_owned())?;
            let duration = ChronoDuration::try_minutes(minutes)
                .ok_or_else(|| "interval is too large".to_owned())?;
            let next = Utc::now()
                .checked_add_signed(duration)
                .ok_or_else(|| "interval is too large".to_owned())?;
            Ok(profile_zone(home).format_iso(next))
        }
        _ => Err(
            "this job's schedule kind is not supported by this offline candidate; \
             edit the schedule to an interval, one-shot delay, or ISO timestamp"
                .to_owned(),
        ),
    }
}
