//! Bounded, fail-closed approval / clarify / secret control boundary for the pinned
//! Hermes Agent v1.0.2 port.
//!
//! # Oracle inventory
//!
//! The pinned oracle is `750c82d8c6ea29fe0d431cd71d4baef86692eb64`. Classification
//! below keeps `SOURCE_PRESENT`, `WIRED`, `EXECUTED`, and `VERIFIED` separate:
//!
//! - `tui_gateway/contracts/server_requests.py`: **source-present, subset wired**. Its
//!   approval, clarify, and sudo/secret result shapes and the `srq-` request id
//!   convention are mirrored here. The gateway's `GatewayControlHandle` emits bounded
//!   approval/clarify/secret frames; vault prompts are deliberately not produced.
//! - `tui_gateway/server_requests.py`: **source-present, subset wired**; the oracle's own
//!   test suite exercises it, but it was not re-run for this lane. Its `send` /
//!   `resolve_response` / `cancel` behavior informs this state machine. The Rust gateway
//!   now pushes frames, replays unanswered requests in resume/events/hello metadata, and
//!   settles response frames through the owning session binding.
//! - `gateway/session_server_requests.py`: **source-present, subset wired**; the oracle's
//!   own suite exercises it, not re-run here. Its owner binding, one-shot
//!   pop-on-resolve, and replay visibility are mirrored as profile+session+generation
//!   binding and one-shot settlement. Event-stream identity and per-question
//!   `clarify.lock` are not implemented in this lane.
//! - `approval/clarify_batch.py`: **source-present, wired**; the oracle's own suite
//!   exercises it, not re-run here. Its `submitted` / `timed_out` / `cancelled`
//!   outcomes map to `Answered` / `Expired` / `Cancelled`.
//! - `approval/gateway_wait.py`, `gateway/approval_actor.py`: **source-present, wired**;
//!   the oracle's own suite exercises them, not re-run here. Their approver policy,
//!   coalescing, and multi-actor admission are not implemented here; this lane binds
//!   each control to one session capability.
//! - `approval/human_input_hooks.py`: **source-present, wired**; the oracle's own suite
//!   exercises it, not re-run here. Observer hooks are not implemented; this lane never
//!   emits prompt or answer payloads to logs.
//! - `vault.*`, `secret`, `sudo` source boundaries: **source-present** in the contract.
//!   This lane only stores an opaque [`SecretValue`] answer; it performs no vault or
//!   credential access.
//!
//! `VERIFIED` in this lane means exercised by `tests/controls.rs` and the loopback
//! gateway fixtures through public APIs. It does not claim upstream parity, vault
//! parity, multi-actor approval policy, or release acceptance.
//!
//! # Invariants
//!
//! - A control belongs to exactly one profile + session + binding generation.
//!   Rebinding or closing the session cancels its pending controls and invalidates
//!   older handles.
//! - Pending is the only non-terminal state. `Answered`, `Rejected`, `Expired`, and
//!   `Cancelled` are terminal; later answers or cancels fail with `AlreadySettled`.
//! - Unknown ids, foreign owners, stale bindings, malformed frames, and controls past
//!   their deadline fail closed without settling the control.
//! - Public views carry the prompt and lifecycle state only. They never carry answers,
//!   outcomes, or secret values. [`SecretValue`] has no serialization implementation,
//!   and its `Debug`/`Display` output is redacted.
//! - Retention is bounded: at most [`MAX_OPEN_CONTROLS`] pending controls, at most
//!   [`MAX_OPEN_PER_SESSION`] per session, and at most [`MAX_RETAINED_CONTROLS`] total
//!   records. Old terminal records are evicted; a replay after eviction is an unknown
//!   request, which also fails closed.
//!
//! Deliberate limitations: no per-question clarify locks, no bulk `approve all`, no
//! approver/subscriber policy, no event-stream identity, no persistence, no hooks, and
//! no vault. Prompt text must already be display-redacted by the caller, matching the
//! oracle's server-side approval redaction step.

use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Debug, Display, Formatter};

/// Prefix used by oracle server-to-client request ids.
pub const REQUEST_ID_PREFIX: &str = "srq-";
/// Maximum pending controls in one session.
pub const MAX_OPEN_PER_SESSION: usize = 8;
/// Maximum pending controls across all sessions.
pub const MAX_OPEN_CONTROLS: usize = 512;
/// Maximum retained control records (pending plus terminal).
pub const MAX_RETAINED_CONTROLS: usize = 1024;
/// Maximum live session bindings.
pub const MAX_SESSIONS: usize = 256;
/// Maximum clarify questions in one control, mirroring the oracle's 1-5 range.
pub const MAX_CLARIFY_QUESTIONS: usize = 5;
/// Maximum choices on one clarify question.
pub const MAX_CHOICES_PER_QUESTION: usize = 32;
/// Maximum control lifetime accepted by this lane.
pub const MAX_TTL_MS: u64 = 86_400_000;

