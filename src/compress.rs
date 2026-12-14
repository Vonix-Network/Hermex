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

use std::ops::Range;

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
