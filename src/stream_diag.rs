//! Stream diagnostics, request timing, and per-turn hop traces.
//!
//! Mirrors upstream `agent/stream_diag.py`: per-attempt stream counters, best-effort
//! monotonic request timing (thread-fenced so a retired worker cannot stamp a newer
//! attempt), exception-chain rendering, retry log formatting, and turn traces.

use crate::error::AppError;
use serde::Serialize;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Lowercased upstream headers captured per attempt for post-hoc analysis.
pub const STREAM_DIAG_HEADERS: &[&str] = &[
    "cf-ray",
    "cf-cache-status",
    "x-openrouter-provider",
    "x-openrouter-model",
    "x-openrouter-id",
    "x-request-id",
    "x-vercel-id",
    "via",
    "server",
    "x-forwarded-for",
];

/// Pipeline order of the hops a gateway turn can stamp.
pub const TURN_HOPS: &[&str] = &[
    "received",
    "admitted",
    "claimed",
    "inbound",
    "resolved",
    "session_loaded",
    "prepared",
    "worker_start",
    "agent_ready",
    "prompt_start",
    "prompt_built",
    "http_send",
    "headers",
    "first_chunk",
    "first_delta",
];

/// Stop/finish reasons meaning the model declined.
pub const REFUSAL_STOPS: &[&str] = &[
    "refusal",
    "content_filter",
    "content_filtered",
    "guardrail_intervened",
];

/// Above this size a refused connect is as likely a body-size limit as an outage.
pub const LARGE_REQUEST_HINT_BYTES: u64 = 256 * 1024;

/// Fresh per-attempt diagnostic state.
#[derive(Clone, Debug, Serialize)]
pub struct StreamDiag {
    pub started_at: f64,
    pub first_chunk_at: Option<f64>,
    pub chunks: u64,
    pub bytes: u64,
    pub headers: BTreeMap<String, String>,
    pub http_status: Option<u16>,
    pub serving_provider: Option<String>,
    pub finish_reason_seen: bool,
}

impl Default for StreamDiag {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamDiag {
    pub fn new() -> Self {
        Self {
            started_at: unix_seconds(),
            first_chunk_at: None,
            chunks: 0,
            bytes: 0,
            headers: BTreeMap::new(),
            http_status: None,
            serving_provider: None,
            finish_reason_seen: false,
        }
    }

    /// Snapshot headers + HTTP status at stream open (so they survive a drop before
    /// the first chunk). Best-effort: never fails.
    pub fn capture_response(&mut self, status: Option<u16>, headers: &[(String, String)]) {
        self.http_status = status;
        let lowered = STREAM_DIAG_HEADERS
            .iter()
            .map(|name| (*name).to_ascii_lowercase())
            .collect::<Vec<_>>();
        for (name, value) in headers {
            let lower = name.trim().to_ascii_lowercase();
            if lowered.contains(&lower) {
                self.headers
                    .entry(lower)
                    .or_insert_with(|| value.trim().chars().take(120).collect());
            }
        }
    }

    pub fn record_chunk(&mut self, bytes: usize) {
        let now = unix_seconds();
        if self.first_chunk_at.is_none() {
            self.first_chunk_at = Some(now);
        }
        self.chunks = self.chunks.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes as u64);
    }

    pub fn note_finish_reason(&mut self) {
        self.finish_reason_seen = true;
    }
}

/// Current UNIX epoch seconds, saturating at 0 for pre-epoch clocks.
pub fn unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Format fractional seconds as `N.NNs` with a minimum width.
pub fn format_seconds(seconds: f64) -> String {
    format!("{:.2}s", seconds.max(0.0))
}

// ── Request timing: one monotonic clock per attempt ─────────────────────────────

const API_HOPS: &[(&str, &str)] = &[
    ("hdr", "headers"),
    ("ttfb", "first_chunk"),
    ("ttft", "first_delta"),
];

/// Monotonic timestamps for one API attempt. The first stamp of a hop wins.
#[derive(Clone, Debug)]
pub struct ApiTiming {
    send: Instant,
    headers: Option<Instant>,
    first_chunk: Option<Instant>,
    first_delta: Option<Instant>,
    first_kind: Option<String>,
}