const MAX_IDENTIFIER_BYTES: usize = 200;
const MAX_QID_BYTES: usize = 128;
const MAX_TOOL_BYTES: usize = 128;
const MAX_ENV_VAR_BYTES: usize = 256;
const MAX_LABEL_BYTES: usize = 256;
const MAX_RISK_BYTES: usize = 1024;
const MAX_HOST_BYTES: usize = 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_COMMAND_BYTES: usize = 16 * 1024;
const MAX_PROMPT_BYTES: usize = 4 * 1024;
const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;
const MAX_CHOICE_BYTES: usize = 512;
const MAX_ANSWER_BYTES: usize = 8 * 1024;
const MAX_REASON_BYTES: usize = 4 * 1024;

/// Fail-closed control errors. Variants carry no user text, prompt data, or answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlError {
    /// No control with that id is retained.
    UnknownRequest,
    /// The control exists but belongs to another session or binding.
    Denied,
    /// The session handle is closed, stale, or was never bound.
    SessionClosed,
    /// The control is already in a terminal state.
    AlreadySettled,
    /// The control passed its deadline.
    Expired,
    /// The payload is malformed, out of bounds, or the wrong control kind.
    InvalidPayload,
    /// The approval choice is not offered by this prompt, or bulk approval was requested.
    UnsupportedChoice,
    /// A pending-control or session-retention bound was reached.
    TooManyOpen,
    /// The live-session bound was reached.
    TooManySessions,
    /// A clarify answer names a question outside this control.
    UnknownQuestion,
    /// An internal encoding step failed.
    Internal,
}

impl Display for ControlError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::UnknownRequest => "control request is not known",
            Self::Denied => "control request is not owned by this session",
            Self::SessionClosed => "session binding is closed or stale",
            Self::AlreadySettled => "control request is already settled",
            Self::Expired => "control request expired",
            Self::InvalidPayload => "control payload is malformed or out of bounds",
            Self::UnsupportedChoice => "approval choice is not offered",
            Self::TooManyOpen => "control retention limit reached",
            Self::TooManySessions => "session binding limit reached",
            Self::UnknownQuestion => "clarify question is not part of this control",
            Self::Internal => "control payload could not be encoded",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for ControlError {}

/// Lifecycle state of one control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlState {
    Pending,
    Answered,
    Rejected,
    Expired,
    Cancelled,
}

impl ControlState {
    /// Terminal states never transition again.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }

    /// Stable lowercase name for logs and serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Answered => "answered",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }
}

impl Display for ControlState {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a pending control ended without an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    Interrupted,
    Shutdown,
    SessionClosed,
    Resolved,
    Skipped,
    ViewerError,
    Declined,
}

/// Approval card category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    Command,
    Access,
    Network,
}

/// Sandbox access level for an access approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessLevel {
    Read,
    ReadWrite,
}

/// Oracle approval choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalChoice {
    Once,
    Session,
    Always,
    Deny,
}

/// Which one-string prompt a secret control represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    Sudo,
    Secret,
    #[serde(rename = "vault.unlock_prompt")]
    VaultUnlock,
}

impl SecretKind {
    /// Oracle server-request method name.
    pub fn method(self) -> &'static str {
        match self {
            Self::Sudo => "sudo",
            Self::Secret => "secret",
            Self::VaultUnlock => "vault.unlock_prompt",
        }
    }
}

/// A dangerous-command, sandbox access, or network approval prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPrompt {
    pub tool: Option<String>,
    pub kind: ApprovalKind,
    /// Display copy. The caller must redact secrets before creating the prompt.
    pub command: String,
    pub description: String,
    pub path: Option<String>,
    pub access: Option<AccessLevel>,
    pub host: Option<String>,
    pub label: Option<String>,
    pub risk: Option<String>,
    pub allow_session: bool,
    pub allow_always: bool,
}

impl ApprovalPrompt {
    fn validate(&self) -> Result<(), ControlError> {
        if let Some(tool) = &self.tool {
            validate_identifier(tool, MAX_TOOL_BYTES)?;
        }
        validate_text(&self.command, MAX_COMMAND_BYTES, true)?;
        validate_text(&self.description, MAX_DESCRIPTION_BYTES, true)?;
        if let Some(path) = &self.path {
            validate_text(path, MAX_PATH_BYTES, false)?;
        }
        if let Some(host) = &self.host {
            validate_text(host, MAX_HOST_BYTES, false)?;
        }
        if let Some(label) = &self.label {
            validate_text(label, MAX_LABEL_BYTES, false)?;
        }
        if let Some(risk) = &self.risk {
            validate_text(risk, MAX_RISK_BYTES, true)?;
        }
        match self.kind {
            ApprovalKind::Command if self.command.trim().is_empty() => {
                Err(ControlError::InvalidPayload)
            }
            ApprovalKind::Access if self.path.is_none() => Err(ControlError::InvalidPayload),
            ApprovalKind::Network if self.host.is_none() => Err(ControlError::InvalidPayload),
            _ => Ok(()),
        }
    }

    fn offers(&self, choice: ApprovalChoice) -> bool {
        match choice {
            ApprovalChoice::Once | ApprovalChoice::Deny => true,
            ApprovalChoice::Session => self.allow_session,
            ApprovalChoice::Always => self.allow_always,
        }
    }
}

