//! Read-only dashboard panels and the server-rendered HTML shell.
//!
//! Every panel is a [`PanelData`]: stable columns, pre-formatted rows, a one-line summary and
//! explicit `total` / `truncated` accounting. The renderer never reaches a store, so panel data
//! is testable without HTML. Builders read the same production stores the CLI uses:
//!
//! * sessions and the token/cost ledger — the profile's `state.db` (read-only);
//! * cron — `cron/jobs.json` and `cron/executions.json` through the cron store;
//! * kanban — the profile's `kanban.db` (read-only, one board per profile in this port);
//! * memory — `memories/MEMORY.md` / `memories/USER.md` with the memory tool's entry rules
//!   and char budgets;
//! * profiles — `<root>/profiles/*` plus the default profile at the root;
//! * status — build version, profile, this server's uptime, and the gateway's published
//!   `gateway.ready.json` state.
//!
//! Timestamps are rendered in the profile timezone (config `timezone`, overridable with
//! `HERMES_TIMEZONE`) through the same [`crate::cron::profile_zone`] resolution the scheduler
//! uses. Nothing here writes: absent stores are empty panels, and a store that cannot be
//! trusted (symlink, oversized file) is an error rather than a partial read.

use crate::cron;
use crate::error::AppError;
use crate::home::{validate_profile_name, ProfileHome};
use chrono::{DateTime, Local, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default rows per panel.
pub const DEFAULT_PANEL_LIMIT: usize = 50;
/// Upper bound accepted for a panel limit.
pub const MAX_PANEL_LIMIT: usize = 500;
/// Built-in memory store char budget, mirroring the `memory` tool's `MEMORY.md` cap.
const MEMORY_CHAR_LIMIT: usize = 2200;
/// Built-in user store char budget, mirroring the `memory` tool's `USER.md` cap.
const USER_CHAR_LIMIT: usize = 1375;
/// Entry delimiter shared with the `memory` tool's on-disk stores.
const MEMORY_ENTRY_DELIMITER: &str = "\n§\n";
const MAX_MEMORY_STORE_BYTES: u64 = 1_048_576;
const MAX_GATEWAY_READINESS_BYTES: u64 = 64 * 1024;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// How a panel renders instants. Production resolves the profile timezone; tests pin UTC or an
/// IANA zone without touching process-global environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeDisplay {
    Utc,
    Local,
    Named(Tz),
}

impl TimeDisplay {
    /// Resolve the profile timezone exactly as the cron scheduler does.
    pub fn for_home(home: &ProfileHome) -> Self {
        match cron::profile_zone(home) {
            cron::Zone::Named(zone) => Self::Named(zone),
            cron::Zone::Local => Self::Local,
        }
    }

    /// The zone's own label, for panel headers and summaries.
    pub fn label(&self) -> String {
        match self {
            Self::Utc => "UTC".to_owned(),
            Self::Local => format!("local ({})", Local::now().offset()),
            Self::Named(zone) => zone.name().to_owned(),
        }
    }

    /// `YYYY-MM-DD HH:MM:SS <zone>` in this display zone.
    pub fn format_unix(&self, seconds: i64) -> String {
        match DateTime::<Utc>::from_timestamp(seconds, 0) {
            Some(instant) => self.format_instant(instant),
            None => seconds.to_string(),
        }
    }

    /// Format an RFC-3339 instant, or leave unparseable input untouched.
    pub fn format_rfc3339(&self, text: &str) -> String {
        match DateTime::parse_from_rfc3339(text) {
            Ok(instant) => self.format_instant(instant.with_timezone(&Utc)),
            Err(_) => text.to_owned(),
        }
    }

    fn format_instant(&self, instant: DateTime<Utc>) -> String {
        const FORMAT: &str = "%Y-%m-%d %H:%M:%S %Z";
        match self {
            Self::Utc => instant.format(FORMAT).to_string(),
            Self::Local => instant.with_timezone(&Local).format(FORMAT).to_string(),
            Self::Named(zone) => instant.with_timezone(zone).format(FORMAT).to_string(),
        }
    }
}

/// Inputs shared by every builder. `limit` is clamped to `1..=MAX_PANEL_LIMIT`.
#[derive(Clone, Debug)]
pub struct PanelOptions {
    pub limit: usize,
    /// Seconds since the Unix epoch; fixed in tests.
    pub now: i64,
    /// This dashboard server's uptime.
    pub uptime_seconds: u64,
    pub time: TimeDisplay,
}

