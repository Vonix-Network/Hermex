//! Mobile device tools (`mobile_*`, 16 tools) from the oracle's
//! `hermes-mobile-app-connector` plugin (`device/__init__.py` and
//! `device/bridge.py`).
//!
//! This lane registers the oracle's bounded argument surface and implements
//! the two read-only tools against the profile's real bridge database:
//! `mobile_devices` lists paired devices and their shared grants, and
//! `mobile_request_result` reads a queued/completed device request. Those
//! reads never create `bridge.db` and never mutate it.
//!
//! Requests that need the phone to execute an Apple API operation cannot be
//! delivered by this runtime lane (there is no wake/relay worker and no
//! claim/complete loop here), so every such call validates the same
//! schema and the same bridge-side argument rules as the oracle, then fails
//! closed with `unsupported_host`. No device state, permission, or success is
//! fabricated.

use super::date::{iso_datetime_seconds, parse_day};
use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode,
    ToolRegistry, ToolSchema,
};
use crate::home::ProfileHome;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STORE_NAME: &str = "hermes-mobile-device-access";
const TERMINAL: &[&str] = &["succeeded", "unavailable", "failed", "expired", "cancelled"];
const HEALTH_METRICS: &[&str] = &[
    "active_energy",
    "blood_glucose",
    "blood_oxygen",
    "blood_pressure",
    "body_fat",
    "body_mass_index",
    "caffeine",
    "carbohydrates",
    "cycling_distance",
    "dietary_energy",
    "exercise_minutes",
    "fat",
    "fiber",
    "flights_climbed",
    "heart_rate",
    "heart_rate_variability",
    "height",
    "lean_body_mass",
    "mindful_minutes",
    "protein",
    "respiratory_rate",
    "resting_energy",
    "resting_heart_rate",
    "sleep",
    "sodium",
    "stand_minutes",
    "steps",
    "sugar",
    "vo2_max",
    "walking_heart_rate",
    "walking_running_distance",
    "water",
    "weight",
    "workouts",
    "wrist_temperature",
];
const HEALTH_WRITE_METRICS: &[&str] = &[
    "body_fat",
    "caffeine",
    "carbohydrates",
    "dietary_energy",
    "fat",
    "fiber",
    "mindful_minutes",
    "protein",
    "sodium",
    "sugar",
    "water",
    "weight",
];
const HEALTH_INTERVALS: &[&str] = &["day", "hour", "month", "week"];
const CONTACT_FIELDS: &[&str] = &["address", "birthday", "email", "phone"];
const REMINDER_PRIORITIES: &[&str] = &["high", "low", "medium", "none"];
const REMINDER_STATUSES: &[&str] = &["all", "completed", "incomplete"];
const WEEKDAYS: &[&str] = &[
    "friday",
    "monday",
    "saturday",
    "sunday",
    "thursday",
    "tuesday",
    "wednesday",
];

const ACCESS_NOTE: &str = "current_access is the latest server-synced sharing configuration, not the scope of an older result. It supersedes calendar/access details remembered from earlier conversation. An empty event list does not mean calendar access is missing. If the user changed sharing and these details disagree, refresh mobile_devices; the iPhone may still need to sync.";
const VISIBILITY_NOTE: &str =
    " The user does not see this result: write out the data they asked for in your answer.";

/// The fifteen device operations that need a paired phone to execute them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MobileOp {
    CalendarEvents,
    CalendarCreate,
    RemindersList,
    ReminderCreate,
    ReminderComplete,
    ReminderUpdate,
    HealthSummary,
    HealthLog,
    Location,
    AlarmsList,
    AlarmCreate,
    TimerStart,
    AlarmCancel,
    ContactsSearch,
}

impl MobileOp {
    fn tool(self) -> &'static str {
        match self {
            Self::CalendarEvents => "mobile_calendar_events",
            Self::CalendarCreate => "mobile_calendar_create",
            Self::RemindersList => "mobile_reminders_list",
            Self::ReminderCreate => "mobile_reminder_create",
            Self::ReminderComplete => "mobile_reminder_complete",
            Self::ReminderUpdate => "mobile_reminder_update",
            Self::HealthSummary => "mobile_health_summary",
            Self::HealthLog => "mobile_health_log",
            Self::Location => "mobile_location",
            Self::AlarmsList => "mobile_alarms_list",
            Self::AlarmCreate => "mobile_alarm_create",
            Self::TimerStart => "mobile_timer_start",
            Self::AlarmCancel => "mobile_alarm_cancel",
            Self::ContactsSearch => "mobile_contacts_search",
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::CalendarEvents => "calendar.events",
            Self::CalendarCreate => "calendar.create",
            Self::RemindersList => "reminders.list",
            Self::ReminderCreate => "reminders.create",
            Self::ReminderComplete => "reminders.complete",
            Self::ReminderUpdate => "reminders.update",
            Self::HealthSummary => "health.summary",
            Self::HealthLog => "health.log",
            Self::Location => "location.current",
            Self::AlarmsList => "alarms.list",
            Self::AlarmCreate => "alarms.create",
            Self::TimerStart => "timers.start",
            Self::AlarmCancel => "alarms.cancel",
            Self::ContactsSearch => "contacts.search",
        }
    }

    fn grant(self) -> &'static str {
        match self {
            Self::CalendarEvents => "calendar.read",
            Self::CalendarCreate => "calendar.write",
            Self::RemindersList => "reminders.read",
            Self::ReminderCreate | Self::ReminderComplete | Self::ReminderUpdate => {
                "reminders.write"
            }
            Self::HealthSummary => "health.read",
            Self::HealthLog => "health.write",
            Self::Location => "location.read",
            Self::AlarmsList | Self::AlarmCreate | Self::TimerStart | Self::AlarmCancel => {
                "alarms.manage"
            }
            Self::ContactsSearch => "contacts.read",
        }
    }

    fn is_write(self) -> bool {
        matches!(
            self,
            Self::CalendarCreate
                | Self::ReminderCreate
                | Self::ReminderComplete
                | Self::ReminderUpdate
                | Self::HealthLog
                | Self::AlarmCreate
                | Self::TimerStart
                | Self::AlarmCancel
        )
    }
}