/// One clarify question.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClarifyQuestion {
    pub qid: String,
    pub question: String,
    pub choices: Option<Vec<String>>,
    pub multi_select: bool,
}

/// A bounded clarify prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClarifyPrompt {
    pub questions: Vec<ClarifyQuestion>,
}

impl ClarifyPrompt {
    fn validate(&self) -> Result<(), ControlError> {
        if self.questions.is_empty() || self.questions.len() > MAX_CLARIFY_QUESTIONS {
            return Err(ControlError::InvalidPayload);
        }
        let mut qids = HashSet::with_capacity(self.questions.len());
        for question in &self.questions {
            validate_identifier(&question.qid, MAX_QID_BYTES)?;
            if !qids.insert(question.qid.as_str()) {
                return Err(ControlError::InvalidPayload);
            }
            validate_text(&question.question, MAX_PROMPT_BYTES, false)?;
            if let Some(choices) = &question.choices {
                if choices.is_empty() || choices.len() > MAX_CHOICES_PER_QUESTION {
                    return Err(ControlError::InvalidPayload);
                }
                let mut seen = HashSet::with_capacity(choices.len());
                for choice in choices {
                    validate_text(choice, MAX_CHOICE_BYTES, false)?;
                    if !seen.insert(choice.as_str()) {
                        return Err(ControlError::InvalidPayload);
                    }
                }
            }
        }
        Ok(())
    }
}

/// A one-string secret prompt (`sudo`, `secret`, or `vault.unlock_prompt`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretPrompt {
    pub kind: SecretKind,
    /// Display copy. The caller must redact secrets before creating the prompt.
    pub prompt: String,
    pub env_var: Option<String>,
    pub label: Option<String>,
}

impl SecretPrompt {
    fn validate(&self) -> Result<(), ControlError> {
        validate_text(&self.prompt, MAX_PROMPT_BYTES, false)?;
        if let Some(env_var) = &self.env_var {
            validate_identifier(env_var, MAX_ENV_VAR_BYTES)?;
        }
        if let Some(label) = &self.label {
            validate_text(label, MAX_LABEL_BYTES, false)?;
        }
        Ok(())
    }
}

/// Prompt payload. Serialization deliberately excludes every answer and outcome.
#[derive(Clone, Debug, PartialEq)]
pub enum Prompt {
    Approval(Box<ApprovalPrompt>),
    Clarify(ClarifyPrompt),
    Secret(Box<SecretPrompt>),
}

impl Prompt {
    /// Oracle server-request method name.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Approval(_) => "approval",
            Self::Clarify(_) => "clarify",
            Self::Secret(prompt) => prompt.kind.method(),
        }
    }
}

impl Serialize for Prompt {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Approval(prompt) => prompt.serialize(serializer),
            Self::Clarify(prompt) => prompt.serialize(serializer),
            Self::Secret(prompt) => prompt.serialize(serializer),
        }
    }
}

/// An approval decision supplied by the owning session.
#[derive(Clone, PartialEq, Eq)]
pub struct ApprovalAnswer {
    pub choice: ApprovalChoice,
    pub reason: Option<String>,
}

impl ApprovalAnswer {
    pub fn grant(choice: ApprovalChoice) -> Self {
        Self {
            choice,
            reason: None,
        }
    }

    pub fn deny(reason: Option<String>) -> Self {
        Self {
            choice: ApprovalChoice::Deny,
            reason,
        }
    }
}

impl Debug for ApprovalAnswer {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApprovalAnswer")
            .field("choice", &self.choice)
            .field("reason", &self.reason.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Opaque secret answer. It is intentionally not serializable and redacts its
/// `Debug`/`Display` output; callers must use [`SecretValue::expose_secret`].
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicit access for the consumer that must use the value. Never log the result.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl Debug for SecretValue {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretValue(<redacted>)")
    }
}

impl Display for SecretValue {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// Settled answer for the owning session. This type has no serialization
/// implementation, and its `Debug` output omits every answer value.
#[derive(Clone, PartialEq, Eq)]
pub enum ControlOutcome {
    ApprovalGranted {
        choice: ApprovalChoice,
    },
    ApprovalDenied {
        reason: Option<String>,
    },
    ClarifyAnswered {
        answers: BTreeMap<String, Option<String>>,
    },
    SecretAnswered(SecretValue),
    Expired,
    Cancelled {
        reason: CancelReason,
    },
}

impl ControlOutcome {
    pub fn approval_choice(&self) -> Option<ApprovalChoice> {
        match self {
            Self::ApprovalGranted { choice } => Some(*choice),
            Self::ApprovalDenied { .. } => Some(ApprovalChoice::Deny),
            _ => None,
        }
    }

    pub fn deny_reason(&self) -> Option<&str> {
        match self {
            Self::ApprovalDenied { reason } => reason.as_deref(),
            _ => None,
        }
    }

