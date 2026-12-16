//! Session rules: the pure decisions the gateway, CLI and store share (PORT-CHECKLIST L5-09).
//!
//! The oracle keeps these rules in `session_rules/` (18 modules) so the application and every
//! storage backend answer the same questions. This module is the Rust candidate's one home for
//! them. Every rule is a pure function of its arguments: no I/O, no clock reads (callers pass
//! the instant they captured), no global state, and no dependency on the gateway or the store.
//!
//! # Rule families
//!
//! - **Session creation** — the `YYYYMMDD_HHMMSS_<hex>` id shape and every derived id shape a
//!   surface mints (`session_ids.py`); the creation-surface labels and their provenance
//!   (`surfaces.py`); per-profile scope and owner checks.
//! - **Turns** — freshness fences (`stale_epoch` / `stale_generation` / `unknown_execution`),
//!   the one-terminal-winner claim (cancel, settle, mark-unknown), and pending-admission
//!   admission/claim (`persistence.authority.admissions`, `ADMISSION_QUEUE_MAX`).
//! - **Surfaces** — which surface may resume which session: the `latest` family filter and the
//!   agent-surface ownership of a session's source/created_source.
//! - **Media and attachments** — native admission media references, hosted prompt documents,
//!   spillover/prune archive pointers and their retirement candidates (`media.py`), and the
//!   compaction of a settled API admission's stored payload, including inline audio omission in
//!   `text` and kept `history` (`api_payloads.py`).
//! - **Durable message projection** — the text-only DB shape of saved history (`turns.py`):
//!   multimodal snippets, image `[screenshot]` markers with optional detail, and the audio
//!   omission marker.
//! - **Imports** — foreign session acceptance: shape, id, message and byte limits, per-field
//!   typing, and per-entry rejection without aborting the rest (`imports.py`).
//! - **Results** — what a caller may read (`settled_result` fences) and the current-turn
//!   projection of an agent result, including the post-compaction anchor search (`results.py`).
//!
//! [`evaluate`] is the single dispatch entry point: `evaluate(rule, context) -> Verdict`. Contexts
//! are JSON so the gateway's wire payloads can be passed in unchanged; a malformed context is a
//! refusal with `invalid_params`, never a panic. The typed functions are public for callers that
//! already hold a typed value (and are the functions the table tests exercise directly).
//!
//! # Oracle constants carried here
//!
//! `IMPORT_MAX_MESSAGES_PER_SESSION` is the pinned oracle's 10_000. `persistence.rs` currently
//! caps at 20_000; that file is outside this lane's ownership, so the divergence is recorded in
//! the lane report rather than edited.

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

// ── Limits and wire vocabularies ────────────────────────────────────────────────────────────

/// Interactive surfaces (CLI, TUI, agent, branches, imports) share 6 hex characters; the
/// Desktop's session-id candidate regex is pinned to that width. Gateway keys use 8 and
/// portability imports 12.
pub const DEFAULT_SESSION_ID_HEX_LEN: usize = 6;

/// `strftime` shape of the stamp in a minted session id.
pub const SESSION_ID_TIMESTAMP_FORMAT: &str = "%Y%m%d_%H%M%S";

/// Default goal turn budget (`session_rules/automation.py` `DEFAULT_MAX_TURNS`); v1.0.4 raised
/// it from 20 to 250. `goal::DEFAULT_MAX_TURNS` re-exports this single value.
pub const DEFAULT_MAX_TURNS: u32 = 250;

/// Queued inputs one session holds; `admit` refuses the next with `queue_full`.
pub const ADMISSION_QUEUE_MAX: u64 = 32;

/// Outcomes a started admission may settle with.
pub const SETTLE_OUTCOMES: [&str; 4] = ["completed", "interrupted", "rejected", "failed"];

/// Largest accepted import payload, in sessions.
pub const IMPORT_MAX_SESSIONS: usize = 500;
/// Per-session message cap.
pub const IMPORT_MAX_MESSAGES_PER_SESSION: usize = 10_000;
/// Whole-payload message cap.
pub const IMPORT_MAX_TOTAL_MESSAGES: usize = 50_000;
/// Whole-payload byte cap.
pub const IMPORT_MAX_TOTAL_BYTES: usize = 25 * 1024 * 1024;
/// Per-session byte cap.
pub const IMPORT_MAX_SESSION_BYTES: usize = 5 * 1024 * 1024;

/// Trust window for stored instants (`persistence.core.conventions`): epoch 0 through 4.2e9.
pub const STORED_EPOCH_MIN: f64 = 0.0;
pub const STORED_EPOCH_MAX: f64 = 4_200_000_000.0;

/// `messages.display_kind` of a mid-turn steer row.
pub const STEER_DISPLAY_KIND: &str = "steer";
/// Creation labels human pickers hide.
pub const INTERNAL_LISTING_SOURCES: [&str; 3] = ["kanban", "tool", "oneshot"];
/// Local surfaces whose unrouted rows the native resume adopts.
pub const LEGACY_LOCAL_SOURCES: [&str; 7] =
    ["cli", "tui", "gui", "desktop", "oneshot", "tool", "acp"];

/// Creation label -> agent surface. `tool` and `oneshot` run as the CLI but keep their own
/// stored label so pickers hide them.
const SURFACES: [(&str, &str); 6] = [
    ("cli", "cli"),
    ("tui", "tui"),
    ("gui", "desktop"),
    ("acp", "acp"),
    ("tool", "cli"),
    ("oneshot", "cli"),
];
/// Every other creation label is rewritten to `source='local'` on peer refresh.
const STORED_AS_LOCAL: [&str; 4] = ["cli", "tui", "gui", "acp"];
/// Routing labels and the accounting placeholder: never a creating surface.
const NOT_A_SURFACE: [&str; 3] = ["", "local", "unknown"];

/// The handoff marker every shipped summary prefix opens with.
const HANDOFF_MARKER_PREFIX: &str = "[CONTEXT COMPACTION — REFERENCE ONLY]";
const LEGACY_SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY]:";
/// Explicit end boundary of a standalone handoff; live content follows it.
const SUMMARY_END_MARKER: &str =
    "--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---";
const MERGED_PRIOR_CONTEXT_HEADER: &str = "[PRIOR CONTEXT — for reference only; not a new message]";
const MERGED_SUMMARY_DELIMITER: &str = "[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]";
const TODO_INJECTION_HEADER: &str =
    "[Your active task list was preserved across context compression]\n";

const COMPRESSION_CONTINUATION_USER_CONTENT: &str =
    "Continue from the compressed conversation context above. \
     This marker exists because no human user turn was available.";
const LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT: &str =
    "Continue from the compressed conversation context above. This marker exists because the \
     compacted transcript contained no preserved user turn.";
const MAX_ITERATIONS_SUMMARY_REQUEST: &str =
    "You've reached the maximum number of tool-calling iterations allowed. Please provide a final \
     response summarizing what you've found and accomplished so far, without calling any more tools.";
const CODEX_INCOMPLETE_NUDGE: &str =
    "[System: Your previous response contained only internal reasoning and never produced a \
     visible answer or tool call. Do not keep thinking. Produce your final answer as plain text \
     now (or make the tool call you were planning).]";
const CODEX_ACK_CONTINUATION_NUDGE: &str =
    "[System: Continue now. Execute the required tool calls and only send your final answer \
     after completing the task.]";
const DEGENERATE_FINAL_NUDGE: &str =
    "[System: Your previous message ended the turn with a fragment that is not a usable answer. \
     If the task is unfinished, continue it and then give the complete answer. If that fragment \
     WAS your complete answer, send it again exactly as before.]";
const DROPPED_TOOLCALL_NUDGE_CONTENT: &str =
    "Your previous turn indicated a tool call but none was included. Do not narrate a plan or \
     restate intent — issue the actual tool call now to continue the task.";
const EMPTY_TOOL_RESPONSE_NUDGE: &str =
    "You just executed tool calls but returned an empty response. Please process the tool \
     results above and continue with the task.";
const LENGTH_CONTINUATION_NETWORK_STUB: &str =
    "[System: The previous response was cut off by a network error mid-stream — a transport \
     interruption, NOT a change in your capabilities. Your tools are still fully available; call \
     them as normal and ignore any earlier claim that you lack tool access. Continue the task \
     from where you left off. Do not restart or repeat prior text.]";
const LENGTH_CONTINUATION_OUTPUT_LIMIT: &str =
    "[System: Your previous response was truncated by the output length limit. Continue exactly \
     where you left off. Do not restart or repeat prior text. Finish the answer directly.]";
const LEGACY_LENGTH_CONTINUATION_NETWORK_STUB: &str =
    "[System: The previous response was cut off by a network error mid-stream. Continue exactly \
     where you left off. Do not restart or repeat prior text. Finish the answer directly.]";
const BACKGROUND_PROCESS_NOTIFICATION_PREFIX: &str = "[IMPORTANT: Background process ";
const LENGTH_CONTINUATION_DROPPED_TOOLS_PREFIX: &str = "[System: Your previous tool call ";

const SYNTHETIC_USER_TURNS: [&str; 13] = [
    COMPRESSION_CONTINUATION_USER_CONTENT,
    LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT,
    MAX_ITERATIONS_SUMMARY_REQUEST,
    CODEX_INCOMPLETE_NUDGE,
    CODEX_ACK_CONTINUATION_NUDGE,
    DEGENERATE_FINAL_NUDGE,
    DROPPED_TOOLCALL_NUDGE_CONTENT,
    EMPTY_TOOL_RESPONSE_NUDGE,
    LENGTH_CONTINUATION_NETWORK_STUB,
    LEGACY_LENGTH_CONTINUATION_NETWORK_STUB,
    LENGTH_CONTINUATION_OUTPUT_LIMIT,
    LENGTH_CONTINUATION_DROPPED_TOOLS_PREFIX,
    BACKGROUND_PROCESS_NOTIFICATION_PREFIX,
];
const SYNTHETIC_USER_TURN_PREFIXES: [&str; 3] = [
    BACKGROUND_PROCESS_NOTIFICATION_PREFIX,
    TODO_INJECTION_HEADER,
    LENGTH_CONTINUATION_DROPPED_TOOLS_PREFIX,
];