impl Default for PanelOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_PANEL_LIMIT,
            now: now_seconds(),
            uptime_seconds: 0,
            time: TimeDisplay::Utc,
        }
    }
}

impl PanelOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Profile timezone and current clock; `uptime_seconds` stays zero for callers that do not
    /// own a process clock.
    pub fn for_home(home: &ProfileHome) -> Self {
        Self {
            time: TimeDisplay::for_home(home),
            ..Self::default()
        }
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.clamp(1, MAX_PANEL_LIMIT);
        self
    }

    pub fn with_uptime(mut self, seconds: u64) -> Self {
        self.uptime_seconds = seconds;
        self
    }

    fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_PANEL_LIMIT)
    }
}

/// One rendered panel. The renderer only reads these fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PanelData {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total: usize,
    pub limit: usize,
    pub truncated: bool,
    pub empty: String,
}

impl PanelData {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: &str,
        title: &str,
        summary: String,
        columns: &[&str],
        rows: Vec<Vec<String>>,
        total: usize,
        limit: usize,
        empty: &str,
    ) -> Self {
        let total = total.max(rows.len());
        Self {
            id: id.to_owned(),
            title: title.to_owned(),
            summary,
            columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            truncated: rows.len() < total,
            rows,
            total,
            limit,
            empty: empty.to_owned(),
        }
    }
}

/// Build one panel by route id. `None` means the id is not a dashboard panel.
pub fn panel(
    id: &str,
    home: &ProfileHome,
    options: &PanelOptions,
) -> Result<Option<PanelData>, AppError> {
    let panel = match id {
        "status" => status_panel(home, options)?,
        "sessions" => sessions_panel(home, options)?,
        "usage" => usage_panel(home, options)?,
        "cron" => cron_panel(home, options)?,
        "kanban" => kanban_panel(home, options)?,
        "memory" => memory_panel(home, options)?,
        "profiles" => profiles_panel(home, options)?,
        _ => return Ok(None),
    };
    Ok(Some(panel))
}

/// Every panel, in the order the HTML shell shows them.
pub fn all_panels(home: &ProfileHome, options: &PanelOptions) -> Result<Vec<PanelData>, AppError> {
    Ok(vec![
        status_panel(home, options)?,
        sessions_panel(home, options)?,
        usage_panel(home, options)?,
        cron_panel(home, options)?,
        kanban_panel(home, options)?,
        memory_panel(home, options)?,
        profiles_panel(home, options)?,
    ])
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

fn status_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let (gateway, instance) = gateway_state(home);
    let mut rows = vec![
        row(&["version", crate::operations::build_version()]),
        row(&["profile", &home.name]),
        row(&["uptime", &human_uptime(options.uptime_seconds)]),
        row(&["timezone", &options.time.label()]),
        row(&["gateway", &gateway]),
        row(&["gateway instance", &instance]),
    ];
    rows.truncate(options.effective_limit());
    Ok(PanelData::new(
        "status",
        "Status",
        format!(
            "Hermes {} on profile {} · gateway {}",
            crate::operations::build_version(),
            home.name,
            gateway
        ),
        &["field", "value"],
        rows,
        6,
        options.effective_limit(),
        "Status is unavailable.",
    ))
}

/// The gateway's published readiness document (`gateway.ready.json` under the profile home) is
/// the only liveness signal this read-only surface has; the file is written on bind and removed
/// on shutdown. A present-but-unreadable document is reported as such, never as healthy.
fn gateway_state(home: &ProfileHome) -> (String, String) {
    let path = home.home.join("gateway.ready.json");
    match read_optional_text(&path, MAX_GATEWAY_READINESS_BYTES) {
        Ok(None) => ("stopped".to_owned(), DASH.to_owned()),
        Ok(Some(text)) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) => {
                let state = value
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("ready")
                    .to_owned();
                let instance = value
                    .get("instance_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|instance| !instance.is_empty())
                    .unwrap_or(DASH)
                    .to_owned();
                (state, instance)
            }
            Err(_) => ("unreadable".to_owned(), DASH.to_owned()),
        },
        Err(_) => ("unreadable".to_owned(), DASH.to_owned()),
    }
}

