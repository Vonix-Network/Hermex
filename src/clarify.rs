//! Tool-layer clarify contract carried from the pinned Hermes Agent v1.0.2 oracle (commit 750c82d8c6ea29fe0d431cd71d4baef86692eb64); unchanged by the v1.0.4 pin.
//!
//! Ported from `tools/clarify_tool.py` (and the server-request wire shape in
//! `tui_gateway/contracts/server_requests.py` / `approval/clarify_batch.py`)
//! at commit `750c82d8c6ea29fe0d431cd71d4baef86692eb64`. This module owns the
//! exact model-facing schema, question normalization, recommended-label
//! handling, choice/question bounds, multi-select parsing, and the
//! `{responses, outcome, notice?}` result grammar.
//!
//! # Integration state
//!
//! **Opt-in interactive tool; catalog-only by default.** A plain
//! [`crate::tools::production_registry`] does not register `clarify`, so the
//! synchronous dispatch boundary still reports `not_implemented`. A caller
//! that has an authenticated gateway session attaches
//! [`crate::turns::InteractiveToolHost`] to its runtime and registers this
//! tool with [`crate::tools::register_clarify_tool`]; only
//! [`crate::tools::ToolRuntime::dispatch_interactive`] may then run it. That
//! path parks an explicit turn worker (not the gateway event loop) on the
//! session-bound [`crate::turns::TurnExecutor`]; a control-plane response
//! frame settles the turn, and a timeout/cancel/close ends it without an
//! answer. The synchronous deadline is never extended: interactive dispatch
//! has its own bounded deadline.
//!
//! The tool result intentionally echoes user answers (that is its purpose),
//! so this module does not redact answers; the tool runtime's bounded result
//! pipeline still scrubs configured secret values and high-signal token shapes.
//! Presentation redaction is a caller-supplied seam ([`present`]); the gateway host supplies the
//! conservative [`crate::tools::redact_display`], which masks token shapes but
//! is not the full oracle `agent.redact.redact_approval_display(..., prose=True)`
//! implementation. A surface that needs the full sanitizer must supply its
//! own [`crate::turns::DisplayRedactor`].
//!
//! # Host integration boundary
//!
//! The gateway host seam is host-side only: [`crate::gateway::GatewayRuntime::tool_turn_handle`]
//! is not a JSON-RPC method, and the default `hermes chat --tools` runtime does not register this
//! tool. A gateway started with an explicit loopback provider route executes a provider turn for
//! an authenticated session that negotiated the single `toolsets: ["clarify"]` capability; that
//! turn builds a capability-scoped registry containing only this tool and attaches the host before
//! calling [`crate::tools::ToolRuntime::dispatch_interactive`]. Without the negotiated capability
//! `session.submit` stays terminal `provider_unavailable`, so the default surface never reaches
//! this tool.
//!
//! # Deliberate fail-closed deltas from the Python implementation
//!
//! - Answer values are accepted as JSON `null`, a string, or (multi-select
//!   only) a list of strings or a JSON-array string. The oracle's Python
//!   stringification of numbers, booleans, objects, or non-string list items
//!   is not reproduced.
//! - `outcome` must be one of `submitted`, `timed_out`, `cancelled`, or
//!   `undelivered`; an unknown or missing outcome is rejected instead of being
//!   passed through.
//! - Unknown answer qids and a `shown` list that does not match the normalized
//!   questions are rejected. The server contract never produces either.
//!
//! The gateway control plane has its own stricter server-side bounds (qid
//! required, 512-byte choices, no duplicate choices); the gateway bridge rejects
//! a prompt that would violate them rather than silently dropping a valid choice.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};