const HOSTED_DOCUMENT_LINE: &str = "\n[Shared attachment] file: ";
const API_IMAGE_MIME_EXTENSIONS: [(&str, &str); 4] = [
    ("image/png", ".png"),
    ("image/jpeg", ".jpg"),
    ("image/gif", ".gif"),
    ("image/webp", ".webp"),
];
/// A settled admission's inline `data:` image is replaced by this reference to its committed bytes.
const RETAINED_PREFIX: &str = "hermes-retained:";
const SPILLOVER_SUBDIR: &str = "cache/spillover";
const PRUNED_SUBDIR: &str = "cache/pruned";

// ── Verdict and refusal ────────────────────────────────────────────────────────────────────

/// A rule refusal. `code` is the stable wire vocabulary (`stale_generation`, `queue_full`,
/// `profile_mismatch`, ...); `detail` is operator-facing context and is never compared by
/// callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub detail: String,
}

impl Refusal {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.detail)
    }
}

/// One rule's decision. Data-producing rules carry their answer in `Allow`; refusals carry the
/// same stable codes the gateway puts on the wire.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Allow(Value),
    Refuse(Refusal),
}

impl Verdict {
    /// The stable result code: `"ok"` for an allowed rule, else the refusal code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Allow(_) => "ok",
            Self::Refuse(refusal) => refusal.code,
        }
    }

    pub fn allows(&self) -> bool {
        matches!(self, Self::Allow(_))
    }

    pub fn value(&self) -> Option<&Value> {
        match self {
            Self::Allow(value) => Some(value),
            Self::Refuse(_) => None,
        }
    }

    pub fn refusal(&self) -> Option<&Refusal> {
        match self {
            Self::Allow(_) => None,
            Self::Refuse(refusal) => Some(refusal),
        }
    }
}

fn invalid_params(detail: impl Into<String>) -> Refusal {
    Refusal::new("invalid_params", detail)
}

fn stale_epoch(detail: impl Into<String>) -> Refusal {
    Refusal::new("stale_epoch", detail)
}

fn stale_generation(detail: impl Into<String>) -> Refusal {
    Refusal::new("stale_generation", detail)
}

fn unknown_execution(detail: impl Into<String>) -> Refusal {
    Refusal::new("unknown_execution", detail)
}

// ── Rule catalogue ─────────────────────────────────────────────────────────────────────────

/// Every decision [`evaluate`] dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Shape and recognizer classification of a session id.
    SessionId,
    /// Mint `<timestamp>_<hex>` at a caller-captured instant.
    MintSessionId,
    /// Reject a creation label that is not a surface.
    CreateSource,
    /// `created_source` provenance for a policy or live label.
    CreatedSurface,
    /// Whether a surface (or `latest` family) may resume a session source.
    ResumeSurface,
    /// Per-profile and per-owner scope.
    ProfileScope,
    /// Epoch/generation/unknown-execution freshness fence.
    TurnFreshness,
    /// First terminal claim: cancel, settle, or mark unknown.
    TerminalWinner,
    /// Pending-admission admission and claim.
    PendingAdmission,
    /// Native media references a payload holds.
    AdmissionMedia,
    /// Retained documents a hosted prompt names.
    HostedDocuments,
    /// Spillover/prune archive pointers in transcript text.
    ArchiveReferences,
    /// What a settled API admission's stored payload keeps.
    CompactedApiPayload,
    /// Foreign session acceptance.
    ImportPayload,
    /// Current-turn projection of an agent result.
    CompactResult,
    /// What a caller may read from a settled admission result.
    ReadResult,
}

/// The one dispatch entry point: `evaluate(rule, context) -> Verdict`. A missing or mistyped
/// context field refuses with `invalid_params`; a rule's own refusal wins unchanged.
pub fn evaluate(rule: Rule, context: &Value) -> Verdict {
    let outcome = match rule {
        Rule::SessionId => eval_session_id(context),
        Rule::MintSessionId => eval_mint_session_id(context),
        Rule::CreateSource => eval_create_source(context),
        Rule::CreatedSurface => eval_created_surface(context),
        Rule::ResumeSurface => eval_resume_surface(context),
        Rule::ProfileScope => eval_profile_scope(context),
        Rule::TurnFreshness => eval_turn_freshness(context),
        Rule::TerminalWinner => eval_terminal_winner(context),
        Rule::PendingAdmission => eval_pending_admission(context),
        Rule::AdmissionMedia => eval_admission_media(context),
        Rule::HostedDocuments => eval_hosted_documents(context),
        Rule::ArchiveReferences => eval_archive_references(context),
        Rule::CompactedApiPayload => eval_compacted_api_payload(context),
        Rule::ImportPayload => eval_import_payload(context),
        Rule::CompactResult => eval_compact_result(context),
        Rule::ReadResult => eval_read_result(context),
    };
    match outcome {
        Ok(value) => Verdict::Allow(value),
        Err(refusal) => Verdict::Refuse(refusal),
    }
}

// ── Session ids ────────────────────────────────────────────────────────────────────────────

fn is_digit(byte: u8) -> bool {
    byte.is_ascii_digit()
}

fn all_digits(bytes: &[u8]) -> bool {
    bytes.iter().copied().all(is_digit)
}

fn all_lower_hex(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// True when `value` starts with the canonical `YYYYMMDD_HHMMSS_` stamp.
pub fn is_session_id_shape(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 16
        && all_digits(&bytes[..8])
        && bytes[8] == b'_'
        && all_digits(&bytes[9..15])
        && bytes[15] == b'_'
}

/// True when `value` has the shape of an id one of this repo's surfaces really mints.
///
/// The recognition side of the minting contract: salvage uses this to tell a session id from an
/// arbitrary cell. The recognizers are, in order: the canonical stamp, `cron_<job>_<stamp>`,
/// `bg_<HHMMSS_>?<hex6>`, `room_<hex32>`, `api_<unix>_<hex8>`, `api-<hex16>`, `run_<hex32>`, and
/// a UUIDv4.
pub fn is_known_session_id(value: &str) -> bool {
    is_session_id_shape(value)
        || is_cron_session_id(value)
        || is_bg_session_id(value)
        || is_room_session_id(value)
        || is_api_session_id(value)
        || is_api_dash_session_id(value)
        || is_run_session_id(value)
        || is_uuid4(value)
}

fn is_cron_session_id(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("cron_") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 17 {
        // one job character + the 16-byte `_dddddddd_dddddd` stamp
        return false;
    }
    let split = bytes.len() - 16;
    let job = &bytes[..split];
    let stamp = &bytes[split..];
    !job.is_empty()
        && job[0].is_ascii_alphanumeric()
        && job
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && stamp[0] == b'_'
        && all_digits(&stamp[1..9])
        && stamp[9] == b'_'
        && all_digits(&stamp[10..16])
}

fn is_bg_session_id(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("bg_") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() == 6 {
        return all_lower_hex(bytes);
    }
    bytes.len() == 13 && all_digits(&bytes[..6]) && bytes[6] == b'_' && all_lower_hex(&bytes[7..])
}

fn is_room_session_id(value: &str) -> bool {
    value
        .strip_prefix("room_")
        .is_some_and(|rest| rest.len() == 32 && all_lower_hex(rest.as_bytes()))
}

fn is_api_session_id(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("api_") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 18 {
        // 9 date digits + '_' + 8 hex
        return false;
    }
    let split = bytes.len() - 9;
    all_digits(&bytes[..split]) && bytes[split] == b'_' && all_lower_hex(&bytes[split + 1..])
}

fn is_api_dash_session_id(value: &str) -> bool {
    value
        .strip_prefix("api-")
        .is_some_and(|rest| rest.len() == 16 && all_lower_hex(rest.as_bytes()))
}

fn is_run_session_id(value: &str) -> bool {
    value
        .strip_prefix("run_")
        .is_some_and(|rest| rest.len() == 32 && all_lower_hex(rest.as_bytes()))
}

fn is_uuid4(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    let groups = [(0usize, 8usize), (9, 13), (14, 18), (19, 23), (24, 36)];
    let separators = [8usize, 13, 18, 23];
    if separators.iter().any(|index| bytes[*index] != b'-') {
        return false;
    }
    if groups
        .iter()
        .any(|(start, end)| !all_lower_hex(&bytes[*start..*end]))
    {
        return false;
    }
    bytes[14] == b'4' && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
}

/// `<stamp>_<hex>` for a caller-supplied stamp and hex tail. Public so tests and replay
/// fixtures can pin the whole id; production callers use [`mint_session_id_at`].
pub fn format_session_id(now: DateTime<Utc>, hex: &str) -> String {
    let stamp = now.format(SESSION_ID_TIMESTAMP_FORMAT).to_string();
    format!("{stamp}_{hex}")
}

/// Mint a fresh session id at `now` with `hex_len` random hex characters.
///
/// `now` pins the timestamp to a clock the caller already captured (`agent.session_start`) so
/// the id and the durable row agree to the second.
pub fn mint_session_id_at(now: DateTime<Utc>, hex_len: usize) -> String {
    let hex_len = hex_len.min(32);
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        // Writing into a String cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    format_session_id(now, &hex[..hex_len])
}

/// Mint a fresh session id with the interactive surface's 6-hex tail.
pub fn mint_session_id(now: DateTime<Utc>) -> String {
    mint_session_id_at(now, DEFAULT_SESSION_ID_HEX_LEN)
}

// ── Creation surfaces and resume families ─────────────────────────────────────────────────

/// `created_source` for a policy or live label.
///
/// `local` and `unknown` are not surfaces. A label stored as `local` maps through the creation
/// table (`gui` is `desktop`). Any other label, including `tool` and `oneshot`, is kept as
/// itself: created_source is provenance.
pub fn created_surface(label: Option<&str>) -> Option<&str> {
    let label = label?;
    if NOT_A_SURFACE.contains(&label) {
        return None;
    }
    if !STORED_AS_LOCAL.contains(&label) {
        // ``tool`` and ``oneshot`` run as the CLI but keep their own stored label.
        return Some(label);
    }
    match SURFACES.iter().find(|(creation, _)| *creation == label) {
        Some((_, surface)) => Some(*surface),
        None => Some(label),
    }
}

/// Whether a creation label's rows are stored `source='local'` on peer refresh.
pub fn stored_as_local(label: &str) -> bool {
    STORED_AS_LOCAL.contains(&label)
}

/// Agent surface of a creation label or already-mapped surface.
///
/// `tool` and `oneshot` are not aliases of `cli` here: their rows keep their own label. A
/// routing or automation label (`cron`, `kanban`, `api_server`, ...) has no agent surface.
pub fn agent_surface(label: &str) -> Option<&str> {
    match label {
        "cli" => Some("cli"),
        "tui" => Some("tui"),
        "gui" | "desktop" => Some("desktop"),
        "acp" => Some("acp"),
        "tool" => Some("tool"),
        "oneshot" => Some("oneshot"),
        _ => None,
    }
}

/// Whether a surface is a valid creation label (`session.create`'s `source` field).
pub fn is_creation_source(label: &str) -> bool {
    SURFACES.iter().any(|(creation, _)| *creation == label)
}

/// Whether a creation label has no surface of its own.
pub fn is_not_a_surface(label: &str) -> bool {
    NOT_A_SURFACE.contains(&label)
}

/// The `latest` family filter: `cli` matches the CLI's own rows and finite one-shot runs; `tui`
/// matches TUI rows. `latest` never names anything else.
pub fn latest_family_matches(family: &str, source: &str) -> bool {
    match family {
        "cli" => matches!(source, "cli" | "oneshot"),
        "tui" => source == "tui",
        _ => false,
    }
}

/// Whether `surface` may resume a session whose stored `source` is `source`.
///
/// A row stored as `local` is owned by the surface named in its `created_source`; a legacy row
/// keeps its creation label (`desktop` and `gui` are the same agent surface). Routing and
/// automation labels have no local surface, so no local surface resumes them through this rule
/// (their own platform lane authorizes them).
pub fn surface_resumes_source(surface: &str, source: &str, created_source: Option<&str>) -> bool {
    let Some(want) = agent_surface(surface) else {
        return false;
    };
    let have = if source == "local" {
        created_source.and_then(agent_surface)
    } else {
        agent_surface(source)
    };
    have == Some(want)
}

// ── Profile and owner scope ───────────────────────────────────────────────────────────────

/// One session operation's scope facts.
#[derive(Debug, Clone, Copy)]
pub struct ProfileScope<'a> {
    /// The gateway/profile process's configured profile.
    pub configured: &'a str,
    /// The connection grant's profile, when the caller has one.
    pub grant_profile: Option<&'a str>,
    /// The profile the request asked for, when it named one.
    pub requested: Option<&'a str>,
    /// The stored session's profile, when the session already exists.
    pub session_profile: Option<&'a str>,
    /// The authenticated caller.
    pub subject: &'a str,
    /// The stored session's owner, when the session already exists.
    pub owner_subject: Option<&'a str>,
}