fn human_uptime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 || !parts.is_empty() {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 || !parts.is_empty() {
        parts.push(format!("{minutes}m"));
    }
    parts.push(format!("{seconds}s"));
    parts.join(" ")
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

fn sessions_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let limit = options.effective_limit();
    let columns = &[
        "session",
        "title",
        "model",
        "messages",
        "started",
        "last active",
        "state",
    ];
    let Some(connection) = open_read_only(&home.state_path())? else {
        return Ok(empty_panel(
            "sessions",
            "Sessions",
            columns,
            limit,
            "No sessions recorded yet.",
        ));
    };
    if !table_exists(&connection, "sessions")? || !table_exists(&connection, "messages")? {
        return Ok(empty_panel(
            "sessions",
            "Sessions",
            columns,
            limit,
            "No sessions recorded yet.",
        ));
    }
    let (total, messages): (i64, i64) = connection.query_row(
        "SELECT COUNT(*), (SELECT COUNT(*) FROM messages) FROM sessions",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let total = nonnegative(total);

    let mut statement = connection.prepare(
        "SELECT s.id, s.title, s.model,
                (SELECT COUNT(*) FROM messages AS m WHERE m.session_id = s.id),
                s.started_at,
                CASE WHEN (SELECT MAX(m.created_at) FROM messages AS m
                           WHERE m.session_id = s.id) > s.started_at
                     THEN (SELECT MAX(m.created_at) FROM messages AS m
                           WHERE m.session_id = s.id)
                     ELSE s.started_at END AS last_active,
                s.ended_at, s.end_reason
         FROM sessions AS s
         ORDER BY last_active DESC, s.started_at DESC, s.id DESC
         LIMIT ?1",
    )?;
    let mut rows = Vec::new();
    let mut query = statement.query([limit as i64])?;
    while let Some(row) = query.next()? {
        let started_at: i64 = row.get(4)?;
        let last_active: i64 = row.get(5)?;
        let ended_at: Option<i64> = row.get(6)?;
        let end_reason: Option<String> = row.get(7)?;
        let state = match ended_at {
            Some(_) => end_reason.unwrap_or_else(|| "ended".to_owned()),
            None => "open".to_owned(),
        };
        rows.push(vec![
            row.get::<_, String>(0)?,
            title_or_placeholder(row.get::<_, Option<String>>(1)?),
            row.get::<_, String>(2)?,
            grouped(nonnegative(row.get::<_, i64>(3)?)),
            options.time.format_unix(started_at),
            options.time.format_unix(last_active),
            state,
        ]);
    }
    let summary = format!(
        "{} sessions · {} messages",
        grouped(total),
        grouped(nonnegative(messages))
    );
    Ok(PanelData::new(
        "sessions",
        "Sessions",
        summary,
        columns,
        rows,
        total as usize,
        limit,
        "No sessions recorded yet.",
    ))
}

// ---------------------------------------------------------------------------
// Usage
// ---------------------------------------------------------------------------

fn usage_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let limit = options.effective_limit();
    let columns = &[
        "session",
        "title",
        "calls",
        "input tokens",
        "output tokens",
        "total tokens",
        "cost",
    ];
    let Some(connection) = open_read_only(&home.state_path())? else {
        return Ok(empty_panel(
            "usage",
            "Usage",
            columns,
            limit,
            "No metered calls yet.",
        ));
    };
    if !table_exists(&connection, "usage")? {
        return Ok(empty_panel(
            "usage",
            "Usage",
            columns,
            limit,
            "No metered calls yet.",
        ));
    }
    let (total, prompt, completion, cost, calls, unpriced): (i64, i64, i64, f64, i64, i64) =
        connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(prompt_tokens), 0),
                    COALESCE(SUM(completion_tokens), 0), COALESCE(SUM(cost_usd), 0),
                    COALESCE(SUM(calls), 0), COALESCE(SUM(unpriced_calls), 0)
             FROM usage",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
    let total = nonnegative(total);
    let tokens = nonnegative(prompt).saturating_add(nonnegative(completion));
    let mut summary = format!(
        "{} metered sessions · {} tokens · {}",
        grouped(total),
        grouped(tokens),
        money(cost)
    );
    if nonnegative(unpriced) > 0 {
        let _ = write!(
            summary,
            " · {} unpriced calls",
            grouped(nonnegative(unpriced))
        );
    }
    if nonnegative(calls) == 0 {
        summary = "No metered calls yet.".to_owned();
    }

    let mut statement = connection.prepare(
        "SELECT u.session_id, s.title, u.calls, u.prompt_tokens, u.completion_tokens,
                u.cached_tokens, u.cache_creation_tokens, u.priced_calls,
                u.unpriced_calls, u.cost_usd, s.started_at
         FROM usage AS u
         LEFT JOIN sessions AS s ON s.id = u.session_id
         ORDER BY COALESCE(s.started_at, 0) DESC, u.session_id ASC
         LIMIT ?1",
    )?;
    let mut rows = Vec::new();
    let mut query = statement.query([limit as i64])?;
    while let Some(row) = query.next()? {
        let session_id: String = row.get(0)?;
        let title: Option<String> = row.get(1)?;
        let calls = nonnegative(row.get::<_, i64>(2)?);
        let prompt_tokens = nonnegative(row.get::<_, i64>(3)?);
        let completion_tokens = nonnegative(row.get::<_, i64>(4)?);
        let cached_tokens = nonnegative(row.get::<_, i64>(5)?);
        let cache_creation_tokens = nonnegative(row.get::<_, i64>(6)?);
        let priced_calls = nonnegative(row.get::<_, i64>(7)?);
        let unpriced_calls = nonnegative(row.get::<_, i64>(8)?);
        let cost_usd: f64 = row.get(9)?;
        let input_tokens = prompt_tokens
            .saturating_sub(cached_tokens)
            .saturating_sub(cache_creation_tokens);
        let row_total = prompt_tokens.saturating_add(completion_tokens);
        let cost = if calls > 0 && unpriced_calls == 0 && priced_calls > 0 && cost_usd.is_finite() {
            money(cost_usd)
        } else if unpriced_calls > 0 {
            "unpriced".to_owned()
        } else {
            DASH.to_owned()
        };
        rows.push(vec![
            session_id,
            title_or_placeholder(title),
            grouped(calls),
            grouped(input_tokens),
            grouped(completion_tokens),
            grouped(row_total),
            cost,
        ]);
    }

    Ok(PanelData::new(
        "usage",
        "Usage",
        summary,
        columns,
        rows,
        total as usize,
        limit,
        "No metered calls yet.",
    ))
}