/// Maximum choices on one question. The UI appends its own "Other" row.
pub const MAX_CHOICES: usize = 4;
/// Maximum independent questions in one call.
pub const MAX_QUESTIONS: usize = 5;
/// Maximum characters in one stripped choice.
pub const MAX_CHOICE_CHARS: usize = 8000;
/// Display-only suffix applied to the first choice when there are at least two.
pub const RECOMMENDED_LABEL: &str = "(Recommended)";
/// Oracle error returned when this execution context has no user callback.
pub const UNAVAILABLE: &str = "Clarify tool is not available in this execution context.";
/// Oracle shape hint appended to batch-validation errors.
pub const SHAPE: &str =
    "Pass questions=[{question, choices?, multi_select?}]; a single question is a one-entry array.";
/// Outcomes the tool result may report.
pub const OUTCOMES: &[&str] = &["submitted", "timed_out", "cancelled", "undelivered"];

const CLARIFY_DESCRIPTION: &str = "Ask the user one or more questions when you need a decision or feedback. Pass every question in `questions` — a single question is a one-entry array, and several INDEPENDENT questions belong in ONE call (one form beats a chain of clarify calls; if one answer would change another question, ask separately). Per question: single-select (put your recommended option FIRST, the UI marks it '(Recommended)' and auto-appends an 'Other' free-text row), multi-select (multi_select=true), or open-ended (omit choices). Options go ONLY in `choices`, never enumerated inside the question text (choices render as pickable rows; options written into the question are dead prose the user can't click). Result: {responses: [...], outcome} in question order. Each response has status answered, skipped or unanswered (user_response is null unless answered); outcome is submitted, cancelled, timed_out or undelivered, with a notice saying why when the wait ended without a submit. Prefer deciding low-stakes questions yourself; don't use this for dangerous-command confirmation (the terminal tool handles that).";

const QUESTIONS_DESCRIPTION: &str = "The question(s). Each: question text (options excluded), optional choices (recommended first; omit for free-text), optional multi_select. Responses come back in question order with the question text echoed.";

/// One normalized question. `choices` carries the decorated display copy;
/// `choices_offered` keeps the raw stripped choices for the result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedQuestion {
    pub qid: String,
    pub question: String,
    pub choices: Option<Vec<String>>,
    pub choices_offered: Option<Vec<String>>,
    pub multi_select: bool,
}

/// Fail-closed clarify validation error. The message is the oracle's
/// user-facing text and never carries an answer or secret value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClarifyError {
    message: String,
}

impl ClarifyError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The oracle's no-callback error.
    pub fn unavailable() -> Self {
        Self::new(UNAVAILABLE)
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Display for ClarifyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ClarifyError {}

fn error(message: impl Into<String>) -> ClarifyError {
    ClarifyError::new(message)
}

/// Exact model-facing schema from the pinned oracle. The generic
/// [`crate::tools::ToolSchema`] wrapper adds `additionalProperties` and string
/// length keywords the oracle does not declare here, so this is returned as
/// the oracle object itself.
pub fn schema() -> Value {
    json!({
        "name": "clarify",
        "description": CLARIFY_DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUESTIONS,
                    "description": QUESTIONS_DESCRIPTION,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string"},
                            "choices": {
                                "type": "array",
                                "items": {"type": "string"},
                                "maxItems": MAX_CHOICES,
                            },
                            "multi_select": {"type": "boolean"},
                        },
                        "required": ["question"],
                    },
                },
            },
            "required": ["questions"],
        },
    })
}

/// The exact model-facing OpenAI tool definition from the pinned oracle.
pub fn definition() -> Value {
    json!({"type": "function", "function": schema()})
}

/// The oracle's model-facing tool description.
pub fn description() -> &'static str {
    CLARIFY_DESCRIPTION
}

