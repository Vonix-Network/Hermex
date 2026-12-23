//! Delivery payloads: what a finished run would send.
//!
//! This module only *produces* a payload; it never transmits. The shape is the
//! one a transport lane consumes: a resolved target, the text, media files
//! collected from the run's output directory, and a status note for failures.
//!
//! Semantics follow the script/no-agent contract already used by the runner:
//! non-empty output is delivered, an empty success stays silent, and an error
//! or timeout produces failure copy that names the exit code. When there is
//! text but no configured transport the builder fails with
//! [`DeliveryError::Unavailable`] rather than dropping the output.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use super::{RunRecord, RunStatus};
use crate::home::ProfileHome;

const MAX_MEDIA_FILES: usize = 32;
const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "avi", "mkv", "webm", "3gp"];
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "ogg", "oga", "opus", "wav", "m4a", "flac"];

/// Where a payload would go. `Origin` replies where the job was created,
/// `Standalone` uses the job's home channel, `Room` names a shared room.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum DeliveryTarget {
    Origin,
    Standalone,
    Room { id: String },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    Document,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MediaRef {
    pub path: PathBuf,
    pub kind: MediaKind,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DeliveryPayload {
    pub target: DeliveryTarget,
    pub text: String,
    pub media: Vec<MediaRef>,
    /// Failure marker (empty for a normal delivery), e.g. `failed: exit code 2`.
    pub status_note: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryError {
    /// There is output to deliver but no transport/target is configured.
    Unavailable(String),
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(formatter, "delivery unavailable: {detail}"),
        }
    }
}

impl std::error::Error for DeliveryError {}

/// `<profile HERMES_HOME>/cron/output/<execution_id>` — where a run's produced
/// files are looked for when media refs are collected.
pub fn output_dir(home: &ProfileHome, execution_id: &str) -> PathBuf {
    home.home.join("cron").join("output").join(execution_id)
}

/// Build the payload a run would deliver.
///
/// `Ok(None)` means there is nothing to send (empty output, cancellation, or
/// an interrupted/missed row). `Err(unavailable)` means there *is* something
/// to send but no transport was supplied — never silently dropped.
pub fn build_delivery_payload(
    record: &RunRecord,
    target: Option<DeliveryTarget>,
    output_dir: Option<&Path>,
) -> Result<Option<DeliveryPayload>, DeliveryError> {
    let (text, status_note) = match record.status {
        RunStatus::Ok => {
            let text = record
                .delivery_payload
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .or_else(|| {
                    Some(record.stdout_tail.as_str()).filter(|text| !text.trim().is_empty())
                });
            let Some(text) = text else {
                return Ok(None);
            };
            (text.to_owned(), String::new())
        }
        RunStatus::Error => (
            failure_copy(record, "failed"),
            format!("failed: exit code {}", exit_code(record)),
        ),
        RunStatus::Timeout => (
            failure_copy(record, "timed out"),
            format!("timed out: exit code {}", exit_code(record)),
        ),
        RunStatus::Running | RunStatus::Cancelled | RunStatus::Missed | RunStatus::Interrupted => {
            return Ok(None)
        }
    };

    let Some(target) = target else {
        return Err(DeliveryError::Unavailable(format!(
            "no delivery transport is configured for cron job '{}' ({}, execution {}); \
             refusing to drop the output",
            display_name(record),
            record.job_id,
            record.execution_id
        )));
    };

    Ok(Some(DeliveryPayload {
        target,
        text,
        media: collect_media(output_dir),
        status_note,
    }))
}

fn display_name(record: &RunRecord) -> &str {
    if record.job_name.trim().is_empty() {
        &record.job_id
    } else {
        &record.job_name
    }
}

fn exit_code(record: &RunRecord) -> String {
    record
        .exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "none".to_owned())
}

fn failure_copy(record: &RunRecord, verb: &str) -> String {
    let detail = record
        .error
        .as_deref()
        .unwrap_or("no error detail was recorded");
    format!(
        "⚠ Cron job '{}' {verb}\n\n{detail}\n\nExit code: {}\nExecution: {}",
        display_name(record),
        exit_code(record),
        record.execution_id
    )
}

/// Files in the output directory, sorted by path for deterministic payloads.
/// Non-regular entries (directories, symlinks) are skipped.
fn collect_media(output_dir: Option<&Path>) -> Vec<MediaRef> {
    let Some(directory) = output_dir else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .take(MAX_MEDIA_FILES)
        .map(|path| MediaRef {
            kind: media_kind(&path),
            path,
        })
        .collect()
}