impl ApiTiming {
    pub fn new() -> Self {
        Self {
            send: Instant::now(),
            headers: None,
            first_chunk: None,
            first_delta: None,
            first_kind: None,
        }
    }

    pub fn mark(&mut self, hop: &str) -> bool {
        let slot = match hop {
            "headers" | "hdr" => &mut self.headers,
            "first_chunk" | "ttfb" => &mut self.first_chunk,
            "first_delta" | "ttft" => &mut self.first_delta,
            _ => return false,
        };
        if slot.is_none() {
            *slot = Some(Instant::now());
            true
        } else {
            false
        }
    }

    pub fn mark_first_output(&mut self, kind: &str) -> bool {
        if self.first_delta.is_none() {
            self.first_delta = Some(Instant::now());
            self.first_kind = Some(kind.to_string());
            true
        } else {
            false
        }
    }

    pub fn since_send(&self, at: Instant) -> Duration {
        at.saturating_duration_since(self.send)
    }

    pub fn elapsed(&self) -> Duration {
        Instant::now().saturating_duration_since(self.send)
    }

    /// ` hdr=<s> ttfb=<s> ttft=<s> first=<kind>` for the hops reached.
    pub fn field(&self) -> String {
        let mut field = String::new();
        for (name, hop) in API_HOPS {
            let at = match *hop {
                "headers" => self.headers,
                "first_chunk" => self.first_chunk,
                "first_delta" => self.first_delta,
                _ => None,
            };
            if let Some(at) = at {
                let _ = write!(
                    field,
                    " {}={}",
                    name,
                    format_seconds(self.since_send(at).as_secs_f64())
                );
            }
        }
        if let Some(kind) = &self.first_kind {
            let _ = write!(field, " first={kind}");
        }
        field
    }
}

impl Default for ApiTiming {
    fn default() -> Self {
        Self::new()
    }
}

thread_local! {
    /// Attempt id each thread opened, per timing-state address. A worker that opened
    /// an older attempt must not stamp the current one.
    static ATTEMPT_OWNER: RefCell<BTreeMap<usize, u64>> = const { RefCell::new(BTreeMap::new()) };
    static TURN_TRACE: RefCell<Option<Arc<Mutex<TurnTrace>>>> = const { RefCell::new(None) };
    static PARKED_TRACES: RefCell<BTreeMap<String, Arc<Mutex<TurnTrace>>>> = const { RefCell::new(BTreeMap::new()) };
}

/// The agent's current API attempt clock, with retired-worker fencing.
pub struct ApiTimingState {
    inner: Mutex<CurrentAttempt>,
    next_id: AtomicU64,
}

struct CurrentAttempt {
    id: u64,
    timing: Option<Arc<Mutex<ApiTiming>>>,
}

impl Default for ApiTimingState {
    fn default() -> Self {
        Self::new()
    }
}

impl ApiTimingState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CurrentAttempt {
                id: 0,
                timing: None,
            }),
            next_id: AtomicU64::new(0),
        }
    }

    fn address(&self) -> usize {
        self as *const Self as usize
    }

    /// Open a fresh attempt clock, owned by the calling thread.
    pub fn start(&self) -> Arc<Mutex<ApiTiming>> {
        let id = self
            .next_id
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let timing = Arc::new(Mutex::new(ApiTiming::new()));
        let mut current = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        current.id = id;
        current.timing = Some(Arc::clone(&timing));
        drop(current);
        ATTEMPT_OWNER.with(|owners| {
            owners.borrow_mut().insert(self.address(), id);
        });
        timing
    }

    fn current_for_caller(&self) -> Option<Arc<Mutex<ApiTiming>>> {
        let address = self.address();
        let owned = ATTEMPT_OWNER.with(|owners| owners.borrow().get(&address).copied());
        let current = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(owned) = owned {
            if owned != current.id {
                return None; // retired worker
            }
        }
        current.timing.clone()
    }

    /// Stamp a hop on the current attempt, if the calling thread owns it.
    pub fn mark(&self, hop: &str) -> bool {
        match self.current_for_caller() {
            Some(timing) => timing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .mark(hop),
            None => false,
        }
    }

    pub fn mark_first_output(&self, kind: &str) -> Option<String> {
        let timing = self.current_for_caller()?;
        let mut guard = timing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.mark_first_output(kind);
        Some(guard.field().trim().to_string())
    }

    /// ` hdr=... first=...` for the current attempt, or empty.
    pub fn field(&self) -> String {
        let current = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &current.timing {
            Some(timing) => timing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .field(),
            None => String::new(),
        }
    }

    pub fn elapsed(&self) -> Option<Duration> {
        let timing = self.current_for_caller()?;
        let elapsed = timing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed();
        Some(elapsed)
    }
}