// ---------------------------------------------------------------------------
// Cron
// ---------------------------------------------------------------------------

fn cron_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let limit = options.effective_limit();
    let columns = &[
        "job",
        "name",
        "schedule",
        "state",
        "next run",
        "last run",
        "last status",
    ];
    let jobs = cron_jobs(home)?;
    let runs = cron_runs(home)?;
    let zone = cron::profile_zone(home);

    // Newest run per job. ISO instants share an offset inside one ledger but are still parsed so
    // a reordered file cannot change the answer; execution id breaks ties deterministically.
    let mut latest: BTreeMap<&str, (i64, &cron::RunRecord)> = BTreeMap::new();
    for run in &runs {
        let started = parse_cron_instant(&run.started_at, &zone)
            .map(|instant| instant.timestamp())
            .unwrap_or(i64::MIN);
        match latest.get(run.job_id.as_str()) {
            Some((current, existing))
                if (*current, existing.execution_id.as_str())
                    >= (started, run.execution_id.as_str()) => {}
            _ => {
                latest.insert(run.job_id.as_str(), (started, run));
            }
        }
    }

    let mut ordered: Vec<(
        Option<DateTime<Utc>>,
        &serde_json::Map<String, serde_json::Value>,
    )> = jobs
        .iter()
        .map(|job| {
            let next = job
                .get("next_run_at")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .and_then(|value| parse_cron_instant(value, &cron::zone_for_job(home, job)));
            (next, job)
        })
        .collect();
    ordered.sort_by(|(left_next, left), (right_next, right)| {
        let next_order = match (left_next, right_next) {
            (Some(left), Some(right)) => left.cmp(right),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        next_order.then_with(|| job_text(left, "id").cmp(&job_text(right, "id")))
    });

    let mut rows = Vec::new();
    for (_, job) in &ordered {
        let id = job_text(job, "id");
        let next_run = job
            .get("next_run_at")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(|value| format_job_time(options.time, value, &cron::zone_for_job(home, job)))
            .unwrap_or_else(|| DASH.to_owned());
        let (last_run, last_status) = match latest.get(id.as_str()) {
            Some((_, run)) => (
                format_job_time(options.time, &run.started_at, &zone),
                run.status.as_str().to_owned(),
            ),
            None => (
                job.get("last_run_at")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| {
                        format_job_time(options.time, value, &cron::zone_for_job(home, job))
                    })
                    .unwrap_or_else(|| DASH.to_owned()),
                job.get("last_status")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(DASH)
                    .to_owned(),
            ),
        };
        rows.push(vec![
            id,
            job_text(job, "name"),
            schedule_display(job),
            job_state(job),
            next_run,
            last_run,
            last_status,
        ]);
    }

    let enabled = ordered
        .iter()
        .filter(|(_, job)| job_schedulable(job))
        .count();
    rows.truncate(limit);
    let summary = format!(
        "{} jobs · {} scheduled · {} runs · times in {}",
        grouped(ordered.len() as i64),
        grouped(enabled as i64),
        grouped(runs.len() as i64),
        options.time.label()
    );
    Ok(PanelData::new(
        "cron",
        "Cron",
        summary,
        columns,
        rows,
        ordered.len(),
        limit,
        "No cron jobs configured.",
    ))
}