    pub fn clarify_answers(&self) -> Option<&BTreeMap<String, Option<String>>> {
        match self {
            Self::ClarifyAnswered { answers } => Some(answers),
            _ => None,
        }
    }

    pub fn secret(&self) -> Option<&SecretValue> {
        match self {
            Self::SecretAnswered(value) => Some(value),
            _ => None,
        }
    }

    pub fn is_expired(&self) -> bool {
        matches!(self, Self::Expired)
    }

    pub fn cancel_reason(&self) -> Option<CancelReason> {
        match self {
            Self::Cancelled { reason } => Some(*reason),
            _ => None,
        }
    }
}

impl Debug for ControlOutcome {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApprovalGranted { choice } => formatter
                .debug_struct("ApprovalGranted")
                .field("choice", choice)
                .finish(),
            Self::ApprovalDenied { reason } => formatter
                .debug_struct("ApprovalDenied")
                .field("reason", &reason.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::ClarifyAnswered { answers } => formatter
                .debug_struct("ClarifyAnswered")
                .field("answer_count", &answers.len())
                .finish(),
            Self::SecretAnswered(_) => formatter.write_str("SecretAnswered(<redacted>)"),
            Self::Expired => formatter.write_str("Expired"),
            Self::Cancelled { reason } => formatter
                .debug_struct("Cancelled")
                .field("reason", reason)
                .finish(),
        }
    }
}

/// Owner-visible prompt and lifecycle state. No answer or secret is present.
#[derive(Clone, PartialEq, Serialize)]
pub struct ControlView {
    pub id: String,
    pub method: String,
    pub profile: String,
    pub session_id: String,
    pub state: ControlState,
    pub created_at_ms: u64,
    pub deadline_ms: Option<u64>,
    pub prompt: Prompt,
}

impl ControlView {
    /// Build the oracle-shaped JSON-RPC request frame. `params` contains the
    /// prompt fields plus `session_id`; it never contains an answer.
    pub fn frame(&self) -> Result<Value, ControlError> {
        let prompt = serde_json::to_value(&self.prompt).map_err(|_| ControlError::Internal)?;
        let mut params = match prompt {
            Value::Object(params) => params,
            _ => return Err(ControlError::Internal),
        };
        params.insert(
            "session_id".to_owned(),
            Value::String(self.session_id.clone()),
        );
        let mut frame = Map::new();
        frame.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        frame.insert("id".to_owned(), Value::String(self.id.clone()));
        frame.insert("method".to_owned(), Value::String(self.method.clone()));
        frame.insert("params".to_owned(), Value::Object(params));
        Ok(Value::Object(frame))
    }
}

impl Debug for ControlView {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlView")
            .field("id", &self.id)
            .field("method", &self.method)
            .field("profile", &self.profile)
            .field("session_id", &self.session_id)
            .field("state", &self.state)
            .field("created_at_ms", &self.created_at_ms)
            .field("deadline_ms", &self.deadline_ms)
            .field("prompt", &"<scoped>")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionKey {
    profile: String,
    session: String,
}

/// Capability proving one profile/session binding generation. Handles are only
/// minted by [`ControlPlane::bind_session`]; an old handle stops working when the
/// session is rebound or closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHandle {
    key: SessionKey,
    generation: u64,
}

impl SessionHandle {
    pub fn profile(&self) -> &str {
        &self.key.profile
    }