/// THE profile/owner rule: a session belongs to exactly one profile, that profile must be this
/// process's, and only its owner may touch it. A request that names another profile is
/// `profile_mismatch`; a caller who is not the owner is `permission_denied`.
pub fn check_profile_scope(scope: &ProfileScope<'_>) -> Result<(), Refusal> {
    if scope.configured.is_empty() {
        return Err(invalid_params("configured profile must not be empty"));
    }
    let profile_mismatch = scope
        .grant_profile
        .is_some_and(|profile| profile != scope.configured)
        || scope
            .requested
            .is_some_and(|profile| profile != scope.configured)
        || scope
            .session_profile
            .is_some_and(|profile| profile != scope.configured);
    if profile_mismatch {
        return Err(Refusal::new(
            "profile_mismatch",
            format!("session scope is not profile {:?}", scope.configured),
        ));
    }
    if scope
        .owner_subject
        .is_some_and(|owner| owner != scope.subject)
    {
        return Err(Refusal::new(
            "permission_denied",
            "session is owned by another subject",
        ));
    }
    Ok(())
}

// ── Turn rules: freshness, one terminal winner, pending admission ────────────────────────

/// Where an admission is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionState {
    Queued,
    Started,
    Unknown,
    Terminal,
}

impl ExecutionState {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "started" => Some(Self::Started),
            "unknown" => Some(Self::Unknown),
            "terminal" => Some(Self::Terminal),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Started => "started",
            Self::Unknown => "unknown",
            Self::Terminal => "terminal",
        }
    }
}

/// The fence facts for one admission claim.
#[derive(Debug, Clone, Copy)]
pub struct Freshness {
    /// The authority epoch this process is running under.
    pub authority_epoch: Option<u64>,
    /// The admission row's owner epoch.
    pub admission_epoch: Option<u64>,
    /// The session's current execution generation.
    pub runtime_generation: Option<u64>,
    /// The admission row's execution generation.
    pub admission_generation: Option<u64>,
    pub state: ExecutionState,
}

/// Whether this claim is fresh enough to proceed: an `unknown` admission refuses
/// `unknown_execution`; a started claim must carry both fences and they must match (fail closed
/// when the caller did not supply them), else `stale_epoch`/`stale_generation`. A queued or
/// terminal row may carry an older queued-owner epoch or a historical generation; those are not
/// stale claims, so neither is compared.
pub fn check_freshness(freshness: &Freshness) -> Result<(), Refusal> {
    if freshness.state == ExecutionState::Unknown {
        return Err(unknown_execution("admission execution is unknown"));
    }
    if freshness.state == ExecutionState::Started {
        let (Some(authority), Some(owner)) = (freshness.authority_epoch, freshness.admission_epoch)
        else {
            return Err(stale_epoch(
                "a started claim requires both authority and admission epochs",
            ));
        };
        if authority != owner {
            return Err(stale_epoch(format!(
                "authority epoch {authority} does not own admission epoch {owner}"
            )));
        }
        let (Some(runtime), Some(admission)) =
            (freshness.runtime_generation, freshness.admission_generation)
        else {
            return Err(stale_generation(
                "a started claim requires both runtime and admission generations",
            ));
        };
        if runtime != admission {
            return Err(stale_generation(format!(
                "runtime generation {runtime} does not match admission generation {admission}"
            )));
        }
    }
    Ok(())
}

/// The first-terminal-claim verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimKind {
    Cancel,
    Settle,
    MarkUnknown,
}

impl ClaimKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cancel" => Some(Self::Cancel),
            "settle" => Some(Self::Settle),
            "mark_unknown" => Some(Self::MarkUnknown),
            _ => None,
        }
    }
}

/// One claim on an admission's terminal transition.
#[derive(Debug, Clone, Copy)]
pub struct TerminalClaim<'a> {
    pub kind: ClaimKind,
    pub status: ExecutionState,
    /// The existing terminal outcome, when the row is already terminal.
    pub outcome: Option<&'a str>,
    pub authority_epoch: Option<u64>,
    pub owner_epoch: Option<u64>,
    pub runtime_generation: Option<u64>,
    pub admission_generation: Option<u64>,
}

/// The winner of a terminal claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalDecision {
    /// `"cancel"`, `"settle"`, `"mark_unknown"`, or `"replay"`.
    pub winner: &'static str,
    /// The status the row holds after this claim (`terminal`, `unknown`), or the replayed one.
    pub status: &'static str,
    pub outcome: Option<String>,
    /// True when the row was already in the claimed state and nothing is written.
    pub replayed: bool,
}

/// Exactly one of cancel, settle or mark-unknown reaches the terminal transition first.
///
/// A terminal row replays for cancel/mark-unknown (its receipt is the answer) and refuses a
/// second settle with `stale_generation`; an unknown row refuses cancel/settle with
/// `unknown_execution` and replays mark-unknown; a queued row may only be cancelled; a started
/// row must pass both fences and then the first claim wins.
pub fn terminal_winner(claim: &TerminalClaim<'_>) -> Result<TerminalDecision, Refusal> {
    if claim.kind == ClaimKind::Settle {
        let outcome = claim
            .outcome
            .ok_or_else(|| invalid_params("settle requires an outcome"))?;
        if !SETTLE_OUTCOMES.contains(&outcome) {
            return Err(invalid_params(format!(
                "unknown settle outcome {outcome:?}"
            )));
        }
    }
    if claim.status == ExecutionState::Started {
        let (Some(authority), Some(owner)) = (claim.authority_epoch, claim.owner_epoch) else {
            return Err(stale_epoch(
                "a started admission requires both authority and admission epochs",
            ));
        };
        if authority != owner {
            return Err(stale_epoch(format!(
                "authority epoch {authority} does not own admission epoch {owner}"
            )));
        }
        let (Some(runtime), Some(admission)) =
            (claim.runtime_generation, claim.admission_generation)
        else {
            return Err(stale_generation(
                "a started admission requires both runtime and admission generations",
            ));
        };
        if runtime != admission {
            return Err(stale_generation(format!(
                "runtime generation {runtime} does not match admission generation {admission}"
            )));
        }
    }
    match claim.status {
        ExecutionState::Terminal => match claim.kind {
            ClaimKind::Settle => Err(stale_generation("admission is already terminal")),
            ClaimKind::Cancel | ClaimKind::MarkUnknown => Ok(TerminalDecision {
                winner: "replay",
                status: "terminal",
                outcome: claim.outcome.map(str::to_owned),
                replayed: true,
            }),
        },
        ExecutionState::Unknown => match claim.kind {
            ClaimKind::MarkUnknown => Ok(TerminalDecision {
                winner: "replay",
                status: "unknown",
                outcome: None,
                replayed: true,
            }),
            ClaimKind::Cancel | ClaimKind::Settle => {
                Err(unknown_execution("admission execution is unknown"))
            }
        },
        ExecutionState::Queued => match claim.kind {
            ClaimKind::Cancel => Ok(TerminalDecision {
                winner: "cancel",
                status: "terminal",
                outcome: Some("cancelled".to_owned()),
                replayed: false,
            }),
            ClaimKind::Settle | ClaimKind::MarkUnknown => Err(stale_generation(
                "admission was never started; nothing to settle",
            )),
        },
        ExecutionState::Started => match claim.kind {
            ClaimKind::Cancel => Ok(TerminalDecision {
                winner: "cancel",
                status: "terminal",
                outcome: Some("cancelled".to_owned()),
                replayed: false,
            }),
            ClaimKind::Settle => Ok(TerminalDecision {
                winner: "settle",
                status: "terminal",
                outcome: claim.outcome.map(str::to_owned),
                replayed: false,
            }),
            ClaimKind::MarkUnknown => Ok(TerminalDecision {
                winner: "mark_unknown",
                status: "unknown",
                outcome: None,
                replayed: false,
            }),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingMode {
    /// Admit one input onto the session's queue.
    Admit,
    /// Claim the FIFO head when no turn is running.
    Claim,
}

impl PendingMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admit" => Some(Self::Admit),
            "claim" => Some(Self::Claim),
            _ => None,
        }
    }
}