fn cron_jobs(
    home: &ProfileHome,
) -> Result<Vec<serde_json::Map<String, serde_json::Value>>, AppError> {
    if fs::symlink_metadata(home.home.join("cron").join("jobs.json")).is_err() {
        return Ok(Vec::new());
    }
    cron::store::read_jobs(home)
        .map_err(|error| AppError::Gateway(format!("dashboard cron job store: {}", error.message)))
}

fn cron_runs(home: &ProfileHome) -> Result<Vec<cron::RunRecord>, AppError> {
    if fs::symlink_metadata(home.home.join("cron").join("executions.json")).is_err() {
        return Ok(Vec::new());
    }
    cron::store::read_executions_raw(home)
        .map_err(|message| AppError::Gateway(format!("dashboard cron run ledger: {message}")))
}

fn parse_cron_instant(value: &str, zone: &cron::Zone) -> Option<DateTime<Utc>> {
    cron::parse_stored_iso(value, zone).ok()
}

fn format_job_time(time: TimeDisplay, value: &str, zone: &cron::Zone) -> String {
    match parse_cron_instant(value, zone) {
        Some(instant) => time.format_unix(instant.timestamp()),
        None => time.format_rfc3339(value),
    }
}

fn job_text(job: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    job.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn schedule_display(job: &serde_json::Map<String, serde_json::Value>) -> String {
    let Some(schedule) = job.get("schedule").and_then(serde_json::Value::as_object) else {
        return DASH.to_owned();
    };
    if let Some(display) = schedule
        .get("display")
        .and_then(serde_json::Value::as_str)
        .filter(|display| !display.is_empty())
    {
        return display.to_owned();
    }
    match schedule
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
    {
        "interval" => match schedule.get("minutes").and_then(serde_json::Value::as_i64) {
            Some(minutes) => format!("every {minutes}m"),
            None => "interval".to_owned(),
        },
        "once" => schedule
            .get("run_at")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("once")
            .to_owned(),
        "cron" => schedule
            .get("expression")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("cron")
            .to_owned(),
        other if !other.is_empty() => other.to_owned(),
        _ => DASH.to_owned(),
    }
}

fn job_state(job: &serde_json::Map<String, serde_json::Value>) -> String {
    if let Some(state) = job
        .get("state")
        .and_then(serde_json::Value::as_str)
        .filter(|state| !state.is_empty())
    {
        return state.to_owned();
    }
    match job.get("enabled").and_then(serde_json::Value::as_bool) {
        Some(false) => "paused".to_owned(),
        _ => "scheduled".to_owned(),
    }
}

fn job_schedulable(job: &serde_json::Map<String, serde_json::Value>) -> bool {
    job.get("enabled").and_then(serde_json::Value::as_bool) != Some(false)
        && !matches!(job_state(job).as_str(), "paused" | "completed" | "error")
}

// ---------------------------------------------------------------------------
// Kanban
// ---------------------------------------------------------------------------

fn kanban_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let limit = options.effective_limit();
    let columns = &[
        "board",
        "card",
        "title",
        "status",
        "assignee",
        "priority",
        "created",
        "completed",
    ];
    let empty = format!("No kanban cards on board {}.", home.name);
    let Some(connection) = open_read_only(&home.home.join("kanban.db"))? else {
        return Ok(empty_panel("kanban", "Kanban", columns, limit, &empty));
    };
    if !table_exists(&connection, "tasks")? {
        return Ok(empty_panel("kanban", "Kanban", columns, limit, &empty));
    }
    let total: i64 = connection.query_row(
        "SELECT COUNT(*) FROM tasks WHERE status != 'archived'",
        [],
        |row| row.get(0),
    )?;
    let total = nonnegative(total);

    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    {
        let mut statement = connection.prepare(
            "SELECT status, COUNT(*) FROM tasks WHERE status != 'archived'
             GROUP BY status ORDER BY status ASC",
        )?;
        let mut query = statement.query([])?;
        while let Some(row) = query.next()? {
            counts.insert(row.get(0)?, nonnegative(row.get(1)?));
        }
    }

    let mut statement = connection.prepare(
        "SELECT id, title, status, assignee, priority, created_at, completed_at
         FROM tasks WHERE status != 'archived'
         ORDER BY priority DESC, created_at ASC, id ASC
         LIMIT ?1",
    )?;
    let mut rows = Vec::new();
    let mut query = statement.query([limit as i64])?;
    while let Some(row) = query.next()? {
        let created_at: i64 = row.get(5)?;
        let completed_at: Option<i64> = row.get(6)?;
        rows.push(vec![
            home.name.clone(),
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?
                .filter(|assignee| !assignee.is_empty())
                .unwrap_or_else(|| DASH.to_owned()),
            row.get::<_, i64>(4)?.to_string(),
            options.time.format_unix(created_at),
            completed_at
                .map(|value| options.time.format_unix(value))
                .unwrap_or_else(|| DASH.to_owned()),
        ]);
    }

    let mut summary = format!("board {} · {} cards", home.name, grouped(total));
    for (status, count) in &counts {
        let _ = write!(summary, " · {status} {}", grouped(*count));
    }
    Ok(PanelData::new(
        "kanban",
        "Kanban",
        summary,
        columns,
        rows,
        total as usize,
        limit,
        &empty,
    ))
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

struct MemoryStore {
    label: &'static str,
    filename: &'static str,
    budget: usize,
}

const MEMORY_STORES: [MemoryStore; 2] = [
    MemoryStore {
        label: "memory",
        filename: "MEMORY.md",
        budget: MEMORY_CHAR_LIMIT,
    },
    MemoryStore {
        label: "user",
        filename: "USER.md",
        budget: USER_CHAR_LIMIT,
    },
];

fn memory_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let limit = options.effective_limit();
    let columns = &["store", "entries", "characters", "budget", "usage"];
    let mut rows = Vec::new();
    let mut total_entries = 0_i64;
    let mut total_chars = 0_i64;
    let mut total_budget = 0_i64;
    for store in &MEMORY_STORES {
        let path = home.home.join("memories").join(store.filename);
        let entries = memory_entries(&path)?;
        let entries_count = entries.len() as i64;
        let chars = entries
            .iter()
            .map(|entry| entry.chars().count())
            .sum::<usize>()
            + if entries.is_empty() {
                0
            } else {
                MEMORY_ENTRY_DELIMITER.chars().count() * (entries.len() - 1)
            };
        let percent = if store.budget == 0 {
            0
        } else {
            (chars as f64 / store.budget as f64 * 100.0).round() as i64
        };
        total_entries += entries_count;
        total_chars += chars as i64;
        total_budget += store.budget as i64;
        rows.push(vec![
            store.label.to_owned(),
            grouped(entries_count),
            grouped(chars as i64),
            grouped(store.budget as i64),
            format!("{percent}%"),
        ]);
    }
    let percent = if total_budget == 0 {
        0
    } else {
        (total_chars as f64 / total_budget as f64 * 100.0).round() as i64
    };
    rows.truncate(limit);
    Ok(PanelData::new(
        "memory",
        "Memory",
        format!(
            "{} entries · {}/{} chars ({}%)",
            grouped(total_entries),
            grouped(total_chars),
            grouped(total_budget),
            percent
        ),
        columns,
        rows,
        2,
        limit,
        "No memory entries yet.",
    ))
}