    pub fn session(&self) -> &str {
        &self.key.session
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[derive(Clone, Copy)]
struct SessionState {
    generation: u64,
    active: bool,
}

struct Control {
    id: String,
    session: SessionKey,
    generation: u64,
    sequence: u64,
    created_at_ms: u64,
    deadline_ms: Option<u64>,
    prompt: Prompt,
    state: ControlState,
    outcome: Option<ControlOutcome>,
}

impl Control {
    fn view(&self) -> ControlView {
        ControlView {
            id: self.id.clone(),
            method: self.prompt.method().to_owned(),
            profile: self.session.profile.clone(),
            session_id: self.session.session.clone(),
            state: self.state,
            created_at_ms: self.created_at_ms,
            deadline_ms: self.deadline_ms,
            prompt: self.prompt.clone(),
        }
    }
}

/// In-memory control boundary. It performs no I/O, persistence, logging, or
/// external effect. All operations are synchronous and bounded.
pub struct ControlPlane {
    next_sequence: u64,
    sessions: HashMap<SessionKey, SessionState>,
    controls: HashMap<String, Control>,
}

impl ControlPlane {
    pub fn new() -> Self {
        Self {
            next_sequence: 1,
            sessions: HashMap::new(),
            controls: HashMap::new(),
        }
    }

    /// Mint a fresh binding generation for `profile` + `session_id`. Any pending
    /// controls from an older generation are cancelled as `SessionClosed`.
    pub fn bind_session(
        &mut self,
        profile: &str,
        session_id: &str,
    ) -> Result<SessionHandle, ControlError> {
        validate_identifier(profile, MAX_IDENTIFIER_BYTES)?;
        validate_identifier(session_id, MAX_IDENTIFIER_BYTES)?;
        let key = SessionKey {
            profile: profile.to_owned(),
            session: session_id.to_owned(),
        };
        let generation = match self.sessions.get_mut(&key) {
            Some(state) => {
                state.generation = state
                    .generation
                    .checked_add(1)
                    .ok_or(ControlError::Internal)?;
                state.active = true;
                state.generation
            }
            None => {
                if self.sessions.len() >= MAX_SESSIONS {
                    let idle = self
                        .sessions
                        .iter()
                        .find(|(_, state)| !state.active)
                        .map(|(key, _)| key.clone());
                    match idle {
                        Some(key) => {
                            self.sessions.remove(&key);
                        }
                        None => return Err(ControlError::TooManySessions),
                    }
                }
                self.sessions.insert(
                    key.clone(),
                    SessionState {
                        generation: 1,
                        active: true,
                    },
                );
                1
            }
        };
        self.cancel_session_pending(&key, CancelReason::SessionClosed);
        Ok(SessionHandle { key, generation })
    }

    /// Close the binding and cancel its pending controls. The handle is stale
    /// afterward; rebinding mints a new generation.
    pub fn close_session(&mut self, session: &SessionHandle) -> Result<usize, ControlError> {
        self.validate_session(session)?;
        if let Some(state) = self.sessions.get_mut(&session.key) {
            state.active = false;
        }
        Ok(self.cancel_session_pending(&session.key, CancelReason::SessionClosed))
    }

    /// Create a pending approval control.
    pub fn request_approval(
        &mut self,
        session: &SessionHandle,
        prompt: ApprovalPrompt,
        now_ms: u64,
        ttl_ms: Option<u64>,
    ) -> Result<ControlView, ControlError> {
        prompt.validate()?;
        self.open(session, Prompt::Approval(Box::new(prompt)), now_ms, ttl_ms)
    }

    /// Create a pending clarify control with 1-5 questions.
    pub fn request_clarify(
        &mut self,
        session: &SessionHandle,
        prompt: ClarifyPrompt,
        now_ms: u64,
        ttl_ms: Option<u64>,
    ) -> Result<ControlView, ControlError> {
        prompt.validate()?;
        self.open(session, Prompt::Clarify(prompt), now_ms, ttl_ms)
    }

    /// Create a pending one-string secret control.
    pub fn request_secret(
        &mut self,
        session: &SessionHandle,
        prompt: SecretPrompt,
        now_ms: u64,
        ttl_ms: Option<u64>,
    ) -> Result<ControlView, ControlError> {
        prompt.validate()?;
        self.open(session, Prompt::Secret(Box::new(prompt)), now_ms, ttl_ms)
    }

    /// Read one control for its owning session, applying deadline expiry first.
    pub fn status(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        now_ms: u64,
    ) -> Result<ControlView, ControlError> {
        self.locate(session, request_id)?;
        self.expire_if_due(request_id, now_ms);
        self.controls
            .get(request_id)
            .map(Control::view)
            .ok_or(ControlError::UnknownRequest)
    }

    /// Read the settled outcome for the owning session. A pending control
    /// returns `None`. The borrow keeps secret material out of clones.
    pub fn outcome(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<&ControlOutcome>, ControlError> {
        self.locate(session, request_id)?;
        self.expire_if_due(request_id, now_ms);
        Ok(self
            .controls
            .get(request_id)
            .and_then(|control| control.outcome.as_ref()))
    }

    /// Pending controls for the owning session, oldest first.
    pub fn list_open(
        &mut self,
        session: &SessionHandle,
        now_ms: u64,
    ) -> Result<Vec<ControlView>, ControlError> {
        self.validate_session(session)?;
        for control in self.controls.values_mut() {
            if control.session == session.key
                && control.state == ControlState::Pending
                && matches!(control.deadline_ms, Some(deadline) if now_ms >= deadline)
            {
                control.state = ControlState::Expired;
                control.outcome = Some(ControlOutcome::Expired);
            }
        }
        let mut open: Vec<&Control> = self
            .controls
            .values()
            .filter(|control| {
                control.session == session.key && control.state == ControlState::Pending
            })
            .collect();
        open.sort_by_key(|control| control.sequence);
        Ok(open.into_iter().map(Control::view).collect())
    }

    /// Build the request frame a viewer would receive. Only pending controls
    /// produce a frame; replayed frame requests fail closed.
    pub fn frame_for(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Value, ControlError> {
        self.ensure_pending(session, request_id, now_ms)?;
        self.controls
            .get(request_id)
            .map(Control::view)
            .ok_or(ControlError::UnknownRequest)?
            .frame()
    }

    /// Settle an approval with an explicit choice. A deny carries `Rejected`;
    /// an allowed choice carries `Answered`. The choice must be offered.
    pub fn answer_approval(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        answer: ApprovalAnswer,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        self.ensure_pending(session, request_id, now_ms)?;
        let offers = match self.controls.get(request_id).map(|control| &control.prompt) {
            Some(Prompt::Approval(prompt)) => prompt.offers(answer.choice),
            _ => return Err(ControlError::InvalidPayload),
        };
        if !offers {
            return Err(ControlError::UnsupportedChoice);
        }
        let reason = match answer.reason {
            Some(reason) => {
                if answer.choice != ApprovalChoice::Deny {
                    return Err(ControlError::InvalidPayload);
                }
                validate_text(&reason, MAX_REASON_BYTES, true)?;
                if reason.is_empty() {
                    None
                } else {
                    Some(reason)
                }
            }
            None => None,
        };
        let control = self
            .controls
            .get_mut(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        match answer.choice {
            ApprovalChoice::Deny => {
                control.state = ControlState::Rejected;
                control.outcome = Some(ControlOutcome::ApprovalDenied { reason });
            }
            choice => {
                control.state = ControlState::Answered;
                control.outcome = Some(ControlOutcome::ApprovalGranted { choice });
            }
        }
        Ok(control.state)
    }

    /// Settle a clarify control with exactly one answer (or `None` for skipped)
    /// per question.
    pub fn answer_clarify(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        answers: BTreeMap<String, Option<String>>,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        self.ensure_pending(session, request_id, now_ms)?;
        let qids: Vec<String> = match self.controls.get(request_id).map(|control| &control.prompt) {
            Some(Prompt::Clarify(prompt)) => prompt
                .questions
                .iter()
                .map(|question| question.qid.clone())
                .collect(),
            _ => return Err(ControlError::InvalidPayload),
        };
        for (qid, answer) in &answers {
            if !qids.contains(qid) {
                return Err(ControlError::UnknownQuestion);
            }
            if let Some(text) = answer {
                validate_text(text, MAX_ANSWER_BYTES, true)?;
            }
        }
        for qid in &qids {
            if !answers.contains_key(qid) {
                return Err(ControlError::InvalidPayload);
            }
        }
        let control = self
            .controls
            .get_mut(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        control.state = ControlState::Answered;
        control.outcome = Some(ControlOutcome::ClarifyAnswered { answers });
        Ok(control.state)
    }

    /// Settle a secret control. An empty value is a skip and settles as
    /// `Cancelled`; a non-empty value settles as `Answered`.
    pub fn answer_secret(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        value: SecretValue,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        self.ensure_pending(session, request_id, now_ms)?;
        if !matches!(
            self.controls.get(request_id).map(|control| &control.prompt),
            Some(Prompt::Secret(_))
        ) {
            return Err(ControlError::InvalidPayload);
        }
        if value.len() > MAX_ANSWER_BYTES || value.expose_secret().contains('\0') {
            return Err(ControlError::InvalidPayload);
        }
        let control = self
            .controls
            .get_mut(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        if value.is_empty() {
            control.state = ControlState::Cancelled;
            control.outcome = Some(ControlOutcome::Cancelled {
                reason: CancelReason::Skipped,
            });
        } else {
            control.state = ControlState::Answered;
            control.outcome = Some(ControlOutcome::SecretAnswered(value));
        }
        Ok(control.state)
    }

    /// Cancel one pending control. Terminal controls are never re-settled.
    pub fn cancel(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        reason: CancelReason,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        self.ensure_pending(session, request_id, now_ms)?;
        let control = self
            .controls
            .get_mut(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        control.state = ControlState::Cancelled;
        control.outcome = Some(ControlOutcome::Cancelled { reason });
        Ok(control.state)
    }

    /// Cancel every pending control of one method in the owning session, as the
    /// oracle does on interrupt or session teardown. Returns the number cancelled.
    pub fn withdraw_method(
        &mut self,
        session: &SessionHandle,
        method: &str,
        reason: CancelReason,
        now_ms: u64,
    ) -> Result<usize, ControlError> {
        self.validate_session(session)?;
        let mut cancelled = 0;
        for control in self.controls.values_mut() {
            if control.session != session.key {
                continue;
            }
            if control.state == ControlState::Pending
                && matches!(control.deadline_ms, Some(deadline) if now_ms >= deadline)
            {
                control.state = ControlState::Expired;
                control.outcome = Some(ControlOutcome::Expired);
                continue;
            }
            if control.state == ControlState::Pending && control.prompt.method() == method {
                control.state = ControlState::Cancelled;
                control.outcome = Some(ControlOutcome::Cancelled { reason });
                cancelled += 1;
            }
        }
        Ok(cancelled)
    }

    /// Expire every pending control whose deadline is at or before `now_ms`.
    pub fn expire_due(&mut self, now_ms: u64) -> usize {
        let mut expired = 0;
        for control in self.controls.values_mut() {
            if control.state == ControlState::Pending
                && matches!(control.deadline_ms, Some(deadline) if now_ms >= deadline)
            {
                control.state = ControlState::Expired;
                control.outcome = Some(ControlOutcome::Expired);
                expired += 1;
            }
        }
        expired
    }

    /// Resolve an oracle-shaped JSON-RPC response frame:
    /// `{"id":"srq-...","result":{...}}` or `{"id":"srq-...","error":{...}}`
    /// with no `method`. The owning session must answer; malformed, foreign,
    /// expired, and replayed frames fail closed.
    pub fn resolve_frame(
        &mut self,
        session: &SessionHandle,
        frame: &Value,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        let object = frame.as_object().ok_or(ControlError::InvalidPayload)?;
        if object.contains_key("method") {
            return Err(ControlError::InvalidPayload);
        }
        let request_id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or(ControlError::InvalidPayload)?;
        if !request_id.starts_with(REQUEST_ID_PREFIX) {
            return Err(ControlError::InvalidPayload);
        }
        let has_result = object.contains_key("result");
        let has_error = object.contains_key("error");
        if has_result == has_error {
            return Err(ControlError::InvalidPayload);
        }
        self.ensure_pending(session, request_id, now_ms)?;
        if has_error {
            return self.cancel(session, request_id, CancelReason::ViewerError, now_ms);
        }
        let result = object.get("result").ok_or(ControlError::InvalidPayload)?;
        let method = match self
            .controls
            .get(request_id)
            .map(|control| control.prompt.method())
        {
            Some(method) => method,
            None => return Err(ControlError::UnknownRequest),
        };
        match method {
            "approval" => self.resolve_approval_frame(session, request_id, result, now_ms),
            "clarify" => self.resolve_clarify_frame(session, request_id, result, now_ms),
            "sudo" | "secret" | "vault.unlock_prompt" => {
                self.resolve_secret_frame(session, request_id, result, now_ms)
            }
            _ => Err(ControlError::Internal),
        }
    }

    fn open(
        &mut self,
        session: &SessionHandle,
        prompt: Prompt,
        now_ms: u64,
        ttl_ms: Option<u64>,
    ) -> Result<ControlView, ControlError> {
        let ttl_ms = validate_window(ttl_ms)?;
        self.validate_session(session)?;
        self.prune_retained();
        let open = self
            .controls
            .values()
            .filter(|control| control.state == ControlState::Pending)
            .count();
        if open >= MAX_OPEN_CONTROLS {
            return Err(ControlError::TooManyOpen);
        }
        let session_open = self
            .controls
            .values()
            .filter(|control| {
                control.session == session.key && control.state == ControlState::Pending
            })
            .count();
        if session_open >= MAX_OPEN_PER_SESSION {
            return Err(ControlError::TooManyOpen);
        }
        let id = self.next_request_id()?;
        let sequence = self.next_sequence;
        self.next_sequence = sequence.checked_add(1).ok_or(ControlError::Internal)?;
        let control = Control {
            id: id.clone(),
            session: session.key.clone(),
            generation: session.generation,
            sequence,
            created_at_ms: now_ms,
            deadline_ms: ttl_ms.map(|ttl| now_ms.saturating_add(ttl)),
            prompt,
            state: ControlState::Pending,
            outcome: None,
        };
        let view = control.view();
        self.controls.insert(id, control);
        Ok(view)
    }

    fn validate_session(&self, session: &SessionHandle) -> Result<(), ControlError> {
        match self.sessions.get(&session.key) {
            Some(state) if state.active && state.generation == session.generation => Ok(()),
            _ => Err(ControlError::SessionClosed),
        }
    }

    fn locate(&self, session: &SessionHandle, request_id: &str) -> Result<(), ControlError> {
        self.validate_session(session)?;
        let control = self
            .controls
            .get(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        if control.session != session.key || control.generation != session.generation {
            return Err(ControlError::Denied);
        }
        Ok(())
    }

    fn ensure_pending(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        now_ms: u64,
    ) -> Result<(), ControlError> {
        self.locate(session, request_id)?;
        self.expire_if_due(request_id, now_ms);
        let control = self
            .controls
            .get(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        match control.state {
            ControlState::Pending => Ok(()),
            ControlState::Expired => Err(ControlError::Expired),
            _ => Err(ControlError::AlreadySettled),
        }
    }

    fn expire_if_due(&mut self, request_id: &str, now_ms: u64) -> bool {
        let control = match self.controls.get_mut(request_id) {
            Some(control) => control,
            None => return false,
        };
        if control.state != ControlState::Pending {
            return false;
        }
        let due = match control.deadline_ms {
            Some(deadline) => now_ms >= deadline,
            None => false,
        };
        if due {
            control.state = ControlState::Expired;
            control.outcome = Some(ControlOutcome::Expired);
        }
        due
    }

    fn cancel_session_pending(&mut self, key: &SessionKey, reason: CancelReason) -> usize {
        let mut cancelled = 0;
        for control in self.controls.values_mut() {
            if control.session == *key && control.state == ControlState::Pending {
                control.state = ControlState::Cancelled;
                control.outcome = Some(ControlOutcome::Cancelled { reason });
                cancelled += 1;
            }
        }
        cancelled
    }

    fn prune_retained(&mut self) {
        while self.controls.len() >= MAX_RETAINED_CONTROLS {
            let oldest = self
                .controls
                .values()
                .filter(|control| control.state.is_terminal())
                .min_by_key(|control| control.sequence)
                .map(|control| control.id.clone());
            match oldest {
                Some(id) => {
                    self.controls.remove(&id);
                }
                None => break,
            }
        }
    }

    fn next_request_id(&self) -> Result<String, ControlError> {
        for _ in 0..8 {
            let id = format!(
                "{REQUEST_ID_PREFIX}{:012x}",
                OsRng.next_u64() & 0x0000_ffff_ffff_ffff
            );
            if !self.controls.contains_key(&id) {
                return Ok(id);
            }
        }
        Err(ControlError::Internal)
    }

    fn resolve_approval_frame(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        result: &Value,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        let result = result.as_object().ok_or(ControlError::InvalidPayload)?;
        match result.get("all") {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => return Err(ControlError::UnsupportedChoice),
            Some(_) => return Err(ControlError::InvalidPayload),
        }
        let choice = result.get("choice").ok_or(ControlError::InvalidPayload)?;
        let choice: ApprovalChoice =
            serde_json::from_value(choice.clone()).map_err(|_| ControlError::InvalidPayload)?;
        let reason = match result.get("reason") {
            None | Some(Value::Null) => None,
            Some(Value::String(reason)) => Some(reason.clone()),
            Some(_) => return Err(ControlError::InvalidPayload),
        };
        self.answer_approval(
            session,
            request_id,
            ApprovalAnswer { choice, reason },
            now_ms,
        )
    }

    fn resolve_clarify_frame(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        result: &Value,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        let object = match result {
            Value::Null => {
                return self.cancel(session, request_id, CancelReason::Declined, now_ms);
            }
            Value::Object(object) => object,
            _ => return Err(ControlError::InvalidPayload),
        };
        let outcome = match object.get("outcome") {
            None | Some(Value::Null) => None,
            Some(Value::String(outcome)) => Some(outcome.as_str()),
            Some(_) => return Err(ControlError::InvalidPayload),
        };
        let answers_empty = match object.get("answers") {
            None | Some(Value::Null) => true,
            Some(Value::Object(answers)) => answers.is_empty(),
            Some(_) => return Err(ControlError::InvalidPayload),
        };
        match outcome {
            Some("cancelled") => {
                if !answers_empty {
                    return Err(ControlError::InvalidPayload);
                }
                self.cancel(session, request_id, CancelReason::Declined, now_ms)
            }
            Some("timed_out") => {
                if !answers_empty {
                    return Err(ControlError::InvalidPayload);
                }
                self.expire_control(session, request_id, now_ms)
            }
            Some("submitted") | None => {
                let answers = match object.get("answers") {
                    Some(Value::Object(answers)) if !answers.is_empty() => answers,
                    _ => {
                        return self.cancel(session, request_id, CancelReason::Declined, now_ms);
                    }
                };
                let mut parsed = BTreeMap::new();
                for (qid, value) in answers {
                    let answer = match value {
                        Value::Null => None,
                        Value::String(text) => Some(text.clone()),
                        _ => return Err(ControlError::InvalidPayload),
                    };
                    parsed.insert(qid.clone(), answer);
                }
                self.answer_clarify(session, request_id, parsed, now_ms)
            }
            Some(_) => Err(ControlError::InvalidPayload),
        }
    }

    fn resolve_secret_frame(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        result: &Value,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        let object = result.as_object().ok_or(ControlError::InvalidPayload)?;
        let value = object
            .get("value")
            .and_then(Value::as_str)
            .ok_or(ControlError::InvalidPayload)?;
        self.answer_secret(session, request_id, SecretValue::new(value), now_ms)
    }

    fn expire_control(
        &mut self,
        session: &SessionHandle,
        request_id: &str,
        now_ms: u64,
    ) -> Result<ControlState, ControlError> {
        self.ensure_pending(session, request_id, now_ms)?;
        let control = self
            .controls
            .get_mut(request_id)
            .ok_or(ControlError::UnknownRequest)?;
        control.state = ControlState::Expired;
        control.outcome = Some(ControlOutcome::Expired);
        Ok(control.state)
    }
}

impl Default for ControlPlane {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ControlPlane {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlPlane")
            .field("sessions", &self.sessions.len())
            .field("controls", &self.controls.len())
            .finish()
    }
}

fn validate_window(ttl_ms: Option<u64>) -> Result<Option<u64>, ControlError> {
    match ttl_ms {
        None => Ok(None),
        Some(0) => Err(ControlError::InvalidPayload),
        Some(ttl) if ttl > MAX_TTL_MS => Err(ControlError::InvalidPayload),
        Some(ttl) => Ok(Some(ttl)),
    }
}

fn validate_text(value: &str, max: usize, allow_empty: bool) -> Result<(), ControlError> {
    if value.len() > max || value.contains('\0') {
        return Err(ControlError::InvalidPayload);
    }
    if !allow_empty && value.trim().is_empty() {
        return Err(ControlError::InvalidPayload);
    }
    Ok(())
}

fn validate_identifier(value: &str, max: usize) -> Result<(), ControlError> {
    if value.is_empty() || value.len() > max || value.trim().is_empty() {
        return Err(ControlError::InvalidPayload);
    }
    if value.chars().any(char::is_control) {
        return Err(ControlError::InvalidPayload);
    }
    Ok(())
}