/// Pending-admission facts. Identity is `(principal, session, request_id)`; `digest` is the
/// canonical payload identity, so an exact retry replays and another payload conflicts.
#[derive(Debug, Clone, Copy)]
pub struct PendingContext<'a> {
    pub mode: PendingMode,
    /// Queued (not started) admissions held by the session.
    pub pending: u64,
    /// True when a turn is currently started.
    pub running: bool,
    /// True when the session has an unknown execution.
    pub unknown: bool,
    /// Defaults to [`ADMISSION_QUEUE_MAX`].
    pub cap: Option<u64>,
    /// The FIFO head's admission id (required for a non-empty claim).
    pub head: Option<&'a str>,
    /// The claim's requested admission id (claim) or request id (admit).
    pub request_id: Option<&'a str>,
    /// This input's canonical payload digest.
    pub digest: Option<&'a str>,
    /// The existing row's digest, when this identity was already admitted.
    pub existing_digest: Option<&'a str>,
    pub existing_admission_id: Option<&'a str>,
}

/// Admit one input or claim the FIFO head.
///
/// Admission order: an exact retry replays its row (`created: false`); the same identity with
/// another digest is `admission_conflict`; a full queue is `queue_full`. Claim order: an unknown
/// execution refuses; a running turn answers `claim: null` (busy); a head other than the one
/// asked for answers `claim: null, not_head: true`; otherwise the head is claimed.
pub fn pending_admission(context: &PendingContext<'_>) -> Result<Value, Refusal> {
    let cap = context.cap.unwrap_or(ADMISSION_QUEUE_MAX);
    match context.mode {
        PendingMode::Admit => {
            if let Some(existing) = context.existing_digest {
                if context.digest == Some(existing) {
                    return Ok(json!({
                        "created": false,
                        "replayed": true,
                        "admission_id": context.existing_admission_id,
                        "position": context.pending,
                    }));
                }
                return Err(Refusal::new(
                    "admission_conflict",
                    "this request id was already admitted with another payload",
                ));
            }
            if context.digest.is_none() {
                return Err(invalid_params("a new admission requires a payload digest"));
            }
            if context.pending >= cap {
                return Err(Refusal::new(
                    "queue_full",
                    format!("session already holds {cap} queued admissions"),
                ));
            }
            Ok(json!({
                "created": true,
                "replayed": false,
                "position": context.pending + 1,
                "queued": context.running,
            }))
        }
        PendingMode::Claim => {
            if context.unknown {
                return Err(unknown_execution("admission execution is unknown"));
            }
            if context.running {
                return Ok(json!({"claim": null, "busy": true}));
            }
            if context.pending == 0 {
                return Ok(json!({"claim": null, "busy": false}));
            }
            let head = context
                .head
                .ok_or_else(|| invalid_params("a non-empty queue requires its head id"))?;
            if context
                .request_id
                .is_some_and(|requested| requested != head)
            {
                return Ok(json!({"claim": null, "not_head": true}));
            }
            Ok(json!({"claim": head, "busy": false}))
        }
    }
}

// ── Media and attachment rules ───────────────────────────────────────────────────────────

/// Native references eligible as deletion candidates after terminal settlement: the payload's
/// `attachments_v1.media` followed by `native_text_v1.media`.
pub fn admission_media_references(payload: &Value) -> Vec<Value> {
    let mut references = Vec::new();
    for section in ["attachments_v1", "native_text_v1"] {
        if let Some(media) = payload
            .get(section)
            .and_then(|value| value.get("media"))
            .and_then(Value::as_array)
        {
            references.extend(media.iter().cloned());
        }
    }
    references
}

fn is_sha256_name(name: &str) -> bool {
    name.len() == 64 && all_lower_hex(name.as_bytes())
}

fn is_api_image_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("api_") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() != 32 + 4 {
        return false;
    }
    let (stem, extension) = rest.split_at(32);
    all_lower_hex(stem.as_bytes())
        && API_IMAGE_MIME_EXTENSIONS
            .iter()
            .any(|(_, extension_name)| *extension_name == extension)
}

/// Retained document references a hosted admission's prompt names (`[]` for other rows).
///
/// Only content-addressed names under this profile's retained root count, and never an API
/// image name: those are held by `api_turn_v1` in every status, so a member's prompt text can
/// name one without gaining deletion authority over it.
pub fn hosted_document_references(
    request_id: &str,
    payload: &Value,
    media_root: &Path,
) -> Vec<Value> {
    if !request_id.starts_with("hosted:") {
        return Vec::new();
    }
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return Vec::new();
    };
    let mut references = Vec::new();
    let mut search = 0;
    while let Some(relative) = text[search..].find(HOSTED_DOCUMENT_LINE) {
        let start = search + relative + HOSTED_DOCUMENT_LINE.len();
        let Some(newline) = text[start..].find('\n') else {
            break;
        };
        let value = &text[start..start + newline];
        search = start + newline + 1;
        let path = Path::new(value);
        let Some(parent) = path.parent() else {
            continue;
        };
        if !path.is_absolute() || parent.parent() != Some(media_root) {
            continue;
        }
        let Some(name) = parent.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_sha256_name(name) {
            continue;
        }
        if path
            .file_name()
            .and_then(|file| file.to_str())
            .is_some_and(is_api_image_name)
        {
            continue;
        }
        references.push(json!({"path": value, "sha256": name}));
    }
    references
}

fn is_archive_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
}

fn scan_archive_pointer(
    text: &str,
    needle: &str,
    allow_backslash: bool,
    subdir: &str,
    references: &mut BTreeSet<String>,
) {
    let bytes = text.as_bytes();
    let mut search = 0;
    while search < text.len() {
        let Some(relative) = text[search..].find(needle) else {
            break;
        };
        let after_needle = search + relative + needle.len();
        let mut name_start = after_needle;
        if allow_backslash {
            if name_start < bytes.len() && bytes[name_start] == b'/' {
                name_start += 1;
            } else if name_start < bytes.len() && bytes[name_start] == b'\\' {
                while name_start < bytes.len() && bytes[name_start] == b'\\' {
                    name_start += 1;
                }
            } else {
                search = after_needle.max(search + 1);
                continue;
            }
        }
        let mut name_end = name_start;
        while name_end < bytes.len() && is_archive_name_byte(bytes[name_end]) {
            name_end += 1;
        }
        if name_end > name_start {
            references.insert(format!("{subdir}/{}", &text[name_start..name_end]));
        }
        search = name_end.max(after_needle + 1);
    }
}

/// `"<subdir>/<name>"` keys (`cache/spillover/x.txt`, `cache/pruned/y.json`) of every archive
/// the transcript text points at (empty set on none).
pub fn archive_refs_in_text<'a, I>(texts: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut references = BTreeSet::new();
    for text in texts {
        scan_archive_pointer(text, "spillover", true, SPILLOVER_SUBDIR, &mut references);
        scan_archive_pointer(text, "cache/pruned/", false, PRUNED_SUBDIR, &mut references);
    }
    references
}

/// The retirement-candidate values of the archives `texts` point at: a spillover archive by
/// its basename (the form every store recorded before prune originals), a prune original by its
/// `cache/pruned/<name>` reference.
pub fn retirement_candidates_in_text<'a, I>(texts: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let spillover_prefix = format!("{SPILLOVER_SUBDIR}/");
    archive_refs_in_text(texts)
        .into_iter()
        .map(
            |reference| match reference.strip_prefix(&spillover_prefix) {
                Some(name) => name.to_owned(),
                None => reference,
            },
        )
        .collect()
}

/// Spillover archive basenames referenced by transcript message text.
pub fn spillover_names_in_text<'a, I>(texts: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let prefix = format!("{SPILLOVER_SUBDIR}/");
    archive_refs_in_text(texts)
        .into_iter()
        .filter_map(|reference| reference.strip_prefix(&prefix).map(str::to_owned))
        .collect()
}