/// Normalize the tool's `questions` array. This mirrors
/// `_normalize_questions` including the oracle's error text.
pub fn normalize_questions(questions: &Value) -> Result<Vec<NormalizedQuestion>, ClarifyError> {
    let items = match questions {
        Value::Array(items) if !items.is_empty() => items,
        _ => {
            return Err(error(format!(
                "questions must be a non-empty array. {SHAPE}"
            )))
        }
    };
    if items.len() > MAX_QUESTIONS {
        return Err(error(format!(
            "questions supports at most {MAX_QUESTIONS} items."
        )));
    }
    let mut normalized = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let object = item
            .as_object()
            .ok_or_else(|| error(format!("questions[{index}] must be an object. {SHAPE}")))?;
        let text = python_text(object.get("question")).trim().to_owned();
        if text.is_empty() {
            return Err(error(format!(
                "questions[{index}].question must be non-empty text."
            )));
        }
        let offered = normalize_choices(object.get("choices"), index)?;
        let choices = offered.as_ref().map(|choices| mark_recommended(choices));
        let multi_select = object.get("multi_select").is_some_and(is_truthy) && offered.is_some();
        normalized.push(NormalizedQuestion {
            qid: format!("q{index}"),
            question: text,
            choices,
            choices_offered: offered,
            multi_select,
        });
    }
    Ok(normalized)
}

/// Normalize a tool-call argument object. Missing `questions` is the same
/// non-empty-array error the oracle produces.
pub fn normalize_arguments(arguments: &Value) -> Result<Vec<NormalizedQuestion>, ClarifyError> {
    match arguments.get("questions") {
        Some(questions) => normalize_questions(questions),
        None => normalize_questions(&Value::Null),
    }
}

/// What a catalog-only runtime can honestly return for a call: the exact
/// validation error for malformed arguments, otherwise the oracle's
/// unavailable error. It never fabricates a response and never blocks.
pub fn dispatch_unavailable(arguments: &Value) -> ClarifyError {
    match normalize_arguments(arguments) {
        Ok(_) => ClarifyError::unavailable(),
        Err(error) => error,
    }
}

fn normalize_choices(
    choices: Option<&Value>,
    index: usize,
) -> Result<Option<Vec<String>>, ClarifyError> {
    let Some(choices) = choices else {
        return Ok(None);
    };
    if choices.is_null() {
        return Ok(None);
    }
    let entries = choices.as_array().ok_or_else(|| {
        error(format!(
            "questions[{index}].choices must be a list of strings."
        ))
    })?;
    for (pos, choice) in entries.iter().enumerate() {
        let text = choice.as_str().ok_or_else(|| {
            error(format!(
                "questions[{index}].choices must be a list of strings."
            ))
        })?;
        let count = text.trim().chars().count();
        if count > MAX_CHOICE_CHARS {
            return Err(error(format!(
                "questions[{index}].choices[{pos}] is {count} characters; the limit is {MAX_CHOICE_CHARS}. Move detail into the question text and resend."
            )));
        }
    }
    let cleaned = entries
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .take(MAX_CHOICES)
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    if !entries.is_empty() && cleaned.is_empty() {
        return Err(error(format!(
            "questions[{index}].choices has {} entries but all are blank. Send real labels, or omit choices to ask open-ended.",
            entries.len()
        )));
    }
    Ok((!cleaned.is_empty()).then_some(cleaned))
}

/// Suffix the first choice with [`RECOMMENDED_LABEL`] when there are at least
/// two choices and the first choice is not already labelled. The label is
/// presentation-only; [`strip_recommended`] removes it from an answer.
pub fn mark_recommended(choices: &[String]) -> Vec<String> {
    let Some(first) = choices.first() else {
        return Vec::new();
    };
    let first = first.trim();
    if choices.len() < 2 || first != strip_recommended(first).as_str() {
        return choices.to_vec();
    }
    let mut decorated = Vec::with_capacity(choices.len());
    decorated.push(format!("{first} {RECOMMENDED_LABEL}"));
    decorated.extend(choices.iter().skip(1).cloned());
    decorated
}