// ── Store reads (read-only, never create or mutate) ─────────────────────────

fn store_path(home: &ProfileHome) -> PathBuf {
    home.home
        .join("plugin-data")
        .join(STORE_NAME)
        .join("bridge.db")
}

#[derive(Debug)]
struct DeviceRecord {
    id: String,
    name: String,
    grants: Vec<String>,
    scope: Value,
    features: Vec<String>,
    last_seen: f64,
}

impl DeviceRecord {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "grants": self.grants,
            "scope": self.scope,
            "features": self.features,
            "last_seen": self.last_seen,
        })
    }
}

fn parse_json_array(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

fn read_devices(path: &Path) -> Result<Vec<DeviceRecord>, ToolError> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| store_error(path, error))?;
    let mut statement = match connection
        .prepare("SELECT id, name, grants, scope, features, seen FROM devices ORDER BY id")
    {
        Ok(statement) => statement,
        Err(error) if error.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(error) => return Err(store_error(path, error)),
    };
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, f64>(5)?,
            ))
        })
        .map_err(|error| store_error(path, error))?;
    let mut devices = Vec::new();
    for row in rows {
        let (id, name, grants, scope, features, last_seen) =
            row.map_err(|error| store_error(path, error))?;
        devices.push(DeviceRecord {
            id,
            name,
            grants: parse_json_array(&grants),
            scope: serde_json::from_str(&scope).unwrap_or_else(|_| json!({})),
            features: parse_json_array(&features),
            last_seen,
        });
    }
    Ok(devices)
}

fn store_error(path: &Path, error: impl std::fmt::Display) -> ToolError {
    ToolError::new(
        ToolErrorCode::UnsupportedHost,
        format!(
            "the paired-device store '{}' could not be read ({error}); \
             no request was sent and no device state was changed",
            path.display()
        ),
    )
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn setup_instruction(owner: &str) -> String {
    format!(
        "Ask the user to open Hermes Agent Settings → Device Access, select agent '{owner}', \
         and choose the calendars or data categories to share. Stop here until they enable access. \
         Retrying tools or inspecting server files cannot grant iPhone access."
    )
}

fn current_access(home: &ProfileHome, devices: &[DeviceRecord]) -> Value {
    json!({
        "profile": home.name,
        "devices": devices.iter().map(DeviceRecord::to_json).collect::<Vec<_>>(),
    })
}

fn with_current_access(home: &ProfileHome, mut result: Value) -> Value {
    let path = store_path(home);
    if let Ok(devices) = read_devices(&path) {
        if let Some(object) = result.as_object_mut() {
            object.insert("current_access".to_owned(), current_access(home, &devices));
            object.insert("access_note".to_owned(), json!(ACCESS_NOTE));
        }
    }
    result
}

#[derive(Debug)]
struct RequestRecord {
    id: String,
    device: String,
    operation: String,
    arguments: Value,
    status: String,
    created: f64,
    expires: f64,
    lease_until: Option<f64>,
    result: Option<Value>,
}

fn read_request(path: &Path, request_id: &str) -> Result<Option<RequestRecord>, ToolError> {
    if !path.is_file() {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| store_error(path, error))?;
    let mut statement = match connection.prepare(
        "SELECT id, device, operation, arguments, status, created, expires, lease_until, result \
         FROM requests WHERE id = ?1",
    ) {
        Ok(statement) => statement,
        Err(error) if error.to_string().contains("no such table") => return Ok(None),
        Err(error) => return Err(store_error(path, error)),
    };
    let row = statement
        .query_row([request_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, f64>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, Option<f64>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })
        .optional()
        .map_err(|error| store_error(path, error))?;
    Ok(row.map(
        |(id, device, operation, arguments, status, created, expires, lease_until, result)| {
            RequestRecord {
                id,
                device,
                operation,
                arguments: serde_json::from_str(&arguments).unwrap_or(Value::Null),
                status,
                created,
                expires,
                lease_until,
                result: result
                    .as_deref()
                    .filter(|raw| !raw.is_empty())
                    .and_then(|raw| serde_json::from_str(raw).ok()),
            }
        },
    ))
}

fn public_request(home: &ProfileHome, request: &RequestRecord) -> Value {
    let now = now_seconds();
    let mut status = request.status.clone();
    if status == "pending" || status == "running" {
        let deadline = if status == "running" {
            request
                .lease_until
                .map(|lease| lease.max(request.expires))
                .unwrap_or(request.expires)
        } else {
            request.expires
        };
        if deadline <= now {
            status = "expired".to_owned();
        }
    }
    json!({
        "id": request.id,
        "profile": home.name,
        "device_id": request.device,
        "operation": request.operation,
        "arguments": request.arguments,
        "status": status,
        "created_at": request.created,
        "expires_at": request.expires,
        "result": request.result,
    })
}

// ── Argument rules mirrored from device/bridge.py ───────────────────────────
//
// These run before the paired-device check, matching the oracle's tool-order:
// a malformed alarm or reminder is refused even when no phone is paired, and a
// valid one reports the missing grant or host instead of a validation error.

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::InvalidArguments, message)
}