/// `(mime, bytes)` for a committable `data:image/...;base64,` URL, else `None`.
pub fn data_url_bytes(url: &str) -> Option<(String, Vec<u8>)> {
    let (header, encoded) = url.split_once(',')?;
    if !url.to_ascii_lowercase().starts_with("data:") {
        return None;
    }
    let mime = header
        .get("data:".len()..)?
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase();
    if !API_IMAGE_MIME_EXTENSIONS
        .iter()
        .any(|(known, _)| *known == mime)
    {
        return None;
    }
    if !header.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    BASE64_STANDARD
        .decode(encoded)
        .ok()
        .map(|bytes| (mime, bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn compacted_content(content: Option<&Value>, media: Option<&Vec<Value>>) -> Option<Value> {
    let parts = content?.as_array()?;
    let media = media?;
    if media.is_empty() {
        return None;
    }
    let mut digests = media
        .iter()
        .filter_map(|reference| reference.get("sha256").and_then(Value::as_str));
    let mut compacted = Vec::with_capacity(parts.len());
    let mut changed = false;
    for part in parts {
        let url = part
            .as_object()
            .filter(|object| object.get("type").and_then(Value::as_str) == Some("image_url"))
            .and_then(|object| object.get("image_url"))
            .and_then(|image| image.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let decoded = if url.is_empty() {
            None
        } else {
            data_url_bytes(url)
        };
        let digest = if decoded.is_some() {
            digests.next()
        } else {
            None
        };
        match (decoded, digest) {
            (Some((_, bytes)), Some(digest)) if sha256_hex(&bytes) == digest => {
                let mut object = part.as_object().cloned().unwrap_or_default();
                let mut image = object
                    .get("image_url")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                image.insert(
                    "url".to_owned(),
                    Value::String(format!("{RETAINED_PREFIX}{digest}")),
                );
                object.insert("image_url".to_owned(), Value::Object(image));
                compacted.push(Value::Object(object));
                changed = true;
            }
            _ => compacted.push(part.clone()),
        }
    }
    changed.then_some(Value::Array(compacted))
}

/// Inline audio clip marker for a settled API admission payload.
pub const AUDIO_OMITTED_TEXT: &str = "[audio omitted: not kept after the request settled]";

/// Inline audio clip marker for saved conversation history.
pub const SAVED_AUDIO_OMITTED_TEXT: &str = "[audio omitted: not kept in saved history]";

fn is_audio_part(part: &Value) -> bool {
    part.as_object()
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
        == Some("input_audio")
}

fn audio_omitted_part() -> Value {
    json!({"type": "text", "text": AUDIO_OMITTED_TEXT})
}

/// `content` with every `input_audio` part replaced by the omission marker, or `None` when it has
/// none.
fn without_audio(content: Option<&Value>) -> Option<Value> {
    let parts = content?.as_array()?;
    if !parts.iter().any(is_audio_part) {
        return None;
    }
    Some(Value::Array(
        parts
            .iter()
            .map(|part| {
                if is_audio_part(part) {
                    audio_omitted_part()
                } else {
                    part.clone()
                }
            })
            .collect(),
    ))
}

/// Whether an API admission payload's `text` or kept `history` still holds an inline
/// `input_audio` part.
pub fn carries_audio(payload: &Value) -> bool {
    let data = payload.get("api_turn_v1").and_then(Value::as_object);
    let history = data
        .and_then(|object| object.get("history"))
        .and_then(Value::as_array);
    without_audio(payload.get("text")).is_some()
        || history.is_some_and(|rows| {
            rows.iter().any(|row| {
                let Some(object) = row.as_object() else {
                    return false;
                };
                ["content", "api_content"]
                    .iter()
                    .any(|key| without_audio(object.get(*key)).is_some())
            })
        })
}

/// `history` with every message's inline `input_audio` (`content` and the `api_content` sidecar)
/// replaced by the omission marker; unchanged rows stay equal. Applies to a settled admission's
/// kept history and to every stored Responses snapshot: a chained follow-up replays the marker,
/// since the model already answered about that clip.
pub fn history_without_audio(history: &Value) -> Value {
    let Some(rows) = history.as_array() else {
        return history.clone();
    };
    Value::Array(
        rows.iter()
            .map(|row| {
                let Some(object) = row.as_object() else {
                    return row.clone();
                };
                let mut changes = Map::new();
                for key in ["content", "api_content"] {
                    if let Some(replaced) = without_audio(object.get(key)) {
                        changes.insert(key.to_owned(), replaced);
                    }
                }
                if changes.is_empty() {
                    row.clone()
                } else {
                    let mut next = object.clone();
                    next.extend(changes);
                    Value::Object(next)
                }
            })
            .collect(),
    )
}

/// A TERMINAL API admission's stored payload without what it no longer needs, or `None` when
/// nothing changes.
///
/// The redundant base64 copy of committed images in `text` is replaced by
/// [`RETAINED_PREFIX`] references (the bytes stay in content-addressed `native-inputs`), inline
/// `input_audio` clips in `text` and a kept `history` become omission markers, and the
/// caller-supplied `api_turn_v1.history` is dropped except for Responses rows, whose terminal
/// replay rebuilds the `previous_response_id` snapshot from it.
pub fn compacted_api_payload(payload: &Value, request_id: &str) -> Option<Value> {
    let data = payload.get("api_turn_v1")?.as_object()?;
    let media = data.get("media").and_then(Value::as_array);
    let image_compacted = compacted_content(payload.get("text"), media);
    let audio_source = image_compacted.as_ref().or_else(|| payload.get("text"));
    let text = without_audio(audio_source).or(image_compacted);
    let history = data.get("history");
    let drop_history =
        history.is_some_and(Value::is_array) && !request_id.starts_with("responses:");
    let kept_history = if drop_history || !history.is_some_and(Value::is_array) {
        None
    } else {
        let original = history.expect("history is present");
        let stripped = history_without_audio(original);
        (stripped != *original).then_some(stripped)
    };
    if text.is_none() && !drop_history && kept_history.is_none() {
        return None;
    }
    let mut compacted = payload.as_object().cloned()?;
    compacted.insert(
        "text".to_owned(),
        text.unwrap_or_else(|| payload.get("text").cloned().unwrap_or(Value::Null)),
    );
    let mut api = data.clone();
    if drop_history {
        api.insert("history".to_owned(), Value::Null);
    } else if let Some(kept) = kept_history {
        api.insert("history".to_owned(), kept);
    }
    compacted.insert("api_turn_v1".to_owned(), Value::Object(api));
    Some(Value::Object(compacted))
}

fn is_multimodal_tool_result(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("_multimodal").and_then(Value::as_bool) == Some(true)
        && object.get("content").is_some_and(Value::is_array)
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn multimodal_text_summary(value: &Value) -> String {
    if let Some(summary) = value.get("text_summary").filter(|summary| {
        !summary.is_null() && summary.as_str().is_none_or(|text| !text.is_empty())
    }) {
        return python_str(summary);
    }
    let parts: Vec<String> = value
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .map(|part| part.get("text").map(python_str).unwrap_or_default())
        .collect();
    if parts.is_empty() {
        "[multimodal tool result]".to_owned()
    } else {
        parts.join("\n")
    }
}

fn image_marker(part: &Value) -> String {
    let detail = part
        .get("detail")
        .filter(|detail| !detail.is_null())
        .or_else(|| {
            part.get("image_url")
                .and_then(Value::as_object)
                .and_then(|image| image.get("detail"))
                .filter(|detail| !detail.is_null())
        })
        .and_then(Value::as_str);
    match detail {
        Some(detail @ ("low" | "high" | "auto")) => format!("[screenshot detail={detail}]"),
        _ => "[screenshot]".to_owned(),
    }
}

/// Text-only DB projection of message content: multimodal envelopes become their summary; part
/// lists keep text, images become `[screenshot]`, and audio becomes an omission marker (the clip
/// is not stored, and a resumed model must not answer as if it heard it).
pub fn durable_content(content: &Value) -> Value {
    if is_multimodal_tool_result(content) {
        return Value::String(multimodal_text_summary(content));
    }
    let Some(parts) = content.as_array() else {
        return content.clone();
    };
    let mut rendered = Vec::new();
    for part in parts {
        let Some(object) = part.as_object() else {
            continue;
        };
        let kind = object
            .get("type")
            .map(python_str)
            .unwrap_or_else(|| "None".to_owned());
        match kind.as_str() {
            "text" => rendered.push(object.get("text").map(python_str).unwrap_or_default()),
            "image" | "image_url" | "input_image" => rendered.push(image_marker(part)),
            "audio" | "input_audio" => rendered.push(SAVED_AUDIO_OMITTED_TEXT.to_owned()),
            _ => {}
        }
    }
    if rendered.is_empty() {
        Value::Null
    } else {
        Value::String(rendered.join("\n"))
    }
}

// ── Import rules ─────────────────────────────────────────────────────────────────────────

const IMPORT_SESSION_TEXT_FIELDS: [&str; 16] = [
    "source",
    "user_id",
    "model",
    "system_prompt",
    "end_reason",
    "cwd",
    "git_branch",
    "git_repo_root",
    "billing_provider",
    "billing_base_url",
    "billing_mode",
    "cost_status",
    "cost_source",
    "pricing_version",
    "title",
    "project_id",
];
const IMPORT_MESSAGE_TEXT_FIELDS: [&str; 8] = [
    "tool_call_id",
    "tool_name",
    "effect_disposition",
    "finish_reason",
    "reasoning",
    "reasoning_content",
    "platform_message_id",
    "message_id",
];
const IMPORT_MESSAGE_JSON_FIELDS: [&str; 5] = [
    "reasoning_details",
    "codex_reasoning_items",
    "codex_message_items",
    "absorbed_message_uids",
    "tool_call_uids",
];
const IMPORT_INT_FIELDS: [&str; 6] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "api_call_count",
];
const IMPORT_FLOAT_FIELDS: [&str; 3] = ["ended_at", "estimated_cost_usd", "actual_cost_usd"];

fn import_text_or_none(value: Option<&Value>, field: &str) -> Result<Value, String> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(text)) => Ok(Value::String(text.clone())),
        Some(_) => Err(format!("{field} must be a string")),
    }
}

/// Python's `int(value)` truncation for the shapes an import payload carries.
fn import_integer(value: &Value) -> Option<i128> {
    match value {
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(i128::from(value))
            } else if let Some(value) = number.as_u64() {
                Some(i128::from(value))
            } else {
                number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value.trunc() as i128)
            }
        }
        Value::String(text) => text.trim().parse::<i128>().ok(),
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        _ => None,
    }
}

fn import_int_or_none(value: Option<&Value>, field: &str) -> Result<Option<i128>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => import_integer(value)
            .map(Some)
            .ok_or_else(|| format!("{field} must be an integer")),
    }
}

fn finite_f64(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}

fn import_non_finite_path(value: &Value, path: &str) -> Option<String> {
    let mut pending = vec![(value, path.to_owned())];
    while let Some((current, current_path)) = pending.pop() {
        match current {
            Value::Number(_) if finite_f64(current).is_none() => return Some(current_path),
            Value::Object(object) => {
                pending.extend(
                    object
                        .iter()
                        .map(|(key, child)| (child, format!("{current_path}.{key}"))),
                );
            }
            Value::Array(items) => {
                pending.extend(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, child)| (child, format!("{current_path}[{index}]"))),
                );
            }
            _ => {}
        }
    }
    None
}

fn import_load_json(text: &str, path: &str) -> Result<Value, String> {
    let parsed: Value =
        serde_json::from_str(text).map_err(|_| format!("{path} must be valid JSON"))?;
    if let Some(non_finite) = import_non_finite_path(&parsed, path) {
        return Err(format!("non-finite number at {non_finite}"));
    }
    Ok(parsed)
}

