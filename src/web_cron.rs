//! Cron job CRUD, run history, pause/resume/trigger/cancel and paused-draft routes.

use crate::cron::store;
use crate::cron::{RunRecord, Scheduler};
use crate::home::ProfileHome;
use crate::web_common::{detail, json_body, profile_for, random_hex, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

fn drafts_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("cron").join("paused_drafts")
}

fn job_id(job: &Map<String, Value>) -> &str {
    job.get("id").and_then(Value::as_str).unwrap_or("")
}

fn job_value_with_latest(
    _home: &ProfileHome,
    job: &Map<String, Value>,
    latest: Option<&RunRecord>,
) -> Value {
    let mut value = Value::Object(job.clone());
    if let Some(object) = value.as_object_mut() {
        object
            .entry("schedule_display".to_owned())
            .or_insert(Value::Null);
        object.insert(
            "latest_execution".to_owned(),
            latest.map(execution_value).unwrap_or(Value::Null),
        );
        object
            .entry("live_execution".to_owned())
            .or_insert(Value::Null);
    }
    value
}

fn job_value(home: &ProfileHome, job: &Map<String, Value>, records: &[RunRecord]) -> Value {
    let id = job_id(job);
    let latest = records.iter().rev().find(|record| record.job_id == id);
    job_value_with_latest(home, job, latest)
}

fn execution_value(record: &RunRecord) -> Value {
    json!({
        "id": record.execution_id,
        "status": record.status.as_str(),
        "claimed_at": record.started_at,
        "delivery_outcome": if record.silent { "silent" } else { "delivered" },
        "error": record.error,
    })
}

fn run_value(record: &RunRecord) -> Value {
    json!({
        "job_id": record.job_id,
        "job_name": record.job_name,
        "execution_id": record.execution_id,
        "trigger": record.trigger.as_str(),
        "status": record.status.as_str(),
        "started_at": record.started_at,
        "ended_at": record.ended_at,
        "exit_code": record.exit_code,
        "error": record.error,
        "silent": record.silent,
        "delivery_kind": record.delivery_kind,
    })
}

fn read_records(home: &ProfileHome) -> Vec<RunRecord> {
    crate::cron::store::read_executions(home).unwrap_or_default()
}

fn schedule_value(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Accept the common forms the desktop sends; the store keeps the raw expression and display.
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("every ") {
        let text = rest.trim();
        if let Some(minutes) = interval_minutes(text) {
            return Some(json!({
                "kind": "interval",
                "minutes": minutes,
                "expr": trimmed,
                "display": trimmed,
            }));
        }
    } else if let Some(minutes) = interval_minutes(&lower) {
        return Some(json!({
            "kind": "interval",
            "minutes": minutes,
            "expr": trimmed,
            "display": trimmed,
        }));
    }
    if lower.starts_with("in ") {
        return Some(json!({
            "kind": "once",
            "expr": trimmed,
            "display": trimmed,
        }));
    }
    Some(json!({
        "kind": if trimmed.split_whitespace().count() == 5 { "cron" } else { "cron" },
        "expr": trimmed,
        "display": trimmed,
    }))
}

fn interval_minutes(text: &str) -> Option<i64> {
    let text = text.trim();
    if text == "hour" || text == "hourly" || text == "1h" || text == "60m" {
        return Some(60);
    }
    let mut chars = text.chars();
    let number: String = chars.by_ref().take_while(|c| c.is_ascii_digit()).collect();
    let unit: String = chars.as_str().trim().to_owned();
    let value: i64 = number.parse().ok()?;
    if value <= 0 {
        return None;
    }
    match unit.as_str() {
        "m" | "min" | "mins" | "minute" | "minutes" => Some(value),
        "h" | "hr" | "hrs" | "hour" | "hours" => value.checked_mul(60),
        "d" | "day" | "days" => value.checked_mul(1440),
        _ => None,
    }
}