fn range(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::ArgumentRange, message)
}

fn arg_str<'a>(arguments: &'a Value, name: &str) -> Option<&'a str> {
    arguments.get(name).and_then(Value::as_str)
}

fn check_text(
    arguments: &Value,
    name: &str,
    limit: usize,
    allow_empty: bool,
) -> Result<(), ToolError> {
    let Some(value) = arguments.get(name) else {
        return Ok(());
    };
    let Some(text) = value.as_str() else {
        return Err(invalid(format!(
            "{name} is text of at most {limit} characters"
        )));
    };
    if text.chars().count() > limit || (!allow_empty && text.trim().is_empty()) {
        return Err(invalid(format!(
            "{name} is text of at most {limit} characters"
        )));
    }
    Ok(())
}

fn check_instant(arguments: &Value, name: &str) -> Result<Option<i64>, ToolError> {
    let Some(value) = arguments.get(name) else {
        return Ok(None);
    };
    let Some(text) = value.as_str() else {
        return Err(invalid(format!(
            "{name} is an ISO 8601 date and time with timezone"
        )));
    };
    iso_datetime_seconds(text)
        .map(Some)
        .ok_or_else(|| invalid(format!("{name} is an ISO 8601 date and time with timezone")))
}

fn check_reminder_list(arguments: &Value) -> Result<(), ToolError> {
    let status = arg_str(arguments, "status").unwrap_or("incomplete");
    if !REMINDER_STATUSES.contains(&status) {
        return Err(invalid("status is incomplete, completed or all"));
    }
    let due_start = check_instant(arguments, "due_start")?;
    let due_end = check_instant(arguments, "due_end")?;
    let completed_start = check_instant(arguments, "completed_start")?;
    let completed_end = check_instant(arguments, "completed_end")?;
    if (completed_start.is_some() || completed_end.is_some()) && status != "completed" {
        return Err(invalid(
            "completed_start and completed_end need status completed",
        ));
    }
    if let (Some(start), Some(end)) = (due_start, due_end) {
        if end <= start {
            return Err(invalid("due_end must be after due_start"));
        }
    }
    if let (Some(start), Some(end)) = (completed_start, completed_end) {
        if end <= start {
            return Err(invalid("completed_end must be after completed_start"));
        }
    }
    if let Some(value) = arguments.get("list_ids") {
        let Some(items) = value.as_array() else {
            return Err(invalid(
                "list_ids is a list of up to 50 list ids from a previous mobile_reminders_list",
            ));
        };
        if items.is_empty()
            || items.len() > 50
            || !items.iter().all(|item| {
                item.as_str()
                    .is_some_and(|text| !text.is_empty() && text.chars().count() <= 256)
            })
        {
            return Err(invalid(
                "list_ids is a list of up to 50 list ids from a previous mobile_reminders_list",
            ));
        }
    }
    check_text(arguments, "query", 200, false)?;
    if let Some(value) = arguments.get("limit") {
        let Some(limit) = value.as_i64() else {
            return Err(invalid("limit is a whole number from 1 to 100"));
        };
        if !(1..=100).contains(&limit) {
            return Err(invalid("limit is a whole number from 1 to 100"));
        }
    }
    if let Some(value) = arguments.get("offset") {
        let Some(offset) = value.as_i64() else {
            return Err(invalid("offset is a whole number from 0 to 100000"));
        };
        if !(0..=100_000).contains(&offset) {
            return Err(invalid("offset is a whole number from 0 to 100000"));
        }
    }
    Ok(())
}

fn check_reminder_common(arguments: &Value) -> Result<(), ToolError> {
    if ["due", "due_date", "clear_due"]
        .iter()
        .filter(|name| arguments.get(**name).is_some())
        .count()
        > 1
    {
        return Err(invalid("Give only one of due, due_date and clear_due"));
    }
    if arguments.get("list_id").is_some() && arguments.get("list").is_some() {
        return Err(invalid("Give either list_id or list, not both"));
    }
    check_text(arguments, "title", 1000, false)?;
    check_text(arguments, "notes", 4000, true)?;
    check_text(arguments, "list_id", 256, false)?;
    check_text(arguments, "list", 300, false)?;
    check_instant(arguments, "due")?;
    if let Some(value) = arguments.get("due_date") {
        let Some(text) = value.as_str() else {
            return Err(invalid("due_date is a date as YYYY-MM-DD"));
        };
        if parse_day(text).is_none() {
            return Err(invalid("due_date is a date as YYYY-MM-DD"));
        }
    }
    if let Some(value) = arguments.get("priority") {
        if !value
            .as_str()
            .is_some_and(|priority| REMINDER_PRIORITIES.contains(&priority))
        {
            return Err(invalid("priority is none, low, medium or high"));
        }
    }
    Ok(())
}