/// Remove a trailing recommendation label, case-insensitively, after
/// whitespace trimming. Other text is returned trimmed.
pub fn strip_recommended(text: &str) -> String {
    let stripped = text.trim();
    let suffix_len = RECOMMENDED_LABEL.chars().count();
    let chars = stripped.chars().collect::<Vec<_>>();
    if chars.len() >= suffix_len {
        let tail = chars[chars.len() - suffix_len..]
            .iter()
            .copied()
            .collect::<String>();
        if tail.as_str().eq_ignore_ascii_case(RECOMMENDED_LABEL) {
            return chars[..chars.len() - suffix_len]
                .iter()
                .copied()
                .collect::<String>()
                .trim()
                .to_owned();
        }
    }
    stripped.to_owned()
}

/// Build the surface copy: redact the question and every offered choice, keep
/// choices that redact alike distinct by appending ` (2)`, ` (3)`, then apply
/// the recommended label. The raw normalized questions are unchanged and are
/// what [`result`] echoes.
pub fn present<F>(normalized: &[NormalizedQuestion], redact: F) -> Vec<NormalizedQuestion>
where
    F: Fn(&str) -> String,
{
    normalized
        .iter()
        .map(|question| {
            let offered = question
                .choices_offered
                .as_ref()
                .map(|choices| present_choices(choices, &redact));
            NormalizedQuestion {
                qid: question.qid.clone(),
                question: redact(&question.question),
                choices: offered.as_ref().map(|choices| mark_recommended(choices)),
                choices_offered: offered,
                multi_select: question.multi_select,
            }
        })
        .collect()
}

fn present_choices<F>(choices: &[String], redact: &F) -> Vec<String>
where
    F: Fn(&str) -> String,
{
    let mut shown = Vec::with_capacity(choices.len());
    for text in choices {
        let text = redact(text);
        let mut label = text.clone();
        let mut suffix = 1;
        while shown.contains(&label) {
            suffix += 1;
            label = format!("{text} ({suffix})");
        }
        shown.push(label);
    }
    shown
}

/// Shape a reply against the raw normalized questions. `reply` is the
/// oracle-shaped `{"answers": {qid: raw|null}, "outcome", "notice"?}` value.
pub fn result(normalized: &[NormalizedQuestion], reply: &Value) -> Result<String, ClarifyError> {
    result_with_shown(normalized, normalized, reply)
}

/// Shape a reply when the surface received a redacted/decorated copy
/// (`shown`). A picked display choice maps back to the raw choice at the same
/// position.
pub fn result_with_shown(
    normalized: &[NormalizedQuestion],
    shown: &[NormalizedQuestion],
    reply: &Value,
) -> Result<String, ClarifyError> {
    let object = reply
        .as_object()
        .ok_or_else(|| error("clarify reply must be an object"))?;
    let answers = match object.get("answers") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(answers)) => answers.clone(),
        Some(_) => return Err(error("clarify reply answers must be an object")),
    };
    let outcome = object
        .get("outcome")
        .and_then(Value::as_str)
        .ok_or_else(|| error("clarify reply outcome must be a string"))?;
    if !OUTCOMES.contains(&outcome) {
        return Err(error(
            "clarify reply outcome must be submitted, timed_out, cancelled, or undelivered",
        ));
    }
    let notice = match object.get("notice") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(error("clarify reply notice must be a string")),
    };
    if shown.len() != normalized.len() {
        return Err(error(
            "clarify presentation does not match the normalized questions",
        ));
    }
    let known = normalized
        .iter()
        .map(|question| question.qid.as_str())
        .collect::<HashSet<_>>();
    for qid in answers.keys() {
        if !known.contains(qid.as_str()) {
            return Err(error(format!(
                "clarify reply contains unknown question id {qid}"
            )));
        }
    }

    let mut responses = Vec::with_capacity(normalized.len());
    for (entry, seen) in normalized.iter().zip(shown.iter()) {
        if entry.qid != seen.qid {
            return Err(error(
                "clarify presentation qids do not match the normalized questions",
            ));
        }
        let (status, value) = response_status(entry, &answers)?;
        let value = value.map(|value| map_back(value, entry, seen));
        responses.push(json!({
            "question": entry.question,
            "choices_offered": choices_value(&entry.choices_offered),
            "status": status.as_str(),
            "user_response": value.unwrap_or(Value::Null),
        }));
    }

    let mut result = Map::new();
    result.insert("responses".to_owned(), Value::Array(responses));
    result.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
    if let Some(notice) = notice {
        result.insert("notice".to_owned(), Value::String(notice));
    }
    serde_json::to_string(&Value::Object(result))
        .map_err(|_| error("clarify result could not be encoded"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseStatus {
    Answered,
    Skipped,
    Unanswered,
}

impl ResponseStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Skipped => "skipped",
            Self::Unanswered => "unanswered",
        }
    }
}