/// Send through `open` on a fresh attempt clock; stamps `headers` on success.
pub fn api_timed_open<T, E>(
    state: &ApiTimingState,
    open: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let _attempt = state.start();
    let opened = open()?;
    state.mark("headers");
    Ok(opened)
}

// ── Per-turn hop trace ──────────────────────────────────────────────────────────

/// Monotonic stamps for one turn's hops plus span notes.
#[derive(Clone, Debug)]
pub struct TurnTrace {
    pub session_id: String,
    pub t0: Instant,
    pub marks: BTreeMap<String, Instant>,
    pub notes: BTreeMap<String, String>,
    pub logged: bool,
    owner: Option<usize>,
}

impl TurnTrace {
    pub fn new(session_id: impl Into<String>) -> Self {
        let t0 = Instant::now();
        let mut marks = BTreeMap::new();
        marks.insert("received".to_string(), t0);
        Self {
            session_id: session_id.into(),
            t0,
            marks,
            notes: BTreeMap::new(),
            logged: false,
            owner: None,
        }
    }

    pub fn with_t0(session_id: impl Into<String>, t0: Instant) -> Self {
        let mut marks = BTreeMap::new();
        marks.insert("received".to_string(), t0);
        Self {
            session_id: session_id.into(),
            t0,
            marks,
            notes: BTreeMap::new(),
            logged: false,
            owner: None,
        }
    }

    pub fn mark(&mut self, hop: &str) {
        self.marks
            .entry(hop.to_string())
            .or_insert_with(Instant::now);
    }

    pub fn mark_with_note(&mut self, hop: &str, key: &str, value: impl ToString) {
        self.mark(hop);
        self.notes.insert(key.to_string(), value.to_string());
    }

    /// Record `<name>_ms` = now - started, rounded to milliseconds.
    pub fn span(&mut self, name: &str, started: Instant) {
        let elapsed_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        self.notes
            .insert(format!("{name}_ms"), elapsed_ms.to_string());
    }

    pub fn line(&self) -> String {
        let hops = TURN_HOPS
            .iter()
            .filter_map(|hop| {
                self.marks.get(*hop).map(|at| {
                    let elapsed_ms = at.saturating_duration_since(self.t0).as_millis();
                    format!("{hop}={elapsed_ms}")
                })
            })
            .collect::<Vec<_>>()
            .join(" ");
        let mut notes = self.notes.clone();
        if let (Some(start), Some(built)) = (
            self.marks.get("prompt_start"),
            self.marks.get("prompt_built"),
        ) {
            notes.insert(
                "prompt_build_ms".to_string(),
                built
                    .saturating_duration_since(*start)
                    .as_millis()
                    .to_string(),
            );
        }
        let notes = notes
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(" ");
        let session = if self.session_id.is_empty() {
            "-"
        } else {
            &self.session_id
        };
        format!("session={session} {hops} (ms since received) {notes}")
            .trim_end()
            .to_string()
    }
}

fn current_trace() -> Option<Arc<Mutex<TurnTrace>>> {
    TURN_TRACE.with(|cell| cell.borrow().clone())
}

fn set_current_trace(trace: Option<Arc<Mutex<TurnTrace>>>) -> Option<Arc<Mutex<TurnTrace>>> {
    TURN_TRACE.with(|cell| cell.replace(trace))
}