fn check_reminder(arguments: &Value, op: MobileOp) -> Result<(), ToolError> {
    match op {
        MobileOp::RemindersList => {
            check_reminder_list(arguments)?;
            return Ok(());
        }
        MobileOp::ReminderComplete => return Ok(()),
        MobileOp::ReminderUpdate => {
            let Some(id) = arg_str(arguments, "id") else {
                return Err(invalid(
                    "Updating needs the id of a reminder from mobile_reminders_list or mobile_reminder_create",
                ));
            };
            if id.trim().is_empty() {
                return Err(invalid(
                    "Updating needs the id of a reminder from mobile_reminders_list or mobile_reminder_create",
                ));
            }
            let changes = [
                "title",
                "notes",
                "due",
                "due_date",
                "clear_due",
                "list_id",
                "list",
                "priority",
                "completed",
            ];
            if !changes.iter().any(|name| arguments.get(*name).is_some()) {
                return Err(invalid("Name at least one field to change"));
            }
            if let Some(value) = arguments.get("clear_due") {
                if value.as_bool() != Some(true) {
                    return Err(range("clear_due is true to remove the due date"));
                }
            }
            if let Some(value) = arguments.get("completed") {
                if !value.is_boolean() {
                    return Err(invalid("completed is true or false"));
                }
            }
        }
        MobileOp::ReminderCreate => {
            if arg_str(arguments, "title").map_or(true, |title| title.trim().is_empty()) {
                return Err(invalid("A reminder needs a title"));
            }
        }
        _ => return Ok(()),
    }
    check_reminder_common(arguments)
}

fn check_alarm(arguments: &Value, op: MobileOp) -> Result<(), ToolError> {
    if let Some(value) = arguments.get("label") {
        let Some(label) = value.as_str() else {
            return Err(invalid("An alarm label is text of at most 100 characters"));
        };
        if label.chars().count() > 100 {
            return Err(invalid("An alarm label is text of at most 100 characters"));
        }
    }
    match op {
        MobileOp::AlarmCancel => {
            let Some(id) = arg_str(arguments, "id") else {
                return Err(invalid(
                    "Cancelling needs the id of an alarm or timer from mobile_alarms_list",
                ));
            };
            if id.trim().is_empty() {
                return Err(invalid(
                    "Cancelling needs the id of an alarm or timer from mobile_alarms_list",
                ));
            }
            return Ok(());
        }
        MobileOp::TimerStart => {
            let Some(seconds) = arguments.get("duration_seconds").and_then(Value::as_f64) else {
                return Err(invalid(
                    "A timer needs duration_seconds between 1 and 86400",
                ));
            };
            if !(1.0..=86_400.0).contains(&seconds) {
                return Err(invalid(
                    "A timer needs duration_seconds between 1 and 86400",
                ));
            }
            return Ok(());
        }
        MobileOp::AlarmCreate => {}
        _ => return Ok(()),
    }

    let at = arguments.get("at");
    let time = arguments.get("time");
    if at.is_some() == time.is_some() {
        return Err(invalid(
            "An alarm needs either at (a date and time) or time (HH:MM), not both",
        ));
    }
    if let Some(value) = at {
        if value.as_str().map_or(true, |text| text.trim().is_empty()) {
            return Err(invalid("at is an ISO 8601 date and time with timezone"));
        }
    }
    if let Some(value) = time {
        let Some(text) = value.as_str() else {
            return Err(invalid(
                "time is a 24-hour HH:MM time on the device's clock",
            ));
        };
        let valid = text.len() == 5
            && text.as_bytes()[2] == b':'
            && text[0..2].bytes().all(|byte| byte.is_ascii_digit())
            && text[3..5].bytes().all(|byte| byte.is_ascii_digit())
            && text[0..2].parse::<u32>().is_ok_and(|hour| hour <= 23)
            && text[3..5].parse::<u32>().is_ok_and(|minute| minute <= 59);
        if !valid {
            return Err(invalid(
                "time is a 24-hour HH:MM time on the device's clock",
            ));
        }
    }
    if let Some(value) = arguments.get("weekdays") {
        if time.is_none() {
            return Err(invalid("weekdays repeats an alarm set with time, not at"));
        }
        let Some(days) = value.as_array() else {
            return Err(invalid("weekdays lists days such as monday or saturday"));
        };
        if days.is_empty()
            || !days
                .iter()
                .all(|day| day.as_str().is_some_and(|day| WEEKDAYS.contains(&day)))
        {
            return Err(invalid("weekdays lists days such as monday or saturday"));
        }
    }
    Ok(())
}

