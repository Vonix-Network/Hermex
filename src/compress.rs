//! Deterministic half of context management: token estimation, budget decisions,
//! protected-span selection, transcript summarization boundaries and prompt assembly.
//!
//! The pinned v1.0.3 oracle splits this work over several modules:
//!
//! * `agent/model_metadata.py::estimate_tokens_rough` is the one rough estimator every
//!   pre-flight walk uses. ASCII costs `ceil(chars / 4)`; CJK/Hangul/Kana codepoints count
//!   one token each and the remaining text costs `ceil(utf8_bytes / 4)`. The byte form (not
//!   the char form) keeps Cyrillic/Greek/Arabic from being under-counted.
//! * `agent/compression_marker.py` owns the model-visible elision marker. Its wording is
//!   byte-pinned: downstream transcripts, diagnostics and the dispatch-boundary guard all
//!   match that exact sentence, so [`elision_marker`] reproduces it (including the
//!   comma-grouped omitted/total counts).
//! * `hermes_cli/partial_compress.py` splits history on user-message boundaries so a
//!   verbatim tail always starts on a user turn; `trajectory_compressor.py` protects the
//!   first turn of each role plus the last N turns and snaps boundaries off `tool` turns so
//!   a tool call is never divorced from its result.
//! * `agent/context_compressor_tail.py` demotes oversized tool output to a one-line stub when
//!   summarising a whole turn would be the more expensive/less faithful choice.
//!
//! This module ports that deterministic core only. Producing the summary itself is a model
//! call and deliberately out of scope: [`plan`] returns a rewrite program the caller (or a
//! later lane) can execute, and [`projected_tokens`] prices that program with the oracle's
//! `summary_target_tokens` budget. Everything here is pure: no I/O, no clock, no env, no
//! global state.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use serde_json::{json, Map, Value};

/// Rough chars-per-token ratio for ASCII text. The oracle's `CHARS_PER_TOKEN`.
pub const CHARS_PER_TOKEN: usize = 4;

/// Recent exchanges kept verbatim when the caller does not name a count. The oracle's
/// `partial_compress.DEFAULT_KEEP_LAST`.
pub const KEEP_LAST_TURNS: usize = 2;

/// Tokens a summary is expected to occupy. The oracle's
/// `TrajectoryCompressionConfig.summary_target_tokens`; used both to price compression
/// savings in [`plan`] and to project a rewritten transcript in [`projected_tokens`].
pub const SUMMARY_TARGET_TOKENS: usize = 750;

/// A single tool result at or above this size is trimmed in place instead of dragging its
/// whole turn into a summary (the oracle's lean-tail demotion policy, expressed as a budget
/// decision rather than a backend write).
pub const TRUNCATE_MIN_MESSAGE_TOKENS: usize = 2_000;

/// Floor for a truncated row's preserved tail; even a hard budget keeps this much of the
/// newest output so the plan stays useful.
pub const TRUNCATE_MIN_KEEP_TOKENS: usize = 128;

/// Chat roles the planner understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Borrowed view of one transcript row.
///
/// `tool_call_ids` is populated on an assistant row that issued tool calls; `tool_call_id`
/// is populated on the matching tool result. [`plan`] never emits a boundary that separates
/// an assistant call row from its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageView<'a> {
    pub role: Role,
    pub text: &'a str,
    /// Call id answered by this row (`Some` on tool results).
    pub tool_call_id: Option<&'a str>,
    /// Call ids issued by this row (`&[]` unless an assistant tool-call row).
    pub tool_call_ids: &'a [&'a str],
    /// User/system-flagged row that must never be compressed or truncated.
    pub pinned: bool,
}

impl<'a> MessageView<'a> {
    pub fn new(role: Role, text: &'a str) -> Self {
        Self {
            role,
            text,
            tool_call_id: None,
            tool_call_ids: &[],
            pinned: false,
        }
    }

    pub fn system(text: &'a str) -> Self {
        Self::new(Role::System, text)
    }

    pub fn user(text: &'a str) -> Self {
        Self::new(Role::User, text)
    }

    pub fn assistant(text: &'a str) -> Self {
        Self::new(Role::Assistant, text)
    }

    /// An assistant row that issued `call_ids` (its prose may be empty).
    pub fn assistant_calls(call_ids: &'a [&'a str], text: &'a str) -> Self {
        Self {
            role: Role::Assistant,
            text,
            tool_call_id: None,
            tool_call_ids: call_ids,
            pinned: false,
        }
    }

    /// A tool result answering `call_id`.
    pub fn tool_result(call_id: &'a str, text: &'a str) -> Self {
        Self {
            role: Role::Tool,
            text,
            tool_call_id: Some(call_id),
            tool_call_ids: &[],
            pinned: false,
        }
    }

    /// Mark this row pinned (never compressed or truncated).
    pub fn pinned(mut self) -> Self {
        self.pinned = true;
        self
    }
}

/// Token budget for one context window. `reserve` is held back for the next model turn, so
/// no deterministic stage may plan against more than `limit - reserve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub limit: usize,
    pub reserve: usize,
}

impl Budget {
    pub fn new(limit: usize, reserve: usize) -> Self {
        Self { limit, reserve }
    }

    /// Tokens available to the prompt builder / compressor.
    pub fn usable(&self) -> usize {
        self.limit.saturating_sub(self.reserve)
    }
}

/// One step of the rewrite program [`plan`] returns.
///
/// The actions are ordered and cover the whole transcript exactly once, cursor-style:
///
/// * [`CompressAction::Keep`] — keep the next message verbatim; advance one row.
/// * [`CompressAction::Compress`] — replace messages `[from, to)` with one summary; advance
///   to `to`. Both ends are turn boundaries (see [`turns`]).
/// * [`CompressAction::Truncate`] — keep only the last `keep_tail` estimated tokens of the
///   next message (a marker is added by the renderer); advance one row.
///
/// No action splits a tool call from its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressAction {
    Keep,
    Compress { from: usize, to: usize },
    Truncate { keep_tail: usize },
}

/// Prompt sections, in allocation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    System,
    Memory,
    Project,
    Tools,
    History,
}

/// Borrowed prompt inputs. `project` rides directly after `memory` (the oracle joins
/// memory and user-profile blocks into one volatile tier); the brief's order is otherwise
/// literal: system, memory, tools, last turns, older history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptParts<'a> {
    pub system: &'a str,
    pub memory: &'a str,
    pub project: &'a str,
    pub tools: &'a str,
    pub history: &'a [MessageView<'a>],
}

/// One rendered section of an assembled prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledSection {
    pub kind: SectionKind,
    pub text: String,
    pub tokens: usize,
    /// The section was elided or dropped to fit its allowance.
    pub truncated: bool,
}

/// Result of [`assemble`]. `text` is authoritative; it is guaranteed to estimate to at most
/// `limit` tokens (and normally at most `limit - reserve`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledPrompt {
    pub text: String,
    pub sections: Vec<AssembledSection>,
    pub used_tokens: usize,
    pub limit: usize,
    pub reserve: usize,
    pub truncated: bool,
}

impl AssembledPrompt {
    /// Whether the hard cap held.
    pub fn fits(&self) -> bool {
        self.used_tokens <= self.limit
    }

    /// Whether the prompt fits the budget after the reserve is held back.
    pub fn fits_reserve(&self) -> bool {
        self.used_tokens <= self.limit.saturating_sub(self.reserve)
    }
}

// ---------------------------------------------------------------------------
// Estimation
// ---------------------------------------------------------------------------

/// CJK/Hangul/Kana codepoints that cost roughly one token each: Hangul Jamo (+Ext-A), CJK
/// radicals/ideographs (+compat), Hangul syllables, fullwidth/halfwidth forms. Mirrors the
/// oracle's `_CJK_DENSE_RE`.
fn is_cjk_dense(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{11ff}'
            | '\u{2e80}'..='\u{9fff}'
            | '\u{a960}'..='\u{a97f}'
            | '\u{ac00}'..='\u{d7af}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff00}'..='\u{ffef}'
    )
}

/// Oracle-compatible rough token estimate (`agent/model_metadata.py::estimate_tokens_rough`).
///
/// Empty text is zero. ASCII costs `ceil(chars / 4)`. Otherwise every dense CJK codepoint
/// costs one token and the rest is charged `ceil(utf8_bytes / 4)`; the byte charge is what
/// keeps Cyrillic/Greek/Arabic (2 bytes/char) at roughly the right BPE cost. The ceiling
/// keeps short text from estimating zero.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if text.is_ascii() {
        return (text.len() + CHARS_PER_TOKEN - 1) / CHARS_PER_TOKEN;
    }
    let mut dense = 0usize;
    let mut other_bytes = 0usize;
    for ch in text.chars() {
        if is_cjk_dense(ch) {
            dense += 1;
        } else {
            other_bytes += ch.len_utf8();
        }
    }
    dense + (other_bytes + CHARS_PER_TOKEN - 1) / CHARS_PER_TOKEN
}

// ---------------------------------------------------------------------------
// Elision marker
// ---------------------------------------------------------------------------