/// Stamp `hop`, starting a trace now when the context has none or only an earlier
/// turn's (one that already passed `hop`).
pub fn turn_trace_begin(hop: &str, session_id: &str) {
    let existing = current_trace();
    let reuse = existing.as_ref().is_some_and(|trace| {
        let guard = trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !guard.marks.contains_key(hop)
    });
    if reuse {
        if let Some(trace) = existing {
            if let Ok(mut guard) = trace.lock() {
                guard.mark(hop);
            }
        }
        return;
    }
    let trace = Arc::new(Mutex::new(TurnTrace::new(session_id)));
    if let Ok(mut guard) = trace.lock() {
        guard.mark(hop);
    }
    set_current_trace(Some(trace));
}

pub fn turn_trace_mark(hop: &str) {
    if let Some(trace) = current_trace() {
        if let Ok(mut guard) = trace.lock() {
            guard.mark(hop);
        }
    }
}

pub fn turn_trace_span(name: &str, started: Instant) {
    if let Some(trace) = current_trace() {
        if let Ok(mut guard) = trace.lock() {
            guard.span(name, started);
        }
    }
}

pub fn current_turn_trace() -> Option<Arc<Mutex<TurnTrace>>> {
    current_trace()
}

/// Hold an admitted input's trace until its turn claims it (bounded at 512 entries).
pub fn park_turn_trace(key: &str, trace: TurnTrace) {
    PARKED_TRACES.with(|parked| {
        let mut parked = parked.borrow_mut();
        parked.insert(key.to_string(), Arc::new(Mutex::new(trace)));
        if parked.len() > 512 {
            if let Some(first) = parked.keys().next().cloned() {
                parked.remove(&first);
            }
        }
    });
}

/// Scope guard restoring the previous turn trace on drop.
pub struct ClaimedTurnTrace {
    trace: Arc<Mutex<TurnTrace>>,
    previous: Option<Arc<Mutex<TurnTrace>>>,
}

impl ClaimedTurnTrace {
    pub fn trace(&self) -> Arc<Mutex<TurnTrace>> {
        Arc::clone(&self.trace)
    }
}

impl Drop for ClaimedTurnTrace {
    fn drop(&mut self) {
        set_current_trace(self.previous.take());
    }
}

/// Install the parked trace (or a fresh one) for a claimed admission; restores the
/// previous context on every exit, including early returns and panics.
pub fn claimed_turn_trace(admission_id: &str, session_id: &str) -> ClaimedTurnTrace {
    let parked = PARKED_TRACES.with(|parked| parked.borrow_mut().remove(admission_id));
    let trace = parked.unwrap_or_else(|| Arc::new(Mutex::new(TurnTrace::new(session_id))));
    if let Ok(mut guard) = trace.lock() {
        guard.mark("claimed");
    }
    let previous = set_current_trace(Some(Arc::clone(&trace)));
    ClaimedTurnTrace { trace, previous }
}

/// The turn trace as `agent` may use it: the first agent to call the model in a turn
/// owns it, and child conversations get `None`.
pub fn bind_turn_trace(agent_key: usize) -> Option<Arc<Mutex<TurnTrace>>> {
    let trace = current_trace()?;
    let mut guard = trace.lock().ok()?;
    match guard.owner {
        None => guard.owner = Some(agent_key),
        Some(owner) if owner != agent_key => return None,
        Some(_) => {}
    }
    drop(guard);
    Some(trace)
}

/// Record a refusal as first output when the wire reports one by stop reason.
pub fn note_refusal(state: &ApiTimingState, stop_reason: Option<&str>) -> bool {
    if stop_reason.is_some_and(|reason| REFUSAL_STOPS.contains(&reason)) {
        note_first_output(state, "refusal");
        true
    } else {
        false
    }
}

/// Stamp the attempt's first output and, once per turn, produce the `Turn timing:` line.
pub fn note_first_output(state: &ApiTimingState, kind: &str) -> Option<String> {
    let _ = state.mark_first_output(kind);
    let trace = current_trace()?;
    let mut guard = trace.lock().ok()?;
    if guard.logged {
        return None;
    }
    guard.logged = true;
    let timing = state.current_for_caller();
    if let Some(timing) = timing {
        let timing = timing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (hop, at) in [
            ("http_send", Some(timing.send)),
            ("headers", timing.headers),
            ("first_chunk", timing.first_chunk),
            ("first_delta", timing.first_delta),
        ] {
            if let Some(at) = at {
                guard.marks.entry(hop.to_string()).or_insert(at);
            }
        }
        guard
            .notes
            .entry("first_output".to_string())
            .or_insert_with(|| {
                timing
                    .first_kind
                    .clone()
                    .unwrap_or_else(|| kind.to_string())
            });
    } else {
        guard.mark("first_delta");
    }
    Some(format!("Turn timing: {}", guard.line()))
}