fn response_status(
    question: &NormalizedQuestion,
    answers: &Map<String, Value>,
) -> Result<(ResponseStatus, Option<Value>), ClarifyError> {
    let Some(raw) = answers.get(&question.qid) else {
        return Ok((ResponseStatus::Unanswered, None));
    };
    if raw.is_null() || raw.as_str().is_some_and(str::is_empty) {
        return Ok((ResponseStatus::Skipped, None));
    }
    match clean_answer(raw, question.multi_select)? {
        Some(value) => Ok((ResponseStatus::Answered, Some(value))),
        None => Ok((ResponseStatus::Skipped, None)),
    }
}

fn clean_answer(raw: &Value, multi: bool) -> Result<Option<Value>, ClarifyError> {
    if !multi {
        let text = raw
            .as_str()
            .ok_or_else(|| error("clarify single-select answer must be a string or null"))?;
        let cleaned = strip_recommended(text);
        return Ok((!cleaned.is_empty()).then_some(Value::String(cleaned)));
    }
    let items = match raw {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => items,
            _ => vec![raw.clone()],
        },
        Value::Array(items) => items.clone(),
        _ => {
            return Err(error(
                "clarify multi-select answer must be a list, a JSON array string, or a string",
            ))
        }
    };
    let mut cleaned = Vec::with_capacity(items.len());
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| error("clarify multi-select answers must be strings"))?;
        let text = strip_recommended(text);
        if !text.is_empty() {
            cleaned.push(Value::String(text));
        }
    }
    Ok((!cleaned.is_empty()).then_some(Value::Array(cleaned)))
}

fn map_back(value: Value, question: &NormalizedQuestion, shown: &NormalizedQuestion) -> Value {
    let back = choices_slice(&shown.choices_offered)
        .iter()
        .zip(choices_slice(&question.choices_offered))
        .map(|(shown, raw)| (shown.as_str(), raw.as_str()))
        .collect::<HashMap<_, _>>();
    match value {
        Value::String(text) => Value::String(mapped_choice(text, &back)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(text) => Value::String(mapped_choice(text, &back)),
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

fn mapped_choice(text: String, back: &HashMap<&str, &str>) -> String {
    back.get(text.as_str())
        .map_or(text, |raw| (*raw).to_owned())
}

fn choices_slice(choices: &Option<Vec<String>>) -> &[String] {
    choices.as_deref().unwrap_or(&[])
}

fn choices_value(choices: &Option<Vec<String>>) -> Value {
    choices
        .as_ref()
        .map_or(Value::Null, |choices| json!(choices))
}

/// Python-`str`-like text for the scalar values the oracle accepts in
/// `question`. Missing/falsy values become the empty string.
fn python_text(value: Option<&Value>) -> String {
    match value {
        Some(value) if is_truthy(value) => match value {
            Value::Null => "None".to_owned(),
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            Value::Number(number) => number.to_string(),
            Value::String(text) => text.clone(),
            Value::Array(_) | Value::Object(_) => value.to_string(),
        },
        _ => String::new(),
    }
}

/// Python truthiness for the JSON values the oracle checks.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}