fn media_kind(path: &Path) -> MediaKind {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
        MediaKind::Image
    } else if VIDEO_EXTENSIONS.contains(&extension.as_str()) {
        MediaKind::Video
    } else if AUDIO_EXTENSIONS.contains(&extension.as_str()) {
        MediaKind::Audio
    } else {
        MediaKind::Document
    }
}

/// Oracle `cron.scheduler_delivery`: relay jobs on shared routes stamp the active profile
/// beside the origin discriminators on both the route and media metadata.
pub fn stamp_relay_profile(
    route_metadata: &mut Map<String, Value>,
    media_metadata: &mut Map<String, Value>,
    is_relay: bool,
    shared_routes: bool,
    active_profile: &str,
) {
    if is_relay && shared_routes {
        route_metadata.insert(
            "profile".to_owned(),
            Value::String(active_profile.to_owned()),
        );
        media_metadata.insert(
            "profile".to_owned(),
            Value::String(active_profile.to_owned()),
        );
    }
}

/// Exact route matches borrow the native adapter; on a miss every relay adapter is tried.
pub fn resolve_shared_route_adapters(
    platform: &str,
    exact: Option<&str>,
    relay_adapters: &[(String, String)],
) -> Vec<(String, String)> {
    if let Some(adapter) = exact {
        return vec![(platform.to_owned(), adapter.to_owned())];
    }
    relay_adapters.to_vec()
}

/// Oracle `cron.scheduler_delivery::_record_delivery_verification`: persist unverified
/// targets, queued Bot Chat receipts, and the execution that failed to reach any target.
/// Stamping the execution id (v1.0.6 delta) keeps a later manual run from inheriting an
/// earlier run's reached-none verdict. Mutates `job` and returns only changed fields.
pub fn delivery_verification_updates(
    job: &mut Map<String, Value>,
    unverified_targets: &[String],
) -> Map<String, Value> {
    let unverified = if unverified_targets.is_empty() {
        Value::Null
    } else {
        Value::Array(
            unverified_targets
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        )
    };
    let queued = job
        .get("_bot_chat_delivery_receipts")
        .and_then(Value::as_object)
        .map(|receipts| {
            receipts
                .iter()
                .filter(|(_, receipt)| {
                    matches!(
                        receipt.get("status").and_then(Value::as_str),
                        Some("queued" | "claimed")
                    )
                })
                .map(|(target, receipt)| (target.clone(), receipt.clone()))
                .collect::<Map<String, Value>>()
        })
        .filter(|receipts| !receipts.is_empty())
        .map(Value::Object)
        .unwrap_or(Value::Null);
    let reached_none = match job.remove("_delivery_reached_none") {
        Some(value) if truthy(&value) => value,
        _ => Value::Null,
    };
    let reached_none_execution = if truthy(&reached_none) {
        job.get("execution_id").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let candidates = [
        ("last_delivery_unverified", unverified),
        ("last_delivery_queued", queued),
        ("last_delivery_reached_none", reached_none),
        (
            "last_delivery_reached_none_execution_id",
            reached_none_execution,
        ),
    ];
    let mut changes = Map::new();
    for (key, value) in candidates {
        let current = job
            .get(key)
            .filter(|value| truthy(value))
            .cloned()
            .unwrap_or(Value::Null);
        if current != value {
            changes.insert(key.to_owned(), value);
        }
    }
    for (key, value) in &changes {
        job.insert(key.clone(), value.clone());
    }
    changes
}

/// Oracle `cron.scheduler_delivery_standalone::_PRE_SEND_LIVE_REJECTIONS`: rejections that
/// precede any send and may be queued only when the adapter marked them retryable (the
/// same wording is permanent when it is not).
const PRE_SEND_LIVE_REJECTIONS: &[&str] = &["Not connected"];

/// Oracle `gateway.delivery_ledger::_RUNTIME_RETRYABLE_ERRORS`: errors whose send contract
/// proves the platform never saw the request, retried on adapter reconnect without backoff.
const RECONNECT_ONLY_ERRORS: &[&str] =
    &["send_path_degraded", "relay routing metadata unavailable"];

/// True for a live-lane rejection only an adapter reconnect may retry.
pub fn is_reconnect_only(error: Option<&str>) -> bool {
    error
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| RECONNECT_ONLY_ERRORS.contains(&value.as_str()))
}

/// A live-lane rejection is queueable for post-reconnect redelivery when its error proves the
/// send never started: the reconnect-only contract errors, or a pre-send rejection the
/// adapter itself marked retryable. "Can try again" (`live_retryable`) alone is not enough
/// for errors that may follow a failed POST that already landed.
pub fn live_rejection_is_queueable(live_error: Option<&str>, live_retryable: bool) -> bool {
    is_reconnect_only(live_error)
        || (live_retryable
            && live_error.is_some_and(|error| PRE_SEND_LIVE_REJECTIONS.contains(&error)))
}