fn new_job(
    profile: &str,
    body: &Value,
    existing: &[Map<String, Value>],
) -> Result<Map<String, Value>, String> {
    let schedule_raw = body
        .get("schedule")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let schedule = schedule_value(schedule_raw).ok_or_else(|| "schedule is required".to_owned())?;
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let skills: Vec<String> = body
        .get("skills")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let script = body
        .get("script")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let no_agent = body
        .get("no_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if no_agent && script.is_none() {
        return Err("script is required when no_agent is true".to_owned());
    }
    if !no_agent && prompt.is_empty() && skills.is_empty() && script.is_none() {
        return Err("prompt is required".to_owned());
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let preview: String = prompt.chars().take(48).collect();
            if preview.is_empty() {
                "Cron job".to_owned()
            } else {
                preview
            }
        });
    let id = format!("job_{}", random_hex(6));
    let now = crate::web_common::now_secs();
    let _ = existing;
    let repeat = body
        .get("repeat")
        .and_then(Value::as_i64)
        .map(|times| json!({"times": times, "completed": 0}))
        .unwrap_or_else(|| json!({"times": null, "completed": 0}));
    let enabled = !body.get("paused").and_then(Value::as_bool).unwrap_or(false);
    let mut job = Map::new();
    job.insert("id".to_owned(), json!(id));
    job.insert("name".to_owned(), json!(name));
    job.insert("prompt".to_owned(), json!(prompt));
    job.insert("skills".to_owned(), json!(skills));
    job.insert(
        "skill".to_owned(),
        body.get("skills")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .cloned()
            .unwrap_or(Value::Null),
    );
    job.insert(
        "model".to_owned(),
        body.get("model").cloned().unwrap_or(Value::Null),
    );
    job.insert(
        "provider".to_owned(),
        body.get("provider").cloned().unwrap_or(Value::Null),
    );
    job.insert(
        "base_url".to_owned(),
        body.get("base_url").cloned().unwrap_or(Value::Null),
    );
    job.insert(
        "script".to_owned(),
        script.map_or(Value::Null, |value| json!(value)),
    );
    job.insert("no_agent".to_owned(), json!(no_agent));
    job.insert(
        "deliver".to_owned(),
        json!(body
            .get("deliver")
            .and_then(Value::as_str)
            .unwrap_or("local")),
    );
    job.insert(
        "context_from".to_owned(),
        body.get("context_from").cloned().unwrap_or(Value::Null),
    );
    job.insert("schedule".to_owned(), schedule);
    job.insert("schedule_display".to_owned(), json!(schedule_raw));
    job.insert("repeat".to_owned(), repeat);
    job.insert("enabled".to_owned(), json!(enabled));
    job.insert(
        "state".to_owned(),
        json!(if enabled { "scheduled" } else { "paused" }),
    );
    job.insert("profile".to_owned(), json!(profile));
    job.insert("created_at".to_owned(), json!(now));
    job.insert("next_run_at".to_owned(), Value::Null);
    job.insert("last_run_at".to_owned(), Value::Null);
    job.insert("last_status".to_owned(), Value::Null);
    job.insert("last_error".to_owned(), Value::Null);
    job.insert("last_delivery_error".to_owned(), Value::Null);
    job.insert("failure_streak".to_owned(), json!(0));
    job.insert(
        "paused_at".to_owned(),
        if enabled { Value::Null } else { json!(now) },
    );
    job.insert("paused_reason".to_owned(), Value::Null);
    for key in [
        "catch_up",
        "timezone",
        "workdir",
        "enabled_toolsets",
        "jitter_seconds",
    ] {
        if let Some(value) = body.get(key) {
            if !value.is_null() {
                job.insert(key.to_owned(), value.clone());
            }
        }
    }
    Ok(job)
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/cron/") {
        return None;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return Some(response),
    };
    let rest = &path["/api/cron/".len()..];
    match rest {
        "delivery-targets" => Some(delivery_targets(request, &profile)),
        _ if rest.starts_with("delivery-targets/") => Some(delivery_target_route(
            request,
            &profile,
            &rest["delivery-targets/".len()..],
        )),
        "blueprints" => Some(blueprints(request)),
        "blueprints/instantiate" => Some(instantiate_blueprint(request, &profile)),
        "fire" => Some(fire(request, &profile)),
        _ if rest == "jobs" => Some(jobs_root(request, &profile)),
        _ if rest.starts_with("jobs/") => {
            let tail = &rest["jobs/".len()..];
            Some(job_route(request, &profile, tail))
        }
        _ => None,
    }
}

fn delivery_target_rows(profile: &ProfileHome) -> Vec<Value> {
    let mut rows = vec![json!({
        "id": "local",
        "name": "Local",
        "home_env_var": null,
        "home_target_set": true,
    })];
    if let Some(custom) = crate::web_common::config_file(profile)
        .get("cron")
        .and_then(|cron| cron.get("delivery_targets"))
        .and_then(Value::as_object)
    {
        let mut entries: Vec<(&String, &Value)> = custom.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (id, target) in entries {
            if id == "local" {
                continue;
            }
            let name = target
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(id.as_str());
            rows.push(json!({
                "id": id,
                "name": name,
                "home_env_var": target.get("home_env_var").cloned().unwrap_or(Value::Null),
                "home_target_set": target
                    .get("home_target_set")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            }));
        }
    }
    rows
}