fn import_json_object_or_none(value: Option<&Value>, field: &str) -> Result<Value, String> {
    let Some(value) = value else {
        return Ok(Value::Null);
    };
    let path = format!("session.{field}");
    match value {
        Value::Null => Ok(Value::Null),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) if parsed.is_object() => {
                if let Some(non_finite) = import_non_finite_path(&parsed, &path) {
                    return Err(format!("non-finite number at {non_finite}"));
                }
                Ok(Value::String(text.clone()))
            }
            Ok(_) => Err(format!("{field} must be a JSON object")),
            Err(_) => Err(format!("{field} must be valid JSON")),
        },
        Value::Object(_) => {
            if let Some(non_finite) = import_non_finite_path(value, &path) {
                return Err(format!("non-finite number at {non_finite}"));
            }
            serde_json::to_string(value)
                .map(Value::String)
                .map_err(|_| format!("{field} must be JSON serializable"))
        }
        _ => Err(format!("{field} must be a JSON object")),
    }
}

/// The trusted-epoch check `stored_instant` applies: unset stays unset, anything outside
/// `[0, 4.2e9]` is untrusted.
fn import_timestamp(value: Option<&Value>, field: &str) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let instant = match value {
        Value::Null => return Ok(()),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse::<f64>().ok(),
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        _ => None,
    };
    if instant.is_some_and(|instant| {
        instant.is_finite() && (STORED_EPOCH_MIN..=STORED_EPOCH_MAX).contains(&instant)
    }) {
        Ok(())
    } else {
        Err(format!("{field} must be a supported Unix timestamp"))
    }
}

fn validate_import_message_content(content: &Value, message_path: &str) -> Result<(), String> {
    if let Value::Number(number) = content {
        if number.is_u64() && number.as_u64().is_some_and(|value| value > i64::MAX as u64) {
            return Err(format!(
                "{message_path}.content is outside SQLite's integer range"
            ));
        }
    }
    Ok(())
}

fn normalize_import_message(message: &Value, index: usize) -> Result<Map<String, Value>, String> {
    let Some(object) = message.as_object() else {
        return Err("messages must contain only objects".to_owned());
    };
    let mut clean = object.clone();
    let role = clean.get("role").and_then(Value::as_str);
    if role.map_or(true, str::is_empty) {
        return Err(format!("messages[{index}].role must be a non-empty string"));
    }
    for field in IMPORT_MESSAGE_TEXT_FIELDS {
        clean.insert(
            field.to_owned(),
            import_text_or_none(clean.get(field), field)?,
        );
    }
    let token_count = import_int_or_none(clean.get("token_count"), "token_count")?;
    if let Some(value) = token_count {
        if value < i128::from(i64::MIN) || value > i128::from(i64::MAX) {
            return Err("token_count is outside SQLite's integer range".to_owned());
        }
    }
    clean.insert(
        "token_count".to_owned(),
        token_count
            .map(|value| Value::Number(serde_json::Number::from(value as i64)))
            .unwrap_or(Value::Null),
    );
    let message_path = format!("session.messages[{index}]");
    import_timestamp(
        clean.get("timestamp"),
        &format!("messages[{index}].timestamp"),
    )?;
    validate_import_message_content(clean.get("content").unwrap_or(&Value::Null), &message_path)?;
    for field in IMPORT_MESSAGE_JSON_FIELDS {
        let Some(json_value) = clean.get(field) else {
            continue;
        };
        if let Value::String(text) = json_value {
            let _ = import_load_json(text, &format!("{message_path}.{field}"));
        } else if !json_value.is_null() {
            if let Some(non_finite) =
                import_non_finite_path(json_value, &format!("{message_path}.{field}"))
            {
                return Err(format!("non-finite number at {non_finite}"));
            }
        }
    }
    Ok(clean)
}

fn normalize_import_session(
    raw: &Map<String, Value>,
    session_id: &str,
    messages: &[Value],
) -> Result<Map<String, Value>, String> {
    let mut clean = raw.clone();
    clean.insert("id".to_owned(), Value::String(session_id.to_owned()));
    clean.insert(
        "model_config".to_owned(),
        import_json_object_or_none(clean.get("model_config"), "model_config")?,
    );
    for field in std::iter::once("parent_session_id").chain(IMPORT_SESSION_TEXT_FIELDS) {
        clean.insert(
            field.to_owned(),
            import_text_or_none(clean.get(field), field)?,
        );
    }
    import_timestamp(clean.get("started_at"), "session.started_at")?;
    for field in IMPORT_FLOAT_FIELDS {
        if let Some(value) = clean.get(field).and_then(finite_f64) {
            if !value.is_finite() {
                return Err(format!("non-finite number at session.{field}"));
            }
        }
    }
    for field in IMPORT_INT_FIELDS {
        let outside = clean
            .get(field)
            .and_then(Value::as_u64)
            .is_some_and(|value| value > i64::MAX as u64);
        if outside {
            return Err(format!("{field} is outside SQLite's integer range"));
        }
    }
    let mut clean_messages = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        clean_messages.push(Value::Object(normalize_import_message(message, index)?));
    }
    let mut session = Map::new();
    session.insert("session".to_owned(), Value::Object(clean));
    session.insert("messages".to_owned(), Value::Array(clean_messages));
    Ok(session)
}

struct ImportTotals {
    messages: usize,
    bytes: usize,
}

fn validate_import_session(
    raw: &Value,
    session_id: &str,
    seen_ids: &mut BTreeSet<String>,
    totals: &mut ImportTotals,
) -> Result<Map<String, Value>, String> {
    let Some(object) = raw.as_object() else {
        return Err("session must be an object".to_owned());
    };
    if session_id.is_empty() {
        return Err("session id is required".to_owned());
    }
    if session_id
        .chars()
        .any(|character| (character as u32) < 0x20 || (0x7F..=0x9F).contains(&(character as u32)))
    {
        return Err("session id contains control characters".to_owned());
    }
    if seen_ids.contains(session_id) {
        return Err("duplicate session id".to_owned());
    }
    let messages = match object.get("messages") {
        Some(value) if truthy(Some(value)) => match value {
            Value::Array(messages) => messages.clone(),
            _ => return Err("messages must be a list".to_owned()),
        },
        _ => Vec::new(),
    };
    if messages.len() > IMPORT_MAX_MESSAGES_PER_SESSION {
        return Err("messages exceeds the per-session import limit".to_owned());
    }
    if messages.iter().any(|message| !message.is_object()) {
        return Err("messages must contain only objects".to_owned());
    }
    let mut measured = object.clone();
    measured.remove("timings");
    let session_bytes = serde_json::to_vec(&Value::Object(measured))
        .map_err(|_| "session must be JSON serializable".to_owned())?
        .len();
    if session_bytes > IMPORT_MAX_SESSION_BYTES {
        return Err("session exceeds the import size limit".to_owned());
    }
    totals.bytes += session_bytes;
    if totals.bytes > IMPORT_MAX_TOTAL_BYTES {
        return Err("import exceeds the total size limit".to_owned());
    }
    let item = normalize_import_session(object, session_id, &messages)?;
    let message_count = messages.len();
    totals.messages += message_count;
    if totals.messages > IMPORT_MAX_TOTAL_MESSAGES {
        return Err("messages exceeds the total import limit".to_owned());
    }
    Ok(item)
}

/// Size/shape/type validation of a whole foreign payload; returns `(normalized_items, errors)`.
///
/// Every rejected entry is reported with its index (and its id when it had one); valid entries
/// are still normalized. Totals accumulate before their limit check, so a rejected oversize
/// entry still counts toward the payload budget.
pub fn validate_import_payload(sessions: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut normalized = Vec::new();
    let mut errors = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut totals = ImportTotals {
        messages: 0,
        bytes: 0,
    };
    for (index, raw) in sessions.iter().enumerate() {
        let session_id = import_session_id(raw);
        match validate_import_session(raw, &session_id, &mut seen_ids, &mut totals) {
            Ok(item) => {
                seen_ids.insert(session_id);
                let mut entry = Map::new();
                entry.insert("index".to_owned(), json!(index));
                entry.insert(
                    "session".to_owned(),
                    item.get("session").cloned().unwrap_or(Value::Null),
                );
                entry.insert(
                    "messages".to_owned(),
                    item.get("messages").cloned().unwrap_or(Value::Null),
                );
                normalized.push(Value::Object(entry));
            }
            Err(error) => {
                let mut entry = Map::new();
                entry.insert("index".to_owned(), json!(index));
                entry.insert("error".to_owned(), Value::String(error));
                if !session_id.is_empty() {
                    entry.insert("session_id".to_owned(), Value::String(session_id));
                }
                errors.push(Value::Object(entry));
            }
        }
    }
    (normalized, errors)
}

fn import_session_id(raw: &Value) -> String {
    let Some(object) = raw.as_object() else {
        return String::new();
    };
    let value = match object.get("id") {
        Some(value) if truthy(Some(value)) => value,
        _ => return String::new(),
    };
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

// ── Result rules ─────────────────────────────────────────────────────────────────────────

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(object)) => !object.is_empty(),
    }
}

fn part_text(part: &Value) -> Option<&str> {
    match part {
        Value::String(text) => Some(text),
        Value::Object(object) => object.get("text").and_then(Value::as_str),
        _ => None,
    }
}

fn with_part_text(part: &Value, text: &str) -> Value {
    match part {
        Value::Object(object) => {
            let mut object = object.clone();
            object.insert("text".to_owned(), Value::String(text.to_owned()));
            Value::Object(object)
        }
        _ => Value::String(text.to_owned()),
    }
}