// ── Exception chains and retry logging ─────────────────────────────────────────

/// Compact `Outer(msg) <- Inner(msg) <- ...` rendering, walking `source()` up to 4
/// links. Newlines are folded and each message capped at 140 characters.
pub fn flatten_exception_chain(error: &(dyn StdError + 'static)) -> String {
    let mut rendered = Vec::new();
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(link) = current {
        if rendered.len() >= 4 {
            break;
        }
        rendered.push(render_error(link));
        current = link.source().and_then(|source| {
            // `source()` is not 'static in general; use the rendered form when downcast fails.
            if let Some(typed) = source.downcast_ref::<AppError>() {
                Some(typed as &(dyn StdError + 'static))
            } else if let Some(typed) = source.downcast_ref::<std::io::Error>() {
                Some(typed as &(dyn StdError + 'static))
            } else {
                None
            }
        });
    }
    if rendered.is_empty() {
        std::any::type_name_of_val(error)
            .rsplit("::")
            .next()
            .unwrap_or("Error")
            .to_string()
    } else {
        rendered.join(" <- ")
    }
}

fn render_error(error: &(dyn StdError + 'static)) -> String {
    let type_name = error
        .source()
        .map(|_| std::any::type_name_of_val(error))
        .unwrap_or_else(|| std::any::type_name_of_val(error));
    let short_type = type_name.rsplit("::").next().unwrap_or(type_name);
    let message = error.to_string().trim().replace('\n', " ");
    let message = if message.chars().count() > 140 {
        let mut truncated: String = message.chars().take(140).collect();
        truncated.push('…');
        truncated
    } else {
        message
    };
    if message.is_empty() {
        short_type.to_string()
    } else {
        format!("{short_type}({message})")
    }
}

/// `(http_status, bytes, chunks, elapsed, ttfb, serving_provider, finish_reason_seen, upstream)`
/// as display fields for the retry log line; `-` when unknown.
#[derive(Clone, Debug, PartialEq)]
pub struct DiagFields {
    pub http_status: String,
    pub bytes: u64,
    pub chunks: u64,
    pub elapsed: f64,
    pub ttfb: String,
    pub serving_provider: String,
    pub finish_reason_seen: bool,
    pub upstream: String,
}

impl Default for DiagFields {
    fn default() -> Self {
        Self {
            http_status: "-".into(),
            bytes: 0,
            chunks: 0,
            elapsed: 0.0,
            ttfb: "-".into(),
            serving_provider: "-".into(),
            finish_reason_seen: false,
            upstream: "-".into(),
        }
    }
}

pub fn diag_fields(diag: Option<&StreamDiag>, now: f64) -> DiagFields {
    let Some(diag) = diag else {
        return DiagFields::default();
    };
    let elapsed = (now - diag.started_at).max(0.0);
    let ttfb = diag
        .first_chunk_at
        .map(|first| format_seconds((first - diag.started_at).max(0.0)))
        .unwrap_or_else(|| "-".to_string());
    let upstream = diag
        .headers
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    DiagFields {
        http_status: diag
            .http_status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "-".to_string()),
        bytes: diag.bytes,
        chunks: diag.chunks,
        elapsed,
        ttfb,
        serving_provider: diag
            .serving_provider
            .clone()
            .unwrap_or_else(|| "-".to_string()),
        finish_reason_seen: diag.finish_reason_seen,
        upstream: if upstream.is_empty() {
            "-".to_string()
        } else {
            upstream
        },
    }
}

/// Render the structured retry warning line for `log_stream_retry`.
#[allow(clippy::too_many_arguments)]
pub fn log_stream_retry_line(
    kind: &str,
    error: &(dyn StdError + 'static),
    attempt: u32,
    max_attempts: u32,
    subagent_id: Option<&str>,
    depth: u32,
    provider: &str,
    base_url: &str,
    diag: Option<&StreamDiag>,
    now: f64,
) -> String {
    let fields = diag_fields(diag, now);
    let mut summary = error.to_string().trim().replace('\n', " ");
    if summary.chars().count() > 240 {
        let mut truncated: String = summary.chars().take(240).collect();
        truncated.push('…');
        summary = truncated;
    }
    let type_name = std::any::type_name_of_val(error)
        .rsplit("::")
        .next()
        .unwrap_or("Error");
    let chain = flatten_exception_chain(error);
    format!(
        "Stream {} on attempt {}/{} — retrying. subagent_id={} depth={} provider={} base_url={} \
         error_type={} error={} chain={} http_status={} bytes={} chunks={} elapsed={} ttfb={} \
         serving_provider={} finish_reason_seen={} upstream=[{}]",
        kind,
        attempt,
        max_attempts,
        subagent_id.filter(|value| !value.is_empty()).unwrap_or("-"),
        depth,
        if provider.is_empty() { "-" } else { provider },
        if base_url.is_empty() { "-" } else { base_url },
        type_name,
        summary,
        chain,
        fields.http_status,
        fields.bytes,
        fields.chunks,
        format_seconds(fields.elapsed),
        fields.ttfb,
        fields.serving_provider,
        fields.finish_reason_seen,
        fields.upstream,
    )
}

/// Compact user-visible status line for a stream drop + retry.
pub fn emit_stream_drop_line(
    provider: &str,
    error: &(dyn StdError + 'static),
    attempt: u32,
    max_attempts: u32,
    mid_tool_call: bool,
    diag: Option<&StreamDiag>,
    now: f64,
) -> String {
    let kind = if mid_tool_call {
        "drop mid tool-call"
    } else {
        "drop"
    };
    let suffix = diag
        .filter(|diag| diag.started_at > 0.0)
        .map(|diag| format!(" after {:.1}s", (now - diag.started_at).max(0.0)))
        .unwrap_or_default();
    let type_name = std::any::type_name_of_val(error)
        .rsplit("::")
        .next()
        .unwrap_or("Error");
    format!(
        "⚠️ {} stream {} ({}){} — attempt {}/{} dropped, reconnecting",
        if provider.is_empty() {
            "provider"
        } else {
            provider
        },
        kind,
        type_name,
        suffix,
        attempt,
        max_attempts,
    )
}

/// One user-facing line when connect retries are spent.
pub fn connect_exhausted_notice(
    host_or_base_url: &str,
    attempts: u32,
    request_body_bytes: Option<u64>,
) -> String {
    let host = extract_host(host_or_base_url).unwrap_or_else(|| "the endpoint".to_string());
    let plural = if attempts == 1 { "attempt" } else { "attempts" };
    let mut line = format!("❌ Could not open a stream to {host} after {attempts} {plural}");
    match request_body_bytes {
        None => line.push_str("; the endpoint looks unreachable — try again in a moment."),
        Some(size) => {
            let kb = size.max(1).div_ceil(1024);
            let _ = write!(line, " (request {kb} KB)");
            if size >= LARGE_REQUEST_HINT_BYTES {
                line.push_str(
                    "; the endpoint or a proxy in front of it may reject requests this large.",
                );
            } else {
                line.push_str("; the endpoint looks unreachable — try again in a moment.");
            }
        }
    }
    line
}

/// Best-effort host extraction from a bare URL or endpoint string.
pub fn extract_host(url: &str) -> Option<String> {
    let without_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = without_scheme.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if let Some(stripped) = host.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        host.split(':').next()?
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Extract request body size from an error's rendered chain if it carries an
/// explicit `(request body: N bytes)` marker; returns `None` otherwise.
pub fn request_body_bytes_from_error(error: &(dyn StdError + 'static)) -> Option<u64> {
    let text = error.to_string();
    let marker = "request body: ";
    let start = text.find(marker)? + marker.len();
    let digits: String = text[start..]
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse().ok()
}