fn check_operation(arguments: &Value, op: MobileOp) -> Result<(), ToolError> {
    match op {
        MobileOp::CalendarEvents | MobileOp::CalendarCreate | MobileOp::AlarmsList => {}
        MobileOp::RemindersList
        | MobileOp::ReminderCreate
        | MobileOp::ReminderComplete
        | MobileOp::ReminderUpdate => check_reminder(arguments, op)?,
        MobileOp::HealthSummary => {
            if let Some(value) = arguments.get("metrics") {
                let Some(metrics) = value.as_array() else {
                    return Err(invalid("metrics must be an array of Health categories"));
                };
                if metrics.is_empty() {
                    return Err(invalid("metrics must name at least one Health category"));
                }
            }
        }
        MobileOp::HealthLog => {
            if let Some(value) = arguments.get("entries") {
                let Some(entries) = value.as_array() else {
                    return Err(invalid(
                        "A Health log needs 1 to 20 entries, each with a metric and a numeric value",
                    ));
                };
                if entries.is_empty() || entries.len() > 20 {
                    return Err(invalid(
                        "A Health log needs 1 to 20 entries, each with a metric and a numeric value",
                    ));
                }
            }
        }
        MobileOp::Location => {}
        MobileOp::AlarmCreate | MobileOp::TimerStart | MobileOp::AlarmCancel => {
            check_alarm(arguments, op)?;
        }
        MobileOp::ContactsSearch => {
            let Some(query) = arg_str(arguments, "query") else {
                return Err(invalid(
                    "A contacts search needs a non-empty name, email address, or phone number",
                ));
            };
            if query.trim().is_empty() || query.chars().count() > 200 {
                return Err(invalid(
                    "A contacts search needs a non-empty name, email address, or phone number",
                ));
            }
        }
    }
    Ok(())
}

// ── Handlers ────────────────────────────────────────────────────────────────

fn profile_home(context: &ToolContext, tool: &str) -> Result<Arc<ProfileHome>, ToolError> {
    context.profile_home().ok_or_else(|| {
        ToolError::new(
            ToolErrorCode::UnsupportedHost,
            format!(
                "{tool} needs a selected profile home to read the paired-device store; \
                 this runtime has no profile bound"
            ),
        )
    })
}

fn handle_devices(context: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = profile_home(context, "mobile_devices")?;
    let devices = read_devices(&store_path(&home))?;
    let mut result = json!({
        "profile": home.name,
        "devices": devices.iter().map(DeviceRecord::to_json).collect::<Vec<_>>(),
    });
    if devices.is_empty() {
        if let Some(object) = result.as_object_mut() {
            object.insert("setup_required".to_owned(), json!(true));
            object.insert("message".to_owned(), json!(setup_instruction(&home.name)));
        }
    }
    Ok(result)
}