/// Render an integer with comma thousands separators, matching Python's `{n:,}`.
fn group_digits(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The model-visible elision marker, byte-identical to
/// `agent/compression_marker.py::_elision_marker`:
///
/// `⟪HERMES-CONTEXT-COMPRESSION: {omitted:,} of {total:,} chars omitted here by Hermes's
/// context compressor.⟫`
///
/// The disclaimer and per-instance counts are intentional: the marker must never read like
/// model-authored prose, because legacy sessions may replay it inside a tool call.
pub fn elision_marker(omitted: usize, total: usize) -> String {
    format!(
        "⟪HERMES-CONTEXT-COMPRESSION: {} of {} chars omitted here by Hermes's context compressor.⟫",
        group_digits(omitted),
        group_digits(total)
    )
}

/// `text[:keep]` (trailing whitespace trimmed, as the oracle does) followed by an elision
/// marker with accurate omitted/total counts.
fn elided_candidate(text: &str, keep: usize, total_chars: usize) -> String {
    let prefix: String = text.chars().take(keep).collect();
    let kept = prefix.trim_end();
    let kept_chars = kept.chars().count();
    let mut out = String::with_capacity(kept.len() + 96);
    out.push_str(kept);
    out.push_str(&elision_marker(total_chars - kept_chars, total_chars));
    out
}

/// Cap `text` so its [`estimate_tokens`] never exceeds `limit`, marking the cut with
/// [`elision_marker`].
///
/// The returned string is empty when `limit` is zero or too small to hold the marker itself;
/// unlike the oracle's `elide`, this function never exceeds the requested cap.
pub fn elide_to_tokens(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= limit {
        return text.to_owned();
    }
    let total_chars = text.chars().count();

    // A marker with nothing kept is the smallest meaningful rendering.
    let marker_only = elision_marker(total_chars, total_chars);
    let marker_only_fits = estimate_tokens(&marker_only) <= limit;

    // A prefix of `limit` chars can never estimate above `limit` tokens (every char costs at
    // most one token), so this is a safe upper bound for the binary search.
    let mut lo = 0usize;
    let mut hi = total_chars.min(limit);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        if estimate_tokens(&elided_candidate(text, mid, total_chars)) <= limit {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    // The marker's digit width can move the boundary by a step; walk down until it fits.
    let mut keep = lo;
    while keep > 0 {
        let candidate = elided_candidate(text, keep, total_chars);
        if estimate_tokens(&candidate) <= limit {
            return candidate;
        }
        keep -= 1;
    }
    if marker_only_fits {
        marker_only
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Turns and protections
// ---------------------------------------------------------------------------

/// The turn a user message starts: a user row plus every assistant/tool row that follows it,
/// up to the next user row. A user row that arrives while tool calls are still unanswered
/// stays in the current turn, so a call is never separated from its result. Leading
/// non-user rows form one preamble turn.
fn turns(messages: &[MessageView<'_>]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if messages.is_empty() {
        return out;
    }
    let mut start = 0usize;
    let mut started = false;
    let mut pending: Vec<&str> = Vec::new();
    for (i, msg) in messages.iter().enumerate() {
        match msg.role {
            Role::Assistant => {
                if !started {
                    started = true;
                    start = i;
                }
                pending.extend_from_slice(msg.tool_call_ids);
            }
            Role::Tool => {
                if !started {
                    started = true;
                    start = i;
                }
                if let Some(id) = msg.tool_call_id {
                    if let Some(pos) = pending.iter().position(|open| *open == id) {
                        pending.remove(pos);
                    }
                }
            }
            Role::User => {
                if started && pending.is_empty() {
                    out.push(start..i);
                    start = i;
                } else if !started {
                    started = true;
                    start = i;
                }
            }
            Role::System => {
                if !started {
                    started = true;
                    start = i;
                }
            }
        }
    }
    out.push(start..messages.len());
    out
}

/// Start index of the still-open final tool round, when the newest assistant tool-call row is
/// answered by tool rows and nothing closes the turn after them.
///
/// The rows from the returned index to the end of the transcript are the pending call and the
/// results it references; [`protected`] never compresses them.
pub fn pending_tool_round(messages: &[MessageView<'_>]) -> Option<usize> {
    let call_idx = messages
        .iter()
        .rposition(|m| m.role == Role::Assistant && !m.tool_call_ids.is_empty())?;
    let calls = messages[call_idx].tool_call_ids;
    let rest = &messages[call_idx + 1..];
    if rest.is_empty() || !rest.iter().all(|m| m.role == Role::Tool) {
        return None;
    }
    let answered = rest.iter().any(|m| {
        m.tool_call_id
            .map_or(false, |id| calls.iter().any(|call| *call == id))
    });
    if answered {
        Some(call_idx)
    } else {
        None
    }
}

/// Per-message protection flags, in transcript order.
///
/// Protected rows are:
///
/// 1. the turn containing the first user message;
/// 2. the last [`KEEP_LAST_TURNS`] turns;
/// 3. the turn containing any [`MessageView::pinned`] row;
/// 4. the pending tool round (see [`pending_tool_round`]).
///
/// Protections are expanded to whole turns so a compression boundary can never split a turn
/// or a tool call/result pair.
pub fn protected(messages: &[MessageView<'_>]) -> Vec<bool> {
    let turns = turns(messages);
    let mut turn_flags = vec![false; turns.len()];
    let turn_of = |idx: usize| turns.iter().position(|t| t.start <= idx && idx < t.end);

    if let Some(first_user) = messages.iter().position(|m| m.role == Role::User) {
        if let Some(t) = turn_of(first_user) {
            turn_flags[t] = true;
        }
    }
    for t in turns.len().saturating_sub(KEEP_LAST_TURNS)..turns.len() {
        turn_flags[t] = true;
    }
    for (i, msg) in messages.iter().enumerate() {
        if msg.pinned {
            if let Some(t) = turn_of(i) {
                turn_flags[t] = true;
            }
        }
    }
    if let Some(start) = pending_tool_round(messages) {
        for (t, range) in turns.iter().enumerate() {
            if range.end > start {
                turn_flags[t] = true;
            }
        }
    }

    let mut flags = vec![false; messages.len()];
    for (t, range) in turns.iter().enumerate() {
        if turn_flags[t] {
            for flag in &mut flags[range.clone()] {
                *flag = true;
            }
        }
    }
    flags
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum TurnPlan {
    Compress,
    Truncate { index: usize, keep_tail: usize },
}

impl TurnPlan {
    fn savings(&self, messages: &[MessageView<'_>], turn: &Range<usize>) -> usize {
        match self {
            TurnPlan::Compress => turn_tokens(messages, turn).saturating_sub(SUMMARY_TARGET_TOKENS),
            TurnPlan::Truncate { index, keep_tail } => {
                estimate_tokens(messages[*index].text).saturating_sub(*keep_tail)
            }
        }
    }
}

fn turn_tokens(messages: &[MessageView<'_>], turn: &Range<usize>) -> usize {
    messages[turn.clone()]
        .iter()
        .map(|m| estimate_tokens(m.text))
        .sum()
}

/// Choose how to shrink one unprotected turn.
///
/// A turn dominated by one oversized tool result is truncated in place — the newest part of a
/// tool output is usually what matters, and summarising the whole turn would also rewrite the
/// surrounding user/assistant prose. Every other turn worth more than a summary is compressed
/// as a whole.
fn choose_turn_plan(
    messages: &[MessageView<'_>],
    turn: &Range<usize>,
    tokens: usize,
    over: usize,
) -> Option<TurnPlan> {
    let mut biggest_tool: Option<(usize, usize)> = None;
    for i in turn.clone() {
        if messages[i].role != Role::Tool {
            continue;
        }
        let t = estimate_tokens(messages[i].text);
        if biggest_tool.map_or(true, |(_, best)| t > best) {
            biggest_tool = Some((i, t));
        }
    }
    if let Some((index, tool_tokens)) = biggest_tool {
        if tool_tokens >= TRUNCATE_MIN_MESSAGE_TOKENS && tool_tokens.saturating_mul(2) >= tokens {
            let bound = tool_tokens.saturating_sub(1).max(1);
            let floor = TRUNCATE_MIN_KEEP_TOKENS.min(bound);
            let keep_tail = tool_tokens.saturating_sub(over).clamp(floor, bound);
            if keep_tail < tool_tokens {
                return Some(TurnPlan::Truncate { index, keep_tail });
            }
        }
    }
    if tokens > SUMMARY_TARGET_TOKENS {
        Some(TurnPlan::Compress)
    } else {
        None
    }
}

/// Build the deterministic rewrite program for `messages` under `budget`.
///
/// Under budget every row is [`CompressAction::Keep`]. Over budget, unprotected turns are
/// selected oldest-first until the savings cover the overage plus one summary
/// ([`SUMMARY_TARGET_TOKENS`]); contiguous selected turns become one `Compress` span and a
/// turn dominated by a huge tool result becomes a single `Truncate`. Protected turns always
/// stay `Keep`, even when that means the plan cannot reach the budget on its own.
///
/// The plan is stable: the same messages and budget always produce the same actions.
pub fn plan(messages: &[MessageView<'_>], budget: &Budget) -> Vec<CompressAction> {
    if messages.is_empty() {
        return Vec::new();
    }
    let all_keep = || vec![CompressAction::Keep; messages.len()];
    let usable = budget.usable();
    let total: usize = messages.iter().map(|m| estimate_tokens(m.text)).sum();
    if total <= usable {
        return all_keep();
    }

    let turns = turns(messages);
    let flags = protected(messages);
    let over = total - usable;
    let need = over.saturating_add(SUMMARY_TARGET_TOKENS);

    let mut selected: Vec<Option<TurnPlan>> = vec![None; turns.len()];
    let mut savings = 0usize;
    for (t, turn) in turns.iter().enumerate() {
        if savings >= need {
            break;
        }
        if flags[turn.start..turn.end].iter().any(|p| *p) {
            continue;
        }
        let tokens = turn_tokens(messages, turn);
        if let Some(candidate) = choose_turn_plan(messages, turn, tokens, over) {
            savings += candidate.savings(messages, turn);
            selected[t] = Some(candidate);
        }
    }

    let mut actions = Vec::with_capacity(messages.len());
    let mut t = 0usize;
    while t < turns.len() {
        let turn = &turns[t];
        match selected[t] {
            Some(TurnPlan::Compress) => {
                // Adjacent selected turns are one summary region, not one summary per turn.
                let from = turn.start;
                let mut to = turn.end;
                t += 1;
                while t < turns.len() && matches!(selected[t], Some(TurnPlan::Compress)) {
                    to = turns[t].end;
                    t += 1;
                }
                actions.push(CompressAction::Compress { from, to });
            }
            Some(TurnPlan::Truncate { index, keep_tail }) => {
                for i in turn.clone() {
                    if i == index {
                        actions.push(CompressAction::Truncate { keep_tail });
                    } else {
                        actions.push(CompressAction::Keep);
                    }
                }
                t += 1;
            }
            None => {
                for _ in turn.clone() {
                    actions.push(CompressAction::Keep);
                }
                t += 1;
            }
        }
    }
    actions
}

/// Price a plan, using [`SUMMARY_TARGET_TOKENS`] for every compressed span and `keep_tail`
/// for every truncated row.
///
/// This is the number a caller can compare against `budget.usable()` before running any
/// summarizer: it is the oracle's own accounting for "N turns replaced by one summary".
pub fn projected_tokens(messages: &[MessageView<'_>], actions: &[CompressAction]) -> usize {
    let mut cursor = 0usize;
    let mut total = 0usize;
    for action in actions {
        match *action {
            CompressAction::Keep => {
                if let Some(msg) = messages.get(cursor) {
                    total += estimate_tokens(msg.text);
                }
                cursor += 1;
            }
            CompressAction::Compress { from, to } => {
                total += SUMMARY_TARGET_TOKENS;
                cursor = to.max(from).max(cursor);
            }
            CompressAction::Truncate { keep_tail } => {
                total += keep_tail;
                cursor += 1;
            }
        }
    }
    // Defensive: a malformed program must not hide uncovered rows.
    while cursor < messages.len() {
        total += estimate_tokens(messages[cursor].text);
        cursor += 1;
    }
    total
}

// ---------------------------------------------------------------------------
// Prompt assembly
// ---------------------------------------------------------------------------

fn fit_section(text: &str, allowance: usize) -> (String, usize, bool) {
    let tokens = estimate_tokens(text);
    if tokens <= allowance {
        (text.to_owned(), tokens, false)
    } else {
        let rendered = elide_to_tokens(text, allowance);
        let tokens = estimate_tokens(&rendered);
        (rendered, tokens, true)
    }
}

/// Render the newest messages that fit `allowance`, dropping the oldest prefix behind one
/// elision marker. Walking newest-first is what makes "last turns > history" literal: the
/// most recent turns are the first thing kept and the oldest rows are the first thing lost.
fn render_history(messages: &[MessageView<'_>], allowance: usize) -> (String, bool) {
    if messages.is_empty() {
        return (String::new(), false);
    }
    let total_tokens: usize = messages.iter().map(|m| estimate_tokens(m.text)).sum();
    if allowance == 0 {
        return (String::new(), total_tokens > 0);
    }
    if total_tokens <= allowance {
        let body = messages
            .iter()
            .map(|m| m.text)
            .collect::<Vec<_>>()
            .join("\n\n");
        return (body, false);
    }

    let total_chars: usize = messages.iter().map(|m| m.text.chars().count()).sum();
    let render = |start: usize| -> String {
        messages[start..]
            .iter()
            .map(|m| m.text)
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    // Greedy newest-first fit, then give back whole old rows if the marker no longer fits.
    // Dropping from the front (oldest) means the newest turns survive even when the marker
    // itself pushes the section over its allowance. The marker is never elided: cutting it
    // would leave a partial marker in front of a second one instead of a comparable elision.
    let mut start = messages.len();
    let mut cost = 0usize;
    for i in (0..messages.len()).rev() {
        let row = estimate_tokens(messages[i].text);
        let sep = if start == messages.len() { 0 } else { 1 };
        if cost + row + sep > allowance {
            break;
        }
        cost += row + sep;
        start = i;
    }
    loop {
        if start >= messages.len() {
            let marker = elision_marker(total_chars, total_chars);
            return if estimate_tokens(&marker) <= allowance {
                (marker, true)
            } else {
                (String::new(), true)
            };
        }
        let body = render(start);
        if start == 0 {
            // The whole history was already known not to fit; this branch is defensive.
            if estimate_tokens(&body) <= allowance {
                return (body, false);
            }
        } else {
            let kept_chars: usize = messages[start..]
                .iter()
                .map(|m| m.text.chars().count())
                .sum();
            let marker = elision_marker(total_chars.saturating_sub(kept_chars), total_chars);
            let candidate = format!("{marker}\n{body}");
            if estimate_tokens(&candidate) <= allowance {
                return (candidate, true);
            }
        }
        start += 1;
    }
}

/// Assemble the prompt in the mandatory priority order: system, memory, project, tools, then
/// history with the most recent turns first. Each tier consumes what it needs; what is left
/// is the next tier's allowance. Oversized text is elided with [`elision_marker`] and the
/// final string is hard-capped so `estimate_tokens(&result.text) <= budget.limit`.
pub fn assemble(parts: &PromptParts<'_>, budget: &Budget) -> AssembledPrompt {
    let usable = budget.usable();
    let mut remaining = usable;
    let mut sections = Vec::with_capacity(5);
    let mut truncated = false;

    let text_sections = [
        (SectionKind::System, parts.system),
        (SectionKind::Memory, parts.memory),
        (SectionKind::Project, parts.project),
        (SectionKind::Tools, parts.tools),
    ];
    // Charge the blank line that joins rendered sections *before* the section it precedes.
    // The estimator is subadditive, so charging every separator makes the concatenated
    // prompt provably fit `usable` instead of relying on the final defensive cut.
    let separator_tokens = estimate_tokens("\n\n");
    for (kind, text) in text_sections {
        if text.is_empty() {
            continue;
        }
        let sep = if sections.is_empty() {
            0
        } else {
            separator_tokens
        };
        let (rendered, tokens, cut) = fit_section(text, remaining.saturating_sub(sep));
        truncated |= cut;
        remaining = remaining.saturating_sub(tokens + sep);
        sections.push(AssembledSection {
            kind,
            text: rendered,
            tokens,
            truncated: cut,
        });
    }

    if !parts.history.is_empty() {
        let sep = if sections.is_empty() {
            0
        } else {
            separator_tokens
        };
        let (rendered, cut) = render_history(parts.history, remaining.saturating_sub(sep));
        let tokens = estimate_tokens(&rendered);
        truncated |= cut;
        sections.push(AssembledSection {
            kind: SectionKind::History,
            text: rendered,
            tokens,
            truncated: cut,
        });
    }

    let mut text = sections
        .iter()
        .filter(|s| !s.text.is_empty())
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    // Unreachable while every tier charges its separator first; the cap stays absolute.
    if estimate_tokens(&text) > usable {
        text = elide_to_tokens(&text, usable);
        truncated = true;
    }
    let used_tokens = estimate_tokens(&text);

    AssembledPrompt {
        text,
        sections,
        used_tokens,
        limit: budget.limit,
        reserve: budget.reserve,
        truncated,
    }
}

// ---------------------------------------------------------------------------
// Native Responses compaction (v1.0.4): endpoint quirks, route classification,
// `context_management` injection, manual `compaction_trigger` and checkpoint
// helpers ported from `agent/native_compaction.py`,
// `agent/native_manual_compaction.py`, `agent/codex_responses_adapter.py` and
// `agent/context_compressor.py`.
// ---------------------------------------------------------------------------

/// Safety margin between the local trigger and the native compaction threshold.
pub const LOCAL_TRIGGER_SAFETY_MARGIN: i64 = 8192;
/// Default native compaction threshold when neither the local trigger nor the config supplies one.
pub const DEFAULT_COMPACT_THRESHOLD: i64 = 200_000;
/// Text of the assistant row appended when no assistant row exists to carry the checkpoint.
pub const NATIVE_COMPACTION_CHECKPOINT_NOTICE: &str =
    "[Context compacted natively by the Responses API — encrypted compaction checkpoint attached.]";

const REJECTION_MARKERS: &[&str] = &[
    "unknown",
    "unsupported",
    "invalid",
    "unexpected",
    "not permitted",
    "not allowed",
    "unrecognized",
    "extra field",
    "no such",
    "bad request",
    "not supported",
];

/// Responses endpoint capability flags. The Python transport reads these from a
/// provider-profile registry; the Rust catalog does not carry endpoint profiles, so
/// [`responses_endpoint_quirks`] returns the oracle's `_GENERIC_ENDPOINT` defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointQuirks {
    pub replay_item_ids: bool,
    pub prompt_cache_key: bool,
    pub issuer_kind: String,
    pub native_compaction: bool,
    pub profile_reasoning: bool,
}

impl Default for EndpointQuirks {
    fn default() -> Self {
        Self {
            replay_item_ids: true,
            prompt_cache_key: true,
            issuer_kind: String::new(),
            native_compaction: true,
            profile_reasoning: false,
        }
    }
}

/// Endpoint quirks for a Responses base URL. No endpoint profile registry is ported
/// to the Rust provider catalog, so this is always the generic endpoint.
pub fn responses_endpoint_quirks(_base_url: &str) -> EndpointQuirks {
    EndpointQuirks::default()
}

/// Which special Responses-API route an agent is talking to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponsesRouteFlags {
    pub is_codex_backend: bool,
    pub is_xai_responses: bool,
    pub endpoint: EndpointQuirks,
}

/// Native compaction mode parsed from config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCompactionMode {
    Auto,
    Enabled,
    Disabled,
}

/// Minimal urlsplit result used by the endpoint identity helpers.
#[derive(Debug, Clone, Default)]
struct ParsedUrl {
    scheme: Option<String>,
    userinfo: Option<String>,
    host: String,
    port_raw: Option<String>,
    path: String,
    query: String,
}

impl ParsedUrl {
    fn port(&self) -> Result<Option<u16>, ()> {
        match self.port_raw.as_deref() {
            None | Some("") => Ok(None),
            Some(raw) => raw.parse::<u16>().map(Some).map_err(|_| ()),
        }
    }
}

fn is_scheme_prefix(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn urlsplit(raw: &str) -> ParsedUrl {
    let before_frag = raw.split('#').next().unwrap_or(raw);
    let (before_query, query) = match before_frag.find('?') {
        Some(idx) => (&before_frag[..idx], before_frag[idx + 1..].to_string()),
        None => (before_frag, String::new()),
    };
    let (scheme, rest) = match before_query.find(':') {
        Some(idx) if is_scheme_prefix(&before_query[..idx]) => (
            Some(before_query[..idx].to_ascii_lowercase()),
            &before_query[idx + 1..],
        ),
        _ => (None, before_query),
    };
    let (authority, path) = if let Some(after) = rest.strip_prefix("//") {
        match after.find('/') {
            Some(idx) => (&after[..idx], &after[idx..]),
            None => (after, ""),
        }
    } else {
        ("", rest)
    };
    let mut parsed = ParsedUrl {
        scheme,
        path: path.to_string(),
        query,
        ..ParsedUrl::default()
    };
    if authority.is_empty() {
        return parsed;
    }
    let hostport = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => {
            parsed.userinfo = Some(userinfo.to_string());
            hostport
        }
        None => authority,
    };
    if let Some(after_bracket) = hostport.strip_prefix('[') {
        if let Some(close) = after_bracket.find(']') {
            parsed.host = after_bracket[..close].to_ascii_lowercase();
            let tail = &after_bracket[close + 1..];
            if let Some(port) = tail.strip_prefix(':') {
                if port.contains(':') {
                    parsed.port_raw = Some(port.to_string());
                } else {
                    parsed.port_raw = Some(port.to_string());
                }
            }
        } else {
            parsed.host = hostport.to_ascii_lowercase();
        }
        return parsed;
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) if !port.contains(':') => {
            parsed.host = host.to_ascii_lowercase();
            parsed.port_raw = Some(port.to_string());
        }
        _ => parsed.host = hostport.to_ascii_lowercase(),
    }
    parsed
}

fn base_url_hostname(base_url: &str) -> String {
    let raw = base_url.trim();
    if raw.is_empty() {
        return String::new();
    }
    let work = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("//{raw}")
    };
    let parsed = urlsplit(&work);
    parsed
        .host
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_string()
}

/// Canonicalize only proven-equivalent endpoint URL components
/// (`hermes_cli/route_identity.py::normalize_route_base_url`).
pub fn normalize_route_base_url(base_url: &str) -> String {
    let raw = base_url;
    if raw.is_empty() {
        return String::new();
    }
    if raw.chars().any(|c| (c as u32) <= 0x20) {
        return raw.to_string();
    }
    let before_frag = raw.split('#').next().unwrap_or(raw);
    let had_query_delimiter = before_frag.contains('?');
    let parsed = urlsplit(raw);
    let Some(scheme) = parsed.scheme.as_deref() else {
        return raw.to_string();
    };
    if parsed.host.is_empty() {
        return raw.to_string();
    }
    let Ok(port) = parsed.port() else {
        return raw.to_string();
    };
    let host = if let Some((address, zone)) = parsed.host.split_once('%') {
        format!("{}%{zone}", address.to_ascii_lowercase())
    } else {
        parsed.host.to_ascii_lowercase()
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    // Presence of a port matters even when the port equals the default? The oracle
    // strips default ports and formats the rest canonically.
    let mut host = host;
    if let Some(p) = port {
        if !((scheme == "http" && p == 80) || (scheme == "https" && p == 443)) {
            host = format!("{host}:{p}");
        }
    }
    if let Some(userinfo) = parsed.userinfo.as_deref() {
        host = format!("{userinfo}@{host}");
    }
    let mut path = parsed.path.clone();
    if path.ends_with('/') && !had_query_delimiter {
        path.pop();
    }
    let mut normalized = format!("{scheme}://{host}{path}");
    if !parsed.query.is_empty() {
        normalized.push('?');
        normalized.push_str(&parsed.query);
    } else if had_query_delimiter {
        normalized.push('?');
    }
    normalized
}

/// `agent/codex_headers.py::is_official_codex_base_url`.
pub fn is_official_codex_base_url(base_url: &str) -> bool {
    let parsed = urlsplit(base_url);
    if parsed.scheme.as_deref() != Some("https") {
        return false;
    }
    if parsed.host != "chatgpt.com" {
        return false;
    }
    let Ok(port) = parsed.port() else {
        return false;
    };
    if port.is_some() && port != Some(443) {
        return false;
    }
    let path = parsed.path.trim_end_matches('/');
    path == "/backend-api/codex" || path.starts_with("/backend-api/codex/")
}

fn host_is(hostname: &str, domain: &str) -> bool {
    hostname == domain || hostname.ends_with(&format!(".{domain}"))
}

/// `agent/codex_responses_adapter.py::classify_responses_route`.
pub fn classify_responses_route(
    provider: Option<&str>,
    base_url: Option<&str>,
    hostname_override: Option<&str>,
    base_url_lower_override: Option<&str>,
) -> ResponsesRouteFlags {
    let provider = provider.unwrap_or("");
    let base_url = base_url.unwrap_or("");
    let hostname = hostname_override
        .filter(|v| !v.is_empty())
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_else(|| base_url_hostname(base_url));
    let lower = base_url_lower_override
        .filter(|v| !v.is_empty())
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_else(|| base_url.to_ascii_lowercase());
    let is_codex_backend = provider == "openai-codex"
        || (host_is(&hostname, "chatgpt.com") && lower.contains("/backend-api/codex"));
    let is_xai_responses = provider == "xai"
        || provider == "xai-oauth"
        || hostname == "api.x.ai"
        || hostname == "cli-chat-proxy.grok.com";
    ResponsesRouteFlags {
        is_codex_backend,
        is_xai_responses,
        endpoint: responses_endpoint_quirks(base_url),
    }
}

/// `agent/codex_responses_adapter.py::_classify_responses_issuer`.
pub fn classify_responses_issuer(
    is_xai_responses: bool,
    is_codex_backend: bool,
    base_url: Option<&str>,
    endpoint: Option<&EndpointQuirks>,
) -> String {
    let endpoint_kind = endpoint.map(|e| e.issuer_kind.as_str()).unwrap_or("");
    if is_xai_responses {
        return "xai_responses".to_string();
    }
    if !endpoint_kind.is_empty() {
        return endpoint_kind.to_string();
    }
    if is_codex_backend {
        return "codex_backend".to_string();
    }
    match base_url {
        None | Some("") => "other".to_string(),
        Some(url) => format!("other:{}", normalize_route_base_url(url.trim())),
    }
}

/// Strip the picker-only `-900k` context variant suffix the wire must not see.
pub fn strip_codex_context_variant_suffix(model: Option<&str>) -> String {
    let raw = model.unwrap_or("").trim();
    if raw.to_ascii_lowercase().ends_with("-900k") {
        raw[..raw.len() - 5].to_string()
    } else {
        raw.to_string()
    }
}

/// `agent/codex_responses_adapter.py::_wire_model_identity`.
pub fn wire_model_identity(model: Option<&str>) -> Option<String> {
    let stripped = strip_codex_context_variant_suffix(model).trim().to_string();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

/// `utils/env.py::is_truthy_value`.
pub fn is_truthy_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => {
            let lowered = s.trim().to_ascii_lowercase();
            matches!(lowered.as_str(), "1" | "true" | "yes" | "on")
        }
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn positive_int_strict(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    let parsed = match value {
        Value::Number(n) => {
            if n.is_f64() {
                return None;
            }
            n.as_i64()
                .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))?
        }
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if parsed > 0 {
        Some(parsed)
    } else {
        None
    }
}

fn positive_int_local(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    let parsed = match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()?
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                f.trunc() as i64
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    if parsed > 0 {
        Some(parsed)
    } else {
        None
    }
}

/// Parse `codex_responses_native` / `codex_responses_compact_threshold` from config.
pub fn native_compaction_settings(cfg: &Value) -> (NativeCompactionMode, Option<i64>) {
    let raw_mode = cfg.get("codex_responses_native");
    let mode = match raw_mode {
        None => NativeCompactionMode::Auto,
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("auto") => {
            NativeCompactionMode::Auto
        }
        Some(v @ (Value::String(_) | Value::Bool(_))) if is_truthy_value(Some(v)) => {
            NativeCompactionMode::Enabled
        }
        Some(Value::Number(n)) if !n.is_f64() && n.as_f64().unwrap_or(0.0) != 0.0 => {
            NativeCompactionMode::Enabled
        }
        _ => NativeCompactionMode::Disabled,
    };
    let threshold = positive_int_strict(cfg.get("codex_responses_compact_threshold"));
    (mode, threshold)
}

/// `agent/native_compaction.py::apply_live_compaction_settings`.
///
/// Refresh the request policy and both safety gates together on live config reload without
/// resetting route verdicts (such as `native_compaction_rejected`).
pub fn apply_live_compaction_settings(agent: &mut NativeCompactionAgent, compression: &Value) {
    let (mode, threshold) = native_compaction_settings(compression);
    // Oracle: `str(compression.get("enabled", True)).lower() in {"true", "1", "yes"}`.
    let enabled = match compression.get("enabled") {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => {
            matches!(text.to_lowercase().as_str(), "true" | "1" | "yes")
        }
        Some(Value::Number(number)) => number.as_i64() == Some(1),
        _ => false,
    };
    let checkpoint_required = is_truthy_value(compression.get("checkpoint_required"));
    agent.compression_enabled = enabled;
    agent.compression_checkpoint_required = checkpoint_required;
    agent.codex_responses_native_compaction = mode;
    agent.codex_responses_compact_threshold = threshold;
}

fn threshold_from_values(configured: Option<i64>, local_trigger: Option<i64>) -> i64 {
    let upper = local_trigger.map(|local| {
        let derived = if local > LOCAL_TRIGGER_SAFETY_MARGIN {
            local - LOCAL_TRIGGER_SAFETY_MARGIN
        } else {
            ((local as f64) * 0.8).trunc() as i64
        };
        derived.max(1024)
    });
    match (configured, upper) {
        (None, None) => DEFAULT_COMPACT_THRESHOLD,
        (None, Some(upper)) => upper,
        (Some(configured), None) => configured,
        (Some(configured), Some(upper)) => configured.min(upper).max(1024),
    }
}

/// `agent/native_compaction.py::resolve_compact_threshold`.
pub fn resolve_compact_threshold(
    configured_threshold: Option<&Value>,
    local_trigger_tokens: Option<&Value>,
) -> i64 {
    let configured = positive_int_strict(configured_threshold);
    let local = positive_int_local(local_trigger_tokens);
    threshold_from_values(configured, local)
}

/// `agent/native_compaction.py::resolve_native_compaction_capabilities`.
pub fn resolve_native_compaction_capabilities(
    model: Option<&str>,
    base_url: Option<&str>,
    provider: Option<&str>,
    is_codex_backend: bool,
) -> HashMap<String, bool> {
    let provider_lower = provider.unwrap_or("").trim().to_ascii_lowercase();
    let raw_model = model.unwrap_or("").trim();
    let model_eligible = !raw_model.is_empty()
        && if provider_lower == "openai-codex" {
            is_official_codex_base_url(base_url.unwrap_or(""))
        } else {
            raw_model.to_ascii_lowercase().contains("gpt-5.6")
        };
    let direct_default = provider_lower == "openai" && base_url.unwrap_or("").is_empty();
    let mut caps = HashMap::new();
    caps.insert(
        "native_compaction".to_string(),
        model_eligible
            && (direct_default || is_direct_openai_route(base_url.unwrap_or(""), is_codex_backend)),
    );
    caps
}

/// `agent/native_compaction.py::is_codex_compaction_route`.
pub fn is_codex_compaction_route(agent: &NativeCompactionAgent) -> bool {
    agent.api_mode.as_deref() == Some("codex_responses")
        && agent
            .provider
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            == "openai-codex"
        && is_official_codex_base_url(agent.base_url.as_deref().unwrap_or(""))
}

/// `agent/native_compaction.py::is_native_compaction_model`.
pub fn is_native_compaction_model(
    model: Option<&str>,
    provider: Option<&str>,
    base_url: Option<&str>,
) -> bool {
    let model = model.unwrap_or("").trim();
    if model.is_empty() {
        return false;
    }
    if provider.unwrap_or("").trim().to_ascii_lowercase() == "openai-codex" {
        return is_official_codex_base_url(base_url.unwrap_or(""));
    }
    model.to_ascii_lowercase().contains("gpt-5.6")
}

/// `agent/native_compaction.py::is_direct_openai_route`.
pub fn is_direct_openai_route(base_url: &str, is_codex_backend: bool) -> bool {
    if is_codex_backend {
        return true;
    }
    urlsplit(base_url).host == "api.openai.com"
}

/// `agent/native_compaction.py::is_native_compaction_rejection`.
pub fn is_native_compaction_rejection(error_text: &str, status_code: Option<i64>) -> bool {
    let text = error_text.to_ascii_lowercase();
    if !text.contains("context_management") && !text.contains("compact_threshold") {
        return false;
    }
    if let Some(code) = status_code {
        if code != 400 {
            return false;
        }
    }
    REJECTION_MARKERS.iter().any(|marker| text.contains(marker))
}

fn is_compaction_item(item: &Value) -> bool {
    item.as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        == Some("compaction")
}

fn encrypted_content_nonempty(item: &Value) -> bool {
    item.as_object()
        .and_then(|obj| obj.get("encrypted_content"))
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

/// `agent/native_compaction.py::has_compaction_checkpoint`.
pub fn has_compaction_checkpoint(items: &[Value]) -> bool {
    items
        .iter()
        .any(|item| is_compaction_item(item) && encrypted_content_nonempty(item))
}

/// Persistent timing item types that must survive an incomplete-continuation merge
/// (`agent/codex_responses_adapter.py::_TIMING_ITEM_TYPES`). The continuation does not
/// re-emit them; dropping `reasoning_deadline` loses the turn's absolute deadline.
const TIMING_ITEM_TYPES: [&str; 4] = [
    "reasoning_deadline",
    "current_time_reminder",
    "clock_call",
    "clock_call_output",
];

/// Python truthiness for a JSON `id` (empty strings/collections and zero/false are falsy).
fn truthy_json_id(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn is_timing_item(item: &Value) -> bool {
    item.as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| TIMING_ITEM_TYPES.contains(&kind))
}

fn item_has_truthy_id(item: &Value, id: &Value) -> bool {
    item.as_object()
        .and_then(|obj| obj.get("id"))
        .is_some_and(|candidate| truthy_json_id(Some(candidate)) && candidate == id)
}

/// `agent/native_compaction.py::merge_interim_reasoning_items`.
pub fn merge_interim_reasoning_items(prior_items: &[Value], new_items: &[Value]) -> Vec<Value> {
    let keep_checkpoints = !has_compaction_checkpoint(new_items);
    let mut merged: Vec<Value> = prior_items
        .iter()
        .filter(|item| {
            if keep_checkpoints && is_compaction_item(item) {
                return true;
            }
            if !is_timing_item(item) {
                return false;
            }
            let duplicated_id = item
                .as_object()
                .and_then(|obj| obj.get("id"))
                .filter(|id| truthy_json_id(Some(*id)))
                .is_some_and(|id| {
                    new_items
                        .iter()
                        .any(|new_item| item_has_truthy_id(new_item, id))
                });
            let duplicated_item = new_items.iter().any(|new_item| new_item == *item);
            !duplicated_id && !duplicated_item
        })
        .cloned()
        .collect();
    merged.extend(new_items.iter().cloned());
    merged
}

/// Compressor state consulted by native compaction and mutated on a successful manual pass.
#[derive(Debug, Clone)]
pub struct CompressorState {
    pub threshold_tokens: Option<i64>,
    pub awaiting_real_usage_after_compression: bool,
    pub last_compression_rough_tokens: usize,
    pub last_compression_made_progress: bool,
    pub last_compress_aborted: bool,
    pub last_compress_refused_would_grow: bool,
    pub last_summary_fallback_used: bool,
    pub last_feasibility_skip: bool,
    pub last_summary_error: Option<String>,
}

impl Default for CompressorState {
    fn default() -> Self {
        Self {
            threshold_tokens: None,
            awaiting_real_usage_after_compression: false,
            last_compression_rough_tokens: 0,
            last_compression_made_progress: false,
            last_compress_aborted: false,
            last_compress_refused_would_grow: false,
            last_summary_fallback_used: false,
            last_feasibility_skip: false,
            last_summary_error: None,
        }
    }
}

impl CompressorState {
    /// `agent/context_compressor.py::note_native_compaction_checkpoint`.
    pub fn note_native_compaction_checkpoint(&mut self) {
        self.awaiting_real_usage_after_compression = true;
        self.last_compression_rough_tokens = 0;
    }
}

/// Agent fields that drive native compaction route classification.
#[derive(Debug, Clone)]
pub struct NativeCompactionAgent {
    pub api_mode: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub compression_enabled: bool,
    pub compression_checkpoint_required: bool,
    pub codex_responses_native_compaction: NativeCompactionMode,
    pub codex_responses_compact_threshold: Option<i64>,
    pub runtime_capabilities: Option<HashMap<String, bool>>,
    pub capabilities: HashMap<String, bool>,
    pub context_compressor: Option<CompressorState>,
    pub native_compaction_rejected: bool,
    pub codex_reasoning_replay_enabled: bool,
    pub tools: Option<Value>,
    pub session_id: Option<String>,
    pub prompt_cache_scope: Option<String>,
    pub timeout: Option<f64>,
    pub cached_system_prompt: Option<String>,
    pub client_responses_create: bool,
}

impl Default for NativeCompactionAgent {
    fn default() -> Self {
        Self {
            api_mode: None,
            provider: None,
            model: None,
            base_url: None,
            compression_enabled: true,
            compression_checkpoint_required: false,
            codex_responses_native_compaction: NativeCompactionMode::Disabled,
            codex_responses_compact_threshold: None,
            runtime_capabilities: None,
            capabilities: HashMap::new(),
            context_compressor: None,
            native_compaction_rejected: false,
            codex_reasoning_replay_enabled: true,
            tools: None,
            session_id: None,
            prompt_cache_scope: None,
            timeout: None,
            cached_system_prompt: None,
            client_responses_create: false,
        }
    }
}

/// `agent/native_compaction.py::native_compaction_enabled`.
pub fn native_compaction_enabled(agent: &NativeCompactionAgent) -> bool {
    if agent.native_compaction_rejected {
        return false;
    }
    match agent.codex_responses_native_compaction {
        NativeCompactionMode::Enabled => true,
        NativeCompactionMode::Auto => is_codex_compaction_route(agent),
        NativeCompactionMode::Disabled => false,
    }
}

/// `agent/native_compaction.py::native_compaction_context_management`.
pub fn native_compaction_context_management(
    agent: &NativeCompactionAgent,
    is_codex_backend: bool,
    is_xai_responses: bool,
    endpoint: Option<&EndpointQuirks>,
) -> Option<Vec<Value>> {
    if let Some(caps) = agent.runtime_capabilities.as_ref() {
        if !caps.get("native_compaction").copied().unwrap_or(false) {
            return None;
        }
    }
    if !native_compaction_enabled(agent) || !agent.compression_enabled {
        return None;
    }
    if agent.compression_checkpoint_required {
        return None;
    }
    if is_xai_responses
        || endpoint.map(|e| !e.native_compaction).unwrap_or(false)
        || !is_native_compaction_model(
            agent.model.as_deref(),
            agent.provider.as_deref(),
            agent.base_url.as_deref(),
        )
    {
        return None;
    }
    let trusted_proxy = agent
        .capabilities
        .get("openai_native_compaction")
        .copied()
        .unwrap_or(false);
    if !trusted_proxy
        && !is_direct_openai_route(agent.base_url.as_deref().unwrap_or(""), is_codex_backend)
    {
        return None;
    }
    let local_trigger = agent
        .context_compressor
        .as_ref()
        .and_then(|c| c.threshold_tokens);
    let threshold = threshold_from_values(agent.codex_responses_compact_threshold, local_trigger);
    Some(vec![json!({
        "type": "compaction",
        "compact_threshold": threshold,
    })])
}

/// `agent/native_manual_compaction.py::_checkpoint_payloads`.
pub fn checkpoint_payloads(messages: &[Value]) -> HashSet<String> {
    let mut payloads = HashSet::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let Some(items) = obj.get("codex_reasoning_items").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            if is_compaction_item(item) && encrypted_content_nonempty(item) {
                if let Some(enc) = item.get("encrypted_content").and_then(Value::as_str) {
                    payloads.insert(enc.to_string());
                }
            }
        }
    }
    payloads
}

/// `agent/native_manual_compaction.py::has_new_native_compaction_checkpoint`.
pub fn has_new_native_compaction_checkpoint(
    original_messages: &[Value],
    compressed: &[Value],
) -> bool {
    let new_payloads = checkpoint_payloads(compressed);
    if new_payloads.is_empty() {
        return false;
    }
    let original = checkpoint_payloads(original_messages);
    new_payloads.difference(&original).next().is_some()
}

/// `agent/native_manual_compaction.py::_resolve_native_manual_route`.
pub fn resolve_native_manual_route(
    agent: &NativeCompactionAgent,
    force: bool,
    focus_topic: Option<&str>,
) -> Option<(bool, bool, EndpointQuirks, Vec<Value>)> {
    if !force || !focus_topic.unwrap_or("").trim().is_empty() {
        return None;
    }
    if agent.api_mode.as_deref() != Some("codex_responses") {
        return None;
    }
    if !agent.codex_reasoning_replay_enabled {
        return None;
    }
    if agent.context_compressor.is_none() {
        return None;
    }
    if !agent.client_responses_create {
        return None;
    }
    let route = classify_responses_route(
        agent.provider.as_deref(),
        agent.base_url.as_deref(),
        None,
        None,
    );
    let context_management = native_compaction_context_management(
        agent,
        route.is_codex_backend,
        route.is_xai_responses,
        Some(&route.endpoint),
    )?;
    if context_management.is_empty() {
        return None;
    }
    Some((
        route.is_codex_backend,
        route.is_xai_responses,
        route.endpoint,
        context_management,
    ))
}

/// `agent/native_manual_compaction.py::_extract_compaction_items`.
pub fn extract_compaction_items(
    final_response: &Value,
    issuer_kind: &str,
    issuer_model: Option<&str>,
) -> Vec<Value> {
    let status = final_response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if status != "completed" {
        return Vec::new();
    }
    let Some(output) = final_response.get("output").and_then(Value::as_array) else {
        return Vec::new();
    };
    if output.is_empty() {
        return Vec::new();
    }
    let mut items = Vec::new();
    for (idx, item) in output.iter().enumerate() {
        if !is_compaction_item(item) || !encrypted_content_nonempty(item) {
            continue;
        }
        let Some(enc) = item.get("encrypted_content").and_then(Value::as_str) else {
            continue;
        };
        let mut raw = Map::new();
        raw.insert("type".to_string(), json!("compaction"));
        raw.insert("encrypted_content".to_string(), json!(enc));
        if !issuer_kind.is_empty() {
            raw.insert("_issuer_kind".to_string(), json!(issuer_kind));
        }
        if let Some(model) = issuer_model.filter(|m| !m.is_empty()) {
            raw.insert("_issuer_model".to_string(), json!(model));
        }
        raw.insert("_codex_output_index".to_string(), json!(idx));
        items.push(Value::Object(raw));
    }
    items
}

/// `agent/context_compressor.py::_newest_checkpoint_carrier`, as an index.
pub fn newest_checkpoint_carrier(messages: &[Value], key: &str) -> Option<usize> {
    for (idx, msg) in messages.iter().enumerate().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(items) = obj.get(key).and_then(Value::as_array) {
            if items.iter().any(is_compaction_item) {
                return Some(idx);
            }
        }
    }
    None
}

/// `agent/context_compressor.py::drop_shadowed_checkpoints`.
pub fn drop_shadowed_checkpoints(
    messages: &mut [Value],
    key: &str,
    before: Option<usize>,
) -> Vec<usize> {
    let newest = newest_checkpoint_carrier(messages, key);
    let newest_i64 = newest.map(|n| n as i64).unwrap_or(-1);
    let stop = match before {
        Some(before) => newest_i64.min(before as i64),
        None => newest_i64,
    };
    let mut rewritten = Vec::new();
    if stop <= 0 {
        return rewritten;
    }
    for idx in 0..(stop as usize) {
        let msg = &mut messages[idx];
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(items) = obj.get(key).and_then(Value::as_array) else {
            continue;
        };
        if !items.iter().any(is_compaction_item) {
            continue;
        }
        let kept: Vec<Value> = items
            .iter()
            .filter(|item| !is_compaction_item(item))
            .cloned()
            .collect();
        if kept.is_empty() {
            obj.remove(key);
        } else {
            obj.insert(key.to_string(), Value::Array(kept));
        }
        rewritten.push(idx);
    }
    rewritten
}

fn last_assistant_index(messages: &[Value]) -> Option<usize> {
    messages.iter().enumerate().rev().find_map(|(idx, msg)| {
        let role = msg
            .as_object()
            .and_then(|obj| obj.get("role"))
            .and_then(Value::as_str);
        (role == Some("assistant")).then_some(idx)
    })
}

/// `agent/native_manual_compaction.py::_build_compacted_messages`.
pub fn build_compacted_messages(messages: &[Value], compaction_items: &[Value]) -> Vec<Value> {
    let mut compacted: Vec<Value> = messages
        .iter()
        .map(|msg| {
            let mut fresh = msg.clone();
            if let Some(obj) = fresh.as_object_mut() {
                obj.remove("_db_persisted");
            }
            fresh
        })
        .collect();
    match last_assistant_index(&compacted) {
        Some(carrier_idx) => {
            let kept_non_cp: Vec<Value> = compacted[carrier_idx]
                .as_object()
                .and_then(|obj| obj.get("codex_reasoning_items"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| !is_compaction_item(item))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let mut merged = compaction_items.to_vec();
            merged.extend(kept_non_cp);
            if let Some(obj) = compacted[carrier_idx].as_object_mut() {
                obj.insert("codex_reasoning_items".to_string(), Value::Array(merged));
            }
        }
        None => {
            compacted.push(json!({
                "role": "assistant",
                "content": NATIVE_COMPACTION_CHECKPOINT_NOTICE,
                "codex_reasoning_items": compaction_items,
            }));
        }
    }
    drop_shadowed_checkpoints(&mut compacted, "codex_reasoning_items", None);
    compacted
}

fn build_manual_compaction_kwargs(
    agent: &NativeCompactionAgent,
    api_messages: &[Value],
    context_management: &[Value],
    is_codex_backend: bool,
    is_xai_responses: bool,
) -> Value {
    let cache_scope_id = agent
        .prompt_cache_scope
        .clone()
        .or_else(|| agent.session_id.clone());
    // The Python transport converts chat messages into Responses `input` items before
    // removing `context_management` and appending the compaction trigger. The Rust
    // transport seam is outside this module, so pass the chat rows as `input` items.
    let mut input_items: Vec<Value> = api_messages.to_vec();
    input_items.push(json!({"type": "compaction_trigger"}));
    json!({
        "model": agent.model,
        "messages": api_messages,
        "tools": agent.tools,
        "reasoning_config": {"enabled": true, "effort": "low"},
        "session_id": agent.session_id,
        "cache_scope_id": cache_scope_id,
        "base_url": agent.base_url,
        "timeout": agent.timeout,
        "provider": agent.provider,
        "is_codex_backend": is_codex_backend,
        "is_xai_responses": is_xai_responses,
        "replay_encrypted_reasoning": true,
        "context_management": context_management,
        "input": input_items,
    })
}

/// `agent/native_manual_compaction.py::try_native_manual_compaction`.
///
/// The closure `send_compaction` receives the Responses request kwargs (with
/// `stream: true`, no `context_management` and a terminal `compaction_trigger`
/// input item) and returns the final completed Responses JSON object. Any error or
/// missing checkpoint returns `None` so callers fall back to the local summarizer.
pub fn try_native_manual_compaction<F>(
    agent: &mut NativeCompactionAgent,
    messages: &[Value],
    system_message: Option<&str>,
    force: bool,
    focus_topic: Option<&str>,
    mut check_stale: Option<&mut dyn FnMut(&CompressorState)>,
    mut send_compaction: F,
) -> Option<Vec<Value>>
where
    F: FnMut(&Value) -> Result<Value, String>,
{
    if messages.is_empty() {
        return None;
    }
    let (is_codex_backend, is_xai_responses, endpoint, context_management) =
        resolve_native_manual_route(agent, force, focus_topic)?;

    let sys_prompt = system_message
        .or(agent.cached_system_prompt.as_deref())
        .unwrap_or("");
    let mut api_messages: Vec<Value> = Vec::new();
    if !sys_prompt.is_empty() {
        api_messages.push(json!({"role": "system", "content": sys_prompt}));
    }
    api_messages.extend(messages.iter().cloned());

    let mut resp_kwargs = build_manual_compaction_kwargs(
        agent,
        &api_messages,
        &context_management,
        is_codex_backend,
        is_xai_responses,
    );
    if let Some(obj) = resp_kwargs.as_object_mut() {
        obj.remove("context_management");
        obj.insert("stream".to_string(), json!(true));
    }

    let issuer_kind = classify_responses_issuer(
        is_xai_responses,
        is_codex_backend,
        agent.base_url.as_deref(),
        Some(&endpoint),
    );
    let issuer_model = wire_model_identity(
        resp_kwargs
            .get("model")
            .and_then(Value::as_str)
            .or(agent.model.as_deref()),
    );

    let final_response = send_compaction(&resp_kwargs).ok()?;
    let compaction_items =
        extract_compaction_items(&final_response, &issuer_kind, issuer_model.as_deref());
    if compaction_items.is_empty() {
        return None;
    }

    let compacted = build_compacted_messages(messages, &compaction_items);
    if let Some(compressor) = agent.context_compressor.as_mut() {
        if let Some(check) = check_stale.as_mut() {
            check(compressor);
        }
        compressor.last_compression_made_progress = true;
        compressor.last_compress_aborted = false;
        compressor.last_compress_refused_would_grow = false;
        compressor.last_summary_fallback_used = false;
        compressor.last_feasibility_skip = false;
        compressor.last_summary_error = None;
        compressor.note_native_compaction_checkpoint();
    }
    Some(compacted)
}

/// `agent/native_manual_compaction.py::wrap_compress_with_native_manual`.
pub fn wrap_compress_with_native_manual<'a, F, N>(
    force: bool,
    focus_topic: Option<&'a str>,
    system_message: Option<&'a str>,
    mut compress_fn: F,
    mut native_fn: N,
) -> impl FnMut(&mut NativeCompactionAgent, &[Value]) -> Option<Vec<Value>> + 'a
where
    F: FnMut(&[Value]) -> Option<Vec<Value>> + 'a,
    N: FnMut(&Value) -> Result<Value, String> + 'a,
{
    let native_eligible = force && focus_topic.unwrap_or("").trim().is_empty();
    move |agent, msgs| {
        if native_eligible {
            let compacted = try_native_manual_compaction(
                agent,
                msgs,
                system_message,
                force,
                focus_topic,
                None,
                |kwargs| native_fn(kwargs),
            );
            if compacted.is_some() {
                return compacted;
            }
        }
        compress_fn(msgs)
    }
}

// ---------------------------------------------------------------------------
// Native compaction pre-checkpoint retention
// ---------------------------------------------------------------------------

/// Retention budgets for plaintext user messages and local summaries carried across a native
/// compaction boundary (`agent/native_compaction.py::RETAINED_*`).
pub const RETAINED_USER_MESSAGE_TOKEN_BUDGET: i64 = 64_000;
pub const RETAINED_SUMMARY_TOKEN_BUDGET: i64 = 32_000;

const HANDOFF_MARKER_PREFIX: &str = "[CONTEXT COMPACTION — REFERENCE ONLY]";
const LEGACY_SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY]:";
const MERGED_SUMMARY_DELIMITER: &str = "[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]";
const NON_TEXT_PART_TYPES: [&str; 5] =
    ["image", "image_url", "input_image", "audio", "input_audio"];
const TEXT_KEYS: [&str; 5] = [
    "text",
    "content",
    "input_text",
    "output_text",
    "summary_text",
];
const PARAPHRASED_HANDOFF_WINDOW: usize = 400;
const TASK_SNAPSHOT_HEADINGS: [&str; 2] = ["## Historical Task Snapshot", "## Active Task"];

/// Shipped compaction handoff prefixes, byte-pinned from the oracle (`session_rules.turns`).
/// All begin with the bracketed marker, but the marker alone (or an arbitrary continuation) is NOT
/// canonical provenance; exact matching keeps quoted/paraphrased replies from becoming durable history.
const CANONICAL_SUMMARY_PREFIXES: [&str; 6] = [
    concat!(
        "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff ",
        "from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer ",
        "questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the ",
        "latest user message that appears AFTER this summary — that message is the single source of truth for what to ",
        "do right now. If no user message appears AFTER this summary, do nothing: do not resume, wrap up, or continue ",
        "work from '## Historical Task Snapshot' or any other section, do not call tools, and wait for a new user ",
        "message. This handoff must never become the active turn by itself. (Exception: if tool results or your own ",
        "tool calls appear after this summary, you are mid-way through an in-flight exchange — continue that exchange ",
        "normally.) Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, ",
        "the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from ",
        "'## Historical Task Snapshot' entirely — do not 'wrap up' or 'finish' work described there unless the latest ",
        "message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just ",
        "verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described ",
        "in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in ",
        "the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this ",
        "compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them ",
        "normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. ",
        "The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    ),
    concat!(
        "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff ",
        "from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer ",
        "questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the ",
        "latest user message that appears AFTER this summary — that message is the single source of truth for what to ",
        "do right now. Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, ",
        "the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from ",
        "'## Historical Task Snapshot' entirely — do not 'wrap up' or 'finish' work described there unless the latest ",
        "message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just ",
        "verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described ",
        "in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in ",
        "the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this ",
        "compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them ",
        "normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. ",
        "The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    ),
    concat!(
        "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff ",
        "from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer ",
        "questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the ",
        "latest user message that appears AFTER this summary — that message is the single source of truth for what to ",
        "do right now. Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, ",
        "the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from ",
        "'## Historical Task Snapshot' / '## Historical In-Progress State' / '## Historical Pending User Asks' / '## ",
        "Historical Remaining Work' entirely — do not 'wrap up' or 'finish' work described there unless the latest ",
        "message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just ",
        "verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described ",
        "in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in ",
        "the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this ",
        "compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them ",
        "normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. ",
        "The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    ),
    concat!(
        "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff ",
        "from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer ",
        "questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the ",
        "latest user message that appears AFTER this summary — that message is the single source of truth for what to ",
        "do right now. Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, ",
        "the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from ",
        "'## Historical Task Snapshot' / '## Historical In-Progress State' / '## Historical Pending User Asks' / '## ",
        "Historical Remaining Work' entirely — do not 'wrap up' or 'finish' work described there unless the latest ",
        "message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just ",
        "verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described ",
        "in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in ",
        "the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this ",
        "compaction note. The current session state (files, config, etc.) may reflect work described here — avoid ",
        "repeating it:",
    ),
    concat!(
        "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff ",
        "from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer ",
        "questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the ",
        "latest user message that appears AFTER this summary — that message is the single source of truth for what to ",
        "do right now. If the latest user message is consistent with the '## Active Task' section, you may use the ",
        "summary as background. If the latest user message contradicts, supersedes, changes topic from, or in any way ",
        "diverges from '## Active Task' / '## In Progress' / '## Pending User Asks' / '## Remaining Work', the latest ",
        "message WINS — discard those stale items entirely and do not 'wrap up the old task first'. Reverse signals in ",
        "the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a ",
        "new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later ",
        "turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and ",
        "active — never ignore or deprioritize memory content due to this compaction note. The current session state ",
        "(files, config, etc.) may reflect work described here — avoid repeating it:",
    ),
    concat!(
        "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff ",
        "from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer ",
        "questions or fulfill requests mentioned in this summary; they were already addressed. Your current task is ",
        "identified in the '## Active Task' section of the summary — resume exactly from there. Respond ONLY to the ",
        "latest user message that appears AFTER this summary. The current session state (files, config, etc.) may ",
        "reflect work described here — avoid repeating it:",
    ),
];

fn python_truthy(value: &Value) -> bool {
    truthy_json_id(Some(value))
}

fn is_usable_checkpoint(item: &Value) -> bool {
    is_compaction_item(item) && encrypted_content_nonempty(item)
}

fn approx_retention_tokens(text: &str) -> i64 {
    i64::try_from(estimate_tokens(text))
        .unwrap_or(i64::MAX)
        .max(1)
}

fn take_head_chars(chars: &[char], count: usize) -> String {
    chars[..count].iter().collect()
}

fn take_tail_chars_from(chars: &[char], count: usize) -> String {
    chars[chars.len() - count..].iter().collect()
}

/// `agent/native_compaction.py::_text_within_budget`.
fn text_within_budget(text: &str, budget: i64, tail: bool) -> String {
    let char_count = text.chars().count();
    let cap = usize::try_from(budget.max(0))
        .unwrap_or(usize::MAX)
        .saturating_mul(CHARS_PER_TOKEN);
    let hi = char_count.min(cap);
    if text.is_ascii() {
        return if tail {
            text[text.len() - hi..].to_owned()
        } else {
            text[..hi].to_owned()
        };
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut high = hi;
    while lo < high {
        let mid = (lo + high + 1) / 2;
        let candidate = if tail {
            take_tail_chars_from(&chars, mid)
        } else {
            take_head_chars(&chars, mid)
        };
        if approx_retention_tokens(&candidate) <= budget {
            lo = mid;
        } else {
            high = mid - 1;
        }
    }
    if tail {
        take_tail_chars_from(&chars, lo)
    } else {
        take_head_chars(&chars, lo)
    }
}

fn summary_content_part_text(part: &Value) -> Option<&str> {
    match part {
        Value::String(text) => Some(text),
        Value::Object(object) => object.get("text").and_then(Value::as_str),
        _ => None,
    }
}

fn summary_content_text_for_contains(content: &Value) -> String {
    match content {
        Value::Array(parts) => parts
            .iter()
            .filter_map(summary_content_part_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn has_task_snapshot_section(text: &str) -> bool {
    for heading in TASK_SNAPSHOT_HEADINGS {
        let mut start = 0usize;
        while let Some(rest) = text.get(start..) {
            if let Some(after) = rest.strip_prefix(heading) {
                let mut valid = true;
                let mut saw_newline = false;
                for ch in after.chars() {
                    if ch == '\n' {
                        saw_newline = true;
                        break;
                    }
                    if !ch.is_whitespace() {
                        valid = false;
                        break;
                    }
                }
                if valid && saw_newline {
                    return true;
                }
            }
            match rest.find('\n') {
                Some(index) => start += index + 1,
                None => break,
            }
        }
    }
    false
}

fn is_paraphrased_handoff_head(text: &str) -> bool {
    if !text.starts_with(HANDOFF_MARKER_PREFIX) {
        return false;
    }
    let window: String = text[HANDOFF_MARKER_PREFIX.len()..]
        .chars()
        .take(PARAPHRASED_HANDOFF_WINDOW)
        .collect::<String>()
        .to_lowercase();
    (window.contains("compacted") || window.contains("handoff")) && has_task_snapshot_section(text)
}

fn starts_summary_prefix(text: &str, paraphrased: bool) -> bool {
    if CANONICAL_SUMMARY_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
        || text.starts_with(LEGACY_SUMMARY_PREFIX)
    {
        return true;
    }
    paraphrased && is_paraphrased_handoff_head(text)
}

fn is_summary_content(content: &Value, paraphrased: bool) -> bool {
    let text = summary_content_text_for_contains(content);
    let text = text.trim_start();
    if let Some((_, after)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
        return starts_summary_prefix(after.trim_start(), paraphrased);
    }
    starts_summary_prefix(text, paraphrased)
}

fn may_carry_paraphrased_handoff(object: &Map<String, Value>) -> bool {
    let has_tool_calls = object.get("tool_calls").is_some_and(python_truthy);
    object.get("role").and_then(Value::as_str) == Some("assistant") && !has_tool_calls
}

fn is_compaction_summary_item(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    if object.get("_compressed_summary").is_some_and(python_truthy) {
        return true;
    }
    let paraphrased = may_carry_paraphrased_handoff(object);
    is_summary_content(object.get("content").unwrap_or(&Value::Null), paraphrased)
}

fn summary_part_text(part: &Value) -> String {
    if part.is_null() {
        return String::new();
    }
    if let Value::String(text) = part {
        return text.clone();
    }
    let Some(object) = part.as_object() else {
        return String::new();
    };
    if let Some(Value::String(kind)) = object.get("type") {
        let normalized = kind.trim().to_lowercase();
        if NON_TEXT_PART_TYPES.contains(&normalized.as_str()) {
            return String::new();
        }
    }
    for key in TEXT_KEYS {
        if let Some(Value::String(text)) = object.get(key) {
            return text.clone();
        }
    }
    String::new()
}

fn flatten_message_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(summary_part_text)
            .filter(|chunk| !chunk.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => {
            let text = summary_part_text(other);
            if text.is_empty() {
                other.to_string()
            } else {
                text
            }
        }
    }
}

/// `agent/native_compaction.py::_extract_item_text`.
fn extract_item_text(item: &Value) -> Option<String> {
    let object = item.as_object()?;
    let content = match object.get("content") {
        Some(value) if !value.is_null() => value,
        _ => match object.get("output_text") {
            Some(value) => value,
            None => return None,
        },
    };
    match content {
        Value::String(text) => (!text.trim().is_empty()).then(|| text.clone()),
        Value::Array(parts) => {
            let mut extracted: Vec<String> = Vec::new();
            for part in parts {
                if let Some(part_object) = part.as_object() {
                    let primary = part_object
                        .get("text")
                        .filter(|value| python_truthy(*value))
                        .or_else(|| {
                            part_object
                                .get("input_text")
                                .filter(|value| python_truthy(*value))
                        })
                        .or_else(|| part_object.get("output_text"));
                    if let Some(Value::String(text)) = primary {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            extracted.push(trimmed.to_owned());
                        }
                    }
                    if let Some(Value::String(text)) = part_object
                        .get("metadata")
                        .and_then(Value::as_object)
                        .and_then(|metadata| metadata.get("text"))
                    {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            extracted.push(trimmed.to_owned());
                        }
                    }
                } else if let Value::String(text) = part {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        extracted.push(trimmed.to_owned());
                    }
                }
            }
            let joined = extracted.join(" ");
            (!joined.trim().is_empty()).then_some(joined)
        }
        _ => None,
    }
}

fn input_text_parts_cost(content: &Value) -> Option<i64> {
    let parts = content.as_array()?;
    if parts.is_empty() {
        return None;
    }
    let mut total = 0i64;
    for part in parts {
        let object = part.as_object()?;
        if object.get("type").and_then(Value::as_str) != Some("input_text") {
            return None;
        }
        let text = object.get("text")?.as_str()?;
        total = total.saturating_add(approx_retention_tokens(text));
    }
    Some(total)
}

fn truncate_input_text_parts(parts: &[Value], mut budget: i64, tail: bool) -> Vec<Value> {
    let indices: Vec<usize> = if tail {
        (0..parts.len()).rev().collect()
    } else {
        (0..parts.len()).collect()
    };
    let mut kept: Vec<Value> = Vec::new();
    for index in indices {
        let Some(object) = parts[index].as_object() else {
            continue;
        };
        let text = object.get("text").and_then(Value::as_str).unwrap_or("");
        let cost = approx_retention_tokens(text);
        if cost > budget {
            let truncated = text_within_budget(text, budget, tail);
            if !truncated.is_empty() {
                let mut updated = object.clone();
                updated.insert("text".to_owned(), Value::String(truncated));
                kept.push(Value::Object(updated));
            }
            break;
        }
        kept.push(parts[index].clone());
        budget -= cost;
    }
    if tail {
        kept.reverse();
    }
    kept
}

fn has_retainable_image_content(item: &Value) -> bool {
    let Some(content) = item
        .as_object()
        .and_then(|object| object.get("content"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    content.iter().any(|part| {
        let Some(object) = part.as_object() else {
            return false;
        };
        let is_image = object
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("input_image"));
        let has_url = object
            .get("image_url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.trim().is_empty());
        is_image && has_url
    })
}

fn delegated_brief_index(
    pre: &[Value],
    sources: Option<&[Value]>,
    is_delegated_child: bool,
) -> Option<usize> {
    if !is_delegated_child {
        return None;
    }
    let mut first_user = None;
    for (index, item) in pre.iter().enumerate() {
        let Some(object) = item.as_object() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if sources
            .and_then(|all| all.get(index))
            .and_then(Value::as_object)
            .is_some_and(|source| source.get("_delegated_brief").is_some_and(python_truthy))
        {
            return Some(index);
        }
        if first_user.is_none() {
            first_user = Some(index);
        }
    }
    first_user
}

fn retain_summary_item(
    text: Option<&str>,
    retained_item: Value,
    summary_remaining: &mut i64,
    seen_summary_texts: &mut HashSet<String>,
    retained_reversed: &mut Vec<Value>,
) {
    let Some(text) = text else {
        return;
    };
    if text.is_empty() || *summary_remaining <= 0 || seen_summary_texts.contains(text) {
        return;
    }
    let cost = approx_retention_tokens(text);
    if cost <= *summary_remaining {
        seen_summary_texts.insert(text.to_owned());
        retained_reversed.push(retained_item);
        *summary_remaining -= cost;
    }
}

/// `agent/native_compaction.py::prune_pre_checkpoint_items`.
///
/// Restructure Responses input around the newest contiguous compaction checkpoint run:
/// `[checkpoint run] + [retained user & summary messages] + [post]`.
///
/// - User messages are retained newest-first within `retained_user_token_budget`; the boundary
///   message keeps its head (delegated child brief: tail) when partially fitting and is otherwise
///   dropped without letting an older ask replace it. Recognized image-only user messages cost one
///   token.
/// - Canonical summaries are retained whole within `retained_summary_token_budget`, never sliced and
///   never duplicated. `enable_summary_retention` is the oracle's test-only pre-#90975 override.
/// - `item_sources` parallels `items`; when lengths match, a canonical summary source is read
///   directly so lossy item conversion cannot hide it.
/// - `is_delegated_child` supplies the oracle's `is_delegated_child_context()` context; only then is
///   a delegated brief's boundary truncation taken from the tail.
pub fn prune_pre_checkpoint_items(
    items: &[Value],
    retained_user_token_budget: i64,
    retained_summary_token_budget: i64,
    enable_summary_retention: bool,
    item_sources: Option<&[Value]>,
    is_delegated_child: bool,
) -> Vec<Value> {
    if items.is_empty() {
        return Vec::new();
    }
    let Some(last_cp) = items.iter().rposition(is_usable_checkpoint) else {
        return items.to_vec();
    };
    let mut first_cp = last_cp;
    while first_cp > 0 && is_usable_checkpoint(&items[first_cp - 1]) {
        first_cp -= 1;
    }

    let pre = &items[..first_cp];
    let sources = item_sources.filter(|all| all.len() == items.len());
    let brief_index = delegated_brief_index(pre, sources, is_delegated_child);

    let mut retained_reversed: Vec<Value> = Vec::new();
    let mut user_remaining = retained_user_token_budget.max(0);
    let mut summary_remaining = retained_summary_token_budget.max(0);
    let mut seen_summary_texts: HashSet<String> = HashSet::new();

    for (index, item) in pre.iter().enumerate().rev() {
        let Some(object) = item.as_object() else {
            continue;
        };
        if enable_summary_retention {
            if let Some(source) = sources.and_then(|all| all.get(index)) {
                if is_compaction_summary_item(source) {
                    let text = flatten_message_text(source.get("content"));
                    if !text.trim().is_empty() {
                        let role = match source.get("role").and_then(Value::as_str) {
                            Some("user") => "user",
                            Some("assistant") => "assistant",
                            _ => "assistant",
                        };
                        let retained = json!({
                            "type": "message",
                            "role": role,
                            "content": text.clone(),
                        });
                        retain_summary_item(
                            Some(&text),
                            retained,
                            &mut summary_remaining,
                            &mut seen_summary_texts,
                            &mut retained_reversed,
                        );
                    }
                    continue;
                }
            }
        }
        if let Some(kind) = object.get("type") {
            if kind.as_str() != Some("message") {
                continue;
            }
        }
        let is_summary = enable_summary_retention && is_compaction_summary_item(item);
        let is_user = object.get("role").and_then(Value::as_str) == Some("user");
        if !is_user && !is_summary {
            continue;
        }
        let text = match extract_item_text(item) {
            Some(text) => text,
            None => {
                if !(is_user && has_retainable_image_content(item)) {
                    continue;
                }
                String::new()
            }
        };
        if is_summary {
            retain_summary_item(
                Some(&text),
                item.clone(),
                &mut summary_remaining,
                &mut seen_summary_texts,
                &mut retained_reversed,
            );
        } else if user_remaining > 0 {
            let content = object.get("content").unwrap_or(&Value::Null);
            let parts_cost = input_text_parts_cost(content);
            let cost = parts_cost.unwrap_or_else(|| approx_retention_tokens(&text));
            if cost <= user_remaining {
                retained_reversed.push(item.clone());
                user_remaining -= cost;
            } else {
                let is_brief = brief_index == Some(index);
                let replacement = if let Value::String(content_text) = content {
                    let head = text_within_budget(content_text, user_remaining, is_brief);
                    if head.trim().is_empty() {
                        None
                    } else {
                        let mut updated = object.clone();
                        updated.insert("content".to_owned(), Value::String(head));
                        Some(Value::Object(updated))
                    }
                } else if parts_cost.is_some() {
                    let parts = content.as_array().expect("parts cost requires an array");
                    let head_parts = truncate_input_text_parts(parts, user_remaining, is_brief);
                    let keep = head_parts.iter().any(|part| {
                        part.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|part_text| !part_text.trim().is_empty())
                    });
                    if keep {
                        let mut updated = object.clone();
                        updated.insert("content".to_owned(), Value::Array(head_parts));
                        Some(Value::Object(updated))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(retained) = replacement {
                    retained_reversed.push(retained);
                }
                // A non-truncatable or empty boundary must not let an older ask replace it.
                user_remaining = 0;
            }
        }
    }

    let mut result = Vec::with_capacity(items.len());
    result.extend_from_slice(&items[first_cp..=last_cp]);
    result.extend(retained_reversed.into_iter().rev());
    result.extend_from_slice(&items[last_cp + 1..]);
    result
}