fn content_text_for_contains(content: &Value) -> String {
    match content {
        Value::Array(parts) => parts
            .iter()
            .filter_map(part_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// True when decoded message content is `None`, whitespace-only, or has no visible text parts.
pub fn is_content_blank(content: &Value) -> bool {
    match content {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(parts) => {
            let text: String = parts
                .iter()
                .filter_map(Value::as_object)
                .filter(|object| object.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|object| object.get("text").and_then(Value::as_str))
                .collect();
            text.trim().is_empty()
        }
        _ => false,
    }
}

fn is_paraphrased_handoff_head(text: &str) -> bool {
    if !text.starts_with(HANDOFF_MARKER_PREFIX) {
        return false;
    }
    let window: String = text[HANDOFF_MARKER_PREFIX.len()..]
        .chars()
        .take(400)
        .collect::<String>()
        .to_lowercase();
    window.contains("compacted")
        && window.contains("handoff")
        && text.lines().any(|line| {
            matches!(
                line.trim_end_matches('\r'),
                "## Historical Task Snapshot" | "## Active Task"
            )
        })
}

fn starts_summary_prefix(text: &str, paraphrased: bool) -> bool {
    if text.starts_with(HANDOFF_MARKER_PREFIX) || text.starts_with(LEGACY_SUMMARY_PREFIX) {
        return true;
    }
    paraphrased && is_paraphrased_handoff_head(text)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SummaryKind {
    Standalone,
    Merged,
}

fn classify_summary_content(content: &Value, paraphrased: bool) -> Option<SummaryKind> {
    let text = content_text_for_contains(content);
    let text = text.trim_start();
    if let Some((_, after)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
        let after = after.trim_start();
        return starts_summary_prefix(after, paraphrased).then_some(SummaryKind::Merged);
    }
    starts_summary_prefix(text, paraphrased).then_some(SummaryKind::Standalone)
}

fn may_carry_paraphrased_handoff(message: &Map<String, Value>) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
        && !truthy(message.get("tool_calls"))
}

fn is_compaction_summary_message(message: &Value) -> bool {
    let Some(object) = message.as_object() else {
        return false;
    };
    if truthy(object.get("_compressed_summary")) {
        return true;
    }
    classify_summary_content(
        object.get("content").unwrap_or(&Value::Null),
        may_carry_paraphrased_handoff(object),
    )
    .is_some()
}

fn strip_context_summary_handoff_content(content: &Value) -> Option<Value> {
    match content {
        Value::String(text) => {
            let prior = if let Some((before, _)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
                let prior = before.trim();
                match prior.strip_prefix(MERGED_PRIOR_CONTEXT_HEADER) {
                    Some(stripped) => stripped.trim_start().to_owned(),
                    None => prior.to_owned(),
                }
            } else if let Some((_, after)) = text.split_once(SUMMARY_END_MARKER) {
                after.trim_start().to_owned()
            } else {
                return None;
            };
            (!prior.is_empty()).then_some(Value::String(prior))
        }
        Value::Array(parts) => {
            let mut prior_blocks = Vec::new();
            let mut found_delimiter = false;
            for part in parts {
                let text = part_text(part);
                if let Some(text) = text {
                    if let Some((before, _)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
                        if !before.trim().is_empty() {
                            prior_blocks.push(with_part_text(part, before));
                        }
                        found_delimiter = true;
                        break;
                    }
                }
                prior_blocks.push(part.clone());
            }
            if !found_delimiter {
                for (index, part) in parts.iter().enumerate() {
                    let Some(text) = part_text(part) else {
                        continue;
                    };
                    let Some((_, after)) = text.split_once(SUMMARY_END_MARKER) else {
                        continue;
                    };
                    let after = after.trim_start();
                    let mut legacy_blocks = Vec::new();
                    if !after.is_empty() {
                        legacy_blocks.push(with_part_text(part, after));
                    }
                    legacy_blocks.extend(parts[index + 1..].iter().cloned());
                    return if legacy_blocks.is_empty() {
                        None
                    } else {
                        Some(Value::Array(legacy_blocks))
                    };
                }
                return None;
            }
            for (index, part) in prior_blocks.iter().enumerate() {
                let Some(text) = part_text(part) else {
                    continue;
                };
                let trimmed = text.trim_start();
                let Some(leading) = trimmed.strip_prefix(MERGED_PRIOR_CONTEXT_HEADER) else {
                    continue;
                };
                let leading = leading.trim_start();
                if leading.is_empty() {
                    prior_blocks.remove(index);
                } else {
                    prior_blocks[index] = with_part_text(part, leading);
                }
                break;
            }
            if prior_blocks.is_empty() {
                None
            } else {
                Some(Value::Array(prior_blocks))
            }
        }
        _ => None,
    }
}

fn is_synthetic_compression_user_turn_content(content: &Value) -> bool {
    let text = content_text_for_contains(content);
    let text = text.trim();
    SYNTHETIC_USER_TURNS.iter().any(|known| *known == text)
        || SYNTHETIC_USER_TURN_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
}

/// The live human-authored content of a user row, if any.
///
/// A compaction carrier splits into its handoff scaffold and its live ask: only the live ask is
/// a turn. Synthetic compression nudges, blank rows, and non-steer display rows are not user
/// input. A `/steer` row is human input and keeps its full authority.
pub fn live_user_content(message: &Value) -> Option<Value> {
    let object = message.as_object()?;
    if object.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = object.get("content").cloned().unwrap_or(Value::Null);
    let display_kind = object
        .get("display_kind")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty());
    let content = if is_compaction_summary_message(message) {
        if display_kind.is_some_and(|kind| kind != "hidden") {
            return None;
        }
        strip_context_summary_handoff_content(&content)?
    } else if display_kind.is_some_and(|kind| kind != STEER_DISPLAY_KIND) {
        return None;
    } else {
        content
    };
    if is_content_blank(&content) || is_synthetic_compression_user_turn_content(&content) {
        return None;
    }
    Some(content)
}

fn content_or_null(message: &Value) -> Value {
    message.get("content").cloned().unwrap_or(Value::Null)
}

/// Locate this turn's user message after compaction rebuilt `messages`.
///
/// Prefers the LAST user message whose content exactly matches this turn's text, else the last
/// user-originated turn; compaction handoffs are never the fallback. Returns -1 when there is
/// no user-originated message.
pub fn reanchor_current_turn_user_idx(messages: &[Value], user_message: &Value) -> isize {
    let mut fallback = -1isize;
    for (index, message) in messages.iter().enumerate().rev() {
        let Some(object) = message.as_object() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        // A /steer row is delivered inside a turn, after its tool results, so it started none.
        if object.get("display_kind").and_then(Value::as_str) == Some(STEER_DISPLAY_KIND) {
            continue;
        }
        if &content_or_null(message) == user_message {
            return index as isize;
        }
        let Some(live) = live_user_content(message) else {
            continue;
        };
        if &live == user_message {
            return index as isize;
        }
        if fallback < 0 {
            fallback = index as isize;
        }
    }
    fallback
}

/// Retain replay/accounting and current-turn API output, never cumulative history.
///
/// The tool schema list rides every turn result for in-process transcript logging and no
/// stored-result reader uses it. Message arrays are projected to the assistant/tool suffix of
/// the current turn unless `_compressed` (its replacement snapshot is the immutable record) or
/// `_messages_are_turn_suffix` already says so. The anchor is `current_turn_user_idx` when it
/// still names a user row, else [`reanchor_current_turn_user_idx`].
pub fn compact_result(result: &Value, user_message: Option<&Value>) -> Value {
    let Some(mut outer) = result.as_object().cloned() else {
        return result.clone();
    };
    let Some(value) = outer.get("result").and_then(Value::as_object).cloned() else {
        return Value::Object(outer);
    };
    let mut value = value;
    value.remove("tools");
    if let Some(Value::Array(messages)) = value.get("messages").cloned() {
        let compressed = truthy(value.get("_compressed"));
        let turn_suffix = truthy(value.get("_messages_are_turn_suffix"));
        if !compressed && !turn_suffix {
            let valid_anchor = value
                .get("current_turn_user_idx")
                .and_then(Value::as_i64)
                .filter(|index| *index >= 0 && (*index as usize) < messages.len())
                .filter(|index| {
                    messages[*index as usize]
                        .get("role")
                        .and_then(Value::as_str)
                        == Some("user")
                });
            let anchor = valid_anchor.unwrap_or_else(|| {
                reanchor_current_turn_user_idx(&messages, user_message.unwrap_or(&Value::Null))
                    as i64
            });
            let start = (anchor + 1).max(0) as usize;
            value.insert(
                "messages".to_owned(),
                Value::Array(messages.iter().skip(start).cloned().collect()),
            );
            if anchor >= 0 {
                if let Some(row) = messages.get(anchor as usize) {
                    if truthy(row.get("api_content")) {
                        let mut turn_row = Map::new();
                        for key in ["role", "content", "api_content"] {
                            if let Some(value) = row.get(key) {
                                turn_row.insert(key.to_owned(), value.clone());
                            }
                        }
                        value.insert("_turn_user_row".to_owned(), Value::Object(turn_row));
                    }
                }
            }
            value.insert("_messages_are_turn_suffix".to_owned(), Value::Bool(true));
            value.remove("current_turn_user_idx");
        }
    }
    outer.insert("result".to_owned(), Value::Object(value));
    Value::Object(outer)
}

/// What a caller may read from a settled admission result.
#[derive(Debug, Clone, Copy)]
pub struct ResultRead {
    pub status: ExecutionState,
    pub has_result: bool,
    /// The caller's authority epoch and the row's owner epoch, when fenced.
    pub authority_epoch: Option<u64>,
    pub owner_epoch: Option<u64>,
    /// The caller's generation and the row's generation, when fenced.
    pub generation: Option<u64>,
    pub current_generation: Option<u64>,
}

/// The result-read fence.
///
/// Unfenced, only a terminal row with a stored result is readable (anything else answers
/// "nothing"). Fenced, a foreign owner or generation refuses `stale_generation`; a row that is
/// not terminal yet answers "no result" (the caller waits), and a terminal row without a stored
/// result refuses `storage_unavailable`.
pub fn read_result(read: &ResultRead) -> Result<Value, Refusal> {
    let fenced = read.generation.is_some() && read.authority_epoch.is_some();
    if read.generation.is_some() != read.authority_epoch.is_some() {
        return Err(invalid_params(
            "epoch and generation must be supplied together",
        ));
    }
    if !fenced {
        return Ok(json!({
            "readable": read.status == ExecutionState::Terminal && read.has_result,
        }));
    }
    if read
        .owner_epoch
        .is_some_and(|owner| Some(owner) != read.authority_epoch)
    {
        return Err(stale_generation(
            "the admission row is owned by another epoch",
        ));
    }
    if read
        .current_generation
        .is_some_and(|current| Some(current) != read.generation)
    {
        return Err(stale_generation(
            "the admission row is at another generation",
        ));
    }
    if read.status != ExecutionState::Terminal {
        return Ok(json!({"readable": false, "pending": true}));
    }
    if !read.has_result {
        return Err(Refusal::new(
            "storage_unavailable",
            "the terminal admission has no stored result",
        ));
    }
    Ok(json!({"readable": true, "pending": false}))
}

// ── Dispatcher context parsing ───────────────────────────────────────────────────────────

fn context_object(context: &Value) -> Result<&Map<String, Value>, Refusal> {
    context
        .as_object()
        .ok_or_else(|| invalid_params("context must be an object"))
}

fn optional_field<'a>(context: &'a Value, key: &str) -> Result<Option<&'a Value>, Refusal> {
    Ok(context_object(context)?
        .get(key)
        .filter(|value| !value.is_null()))
}