fn delivery_targets(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(200, &json!({"targets": delivery_target_rows(profile)}))
}

fn delivery_target_route(request: &Request, profile: &ProfileHome, id: &str) -> Response {
    let id = id.trim();
    if id.is_empty() || id.contains('/') || id.contains("..") {
        return detail(404, "Unknown delivery target");
    }
    match request.method.as_str() {
        "GET" | "HEAD" => match delivery_target_rows(profile)
            .into_iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
        {
            Some(target) => Response::json(200, &json!({"target": target})),
            None => detail(404, format!("Unknown delivery target: {id}")),
        },
        "PUT" | "POST" => {
            if id == "local" {
                return detail(
                    400,
                    "The local delivery target is built in and cannot be edited.",
                );
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(name) = body
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return detail(400, "name is required");
            };
            let mut target = Map::new();
            target.insert("name".to_owned(), json!(name));
            if let Some(value) = body.get("home_env_var") {
                target.insert("home_env_var".to_owned(), value.clone());
            }
            if let Some(value) = body.get("home_target_set").and_then(Value::as_bool) {
                target.insert("home_target_set".to_owned(), json!(value));
            }
            let key = format!("cron.delivery_targets.{id}");
            if let Err(error) = crate::web_common::config_set(profile, &key, Value::Object(target))
            {
                return detail(500, error);
            }
            Response::json(200, &json!({"ok": true, "id": id, "name": name}))
        }
        "DELETE" => {
            if id == "local" {
                return detail(
                    400,
                    "The local delivery target is built in and cannot be removed.",
                );
            }
            let exists = delivery_target_rows(profile)
                .iter()
                .any(|row| row.get("id").and_then(Value::as_str) == Some(id));
            if !exists {
                return detail(404, format!("Unknown delivery target: {id}"));
            }
            let key = format!("cron.delivery_targets.{id}");
            if let Err(error) = crate::web_common::config_unset(profile, &key) {
                return detail(500, error);
            }
            Response::json(200, &json!({"ok": true, "id": id}))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn blueprints(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(200, &json!({"blueprints": []}))
}

fn instantiate_blueprint(request: &Request, _home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let key = body.get("key").and_then(Value::as_str).unwrap_or("");
    if key.is_empty() {
        return detail(400, "key is required");
    }
    detail(404, format!("Unknown blueprint: {key}"))
}

fn fire(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(id) = body.get("job_id").and_then(Value::as_str) else {
        return detail(400, "job_id is required");
    };
    let scheduler = Scheduler::new(home.clone());
    match scheduler.run_now(id, body.get("prompt").and_then(Value::as_str)) {
        Ok(_) => Response::json(200, &json!({"ok": true, "job_id": id})),
        Err(error) => detail(400, error.to_string()),
    }
}

fn jobs_root(request: &Request, home: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let jobs = match store::read_jobs(home) {
                Ok(jobs) => jobs,
                Err(error) => return detail(500, error.to_string()),
            };
            let records = read_records(home);
            let mut latest_by_job: HashMap<&str, &RunRecord> = HashMap::new();
            for record in &records {
                latest_by_job.insert(record.job_id.as_str(), record);
            }
            let values: Vec<Value> = jobs
                .iter()
                .map(|job| {
                    job_value_with_latest(home, job, latest_by_job.get(job_id(job)).copied())
                })
                .collect();
            Response::json(200, &Value::Array(values))
        }
        "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let _guard = match store::store_guard(home) {
                Ok(guard) => guard,
                Err(error) => return detail(500, error.to_string()),
            };
            let mut jobs = match store::read_jobs(home) {
                Ok(jobs) => jobs,
                Err(error) => return detail(500, error.to_string()),
            };
            let job = match new_job(&home.name, &body, &jobs) {
                Ok(job) => job,
                Err(error) => return detail(400, error),
            };
            jobs.push(job.clone());
            if let Err(error) = store::save_jobs(home, &jobs) {
                return detail(500, error.to_string());
            }
            Response::json(200, &job_value(home, &job, &[]))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn job_route(request: &Request, home: &ProfileHome, tail: &str) -> Response {
    if let Some(draft_id) = tail.strip_prefix("paused/") {
        return paused_draft(request, home, draft_id);
    }
    let parts: Vec<&str> = tail.split('/').collect();
    let id = parts.first().copied().unwrap_or("");
    if id.is_empty() {
        return detail(404, "not found");
    }
    let action = parts.get(1).copied().unwrap_or("");
    if parts.len() > 2 {
        return detail(404, "not found");
    }
    match action {
        "" => match request.method.as_str() {
            "GET" | "HEAD" => get_job(request, home, id),
            "PUT" | "PATCH" => update_job(request, home, id),
            "DELETE" => delete_job(request, home, id),
            _ => detail(405, "Method Not Allowed"),
        },
        "runs" => match request.method.as_str() {
            "GET" | "HEAD" => job_runs(request, home, id),
            _ => detail(405, "Method Not Allowed"),
        },
        "pause" => mutation(request, home, id, "pause"),
        "resume" => mutation(request, home, id, "resume"),
        "trigger" => mutation(request, home, id, "trigger"),
        "cancel" => mutation(request, home, id, "cancel"),
        _ => detail(404, "not found"),
    }
}

fn get_job(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let jobs = match store::read_jobs(home) {
        Ok(jobs) => jobs,
        Err(error) => return detail(500, error.to_string()),
    };
    let Some(job) = jobs.iter().find(|job| job_id(job) == id) else {
        return detail(404, format!("Cron job '{id}' not found."));
    };
    Response::json(200, &job_value(home, job, &read_records(home)))
}

fn update_job(request: &Request, home: &ProfileHome, id: &str) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let updates = body.get("updates").cloned().unwrap_or(body);
    let Some(updates) = updates.as_object() else {
        return detail(400, "updates must be an object");
    };
    let _guard = match store::store_guard(home) {
        Ok(guard) => guard,
        Err(error) => return detail(500, error.to_string()),
    };
    let mut jobs = match store::read_jobs(home) {
        Ok(jobs) => jobs,
        Err(error) => return detail(500, error.to_string()),
    };
    let Some(index) = jobs.iter().position(|job| job_id(job) == id) else {
        return detail(404, format!("Cron job '{id}' not found."));
    };
    let job = &mut jobs[index];
    for key in [
        "name",
        "prompt",
        "model",
        "provider",
        "deliver",
        "skills",
        "script",
        "catch_up",
        "context_from",
        "enabled_toolsets",
        "workdir",
        "timezone",
        "jitter_seconds",
        "repeat",
        "paused_reason",
    ] {
        if let Some(value) = updates.get(key) {
            if key == "skills" {
                job.insert(
                    "skill".to_owned(),
                    value
                        .as_array()
                        .and_then(|items| items.first())
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            job.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(enabled) = updates.get("enabled").and_then(Value::as_bool) {
        job.insert("enabled".to_owned(), json!(enabled));
        job.insert(
            "state".to_owned(),
            json!(if enabled { "scheduled" } else { "paused" }),
        );
        if !enabled {
            job.insert("paused_at".to_owned(), json!(crate::web_common::now_secs()));
        }
    }
    if let Some(schedule) = updates.get("schedule").and_then(Value::as_str) {
        match schedule_value(schedule) {
            Some(value) => {
                job.insert("schedule".to_owned(), value);
                job.insert("schedule_display".to_owned(), json!(schedule));
            }
            None => return detail(400, "schedule is required"),
        }
    }
    let updated = job.clone();
    if let Err(error) = store::save_jobs(home, &jobs) {
        return detail(500, error.to_string());
    }
    Response::json(200, &job_value(home, &updated, &read_records(home)))
}

fn delete_job(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["DELETE"]) {
        return response;
    }
    let _guard = match store::store_guard(home) {
        Ok(guard) => guard,
        Err(error) => return detail(500, error.to_string()),
    };
    let mut jobs = match store::read_jobs(home) {
        Ok(jobs) => jobs,
        Err(error) => return detail(500, error.to_string()),
    };
    let Some(index) = jobs.iter().position(|job| job_id(job) == id) else {
        return detail(404, format!("Cron job '{id}' not found."));
    };
    jobs.remove(index);
    if let Err(error) = store::save_jobs(home, &jobs) {
        return detail(500, error.to_string());
    }
    Response::json(200, &json!({"ok": true, "job_id": id}))
}

fn job_runs(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let jobs = match store::read_jobs(home) {
        Ok(jobs) => jobs,
        Err(error) => return detail(500, error.to_string()),
    };
    if !jobs.iter().any(|job| job_id(job) == id) {
        return detail(404, format!("Cron job '{id}' not found."));
    }
    let limit = request
        .query_param("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(20)
        .min(500);
    let mut records: Vec<RunRecord> = read_records(home)
        .into_iter()
        .rev()
        .filter(|record| record.job_id == id)
        .take(limit)
        .collect();
    records.reverse();
    let runs: Vec<Value> = records.iter().map(run_value).collect();
    Response::json(200, &json!({"runs": runs}))
}

fn mutation(request: &Request, home: &ProfileHome, id: &str, action: &str) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    if action == "trigger" {
        let scheduler = Scheduler::new(home.clone());
        return match scheduler.run_now(id, None) {
            Ok(_) => match store::read_jobs(home)
                .ok()
                .and_then(|jobs| jobs.into_iter().find(|job| job_id(job) == id))
            {
                Some(job) => Response::json(200, &job_value(home, &job, &read_records(home))),
                None => detail(404, format!("Cron job '{id}' not found.")),
            },
            Err(error) => detail(400, error.to_string()),
        };
    }
    if action == "cancel" {
        let scheduler = Scheduler::new(home.clone());
        return match scheduler.cancel(id) {
            Ok(outcome) => Response::json(
                200,
                &json!({
                    "cancelled": outcome.cancelled,
                    "detail": outcome.detail,
                    "execution_id": outcome.execution_id,
                    "job_id": id,
                }),
            ),
            Err(error) => detail(400, error.to_string()),
        };
    }
    let _guard = match store::store_guard(home) {
        Ok(guard) => guard,
        Err(error) => return detail(500, error.to_string()),
    };
    let mut jobs = match store::read_jobs(home) {
        Ok(jobs) => jobs,
        Err(error) => return detail(500, error.to_string()),
    };
    let Some(index) = jobs.iter().position(|job| job_id(job) == id) else {
        return detail(404, format!("Cron job '{id}' not found."));
    };
    let now = crate::web_common::now_secs();
    if action == "pause" {
        let job = &mut jobs[index];
        job.insert("enabled".to_owned(), json!(false));
        job.insert("state".to_owned(), json!("paused"));
        job.insert("paused_at".to_owned(), json!(now));
        job.insert("next_run_at".to_owned(), Value::Null);
    } else if action == "resume" {
        let job = &mut jobs[index];
        job.insert("enabled".to_owned(), json!(true));
        job.insert("state".to_owned(), json!("scheduled"));
        job.insert("paused_at".to_owned(), Value::Null);
        job.insert("paused_reason".to_owned(), Value::Null);
    }
    let updated = jobs[index].clone();
    if let Err(error) = store::save_jobs(home, &jobs) {
        return detail(500, error.to_string());
    }
    Response::json(200, &job_value(home, &updated, &read_records(home)))
}

fn paused_draft(request: &Request, home: &ProfileHome, draft_id: &str) -> Response {
    if draft_id.is_empty() || draft_id.contains('/') || draft_id.contains("..") {
        return detail(400, "invalid draft id");
    }
    let path = drafts_dir(home).join(format!("{draft_id}.json"));
    match request.method.as_str() {
        "GET" | "HEAD" => {
            if !path.is_file() {
                return detail(404, "Paused draft not found");
            }
            Response::json(200, &json!({"install_id": draft_id, "profile": home.name}))
        }
        "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let _guard = match store::store_guard(home) {
                Ok(guard) => guard,
                Err(error) => return detail(500, error.to_string()),
            };
            let mut jobs = match store::read_jobs(home) {
                Ok(jobs) => jobs,
                Err(error) => return detail(500, error.to_string()),
            };
            let mut body = body;
            if let Some(object) = body.as_object_mut() {
                object.insert("paused".to_owned(), json!(false));
            }
            let job = match new_job(&home.name, &body, &jobs) {
                Ok(job) => job,
                Err(error) => return detail(400, error),
            };
            jobs.push(job.clone());
            if let Err(error) = store::save_jobs(home, &jobs) {
                return detail(500, error.to_string());
            }
            let _ = fs::remove_file(&path);
            Response::json(200, &job_value(home, &job, &[]))
        }
        "DELETE" => {
            let _ = fs::remove_file(&path);
            Response::json(200, &json!({"ok": true}))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}