/// Inputs `_queue_for_live_reconnect` reads from the target, the live lane and the active
/// profile.
#[derive(Clone, Copy, Debug)]
pub struct LiveReconnectAttempt<'a> {
    pub platform: &'a str,
    pub chat_id: &'a str,
    pub thread_id: Option<&'a str>,
    pub job_id: Option<&'a str>,
    pub content: &'a str,
    pub media_count: usize,
    pub live_error: Option<&'a str>,
    pub live_retryable: bool,
    pub ledger_enabled: bool,
    pub active_profile: &'a str,
    pub adapter_profile: Option<&'a str>,
}

/// One queued-for-reconnect delivery obligation, ready for the delivery-ledger write and
/// the delivery-error note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveReconnectQueue {
    pub session_key: String,
    pub obligation_id: String,
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub content: String,
    /// `routing_metadata["profile"]` (v1.0.6): the job-owning profile, not the adapter's.
    pub routing_profile: String,
    pub adapter_profile: Option<String>,
    /// Note appended to delivery errors when queueing completes; attachments are
    /// reported as not queued.
    pub note: String,
}

/// Oracle `cron.scheduler_delivery_standalone::_queue_for_live_reconnect` planning half:
/// `None` when the rejection is not retryable or the ledger is disabled, else the
/// obligation id (first 24 hex chars of sha256(session_key|job:<id>|content)), session key
/// and routing metadata to persist.
pub fn plan_live_reconnect_queue(attempt: LiveReconnectAttempt<'_>) -> Option<LiveReconnectQueue> {
    if !attempt.ledger_enabled
        || !live_rejection_is_queueable(attempt.live_error, attempt.live_retryable)
    {
        return None;
    }
    let thread = attempt.thread_id.filter(|thread_id| !thread_id.is_empty());
    let target = match thread {
        Some(thread_id) => format!("{}:{}:{}", attempt.platform, attempt.chat_id, thread_id),
        None => format!("{}:{}", attempt.platform, attempt.chat_id),
    };
    let session_key = format!("cron:{target}");
    let message_ref = format!("job:{}", attempt.job_id.unwrap_or("?"));
    let mut hasher = Sha256::new();
    hasher.update(session_key.as_bytes());
    hasher.update(b"|");
    hasher.update(message_ref.as_bytes());
    hasher.update(b"|");
    hasher.update(attempt.content.as_bytes());
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut obligation_id = String::with_capacity(24);
    for &byte in &digest[..12] {
        obligation_id.push(HEX[(byte >> 4) as usize] as char);
        obligation_id.push(HEX[(byte & 0x0f) as usize] as char);
    }
    let mut note =
        format!("queued text for {target} for redelivery once the live adapter reconnects");
    if attempt.media_count > 0 {
        note.push_str(&format!(
            " ({} attachment(s) not queued)",
            attempt.media_count
        ));
    }
    Some(LiveReconnectQueue {
        session_key,
        obligation_id,
        platform: attempt.platform.to_owned(),
        chat_id: attempt.chat_id.to_owned(),
        thread_id: thread.map(str::to_owned),
        content: attempt.content.to_owned(),
        routing_profile: attempt.active_profile.to_owned(),
        adapter_profile: attempt.adapter_profile.map(str::to_owned),
        note,
    })
}

/// Outcome of queueing a live-reconnect payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveReconnectOutcome {
    /// The pending obligation row was recorded (or proved already present), so startup can
    /// recover it; a manual run counts the payload as reached even if later steps fail.
    pub queued: bool,
    /// The retry stamp (and drain arming) completed, so the success note is reported.
    pub stamped: bool,
}

/// Oracle `cron.scheduler_delivery_standalone::_queue_for_live_reconnect` write half:
/// recording the pending obligation is what makes the row recoverable, so `queued` stays
/// true even when the retry stamp (or drain arming) fails afterward. The success note is
/// appended only when the whole sequence completes, matching the oracle's `try` scope.
pub fn queue_live_reconnect(
    plan: &LiveReconnectQueue,
    record: impl FnOnce(&LiveReconnectQueue) -> bool,
    stamp_retry: impl FnOnce(&LiveReconnectQueue) -> bool,
) -> LiveReconnectOutcome {
    if !record(plan) {
        return LiveReconnectOutcome {
            queued: false,
            stamped: false,
        };
    }
    LiveReconnectOutcome {
        queued: true,
        stamped: stamp_retry(plan),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map_or(true, |number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}