fn string_field<'a>(context: &'a Value, key: &str) -> Result<Option<&'a str>, Refusal> {
    match optional_field(context, key)? {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(invalid_params(format!("context.{key} must be a string"))),
    }
}

fn required_string<'a>(context: &'a Value, key: &str) -> Result<&'a str, Refusal> {
    string_field(context, key)?.ok_or_else(|| invalid_params(format!("context.{key} is required")))
}

fn u64_field(context: &Value, key: &str) -> Result<Option<u64>, Refusal> {
    match optional_field(context, key)? {
        None => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid_params(format!("context.{key} must be a u64"))),
        Some(_) => Err(invalid_params(format!("context.{key} must be a u64"))),
    }
}

fn required_u64(context: &Value, key: &str) -> Result<u64, Refusal> {
    u64_field(context, key)?.ok_or_else(|| invalid_params(format!("context.{key} is required")))
}

fn bool_field(context: &Value, key: &str) -> Result<bool, Refusal> {
    match optional_field(context, key)? {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(invalid_params(format!("context.{key} must be a boolean"))),
    }
}

fn array_field<'a>(context: &'a Value, key: &str) -> Result<Option<&'a Vec<Value>>, Refusal> {
    match optional_field(context, key)? {
        None => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(_) => Err(invalid_params(format!("context.{key} must be an array"))),
    }
}

fn execution_state_field(context: &Value, key: &str) -> Result<ExecutionState, Refusal> {
    let value = required_string(context, key)?;
    ExecutionState::parse(value)
        .ok_or_else(|| invalid_params(format!("context.{key} is not a known state")))
}

fn eval_session_id(context: &Value) -> Result<Value, Refusal> {
    let value = required_string(context, "value")?;
    Ok(json!({
        "shape": is_session_id_shape(value),
        "known": is_known_session_id(value),
    }))
}

fn eval_mint_session_id(context: &Value) -> Result<Value, Refusal> {
    let seconds = context
        .get("now_unix")
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid_params("context.now_unix is required"))?;
    let now = DateTime::<Utc>::from_timestamp(seconds, 0)
        .ok_or_else(|| invalid_params("context.now_unix is outside the supported range"))?;
    let hex_len = u64_field(context, "hex_len")?.unwrap_or(DEFAULT_SESSION_ID_HEX_LEN as u64);
    let hex_len = usize::try_from(hex_len).unwrap_or(usize::MAX);
    Ok(json!({"session_id": mint_session_id_at(now, hex_len)}))
}

fn eval_create_source(context: &Value) -> Result<Value, Refusal> {
    let label = required_string(context, "value")?;
    if !is_creation_source(label) {
        return Err(invalid_params("source is not supported"));
    }
    Ok(json!({"source": label}))
}

fn eval_created_surface(context: &Value) -> Result<Value, Refusal> {
    let label = string_field(context, "label")?;
    Ok(json!({"surface": created_surface(label)}))
}

fn eval_resume_surface(context: &Value) -> Result<Value, Refusal> {
    let source = required_string(context, "source")?;
    if let Some(family) = string_field(context, "family")? {
        if !latest_family_matches(family, source) {
            return Err(Refusal::new(
                "not_found",
                format!("no {family} session matches source {source:?}"),
            ));
        }
        return Ok(json!({"matches": true, "mode": "family", "family": family}));
    }
    let surface = required_string(context, "surface")?;
    let created_source = string_field(context, "created_source")?;
    if !surface_resumes_source(surface, source, created_source) {
        return Err(Refusal::new(
            "not_found",
            format!("{surface:?} cannot resume a {source:?} session"),
        ));
    }
    Ok(json!({"matches": true, "mode": "surface", "surface": surface}))
}

fn eval_profile_scope(context: &Value) -> Result<Value, Refusal> {
    let configured = required_string(context, "configured")?;
    let subject = required_string(context, "subject")?;
    let scope = ProfileScope {
        configured,
        grant_profile: string_field(context, "grant_profile")?,
        requested: string_field(context, "requested")?,
        session_profile: string_field(context, "session_profile")?,
        subject,
        owner_subject: string_field(context, "owner_subject")?,
    };
    check_profile_scope(&scope)?;
    Ok(json!({"profile": configured}))
}

fn eval_turn_freshness(context: &Value) -> Result<Value, Refusal> {
    let freshness = Freshness {
        authority_epoch: u64_field(context, "authority_epoch")?,
        admission_epoch: u64_field(context, "admission_epoch")?,
        runtime_generation: u64_field(context, "runtime_generation")?,
        admission_generation: u64_field(context, "admission_generation")?,
        state: execution_state_field(context, "state")?,
    };
    check_freshness(&freshness)?;
    Ok(json!({"fresh": true, "state": freshness.state.as_str()}))
}

fn eval_terminal_winner(context: &Value) -> Result<Value, Refusal> {
    let kind = ClaimKind::parse(required_string(context, "claim")?)
        .ok_or_else(|| invalid_params("context.claim is not cancel, settle, or mark_unknown"))?;
    let claim = TerminalClaim {
        kind,
        status: execution_state_field(context, "status")?,
        outcome: string_field(context, "outcome")?,
        authority_epoch: u64_field(context, "authority_epoch")?,
        owner_epoch: u64_field(context, "owner_epoch")?,
        runtime_generation: u64_field(context, "runtime_generation")?,
        admission_generation: u64_field(context, "admission_generation")?,
    };
    let TerminalDecision {
        winner,
        status,
        outcome,
        replayed,
    } = terminal_winner(&claim)?;
    Ok(json!({
        "winner": winner,
        "status": status,
        "outcome": outcome,
        "replayed": replayed,
    }))
}

fn eval_pending_admission(context: &Value) -> Result<Value, Refusal> {
    let mode = PendingMode::parse(required_string(context, "mode")?)
        .ok_or_else(|| invalid_params("context.mode is not admit or claim"))?;
    let pending = required_u64(context, "pending")?;
    let admission = PendingContext {
        mode,
        pending,
        running: bool_field(context, "running")?,
        unknown: bool_field(context, "unknown")?,
        cap: u64_field(context, "cap")?,
        head: string_field(context, "head")?,
        request_id: string_field(context, "request_id")?,
        digest: string_field(context, "digest")?,
        existing_digest: string_field(context, "existing_digest")?,
        existing_admission_id: string_field(context, "existing_admission_id")?,
    };
    pending_admission(&admission)
}

fn eval_admission_media(context: &Value) -> Result<Value, Refusal> {
    let payload = optional_field(context, "payload")?
        .ok_or_else(|| invalid_params("context.payload is required"))?;
    if !payload.is_object() {
        return Err(invalid_params("context.payload must be an object"));
    }
    Ok(json!({"references": admission_media_references(payload)}))
}

fn eval_hosted_documents(context: &Value) -> Result<Value, Refusal> {
    let request_id = required_string(context, "request_id")?;
    let payload = optional_field(context, "payload")?
        .ok_or_else(|| invalid_params("context.payload is required"))?;
    let media_root = required_string(context, "media_root")?;
    Ok(json!({
        "references": hosted_document_references(request_id, payload, Path::new(media_root)),
    }))
}

fn eval_archive_references(context: &Value) -> Result<Value, Refusal> {
    let texts = array_field(context, "texts")?
        .ok_or_else(|| invalid_params("context.texts is required"))?;
    let texts: Vec<&str> = texts.iter().filter_map(Value::as_str).collect();
    let references: Vec<String> = archive_refs_in_text(texts.iter().copied())
        .into_iter()
        .collect();
    let retirement: Vec<String> = retirement_candidates_in_text(texts.iter().copied())
        .into_iter()
        .collect();
    let spillover: Vec<String> = spillover_names_in_text(texts.iter().copied())
        .into_iter()
        .collect();
    Ok(json!({
        "refs": references,
        "retirement": retirement,
        "spillover": spillover,
    }))
}

fn eval_compacted_api_payload(context: &Value) -> Result<Value, Refusal> {
    let payload = optional_field(context, "payload")?
        .ok_or_else(|| invalid_params("context.payload is required"))?;
    let request_id = required_string(context, "request_id")?;
    Ok(json!({"payload": compacted_api_payload(payload, request_id)}))
}

fn eval_import_payload(context: &Value) -> Result<Value, Refusal> {
    let sessions = array_field(context, "sessions")?
        .ok_or_else(|| invalid_params("context.sessions is required"))?;
    if sessions.len() > IMPORT_MAX_SESSIONS {
        return Err(invalid_params(format!(
            "import exceeds the {IMPORT_MAX_SESSIONS}-session limit"
        )));
    }
    let (normalized, errors) = validate_import_payload(sessions);
    Ok(json!({"sessions": normalized, "errors": errors}))
}

fn eval_compact_result(context: &Value) -> Result<Value, Refusal> {
    let result = optional_field(context, "result")?
        .ok_or_else(|| invalid_params("context.result is required"))?;
    let user_message = optional_field(context, "user_message")?;
    Ok(json!({"result": compact_result(result, user_message)}))
}

fn eval_read_result(context: &Value) -> Result<Value, Refusal> {
    let read = ResultRead {
        status: execution_state_field(context, "status")?,
        has_result: bool_field(context, "has_result")?,
        authority_epoch: u64_field(context, "authority_epoch")?,
        owner_epoch: u64_field(context, "owner_epoch")?,
        generation: u64_field(context, "generation")?,
        current_generation: u64_field(context, "current_generation")?,
    };
    read_result(&read)
}
