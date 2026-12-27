//! Why the last prompt-cache miss happened, kept locally per agent and never sent anywhere.
//!
//! Port of `agent/prompt_cache_lifecycle/miss.py` (v1.1.1) reduced to the content-free facts
//! this runtime can observe: a per-session ledger of requests, piece digests (model, tools,
//! system, history), reasoning effort/thinking mode, cache scope/key and the provider-reported
//! cache read/write counters. The latest reply is classified as a hit, first reply, unreported
//! or a miss whose cause names what changed (or that nothing on our side changed).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// A reply that reads less than this share of what the previous request had cached is a miss.
pub const MISS_READ_SHARE: f64 = 0.5;
const UNEXPLAINED: &str = "unexplained";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestPiece {
    pub kind: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestFacts {
    pub pieces: Vec<RequestPiece>,
    pub effort: Option<String>,
    pub thinking: Option<String>,
    pub sent_at: f64,
    pub clock_reason: Option<String>,
    pub clock_expired: bool,
    pub session_id: String,
    pub rewrites: u64,
    pub scope: String,
    pub cache_key: String,
    pub upstream: Option<String>,
    pub route: String,
}

impl Default for RequestFacts {
    fn default() -> Self {
        Self {
            pieces: Vec::new(),
            effort: None,
            thinking: None,
            sent_at: now_epoch(),
            clock_reason: None,
            clock_expired: false,
            session_id: String::new(),
            rewrites: 0,
            scope: "main".into(),
            cache_key: String::new(),
            upstream: None,
            route: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissReport {
    pub at: f64,
    pub kind: String,
    pub cause: String,
    pub confidence: String,
    pub read_tokens: u64,
    pub write_tokens: Option<u64>,
    pub prompt_tokens: u64,
    #[serde(default)]
    pub diverged_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildTally {
    pub expected: u64,
    pub surprises: u64,
    pub written_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<MissReport>,
}

impl ChildTally {
    pub fn payload(&self) -> Value {
        json!({
            "expected": self.expected,
            "surprises": self.surprises,
            "written_tokens": self.written_tokens,
            "last": self.last,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct MissLedger {
    pub scope: String,
    pub observed: Option<String>,
    pub requests: u64,
    pub expected: u64,
    pub surprises: u64,
    pub recached_tokens: u64,
    pub written_tokens: u64,
    pub writes_unknown: u64,
    pub last: Option<MissReport>,
    pub children: Option<ChildTally>,
    answered: Option<RequestFacts>,
    answered_cached: u64,
    rewrites_pending: u64,
    in_flight: Option<RequestFacts>,
}

impl MissLedger {
    pub fn new(scope: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            ..Self::default()
        }
    }

    /// The payload surfaces carry; None before any reply was observed.
    pub fn payload(&self) -> Option<Value> {
        let observed = self.observed.as_ref()?;
        let mut out = serde_json::Map::new();
        out.insert("scope".into(), json!(self.scope));
        out.insert("observed".into(), json!(observed));
        out.insert("requests".into(), json!(self.requests));
        out.insert("expected".into(), json!(self.expected));
        out.insert("surprises".into(), json!(self.surprises));
        out.insert("recached_tokens".into(), json!(self.recached_tokens));
        out.insert("written_tokens".into(), json!(self.written_tokens));
        out.insert("writes_unknown".into(), json!(self.writes_unknown));
        out.insert("last".into(), json!(self.last));
        out.insert(
            "children".into(),
            self.children
                .as_ref()
                .map(ChildTally::payload)
                .unwrap_or(Value::Null),
        );
        Some(Value::Object(out))
    }

    pub fn begin_request(&mut self, facts: RequestFacts) {
        self.in_flight = Some(facts);
    }

    pub fn note_rewrite(&mut self) {
        self.rewrites_pending = self.rewrites_pending.saturating_add(1);
    }

    pub fn abandon_request(&mut self) {
        self.in_flight = None;
    }

    /// Fold one answered request into the ledger; returns the new miss report, if any.
    pub fn observe_response(
        &mut self,
        read: u64,
        write: Option<u64>,
        prompt: u64,
        reported: bool,
        prompt_reported: bool,
        upstream: Option<String>,
    ) -> Option<MissReport> {
        let mut current = self.in_flight.take()?;
        current.upstream = upstream;
        self.classify(current, read, write, prompt, reported, prompt_reported)
    }

    /// Pure ledger update for one reply (same rules as upstream `classify`).
    pub fn classify(
        &mut self,
        current: RequestFacts,
        read: u64,
        write: Option<u64>,
        prompt: u64,
        reported: bool,
        prompt_reported: bool,
    ) -> Option<MissReport> {
        let previous = self.answered.clone();
        let mut cached = self.answered_cached;
        self.in_flight = None;
        self.requests = self.requests.saturating_add(1);
        self.scope = current.scope.clone();
        if !reported {
            self.observed = Some("unreported".into());
            return None;
        }
        let rewritten = self.rewrites_pending > 0;
        self.rewrites_pending = 0;
        if prompt_reported && prompt > 0 {
            cached = cached.min(prompt);
        }
        let next_cached = match write {
            Some(write) => read.saturating_add(write),
            None => read.max(cached),
        };
        self.answered_cached = if next_cached > 0 { next_cached } else { cached };
        self.answered = Some(current.clone());

        let Some(previous) = previous else {
            self.observed = Some("first".into());
            return None;
        };
        if cached == 0 {
            self.observed = Some("first".into());
            return None;
        }
        if (read as f64) >= cached as f64 * MISS_READ_SHARE {
            self.observed = Some("hit".into());
            return None;
        }
        self.observed = Some("miss".into());
        let (mut kind, mut cause, point) = cause_for(&previous, &current);
        if kind == "surprise" && rewritten {
            kind = "expected".to_owned();
            cause = "compaction".into();
        }
        if kind == "expected" {
            self.expected = self.expected.saturating_add(1);
        } else {
            self.surprises = self.surprises.saturating_add(1);
            self.recached_tokens = self
                .recached_tokens
                .saturating_add(prompt.saturating_sub(read));
            self.written_tokens = self.written_tokens.saturating_add(write.unwrap_or(0));
            if write.is_none() {
                self.writes_unknown = self.writes_unknown.saturating_add(1);
            }
        }
        let confidence = if kind == "expected" {
            "expected"
        } else {
            match cause.as_str() {
                "expired" => "possible",
                UNEXPLAINED => "unknown",
                _ => "likely",
            }
        };
        let report = MissReport {
            at: current.sent_at,
            kind,
            cause,
            confidence: confidence.into(),
            read_tokens: read,
            write_tokens: write,
            prompt_tokens: prompt,
            diverged_at: point,
        };
        self.last = Some(report.clone());
        Some(report)
    }

    /// Fold a subagent's miss into this root chat's children tally.
    pub fn fold_child(&mut self, report: &MissReport) {
        let tally = self.children.get_or_insert_with(ChildTally::default);
        if report.kind == "expected" {
            tally.expected = tally.expected.saturating_add(1);
        } else {
            tally.surprises = tally.surprises.saturating_add(1);
            tally.written_tokens = tally
                .written_tokens
                .saturating_add(report.write_tokens.unwrap_or(0));
        }
        tally.last = Some(report.clone());
    }
}

fn cause_for(previous: &RequestFacts, current: &RequestFacts) -> (String, String, String) {
    let point = diverged_at(&previous.pieces, &current.pieces);
    let expected_reason = |reason: &str| match reason {
        "compacted" => Some("compaction"),
        "route_changed" => Some("route_change"),
        "session_rotated" => Some("new_session"),
        _ => None,
    };
    if let Some(reason) = current.clock_reason.as_deref() {
        if reason != previous.clock_reason.as_deref().unwrap_or("") {
            if let Some(mapped) = expected_reason(reason) {
                return ("expected".into(), mapped.into(), point);
            }
        }
    }
    if current.session_id != previous.session_id {
        return ("expected".into(), "new_session".into(), point);
    }
    if current.rewrites != previous.rewrites {
        return ("expected".into(), "compaction".into(), point);
    }
    if !current.route.is_empty() && !previous.route.is_empty() && current.route != previous.route {
        return ("expected".into(), "route_change".into(), point);
    }
    if point == "model" {
        return ("expected".into(), "route_change".into(), point);
    }
    if upstreams_differ(previous.upstream.as_deref(), current.upstream.as_deref()) {
        return ("surprise".into(), "upstream_changed".into(), point);
    }
    if current.scope != previous.scope || current.cache_key != previous.cache_key {
        return ("surprise".into(), "scope_changed".into(), point);
    }
    let mapped = match point.as_str() {
        "tools" => Some("tools_changed"),
        "system" => Some("system_changed"),
        "user" | "assistant" | "tool" | "other" | "truncated" => Some("history_changed"),
        _ => None,
    };
    if let Some(cause) = mapped {
        return ("surprise".into(), cause.into(), point);
    }
    if current.thinking != previous.thinking {
        return ("surprise".into(), "thinking_changed".into(), point);
    }
    if current.effort != previous.effort {
        return ("surprise".into(), "effort_changed".into(), point);
    }
    if current.clock_expired {
        return ("surprise".into(), "expired".into(), point);
    }
    ("surprise".into(), UNEXPLAINED.into(), point)
}

fn upstreams_differ(previous: Option<&str>, current: Option<&str>) -> bool {
    match (previous, current) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

fn diverged_at(previous: &[RequestPiece], current: &[RequestPiece]) -> String {
    if previous.len() != current.len() {
        return "truncated".into();
    }
    for (a, b) in previous.iter().zip(current) {
        if a.kind != b.kind || a.digest != b.digest {
            return a.kind.clone();
        }
    }
    String::new()
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Build content-free request facts from the actual request pieces (model, tools, system, history).
#[allow(clippy::too_many_arguments)]
pub fn facts_for_request(
    session_id: &str,
    provider: &str,
    model: &str,
    base_url: &str,
    scope: &str,
    tools: &[Value],
    system: Option<&str>,
    messages: &[Value],
    effort: Option<&str>,
    thinking: Option<&str>,
) -> RequestFacts {
    let mut pieces = Vec::new();
    pieces.push(RequestPiece {
        kind: "model".into(),
        digest: hash_bytes(format!("{provider}|{base_url}|{model}").as_bytes()),
    });
    let tools_json = serde_json::to_vec(tools).unwrap_or_default();
    pieces.push(RequestPiece {
        kind: "tools".into(),
        digest: hash_bytes(&tools_json),
    });
    if let Some(system) = system {
        pieces.push(RequestPiece {
            kind: "system".into(),
            digest: hash_bytes(system.as_bytes()),
        });
    }
    for message in messages {
        let kind = message
            .get("role")
            .and_then(Value::as_str)
            .map(|role| match role {
                "user" | "assistant" | "tool" | "system" => role,
                _ => "other",
            })
            .unwrap_or("other");
        let body = serde_json::to_vec(message).unwrap_or_default();
        pieces.push(RequestPiece {
            kind: kind.into(),
            digest: hash_bytes(&body),
        });
    }
    let route = hash_bytes(format!("{provider}|{base_url}|{model}").as_bytes());
    RequestFacts {
        pieces,
        effort: effort.map(str::to_owned),
        thinking: thinking.map(str::to_owned),
        sent_at: now_epoch(),
        clock_reason: None,
        clock_expired: false,
        session_id: session_id.to_owned(),
        rewrites: 0,
        scope: scope.to_owned(),
        cache_key: String::new(),
        upstream: None,
        route,
    }
}

/// `/context` evidence line describing the last miss, or None before any reply was observed.
pub fn render_miss_line(payload: Option<&Value>) -> Option<String> {
    let payload = payload?.as_object()?;
    let mut lines = vec![render_own(payload)];
    if let Some(children) = payload.get("children").and_then(Value::as_object) {
        let expected = children
            .get("expected")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let surprises = children
            .get("surprises")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        lines.push(format!(
            "Subagent misses: {expected} expected, {surprises} unexpected."
        ));
    }
    Some(lines.join(" "))
}

fn render_own(payload: &serde_json::Map<String, Value>) -> String {
    let expected = payload.get("expected").and_then(Value::as_u64).unwrap_or(0);
    let surprises = payload
        .get("surprises")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let last = payload.get("last").and_then(Value::as_object);
    let unreported = payload.get("observed").and_then(Value::as_str) == Some("unreported");
    if unreported && expected + surprises == 0 && last.is_none() {
        return "Cache misses: unknown (this provider does not report cache reads).".into();
    }
    let unknown = payload
        .get("writes_unknown")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let written = payload
        .get("written_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let recached = payload
        .get("recached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut counts = if unknown > 0 && unknown >= surprises {
        format!(
            "Misses: {expected} expected, {surprises} unexpected (writes not reported; ~{recached} estimated re-cached)."
        )
    } else if unknown > 0 {
        format!(
            "Misses: {expected} expected, {surprises} unexpected ({written} tokens written, as reported; {unknown} of them did not report writes; ~{recached} estimated re-cached)."
        )
    } else {
        format!(
            "Misses: {expected} expected, {surprises} unexpected ({written} tokens written, as reported; ~{recached} estimated re-cached)."
        )
    };
    if unreported {
        counts.push_str(" The latest reply did not report cache reads.");
    }
    let Some(last) = last else {
        return format!("No cache miss yet. {counts}");
    };
    let cause = cause_label(
        last.get("cause")
            .and_then(Value::as_str)
            .unwrap_or(UNEXPLAINED),
    );
    let confidence = confidence_label(
        last.get("confidence")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
    );
    let at = format_clock(last.get("at").and_then(Value::as_f64).unwrap_or(0.0));
    format!("Last cache miss at {at}: {cause} ({confidence}). {counts}")
}

fn cause_label(cause: &str) -> &'static str {
    match cause {
        "compaction" => "compaction",
        "route_change" => "model or route switch",
        "new_session" => "new session",
        "tools_changed" => "tool list changed",
        "system_changed" => "system prompt changed",
        "history_changed" => "earlier messages changed",
        "effort_changed" => "reasoning effort changed",
        "thinking_changed" => "thinking mode changed",
        "expired" => "cache had expired",
        "upstream_changed" => "a different upstream served it",
        "scope_changed" => "cache scope changed",
        _ => "no change found locally",
    }
}

fn confidence_label(confidence: &str) -> &'static str {
    match confidence {
        "expected" => "expected",
        "likely" => "likely",
        "possible" => "possible",
        _ => "cause unknown",
    }
}

fn format_clock(epoch_secs: f64) -> String {
    let secs = epoch_secs.max(0.0) as i64;
    let local = secs.rem_euclid(86_400);
    format!("{:02}:{:02}", local / 3600, (local % 3600) / 60)
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Convenience for callers that only have a message map keyed by role.
pub fn pieces_from_messages(messages: &[Value]) -> Vec<RequestPiece> {
    messages
        .iter()
        .map(|message| {
            let body = serde_json::to_vec(message).unwrap_or_default();
            RequestPiece {
                kind: "other".into(),
                digest: hash_bytes(&body),
            }
        })
        .collect()
}

/// Digest map helper for callers building facts piecewise.
pub fn piece_digest(value: &Value) -> String {
    hash_bytes(&serde_json::to_vec(value).unwrap_or_default())
}

pub fn payload_children_count(payload: &Value) -> (u64, u64) {
    let Some(children) = payload.get("children").and_then(Value::as_object) else {
        return (0, 0);
    };
    (
        children
            .get("expected")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        children
            .get("surprises")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
}

#[allow(dead_code)]
fn _assert_map_shape() -> BTreeMap<String, String> {
    BTreeMap::new()
}