/// The memory tool's load rules: BOM-tolerant, delimiter-split, trimmed, non-empty, first-wins
/// deduplicated entries. Read-only here, so an unreadable store fails the panel instead of
/// being treated as empty.
fn memory_entries(path: &Path) -> Result<Vec<String>, AppError> {
    let Some(text) = read_optional_text(path, MAX_MEMORY_STORE_BYTES)? else {
        return Ok(Vec::new());
    };
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for part in text.split(MEMORY_ENTRY_DELIMITER) {
        let entry = part.strip_prefix('\u{feff}').unwrap_or(part).trim();
        if !entry.is_empty() && seen.insert(entry.to_owned()) {
            entries.push(entry.to_owned());
        }
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Profiles
// ---------------------------------------------------------------------------

fn profiles_panel(home: &ProfileHome, options: &PanelOptions) -> Result<PanelData, AppError> {
    let limit = options.effective_limit();
    let columns = &["profile", "active", "home"];
    let mut profiles: Vec<(String, std::path::PathBuf)> =
        vec![("default".to_owned(), home.root.clone())];
    let profiles_dir = home.root.join("profiles");
    match fs::read_dir(&profiles_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let metadata = fs::symlink_metadata(entry.path())?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if name == "default" || validate_profile_name(&name).is_err() {
                    continue;
                }
                profiles.push((name, entry.path()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if !profiles.iter().any(|(name, _)| name == &home.name) {
        profiles.push((home.name.clone(), home.home.clone()));
    }
    profiles.sort_by(|(left, _), (right, _)| {
        (left.as_str() != "default", left.as_str())
            .cmp(&(right.as_str() != "default", right.as_str()))
    });
    let active = home.name.clone();
    let rows: Vec<Vec<String>> = profiles
        .iter()
        .take(limit)
        .map(|(name, path)| {
            vec![
                name.clone(),
                if name == &active {
                    "active".to_owned()
                } else {
                    String::new()
                },
                path.display().to_string(),
            ]
        })
        .collect();
    let total = profiles.len();
    Ok(PanelData::new(
        "profiles",
        "Profiles",
        format!("{} profiles · active {}", grouped(total as i64), active),
        columns,
        rows,
        total,
        limit,
        "No profiles found.",
    ))
}

// ---------------------------------------------------------------------------
// Shared store helpers
// ---------------------------------------------------------------------------

const DASH: &str = "—";

fn row(cells: &[&str]) -> Vec<String> {
    cells.iter().map(|cell| (*cell).to_owned()).collect()
}

fn title_or_placeholder(title: Option<String>) -> String {
    title
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "(untitled)".to_owned())
}

fn nonnegative(value: i64) -> i64 {
    value.max(0)
}

fn grouped(value: i64) -> String {
    let negative = value < 0;
    let mut value = value.unsigned_abs();
    let mut out = String::new();
    loop {
        if value >= 1000 {
            out = format!(",{:03}{out}", value % 1000);
            value /= 1000;
        } else {
            out = format!("{value}{out}");
            break;
        }
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}

fn money(value: f64) -> String {
    if !value.is_finite() {
        return DASH.to_owned();
    }
    if value.abs() >= 0.01 {
        format!("${value:.2}")
    } else {
        format!("${value:.6}")
    }
}

fn empty_panel(id: &str, title: &str, columns: &[&str], limit: usize, empty: &str) -> PanelData {
    PanelData::new(
        id,
        title,
        empty.to_owned(),
        columns,
        Vec::new(),
        0,
        limit,
        empty,
    )
}

/// Open an existing SQLite store without creating it. Missing stores are `Ok(None)`; symlinks
/// and non-regular files are refused.
fn open_read_only(path: &Path) -> Result<Option<Connection>, AppError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::InvalidInput(format!(
            "dashboard store is not a regular file: {}",
            path.display()
        )));
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    Ok(Some(connection))
}

fn table_exists(connection: &Connection, name: &str) -> Result<bool, AppError> {
    let exists: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

fn read_optional_text(path: &Path, max_bytes: u64) -> Result<Option<String>, AppError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::InvalidInput(format!(
            "dashboard input is not a regular file: {}",
            path.display()
        )));
    }
    if metadata.len() > max_bytes {
        return Err(AppError::InvalidInput(format!(
            "dashboard input exceeds {max_bytes} bytes: {}",
            path.display()
        )));
    }
    let bytes = fs::read(path)?;
    String::from_utf8(bytes).map(Some).map_err(|_| {
        AppError::InvalidInput(format!("dashboard input is not UTF-8: {}", path.display()))
    })
}

/// Seconds since the Unix epoch, saturating at zero on a clock before 1970.
pub fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------

const STYLE: &str = "\
:root { color-scheme: light dark; --bg:#f6f6f3; --fg:#1b1b18; --muted:#61615a; --line:#d9d9d0; --panel:#ffffff; --accent:#31597a; }
@media (prefers-color-scheme: dark) { :root { --bg:#151514; --fg:#ececea; --muted:#a5a59c; --line:#37372f; --panel:#1d1d1b; --accent:#8fb6d5; } }
* { box-sizing: border-box; }
body { margin:0; padding:24px; background:var(--bg); color:var(--fg); font:14px/1.5 ui-sans-serif, system-ui, -apple-system, \"Segoe UI\", sans-serif; }
header.page, main, footer { max-width:1120px; margin-left:auto; margin-right:auto; }
h1 { font-size:20px; margin:0 0 4px; }
.meta { color:var(--muted); margin:0; }
nav { display:flex; flex-wrap:wrap; gap:8px; margin-top:16px; }
nav a { color:var(--accent); text-decoration:none; border:1px solid var(--line); border-radius:999px; padding:2px 10px; font-size:12px; }
main { display:grid; gap:18px; margin-top:20px; }
section.panel { background:var(--panel); border:1px solid var(--line); border-radius:10px; padding:16px; overflow:hidden; }
section.panel h2 { font-size:15px; margin:0; }
.summary { color:var(--muted); margin:2px 0 12px; font-size:12px; }
.scroll { overflow-x:auto; }
table { border-collapse:collapse; width:100%; font-size:12.5px; }
th, td { text-align:left; padding:5px 12px 5px 0; border-bottom:1px solid var(--line); vertical-align:top; white-space:nowrap; }
th { color:var(--muted); font-weight:600; }
tbody tr:last-child td { border-bottom:0; }
.empty { color:var(--muted); margin:0; font-style:italic; }
.truncated { color:var(--muted); margin:10px 0 0; font-size:12px; }
footer { color:var(--muted); font-size:12px; margin-top:24px; }
";

/// Escape every HTML-significant character. Used for text and attribute values.
pub fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(character),
        }
    }
    out
}

/// Render the whole dashboard. No JavaScript and no external asset: one inline stylesheet and
/// server-rendered tables. Every dynamic value passes through [`escape_html`].
pub fn render_html(profile: &str, panels: &[PanelData], generated_at: &str) -> String {
    let mut out = String::with_capacity(16 * 1024);
    out.push_str("<!doctype html>\n<html lang=\"en\">\n<head>\n");
    out.push_str("<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str("<meta name=\"color-scheme\" content=\"light dark\">\n");
    let _ = write!(
        out,
        "<title>Hermes dashboard — {}</title>\n",
        escape_html(profile)
    );
    let _ = write!(out, "<style>\n{STYLE}</style>\n</head>\n<body>\n");
    out.push_str("<header class=\"page\">\n<h1>Hermes dashboard</h1>\n");
    let _ = write!(
        out,
        "<p class=\"meta\">Profile <strong>{}</strong> · generated {}</p>\n",
        escape_html(profile),
        escape_html(generated_at)
    );
    out.push_str("<nav aria-label=\"Panels\">\n");
    for panel in panels {
        let id = escape_html(&panel.id);
        let _ = write!(
            out,
            "<a href=\"#panel-{id}\">{}</a>\n",
            escape_html(&panel.title)
        );
    }
    out.push_str("</nav>\n</header>\n<main>\n");

    for panel in panels {
        let id = escape_html(&panel.id);
        let title = escape_html(&panel.title);
        let _ = write!(
            out,
            "<section class=\"panel\" id=\"panel-{id}\" aria-labelledby=\"panel-{id}-title\">\n"
        );
        let _ = write!(
            out,
            "<h2 id=\"panel-{id}-title\">{title}</h2>\n<p class=\"summary\">{}</p>\n",
            escape_html(&panel.summary)
        );
        if panel.rows.is_empty() {
            let _ = write!(
                out,
                "<p class=\"empty\">{}</p>\n",
                escape_html(&panel.empty)
            );
        } else {
            out.push_str("<div class=\"scroll\"><table>\n<thead><tr>");
            for column in &panel.columns {
                let _ = write!(out, "<th scope=\"col\">{}</th>", escape_html(column));
            }
            out.push_str("</tr></thead>\n<tbody>\n");
            for row in &panel.rows {
                out.push_str("<tr>");
                for cell in row {
                    let _ = write!(out, "<td>{}</td>", escape_html(cell));
                }
                out.push_str("</tr>\n");
            }
            out.push_str("</tbody>\n</table></div>\n");
            if panel.truncated {
                let _ = write!(
                    out,
                    "<p class=\"truncated\">Showing {} of {} rows (limit {}).</p>\n",
                    panel.rows.len(),
                    panel.total,
                    panel.limit
                );
            }
        }
        out.push_str("</section>\n");
    }

    out.push_str(
        "</main>\n<footer>Read-only panels. Timestamps use the profile timezone.</footer>\n",
    );
    out.push_str("</body>\n</html>\n");
    out
}