fn handle_request_result(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = profile_home(context, "mobile_request_result")?;
    let Some(request_id) = arg_str(arguments, "request_id") else {
        let result = json!({"status": "failed", "error": "Request not found in this profile"});
        return Ok(with_current_access(&home, result));
    };
    let wait_seconds = arguments
        .get("wait_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .clamp(0.0, 20.0);
    let path = store_path(&home);
    let started = Instant::now();
    let remaining = (context.remaining().as_secs_f64() - 0.01).max(0.0);
    let wait_budget = Duration::from_secs_f64(wait_seconds.min(remaining));
    let mut request = read_request(&path, request_id)?;
    while request
        .as_ref()
        .is_some_and(|record| !TERMINAL.contains(&record.status.as_str()))
        && started.elapsed() < wait_budget
    {
        context.check()?;
        std::thread::sleep(Duration::from_millis(50));
        request = read_request(&path, request_id)?;
    }
    let result = match request {
        Some(record) => public_request(&home, &record),
        None => json!({"status": "failed", "error": "Request not found in this profile"}),
    };
    Ok(with_current_access(&home, result))
}

fn handle_operation(
    op: MobileOp,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let tool = op.tool();
    let home = profile_home(context, tool)?;
    if let Some(device_id) = arg_str(arguments, "device_id") {
        if device_id.chars().count() > 128 {
            return Err(invalid("device_id is at most 128 characters"));
        }
    }
    if op.is_write() {
        let Some(key) = arg_str(arguments, "idempotency_key") else {
            return Err(invalid(
                "Writes require an idempotency_key; reuse it when retrying the same action",
            ));
        };
        if key.is_empty() || key.chars().count() > 128 {
            return Err(invalid("Invalid idempotency key"));
        }
    }
    check_operation(arguments, op)?;

    let path = store_path(&home);
    let devices = read_devices(&path)?;
    if devices.is_empty() {
        return Err(ToolError::new(
            ToolErrorCode::UnsupportedHost,
            format!(
                "{} requires a paired mobile device; no device is paired with this profile. \
                 {}",
                tool,
                setup_instruction(&home.name)
            ),
        ));
    }
    let requested_device = arg_str(arguments, "device_id");
    let grant = op.grant();
    let mut matching = devices
        .iter()
        .filter(|device| device.grants.iter().any(|held| held == grant))
        .filter(|device| requested_device.map_or(true, |id| id == device.id))
        .collect::<Vec<_>>();
    if matching.is_empty() {
        return Err(ToolError::new(
            ToolErrorCode::UnsupportedHost,
            format!(
                "{} needs the '{}' grant, but no paired device has shared this data with the \
                 current agent; no request was sent and no device state was changed",
                tool, grant
            ),
        ));
    }
    if matching.len() > 1 && requested_device.is_none() {
        return Err(invalid(
            "More than one device is available. Choose a device_id from mobile_devices.",
        ));
    }
    matching.sort_by(|left, right| left.id.cmp(&right.id));
    let device = matching[0];
    Err(ToolError::new(
        ToolErrorCode::UnsupportedHost,
        format!(
            "{} ({}) is schema- and argument-validated, but this runtime lane has no \
             paired-device request bridge: device '{}' is paired and grants '{}', so no request \
             was queued, no wake was sent, and no device state was changed",
            tool,
            op.operation(),
            device.id,
            grant
        ),
    ))
}

// ── Schemas and registration ─────────────────────────────────────────────────

fn text_description() -> PropertySchema {
    PropertySchema::plain_string()
}

fn date_description() -> PropertySchema {
    PropertySchema::plain_string()
}

fn device_fields(schema: ToolSchema) -> ToolSchema {
    schema
        .property(
            "device_id",
            PropertySchema::plain_string(),
        )
        .property_documented(
            "wait_seconds",
            PropertySchema::number(0.0, 20.0),
            "Seconds to wait for the device to answer.",
        )
        .property_documented(
            "notify_when_ready",
            PropertySchema::boolean(),
            "Default true. When pending and push is configured, schedule one Hermes reply after data arrives or expires.",
        )
}

fn write_fields(schema: ToolSchema) -> ToolSchema {
    schema
        .property_documented(
            "idempotency_key",
            PropertySchema::string(1, 128),
            "Unique key for this action. Reuse the same key for retries; never create a new key to retry.",
        )
        .require("idempotency_key")
}

fn reminder_query_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "status",
            PropertySchema::string_enum(REMINDER_STATUSES),
            "Default incomplete.",
        )
        .property_documented(
            "due_start",
            date_description(),
            "Only reminders due at or after this ISO 8601 date and time with timezone.",
        )
        .property_documented(
            "due_end",
            date_description(),
            "Only reminders due before this (exclusive). For overdue reminders pass the current time with status incomplete.",
        )
        .property_documented(
            "include_undated",
            PropertySchema::boolean(),
            "Also return reminders with no due date. Default true without a due range, false with one.",
        )
        .property_documented(
            "completed_start",
            date_description(),
            "Only with status completed: completed at or after this. Defaults to one year ago.",
        )
        .property_documented(
            "completed_end",
            date_description(),
            "Only with status completed: completed before this (exclusive).",
        )
        .property_documented(
            "list_ids",
            PropertySchema::string_array_bounded(0, 50, 256),
            "Only these lists, by id from lists in an earlier result.",
        )
        .property_documented(
            "query",
            PropertySchema::string(0, 200),
            "Case-insensitive text to find in the title or notes.",
        )
        .property_documented(
            "limit",
            PropertySchema::integer(1, 100),
            "Default 50.",
        )
        .property_documented(
            "offset",
            PropertySchema::integer(0, 100_000),
            "Skip this many matches; pass next_offset from the previous page.",
        )
}

fn reminder_update_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "id",
            text_description(),
            "The reminder's id from mobile_reminders_list or mobile_reminder_create.",
        )
        .property("title", text_description())
        .property_documented(
            "notes",
            PropertySchema::plain_string(),
            "New notes; an empty string clears them.",
        )
        .property("due", date_description())
        .property_documented(
            "due_date",
            PropertySchema::plain_string(),
            "A date as YYYY-MM-DD: an all-day reminder, with no time and no alert",
        )
        .property_documented(
            "clear_due",
            PropertySchema::boolean_enum(&[true]),
            "Remove the due date.",
        )
        .property("list_id", text_description())
        .property("list", text_description())
        .property(
            "priority",
            PropertySchema::plain_string_enum(REMINDER_PRIORITIES),
        )
        .property_documented(
            "completed",
            PropertySchema::boolean(),
            "false reopens a completed reminder.",
        )
        .require("id")
}

fn log_entries_schema() -> PropertySchema {
    PropertySchema::object_array_bounded(
        vec![
            ObjectProperty::described(
                "metric",
                PropertySchema::plain_string_enum(HEALTH_WRITE_METRICS),
                "Health category to log.",
            ),
            ObjectProperty::described(
                "value",
                PropertySchema::number_above(0.0),
                "Amount in the category's fixed unit.",
            ),
        ],
        &["metric", "value"],
        1,
        20,
    )
}

pub(super) fn register_mobile_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes: &[Scope] = &[Scope::Local, Scope::Hosted];

    registry.register(
        "mobile_devices",
        &format!(
            "List current devices, selected calendars (IDs/names), Health categories shared with this Hermes profile (health_metrics to read, health_write_metrics to log). Refresh this after the user changes sharing and before claiming which calendars are accessible; earlier conversation may be stale. Enable individual access in Hermes Agent Settings → Device Access.{}",
            VISIBILITY_NOTE
        ),
        ToolSchema::new(),
        scopes,
        handle_devices,
    )?;

    registry.register(
        "mobile_request_result",
        &format!(
            "Read a previous device request. Pending is not success. Check status and observed_at before using results.{}",
            VISIBILITY_NOTE
        ),
        ToolSchema::new()
            .property("request_id", PropertySchema::plain_string())
            .property_documented(
                "wait_seconds",
                PropertySchema::number(0.0, 20.0),
                "Seconds to wait for the device to answer.",
            )
            .require("request_id"),
        scopes,
        handle_request_result,
    )?;

    let common = || device_fields(ToolSchema::new());

    registry.register(
        "mobile_calendar_events",
        &format!(
            "Read events only from calendars shared with this agent, in a range of at most 31 days.{}",
            VISIBILITY_NOTE
        ),
        common()
            .property_documented(
                "start",
                date_description(),
                "ISO 8601 date and time with timezone",
            )
            .property_documented(
                "end",
                date_description(),
                "ISO 8601 date and time with timezone",
            )
            .property_documented(
                "calendar_ids",
                PropertySchema::string_array(128, 256),
                "Optional subset of shared calendar IDs from mobile_devices. Defaults to all shared calendars.",
            )
            .require("start")
            .require("end"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::CalendarEvents, context, arguments),
    )?;

    registry.register(
        "mobile_calendar_create",
        &format!(
            "Create one event in a shared writable calendar. Pass calendar_id from mobile_devices, or use the shared default/only writable calendar.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property("title", text_description())
            .property_documented(
                "start",
                date_description(),
                "ISO 8601 date and time with timezone",
            )
            .property_documented(
                "end",
                date_description(),
                "ISO 8601 date and time with timezone",
            )
            .property("notes", text_description())
            .property("calendar_id", text_description())
            .require("title")
            .require("start")
            .require("end"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::CalendarCreate, context, arguments),
    )?;

    registry.register(
        "mobile_reminders_list",
        &format!(
            "Read reminders, newest page first: incomplete ones by default (soonest due first, undated last), or completed ones (most recently completed first, from the last year unless completed_start says otherwise). Filter by due date range, completion date range, lists and text. Each reminder has id, title, list and list_id, notes (shortened), priority, and due (a date and time) or due_date with all_day. The result also lists the user's Reminders lists (id, title, writable, default), total matches and next_offset; page with offset = next_offset rather than widening the range.{}",
            VISIBILITY_NOTE
        ),
        device_fields(reminder_query_schema()),
        scopes,
        move |context, arguments| handle_operation(MobileOp::RemindersList, context, arguments),
    )?;

    registry.register(
        "mobile_reminder_create",
        &format!(
            "Create one reminder, in the default list unless list_id or list names another writable one.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property("title", text_description())
            .property("due", date_description())
            .property_documented(
                "due_date",
                PropertySchema::plain_string(),
                "A date as YYYY-MM-DD: an all-day reminder, with no time and no alert",
            )
            .property("notes", text_description())
            .property("list_id", text_description())
            .property("list", text_description())
            .property(
                "priority",
                PropertySchema::plain_string_enum(REMINDER_PRIORITIES),
            )
            .require("title"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::ReminderCreate, context, arguments),
    )?;

    registry.register(
        "mobile_reminder_complete",
        &format!(
            "Complete the reminder identified by a previous list result.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property("id", text_description())
            .require("id"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::ReminderComplete, context, arguments),
    )?;

    registry.register(
        "mobile_reminder_update",
        &format!(
            "Change one reminder identified by a previous list or create result; only the fields given change; nothing is deleted. Move it to another list with list_id or list, set due (date and time) or due_date (all day) or clear_due, set priority, or reopen it with completed false.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common()).merge(reminder_update_schema()),
        scopes,
        move |context, arguments| handle_operation(MobileOp::ReminderUpdate, context, arguments),
    )?;

    registry.register(
        "mobile_health_summary",
        &format!(
            "Read only Health categories shared with this agent for a health, fitness, nutrition or sleep question, over a range of up to two years (end is exclusive). Request the entire range in ONE call; never one call per day. The answer lists buckets (start, end) for the interval in the device time zone. metrics.<category> holds each measured category: summed ones (steps, distance, energy, exercise, nutrition, water) give unit, total and series (one total per bucket); others (heart rate, HRV, weight, blood oxygen, ...) give unit, average, minimum, maximum, latest (value, date) and series (one average per bucket). blood_pressure has systolic and diastolic. sleep gives asleep, in-bed, awake and stage hours (core, deep, REM) plus nights (each with its stages); mindfulness gives sessions, total minutes and series; workouts lists up to 60 newest workouts with activity_type, duration, source, statistics (energy, distance, heart rate, power, cadence, ...), elevation, weather, laps, pauses, effort scores and multisport activities. Unshared categories are omitted; null means no readable data, never zero.{}",
            VISIBILITY_NOTE
        ),
        common()
            .property_documented(
                "start",
                date_description(),
                "ISO 8601 date and time with timezone",
            )
            .property_documented(
                "end",
                date_description(),
                "ISO 8601 date and time with timezone",
            )
            .property_documented(
                "metrics",
                PropertySchema::string_array_enum(0, 64, 64, HEALTH_METRICS),
                "Subset of shared Health categories (see health_metrics in mobile_devices). Defaults to every category this agent may read; ask only for what the question needs.",
            )
            .property_documented(
                "interval",
                PropertySchema::string_enum(HEALTH_INTERVALS),
                "Bucket size for each series. Defaults to day for ranges up to 92 days, else week. hour allows up to 4 days, day up to 92 days, week and month up to two years.",
            )
            .require("start")
            .require("end"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::HealthSummary, context, arguments),
    )?;

    registry.register(
        "mobile_health_log",
        &format!(
            "Log entries to Apple Health, only in categories this agent may log (health_write_metrics in mobile_devices), such as a glass of water, a coffee, a meal's nutrients, a weight reading or a meditation. Confirm amounts the user did not state before logging. Each entry becomes its own Health sample; nothing existing is changed or deleted.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property_documented(
                "entries",
                log_entries_schema(),
                "Entries saved at the same time. Units are fixed: water mL, caffeine mg, sodium mg, dietary_energy kcal, protein/carbohydrates/fat/sugar/fiber g, weight kg, body_fat percent (e.g. 21.5), mindful_minutes minutes (the session ends at date).",
            )
            .property_documented(
                "date",
                PropertySchema::plain_string(),
                "ISO 8601 date and time with timezone when it happened. Defaults to now; at most a year ago.",
            )
            .property_documented(
                "food",
                PropertySchema::plain_string(),
                "Optional food or drink name, saved with nutrition entries.",
            )
            .require("entries"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::HealthLog, context, arguments),
    )?;

    registry.register(
        "mobile_location",
        &format!(
            "Request current location. Background requests may be unavailable; inspect timestamp and accuracy.{}",
            VISIBILITY_NOTE
        ),
        common(),
        scopes,
        move |context, arguments| handle_operation(MobileOp::Location, context, arguments),
    )?;

    registry.register(
        "mobile_alarms_list",
        &format!(
            "List the alarms and timers Hermes Agent set on the device for this agent, with their id, label, kind, state, and schedule or fire time. Alarms in Apple's Clock app are not visible.{}",
            VISIBILITY_NOTE
        ),
        common(),
        scopes,
        move |context, arguments| handle_operation(MobileOp::AlarmsList, context, arguments),
    )?;

    registry.register(
        "mobile_alarm_create",
        &format!(
            "Set one alarm on the device that rings through Silent mode and Focus. Pass either at (one alarm at a date and time) or time (HH:MM on the device's clock, the next occurrence), optionally with weekdays to repeat weekly. The user can snooze it.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property("at", date_description())
            .property_documented(
                "time",
                PropertySchema::plain_string(),
                "24-hour HH:MM in the device's local time",
            )
            .property_documented(
                "weekdays",
                PropertySchema::string_array_enum(1, 7, 16, WEEKDAYS),
                "Repeat on these days. Only with time.",
            )
            .property_documented(
                "label",
                PropertySchema::plain_string(),
                "Short title shown when it rings, at most 100 characters",
            ),
        scopes,
        move |context, arguments| handle_operation(MobileOp::AlarmCreate, context, arguments),
    )?;

    registry.register(
        "mobile_timer_start",
        &format!(
            "Start one countdown timer on the device. It shows on the Lock Screen and Dynamic Island and rings when it ends.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property_documented(
                "duration_seconds",
                PropertySchema::number(1.0, 86_400.0),
                "Countdown length in seconds.",
            )
            .property_documented(
                "label",
                PropertySchema::plain_string(),
                "Short title, at most 100 characters",
            )
            .require("duration_seconds"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::TimerStart, context, arguments),
    )?;

    registry.register(
        "mobile_alarm_cancel",
        &format!(
            "Cancel one alarm or timer identified by a previous mobile_alarms_list, mobile_alarm_create, or mobile_timer_start result.{}",
            VISIBILITY_NOTE
        ),
        write_fields(common())
            .property("id", text_description())
            .require("id"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::AlarmCancel, context, arguments),
    )?;

    registry.register(
        "mobile_contacts_search",
        &format!(
            "Look up one person in the user's contacts by name, email address, or phone number, to reach them or to answer a question about their details. Search returns only matches; there is no way to list the address book. Only the detail categories the user shared are returned, and iOS may limit the search to contacts the user picked. Do not save returned details to memory unless the user asks.{}",
            VISIBILITY_NOTE
        ),
        common()
            .property_documented(
                "query",
                PropertySchema::plain_string(),
                "A name, email address, or phone number to match. Required.",
            )
            .property_documented(
                "limit",
                PropertySchema::number(1.0, 10.0),
                "Maximum matches to return. Default 5.",
            )
            .property_documented(
                "fields",
                PropertySchema::string_array_enum(0, 4, 16, CONTACT_FIELDS),
                "Optional subset of shared contact details. Defaults to everything this agent is allowed to read. Ask for only what the task needs.",
            )
            .require("query"),
        scopes,
        move |context, arguments| handle_operation(MobileOp::ContactsSearch, context, arguments),
    )?;

    Ok(())
}
