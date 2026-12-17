//! Oracle v1.0.4 gateway lifecycle guard (`cron/lifecycle_guard.py`) and conservative
//! heredoc masking (`approval/detection/shell_heredoc.py`).
//!
//! The guard rejects cron jobs whose prompt or executed scripts contain a gateway lifecycle
//! command (`hermes gateway restart`, `launchctl bootout gui/$uid/ai.hermes.gateway`, a
//! literal-PID kill of the gateway, or a host-interpreter kill), to prevent supervised
//! SIGTERM-respawn loops. Heredoc handling, token splicing, transparent wrapper peeling,
//! data-sink exemptions, written-script discovery and whole-walk budgets mirror the oracle.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

// ── public constants ──────────────────────────────────────────────────────────────────────────

/// Per-referenced-script byte cap (1 MiB).
pub const MAX_REFERENCED_SCRIPT_BYTES: usize = 1024 * 1024;
/// Whole-walk byte cap.
pub const MAX_LIFECYCLE_SCAN_BYTES: usize = MAX_REFERENCED_SCRIPT_BYTES;
/// Whole-walk line count cap.
pub const MAX_LIFECYCLE_SCAN_LINES: usize = 16384;
/// Longest physical line (characters) that may enter tokenization.
pub const MAX_LIFECYCLE_SCAN_LINE_BYTES: usize = 64 * 1024;
/// Unique referenced paths per walk.
pub const MAX_LIFECYCLE_SCAN_PATHS: usize = 1024;
/// Remote-backend reads per walk.
pub const MAX_LIFECYCLE_SCAN_REMOTE_READS: usize = 64;
/// Recursion depth for referenced scripts and string runners.
pub const MAX_REFERENCED_SCRIPT_DEPTH: usize = 8;
/// Reader-process timeout documented by the oracle (the Rust reader runs in-process).
pub const WORKER_TIMEOUT_S: f64 = 5.0;

const GENERIC_REJECTION: &str =
    "Blocked: cron job contains a gateway lifecycle command or persistent \
launchctl submit operation. This is blocked to prevent agent-driven SIGTERM-respawn loops under \
launchd/systemd supervision (#30719). Run `hermes gateway restart` from a shell outside the \
running gateway instead.";

const REFUSAL_PREFIX: &str =
    "Blocked: the lifecycle guard could not scan this cron job or referenced script: ";
const REFUSAL_SUFFIX: &str = ". Nothing in the job is known to contain a gateway lifecycle command, \
but a script the job executes must be scannable (a regular text file under 1 MiB) before it can run.";

const CLOUD_REJECTION: &str = "Blocked: the cron script lives on a cloud-synced path \
(iCloud Drive / ~/Library/CloudStorage). Opening an evicted FileProvider placeholder can hang the \
guard's preflight scan indefinitely, so it is refused without being read. Move the script to a local, \
non-cloud path (e.g. ~/.hermes/scripts/) and recreate the job.";

pub const HOST_INTERPRETER_KILL_REJECTION: &str = "Blocked: this command kills every process whose \
image/name matches the Python interpreter, which is the process hosting this gateway (and this command). \
Stop only the process you own instead: process(action=\"kill\", session_id=\"proc_…\") for a background \
job Hermes started, or kill/taskkill by its explicit PID.";

const READER_CLOUD_REASON: &str =
    "lives on a cloud-synced path (iCloud Drive / ~/Library/CloudStorage) that the guard refuses to open";
const READER_SPECIAL_REASON: &str = "is not a regular file (a device, FIFO or socket)";
const READER_SIZE_REASON: &str = "is larger than the scan can read (1 MiB per script, less when the command's scan budget is nearly spent)";

/// Exception-shaped rejection raised by [`check_gateway_lifecycle`] (oracle `GatewayLifecycleBlocked`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayLifecycleBlocked {
    message: String,
}

impl GatewayLifecycleBlocked {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for GatewayLifecycleBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GatewayLifecycleBlocked {}

/// Tunable work limits for a lifecycle walk. Production uses [`Default`], matching the oracle
/// module constants; tests can lower individual limits without mutating globals.
#[derive(Debug, Clone)]
pub struct LifecycleScanLimits {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub max_line_bytes: usize,
    pub max_paths: usize,
    pub max_remote_reads: usize,
    pub max_referenced_script_bytes: usize,
    pub max_depth: usize,
}

impl Default for LifecycleScanLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_LIFECYCLE_SCAN_BYTES,
            max_lines: MAX_LIFECYCLE_SCAN_LINES,
            max_line_bytes: MAX_LIFECYCLE_SCAN_LINE_BYTES,
            max_paths: MAX_LIFECYCLE_SCAN_PATHS,
            max_remote_reads: MAX_LIFECYCLE_SCAN_REMOTE_READS,
            max_referenced_script_bytes: MAX_REFERENCED_SCRIPT_BYTES,
            max_depth: MAX_REFERENCED_SCRIPT_DEPTH,
        }
    }
}

// ── shell heredoc masking (approval/detection/shell_heredoc.py) ──────────────────────────────

#[derive(Debug, Clone)]
struct HeredocSpec {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    opener: usize,
}

fn chars_of(text: &str) -> Vec<char> {
    text.chars().collect()
}

fn substr(chars: &[char], start: usize, end: usize) -> String {
    let end = end.min(chars.len());
    if start >= end {
        String::new()
    } else {
        chars[start..end].iter().collect()
    }
}

fn starts_at(chars: &[char], index: usize, pattern: &[char]) -> bool {
    index + pattern.len() <= chars.len() && chars[index..index + pattern.len()] == *pattern
}

fn span_end(chars: &[char], cursor: usize, closer: char) -> usize {
    let mut end = cursor + 1;
    while end < chars.len() {
        if chars[end] == closer {
            return end + 1;
        }
        end += if chars[end] == '\\' && end + 1 < chars.len() {
            2
        } else {
            1
        };
    }
    end
}

fn mask_simple_quotes(chars: &[char]) -> String {
    let mut result = String::new();
    let mut cursor = 0;
    while cursor < chars.len() {
        let ch = chars[cursor];
        if ch == '\'' || ch == '"' {
            let end = if ch == '\'' {
                match (cursor + 1..chars.len()).find(|&i| chars[i] == '\'') {
                    Some(position) => position + 1,
                    None => 0,
                }
            } else {
                span_end(chars, cursor, '"')
            };
            let segment_end = end.min(chars.len());
            let segment = substr(chars, cursor, segment_end);
            if end == 0 || !segment.ends_with(ch) {
                result.push_str(&substr(chars, cursor, chars.len()));
                break;
            }
            let keep = ch == '"' && (segment.contains("$(") || segment.contains('`'));
            if keep {
                result.push_str(&segment);
            } else {
                result.push(ch);
                result.push(ch);
            }
            cursor = segment_end;
        } else if ch == '`' {
            let end = span_end(chars, cursor, '`');
            result.push_str(&substr(chars, cursor, end));
            cursor = end;
        } else {
            result.push(ch);
            cursor += 1;
        }
    }
    result
}

/// Parse one `<<` opener -> `(end_index, delimiter, strip_tabs, quoted)`.
fn parse_heredoc_operator(chars: &[char], index: usize) -> Option<(usize, String, bool, bool)> {
    if !starts_at(chars, index, &['<', '<']) || starts_at(chars, index, &['<', '<', '<']) {
        return None;
    }
    let strip_tabs = index + 2 < chars.len() && chars[index + 2] == '-';
    let mut cursor = if strip_tabs { index + 3 } else { index + 2 };
    while cursor < chars.len() && (chars[cursor] == ' ' || chars[cursor] == '\t') {
        cursor += 1;
    }
    if cursor >= chars.len() || chars[cursor] == '\r' || chars[cursor] == '\n' {
        return None;
    }
    let mut delimiter = String::new();
    let mut quoted = false;
    while cursor < chars.len()
        && !(chars[cursor].is_whitespace() || "; &|<>()".contains(chars[cursor]))
    {
        let ch = chars[cursor];
        if ch == '$' {
            return None;
        }
        if ch == '\\' {
            if cursor + 1 >= chars.len() || chars[cursor + 1] == '\r' || chars[cursor + 1] == '\n' {
                return None;
            }
            quoted = true;
            delimiter.push(chars[cursor + 1]);
            cursor += 2;
        } else if ch == '\'' || ch == '"' {
            quoted = true;
            cursor += 1;
            while cursor < chars.len() && chars[cursor] != ch {
                let current = chars[cursor];
                if current == '\r' || current == '\n' {
                    return None;
                }
                if ch == '"' && current == '\\' {
                    if cursor + 1 >= chars.len() {
                        return None;
                    }
                    if "$`\"\\\n".contains(chars[cursor + 1]) {
                        cursor += 1;
                        delimiter.push(chars[cursor]);
                        cursor += 1;
                        continue;
                    }
                }
                delimiter.push(current);
                cursor += 1;
            }
            if cursor >= chars.len() {
                return None;
            }
            cursor += 1;
        } else {
            delimiter.push(ch);
            cursor += 1;
        }
    }
    if delimiter.is_empty() && !quoted {
        return None;
    }
    Some((cursor, delimiter, strip_tabs, quoted))
}

fn is_fd_redirect_ampersand(chars: &[char], index: usize) -> bool {
    let before = if index > 0 {
        Some(chars[index - 1])
    } else {
        None
    };
    let after = chars.get(index + 1).copied();
    index == 0 || matches!(before, Some('<' | '>')) || after == Some('>')
}

struct CommandUnitScan {
    end: usize,
    specs: Vec<HeredocSpec>,
    unknown_operator: bool,
    operators: Vec<(usize, String)>,
    owner_start: usize,
}

fn scan_heredoc_command_unit(chars: &[char], start: usize) -> CommandUnitScan {
    let mut cursor = start;
    let mut quote: Option<char> = None;
    let mut comment = false;
    let mut specs: Vec<HeredocSpec> = Vec::new();
    let mut unknown_operator = false;
    let mut operators: Vec<(usize, String)> = Vec::new();
    let mut owner_start = start;
    while cursor < chars.len() {
        let ch = chars[cursor];
        if ch == '\n' && (comment || quote.is_none()) {
            break;
        }
        let escaped = ch == '\\' && quote != Some('\'') && !comment && cursor + 1 < chars.len();
        if comment || quote.is_some() || escaped {
            if Some(ch) == quote {
                quote = None;
            }
            cursor += if escaped { 2 } else { 1 };
        } else if ch == '\'' || ch == '"' || ch == '`' {
            quote = Some(ch);
            cursor += 1;
        } else if ch == '#'
            && (cursor == start
                || chars[cursor - 1].is_whitespace()
                || "; &|()".contains(chars[cursor - 1]))
        {
            comment = true;
            cursor += 1;
        } else if starts_at(chars, cursor, &['<', '<', '<']) {
            cursor += 3;
        } else if starts_at(chars, cursor, &['<', '<']) {
            if let Some((end, delimiter, strip_tabs, quoted)) =
                parse_heredoc_operator(chars, cursor)
            {
                specs.push(HeredocSpec {
                    delimiter,
                    strip_tabs,
                    quoted,
                    opener: cursor,
                });
                cursor = end;
            } else {
                unknown_operator = true;
                cursor += 2;
            }
        } else if ";|&".contains(ch) && !(ch == '&' && is_fd_redirect_ampersand(chars, cursor)) {
            let pair: String = chars[cursor..(cursor + 2).min(chars.len())]
                .iter()
                .collect();
            let operator = if matches!(pair.as_str(), "||" | "|&" | "&&") {
                pair
            } else {
                ch.to_string()
            };
            operators.push((cursor, operator.clone()));
            cursor += operator.chars().count();
            if specs.is_empty() {
                owner_start = cursor;
            }
        } else {
            cursor += 1;
        }
    }
    CommandUnitScan {
        end: cursor,
        specs,
        unknown_operator,
        operators,
        owner_start,
    }
}

fn is_assignment_word_ci(token: &str) -> bool {
    // shell_heredoc: `(?:[A-Z_][A-Z0-9_]*=\S+\s+)*` under `re.IGNORECASE`.
    let Some((name, value)) = token.split_once('=') else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    let mut name_chars = name.chars();
    match name_chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    name_chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_decimal_duration(token: &str) -> bool {
    let chars: Vec<char> = token.chars().collect();
    let mut index = 0;
    let mut digits = 0;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
        digits += 1;
    }
    if digits == 0 {
        return false;
    }
    if index < chars.len() && chars[index] == '.' {
        index += 1;
        let mut frac = 0;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
            frac += 1;
        }
        if frac == 0 {
            return false;
        }
    }
    if index < chars.len() && "smhdSMHD".contains(chars[index]) {
        index += 1;
    }
    index == chars.len()
}

fn is_heredoc_consumer_name(name: &str, allow_code: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "cat" {
        return true;
    }
    if !allow_code {
        return false;
    }
    if lower == "osascript" {
        return true;
    }
    if lower == "python" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("python3") {
        if rest.is_empty() {
            return true;
        }
        let mut chars = rest.chars().peekable();
        while chars.peek() == Some(&'.') {
            chars.next();
            let mut digits = 0;
            while let Some(c) = chars.peek() {
                if c.is_ascii_digit() {
                    chars.next();
                    digits += 1;
                } else {
                    break;
                }
            }
            if digits == 0 {
                return false;
            }
        }
        return chars.peek().is_none();
    }
    false
}

/// Regex path prefix `(?:[A-Za-z0-9_./-]+/)?` plus a bare command name, case-insensitive.
fn heredoc_command_basename(token: &str) -> Option<&str> {
    if token.is_empty()
        || !token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
    {
        return None;
    }
    match token.rfind('/') {
        Some(0) => None,
        Some(index) => {
            let base = &token[index + 1..];
            if base.is_empty() {
                None
            } else {
                Some(base)
            }
        }
        None => Some(token),
    }
}

fn is_word_dot_value(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
}

fn is_optional_minus_digits(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn is_stdbuf_value(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c.to_ascii_lowercase(), 'l' | 'k' | 'm' | 'g'))
}

fn option_letter(token: &str, second: &str) -> bool {
    let mut chars = token.chars();
    chars.next() == Some('-')
        && chars
            .next()
            .is_some_and(|c| second.contains(c.to_ascii_lowercase()))
}

fn timeout_option_next(tokens: &[&str], index: usize) -> Vec<usize> {
    let token = tokens[index];
    let mut next = Vec::new();
    let lower = token.to_ascii_lowercase();
    // `-[sk]\s*[\w.]+`
    if option_letter(token, "sk") && token.is_ascii() {
        let rest = &token[2..];
        if rest.is_empty() {
            if let Some(value) = tokens.get(index + 1) {
                if is_word_dot_value(value) {
                    next.push(index + 2);
                }
            }
        } else if is_word_dot_value(rest) {
            next.push(index + 1);
        }
    }
    // `--(?:signal|kill-after)=[\w.]+`
    for prefix in ["--signal=", "--kill-after="] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if is_word_dot_value(rest) {
                next.push(index + 1);
            }
        }
    }
    // `--?[a-z][-a-z]*`
    let generic = token.strip_prefix("--").or_else(|| token.strip_prefix('-'));
    if let Some(rest) = generic {
        let mut chars = rest.chars();
        if matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphabetic() || c == '-')
        {
            next.push(index + 1);
        }
    }
    next.sort_unstable();
    next.dedup();
    next
}

fn timeout_wrapper_ends(tokens: &[&str], start: usize) -> Vec<usize> {
    let mut seen = vec![false; tokens.len() + 1];
    let mut stack = vec![start];
    seen[start] = true;
    let mut ends = Vec::new();
    while let Some(position) = stack.pop() {
        if position >= tokens.len() {
            continue;
        }
        for next in timeout_option_next(tokens, position) {
            if next <= tokens.len() && !seen[next] {
                seen[next] = true;
                stack.push(next);
            }
        }
    }
    for (index, _token) in tokens.iter().enumerate() {
        if seen[index] && is_decimal_duration(tokens[index]) {
            ends.push(index + 1);
        }
    }
    ends.sort_unstable();
    ends.dedup();
    ends
}

fn nice_wrapper_ends(tokens: &[&str], start: usize) -> Vec<usize> {
    // `start` is the token right after `nice`; the no-option repetition ends there.
    let mut ends = vec![start];
    let Some(token) = tokens.get(start).copied() else {
        return ends;
    };
    let lower = token.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("-n") {
        // `-n\s*-?\d+`
        if rest.is_empty() {
            if let Some(value) = tokens.get(start + 1) {
                if is_optional_minus_digits(value) {
                    ends.push(start + 2);
                }
            }
        } else if is_optional_minus_digits(rest) {
            ends.push(start + 1);
        }
    } else if let Some(rest) = token.strip_prefix('-') {
        if is_optional_minus_digits(rest) && !rest.starts_with('-') {
            ends.push(start + 1);
        }
    }
    ends.sort_unstable();
    ends.dedup();
    ends
}

fn repeat_option_wrapper_ends(
    tokens: &[&str],
    start: usize,
    matches_option: fn(&[&str], usize) -> Vec<usize>,
) -> Vec<usize> {
    let mut seen = vec![false; tokens.len() + 1];
    let mut stack = vec![start];
    seen[start] = true;
    while let Some(position) = stack.pop() {
        if position >= tokens.len() {
            continue;
        }
        for next in matches_option(tokens, position) {
            if next <= tokens.len() && !seen[next] {
                seen[next] = true;
                stack.push(next);
            }
        }
    }
    (0..=tokens.len()).filter(|&index| seen[index]).collect()
}

fn stdbuf_option_next(tokens: &[&str], index: usize) -> Vec<usize> {
    let token = tokens[index];
    let mut next = Vec::new();
    if option_letter(token, "ioe") && token.is_ascii() {
        let rest = &token[2..];
        if rest.is_empty() {
            if let Some(value) = tokens.get(index + 1) {
                if is_stdbuf_value(value) {
                    next.push(index + 2);
                }
            }
        } else if is_stdbuf_value(rest) {
            next.push(index + 1);
        }
    }
    next
}

fn ionice_option_next(tokens: &[&str], index: usize) -> Vec<usize> {
    let token = tokens[index];
    let mut next = Vec::new();
    if option_letter(token, "cn") && token.is_ascii() {
        let rest = &token[2..];
        if rest.is_empty() {
            if let Some(value) = tokens.get(index + 1) {
                if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
                    next.push(index + 2);
                }
            }
        } else if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            next.push(index + 1);
        }
    }
    next
}

fn heredoc_wrapper_ends(tokens: &[&str], start: usize) -> Vec<usize> {
    let mut seen = vec![false; tokens.len() + 1];
    let mut stack = vec![start];
    seen[start] = true;
    while let Some(position) = stack.pop() {
        let Some(token) = tokens.get(position).copied() else {
            continue;
        };
        let Some(base) = heredoc_command_basename(token) else {
            continue;
        };
        let lower = base.to_ascii_lowercase();
        let ends = match lower.as_str() {
            "nohup" => vec![position + 1],
            "nice" => nice_wrapper_ends(tokens, position + 1),
            "timeout" => timeout_wrapper_ends(tokens, position + 1),
            "stdbuf" => repeat_option_wrapper_ends(tokens, position + 1, stdbuf_option_next),
            "ionice" => repeat_option_wrapper_ends(tokens, position + 1, ionice_option_next),
            _ => Vec::new(),
        };
        for next in ends {
            if next <= tokens.len() && !seen[next] {
                seen[next] = true;
                stack.push(next);
            }
        }
    }
    (0..=tokens.len()).filter(|&index| seen[index]).collect()
}

fn heredoc_consumer_matches(segment: &str, allow_code: bool) -> bool {
    let tokens: Vec<&str> = segment.split_whitespace().collect();
    let mut index = 0;
    while index < tokens.len() && is_assignment_word_ci(tokens[index]) {
        index += 1;
    }
    if index < tokens.len() && tokens[index].eq_ignore_ascii_case("env") {
        index += 1;
    }
    for end in heredoc_wrapper_ends(&tokens, index) {
        let Some(consumer) = tokens.get(end) else {
            continue;
        };
        let Some(base) = heredoc_command_basename(consumer) else {
            continue;
        };
        if is_heredoc_consumer_name(base, allow_code) {
            return true;
        }
    }
    false
}

fn pipe_filter_matches(segment: &str) -> bool {
    let trimmed = segment.trim_start();
    let word: String = trimmed.chars().take_while(|c| !c.is_whitespace()).collect();
    matches!(
        word.as_str(),
        "grep"
            | "egrep"
            | "fgrep"
            | "head"
            | "tail"
            | "uniq"
            | "wc"
            | "cut"
            | "tr"
            | "column"
            | "jq"
            | "cat"
    )
}

fn heredoc_feeds_only_inert_owner(
    chars: &[char],
    start: usize,
    end: usize,
    first_opener: usize,
    operators: &[(usize, String)],
    allow_code: bool,
) -> bool {
    let before: Vec<usize> = operators
        .iter()
        .filter(|(i, _)| *i < first_opener)
        .map(|(i, op)| i + op.chars().count())
        .collect();
    let after: Vec<(usize, String)> = operators
        .iter()
        .filter(|(i, _)| *i > first_opener)
        .cloned()
        .collect();
    if after
        .iter()
        .any(|(_, op)| !matches!(op.as_str(), "|" | "|&"))
    {
        return false;
    }
    let mut bounds: Vec<usize> = after.iter().map(|(i, _)| *i).collect();
    bounds.push(end);
    let owner_start = before.last().copied().unwrap_or(start);
    let owner_segment = substr(chars, owner_start, bounds[0]);
    let owner_masked = mask_simple_quotes(&chars_of(&owner_segment));
    if !heredoc_consumer_matches(&owner_masked, allow_code) {
        return false;
    }
    for (k, (i, op)) in after.iter().enumerate() {
        let segment = substr(chars, i + op.chars().count(), bounds[k + 1]);
        let masked = mask_simple_quotes(&chars_of(&segment));
        if !pipe_filter_matches(&masked) {
            return false;
        }
    }
    true
}

fn find_heredoc_close(
    chars: &[char],
    body_start: usize,
    delimiter: &str,
    strip_tabs: bool,
    joins_continuations: bool,
) -> Option<usize> {
    let mut cursor = body_start;
    let mut line = String::new();
    loop {
        let newline = (cursor..chars.len()).find(|&i| chars[i] == '\n');
        let after = match newline {
            Some(index) => index + 1,
            None => chars.len(),
        };
        let mut chunk = substr(chars, cursor, after);
        if chunk.ends_with('\n') {
            chunk.pop();
        }
        if chunk.ends_with('\r') {
            chunk.pop();
        }
        line.push_str(&chunk);
        cursor = after;
        if joins_continuations && newline.is_some() {
            let trailing = line.chars().rev().take_while(|c| *c == '\\').count();
            if trailing % 2 == 1 {
                line.pop();
                continue;
            }
        }
        let candidate = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line.as_str()
        };
        if candidate == delimiter {
            return Some(after);
        }
        if newline.is_none() {
            return None;
        }
        line.clear();
    }
}

/// Iterate `(command_unit, body)` per command line that opens heredocs, quoted or not.
pub fn iter_heredoc_bodies(command: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if !command.contains("<<") {
        return out;
    }
    let chars = chars_of(command);
    let mut command_start = 0;
    while command_start < chars.len() {
        let scan = scan_heredoc_command_unit(&chars, command_start);
        if scan.unknown_operator {
            return out;
        }
        if scan.specs.is_empty() {
            command_start = scan.end + 1;
            continue;
        }
        let mut body_cursor = scan.end + 1;
        let mut bodies = String::new();
        for spec in &scan.specs {
            let Some(close_end) =
                find_heredoc_close(&chars, body_cursor, &spec.delimiter, spec.strip_tabs, false)
            else {
                return out;
            };
            let terminator_newline = if close_end > 0 {
                (body_cursor..close_end.saturating_sub(1))
                    .rev()
                    .find(|&i| chars[i] == '\n')
            } else {
                None
            };
            let terminator_start = match terminator_newline {
                Some(index) => index + 1,
                None => 0,
            };
            bodies.push_str(&substr(
                &chars,
                body_cursor,
                terminator_start.max(body_cursor),
            ));
            body_cursor = close_end;
        }
        out.push((substr(&chars, scan.owner_start, scan.end), bodies));
        command_start = body_cursor;
    }
    out
}

fn inert_heredoc_body_ranges(chars: &[char], allow_code: bool) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if !chars.windows(2).any(|w| w == ['<', '<']) {
        return ranges;
    }
    let last_opener_index = chars
        .windows(2)
        .enumerate()
        .rev()
        .find(|(_, w)| *w == ['<', '<'])
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut command_start = 0;
    while command_start <= last_opener_index {
        let scan = scan_heredoc_command_unit(chars, command_start);
        if scan.unknown_operator {
            return Vec::new();
        }
        if scan.specs.is_empty() {
            if scan.end >= chars.len() {
                break;
            }
            command_start = scan.end + 1;
            continue;
        }
        if scan.end >= chars.len() {
            return Vec::new();
        }
        let mut body_cursor = scan.end + 1;
        let mut body_ranges: Vec<(usize, usize, usize)> = Vec::new();
        for spec in &scan.specs {
            let Some(close_end) =
                find_heredoc_close(chars, body_cursor, &spec.delimiter, spec.strip_tabs, false)
            else {
                return Vec::new();
            };
            body_ranges.push((body_cursor, close_end, spec.opener));
            body_cursor = close_end;
        }
        let masked_opener = mask_simple_quotes(&chars[command_start..scan.end]);
        let all_quoted = scan.specs.iter().all(|spec| spec.quoted);
        let has_markers = ["$(", "`", "<(", ">(", "(", ")", "{", "}"]
            .iter()
            .any(|marker| masked_opener.contains(marker));
        if all_quoted && !has_markers {
            let first_opener = scan.specs[0].opener;
            if heredoc_feeds_only_inert_owner(
                chars,
                command_start,
                scan.end,
                first_opener,
                &scan.operators,
                allow_code,
            ) {
                for (body_start, body_end, _) in &body_ranges {
                    ranges.push((*body_start, *body_end));
                }
            }
        }
        command_start = body_cursor;
    }
    ranges
}

fn replace_ranges(
    command: &str,
    chars: &[char],
    ranges: &[(usize, usize)],
    keep_newlines: bool,
) -> String {
    let mut parts = String::new();
    let mut previous = 0;
    for (start, end) in ranges {
        if *start < previous {
            continue;
        }
        parts.push_str(&substr(chars, previous, *start));
        if keep_newlines {
            for ch in &chars[*start..(*end).min(chars.len())] {
                if *ch == '\n' {
                    parts.push('\n');
                }
            }
        }
        previous = *end;
    }
    parts.push_str(&substr(chars, previous, chars.len()));
    let _ = command;
    parts
}

/// Mask heredoc bodies that are provably inert data (quoted delimiter, allowlisted consumer, only
/// text-filter pipes after). `mask_code_consumers=false` leaves `python`/`osascript` bodies visible.
pub fn strip_inert_heredoc_bodies(command: &str, mask_code_consumers: bool) -> String {
    let chars = chars_of(command);
    let ranges = inert_heredoc_body_ranges(&chars, mask_code_consumers);
    replace_ranges(command, &chars, &ranges, true)
}

/// Drop inert heredoc bodies and their terminator lines (approval scanners).
pub fn mask_heredoc_bodies_for_shell_scan(command: &str, code_consumers: bool) -> String {
    let chars = chars_of(command);
    let ranges = inert_heredoc_body_ranges(&chars, code_consumers);
    let mut bodies = Vec::new();
    for (start, end) in ranges {
        let terminator_newline = if end > 0 {
            (start..end.saturating_sub(1))
                .rev()
                .find(|&i| chars[i] == '\n')
        } else {
            None
        };
        let terminator_start = match terminator_newline {
            Some(index) => index + 1,
            None => 0,
        };
        bodies.push((start, terminator_start.max(start)));
    }
    replace_ranges(command, &chars, &bodies, false)
}

/// Byte-free body spans `(start, end)` of every heredoc body without its terminator line;
/// `None` when an opener cannot be parsed or a body is unterminated.
pub fn heredoc_body_spans(command: &str) -> Option<Vec<(usize, usize)>> {
    let chars = chars_of(command);
    let mut spans = Vec::new();
    let mut command_start = if command.contains("<<") {
        0
    } else {
        chars.len()
    };
    while command_start < chars.len() {
        let scan = scan_heredoc_command_unit(&chars, command_start);
        if scan.unknown_operator {
            return None;
        }
        let mut body_cursor = scan.end + 1;
        for spec in &scan.specs {
            let close_end = find_heredoc_close(
                &chars,
                body_cursor,
                &spec.delimiter,
                spec.strip_tabs,
                !spec.quoted,
            )?;
            let newline = if close_end > 0 {
                (body_cursor..close_end.saturating_sub(1))
                    .rev()
                    .find(|&i| chars[i] == '\n')
            } else {
                None
            };
            let terminator_start = match newline {
                Some(index) => index + 1,
                None => 0,
            };
            spans.push((body_cursor, terminator_start.max(body_cursor)));
            body_cursor = close_end;
        }
        command_start = if scan.specs.is_empty() {
            scan.end + 1
        } else {
            body_cursor
        };
    }
    Some(spans)
}

// ── POSIX shell tokenization (shlex subset used by the guard) ─────────────────────────────────

fn split_logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    for ch in text.chars() {
        if escape {
            escape = false;
        } else if ch == '\\' {
            escape = true;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\n' && !in_single && !in_double {
            lines.push(std::mem::take(&mut current));
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn shlex_tokens(line: &str, punctuation: &str) -> Result<Vec<String>, ()> {
    let chars = chars_of(line);
    let len = chars.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < len {
        while i < len && matches!(chars[i], ' ' | '\t' | '\r' | '\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if chars[i] == '#' {
            break;
        }
        if punctuation.contains(chars[i]) {
            let mut run = String::new();
            while i < len && punctuation.contains(chars[i]) {
                run.push(chars[i]);
                i += 1;
            }
            tokens.push(run);
            continue;
        }
        let mut current = String::new();
        let mut started = false;
        let mut comment = false;
        while i < len {
            let ch = chars[i];
            if matches!(ch, ' ' | '\t' | '\r' | '\n') {
                break;
            }
            if ch == '#' {
                comment = true;
                break;
            }
            if punctuation.contains(ch) {
                break;
            }
            if ch == '\'' {
                started = true;
                i += 1;
                while i < len && chars[i] != '\'' {
                    current.push(chars[i]);
                    i += 1;
                }
                if i >= len {
                    return Err(());
                }
                i += 1;
            } else if ch == '"' {
                started = true;
                i += 1;
                while i < len && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < len && matches!(chars[i + 1], '"' | '\\') {
                        current.push(chars[i + 1]);
                        i += 2;
                    } else {
                        current.push(chars[i]);
                        i += 1;
                    }
                }
                if i >= len {
                    return Err(());
                }
                i += 1;
            } else if ch == '\\' {
                started = true;
                if i + 1 >= len {
                    return Err(());
                }
                current.push(chars[i + 1]);
                i += 2;
            } else {
                started = true;
                current.push(ch);
                i += 1;
            }
        }
        if started {
            tokens.push(current);
        }
        if comment {
            break;
        }
    }
    Ok(tokens)
}

const CONTROL_CHARS: &str = ";&|()";

fn is_control_token(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| CONTROL_CHARS.contains(c))
}

fn split_segments(tokens: &[String], keep_controls: bool) -> Vec<Vec<String>> {
    let mut result = Vec::new();
    let mut segment = Vec::new();
    for token in tokens {
        if is_control_token(token) {
            if !segment.is_empty() {
                result.push(std::mem::take(&mut segment));
            }
            if keep_controls {
                result.push(vec![token.clone()]);
            }
            continue;
        }
        segment.push(token.clone());
    }
    if !segment.is_empty() {
        result.push(segment);
    }
    result
}

fn python_splitlines(text: &str) -> Vec<&str> {
    // Python str.splitlines boundaries: \n, \r, \r\n, \v, \f, \x1c-\x1e, \x85, U+2028, U+2029.
    let mut lines = Vec::new();
    let mut start = 0usize;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (byte, ch) = chars[i];
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\u{000b}' | '\u{000c}' | '\u{001c}'
                ..='\u{001e}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        );
        if is_break {
            lines.push(&text[start..byte]);
            let next = byte + ch.len_utf8();
            if ch == '\r' && text[next..].starts_with('\n') {
                start = next + 1;
                while i + 1 < chars.len() && chars[i + 1].0 < start {
                    i += 1;
                }
            } else {
                start = next;
            }
        }
        i += 1;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn iter_command_segments(command: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let replaced = command.replace("\\\n", "");
    for line in split_logical_lines(&replaced) {
        match shlex_tokens(&line, CONTROL_CHARS) {
            Ok(tokens) => {
                segments.extend(split_segments(&tokens, false));
            }
            Err(()) => {
                for physical in python_splitlines(&line) {
                    if let Ok(tokens) = shlex_tokens(physical, CONTROL_CHARS) {
                        segments.extend(split_segments(&tokens, false));
                    }
                }
            }
        }
    }
    segments
}

fn executable_name(token: &str) -> String {
    // Match pathlib Path(token).name (or token): empty and "." components are dropped, ".."
    // is kept as a component, and an empty result falls back to the raw token.
    let last = token
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .last();
    match last {
        Some(name) => name.to_owned(),
        None => token.to_owned(),
    }
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

const TRANSPARENT_COMMAND_PREFIXES: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "nohup",
    "setsid",
    "nice",
    "ionice",
    "stdbuf",
    "timeout",
    "exec",
    "command",
    "builtin",
    "eatmydata",
    "pkexec",
    "su",
    "runuser",
    "setpriv",
    "systemd-run",
    "nsenter",
    "unshare",
];

fn transparent_value_options(name: &str) -> &'static [&'static str] {
    match name {
        "sudo" => &[
            "-u", "-g", "-U", "-C", "-p", "-r", "-t", "-T", "--user", "--group", "--prompt",
        ],
        "doas" => &["-u", "-C"],
        "env" => &["-u", "--unset", "-S", "--split-string", "-C", "--chdir"],
        "nice" => &["-n", "--adjustment"],
        "ionice" => &["-c", "-n", "-p", "--class", "--classdata"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "timeout" => &["-s", "-k", "--signal", "--kill-after"],
        "pkexec" => &["--user"],
        "su" => &["-s", "--shell", "-g", "--group", "-G", "--supp-group"],
        "runuser" => &[
            "-u",
            "--user",
            "-s",
            "--shell",
            "-g",
            "--group",
            "-G",
            "--supp-group",
        ],
        "setpriv" => &[
            "--reuid",
            "--regid",
            "--groups",
            "--inh-caps",
            "--ambient-caps",
            "--bounding-set",
            "--selinux-label",
            "--apparmor-profile",
        ],
        "systemd-run" => &[
            "-u",
            "--unit",
            "-p",
            "--property",
            "-E",
            "--setenv",
            "--slice",
            "--description",
            "--uid",
            "--gid",
            "--on-calendar",
            "--service-type",
        ],
        "nsenter" => &[
            "-t", "--target", "-S", "--setuid", "-G", "--setgid", "-r", "--root", "-w", "--wd",
        ],
        "unshare" => &[
            "--map-user",
            "--map-group",
            "--setgroups",
            "-R",
            "--root",
            "-w",
            "--wd",
        ],
        _ => &[],
    }
}

fn peel_transparent_prefixes(segment: &[String], mut index: usize) -> usize {
    const MAX_PREFIX_PEELS: usize = 8;
    for _ in 0..MAX_PREFIX_PEELS {
        if index >= segment.len() {
            return index;
        }
        let name = executable_name(&segment[index]);
        if !TRANSPARENT_COMMAND_PREFIXES.contains(&name.as_str()) {
            return index;
        }
        let value_options = transparent_value_options(&name);
        index += 1;
        while index < segment.len() {
            let token = &segment[index];
            if token == "--" {
                index += 1;
                break;
            }
            if value_options.contains(&token.as_str()) {
                index += 2;
                continue;
            }
            if token.starts_with('-') || is_env_assignment(token) {
                index += 1;
                continue;
            }
            break;
        }
        if name == "timeout" && index < segment.len() && !segment[index].starts_with('-') {
            index += 1;
        }
    }
    index
}

fn command_token_index(segment: &[String]) -> Option<usize> {
    segment.iter().position(|token| !is_env_assignment(token))
}

fn executed_command_index(segment: &[String]) -> Option<usize> {
    let index = command_token_index(segment)?;
    let index = peel_transparent_prefixes(segment, index);
    (index < segment.len()).then_some(index)
}

// ── direct string scans (branches A-D, profile flag, launchctl and interpreter kill) ─────────

fn collapse_shell_continuations(text: &str) -> String {
    let chars = chars_of(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let mut j = i + 1;
            if j < chars.len() && chars[j] == '\r' {
                j += 1;
            }
            if j < chars.len() && chars[j] == '\n' {
                j += 1;
                while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                    j += 1;
                }
                out.push(' ');
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_word_char(ch: Option<char>) -> bool {
    matches!(ch, Some(c) if c.is_alphanumeric() || c == '_')
}

fn word_boundary(chars: &[char], index: usize) -> bool {
    let before = if index > 0 {
        chars.get(index - 1).copied()
    } else {
        None
    };
    let after = chars.get(index).copied();
    is_word_char(before) != is_word_char(after)
}

fn find_ci(chars: &[char], needle: &str, from: usize, end: Option<usize>) -> Option<usize> {
    let needle_chars: Vec<char> = needle.chars().collect();
    if needle_chars.is_empty() || from >= chars.len() {
        return None;
    }
    let limit = end.unwrap_or(chars.len()).min(chars.len());
    if limit < needle_chars.len() {
        return None;
    }
    let mut i = from;
    while i + needle_chars.len() <= limit {
        if chars[i..i + needle_chars.len()]
            .iter()
            .zip(needle_chars.iter())
            .all(|(c, n)| c.to_ascii_lowercase() == *n)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn starts_with_ci(chars: &[char], index: usize, needle: &str) -> bool {
    let mut i = index;
    for expected in needle.chars() {
        if i >= chars.len() || chars[i].to_ascii_lowercase() != expected {
            return false;
        }
        i += 1;
    }
    true
}

fn skip_whitespace(chars: &[char], mut index: usize, newline: bool) -> usize {
    while index < chars.len() && chars[index].is_whitespace() && (newline || chars[index] != '\n') {
        index += 1;
    }
    index
}

fn skip_nonspace(chars: &[char], mut index: usize) -> usize {
    while index < chars.len() && !chars[index].is_whitespace() {
        index += 1;
    }
    index
}

fn line_end_from(chars: &[char], start: usize) -> usize {
    (start..chars.len())
        .find(|&i| chars[i] == '\n')
        .unwrap_or(chars.len())
}

/// Search a `\bhermes[.\-]?gateway` label from `from` within the same line.
fn find_gateway_label(
    chars: &[char],
    from: usize,
    trailing_boundary: bool,
) -> Option<(usize, usize)> {
    let limit = line_end_from(chars, from);
    let mut i = from;
    while let Some(found) = find_ci(chars, "hermes", i, Some(limit)) {
        let start = found;
        if !word_boundary(chars, start) {
            i = found + 1;
            continue;
        }
        let mut p = found + "hermes".len();
        if p < limit && (chars[p] == '.' || chars[p] == '-') {
            p += 1;
        }
        if starts_with_ci(chars, p, "gateway") {
            let end = p + "gateway".len();
            if !trailing_boundary || end >= chars.len() || word_boundary(chars, end) {
                return Some((start, end));
            }
        }
        i = found + 1;
    }
    None
}

/// Greedy `[^\n]*\bhermes[.\-]?gateway` variant: the rightmost label on the line.
fn find_last_gateway_label(
    chars: &[char],
    from: usize,
    trailing_boundary: bool,
) -> Option<(usize, usize)> {
    let limit = line_end_from(chars, from);
    let mut last = None;
    let mut i = from;
    while let Some(found) = find_ci(chars, "hermes", i, Some(limit)) {
        i = found + 1;
        if !word_boundary(chars, found) {
            continue;
        }
        let mut p = found + "hermes".len();
        if p < limit && (chars[p] == '.' || chars[p] == '-') {
            p += 1;
        }
        if starts_with_ci(chars, p, "gateway") {
            let end = p + "gateway".len();
            if !trailing_boundary || end >= chars.len() || word_boundary(chars, end) {
                last = Some((found, end));
            }
        }
    }
    last
}

fn is_lifecycle_destruction_verb(chars: &[char], index: usize) -> Option<usize> {
    for verb in ["uninstall", "restart", "stop"] {
        if starts_with_ci(chars, index, verb) {
            let end = index + verb.len();
            if word_boundary(chars, end) {
                return Some(end);
            }
        }
    }
    None
}

fn match_branch_a(chars: &[char]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(found) = find_ci(chars, "hermes", search, None) {
        search = found + 1;
        // Lookbehind (?<![/\w.\-])
        if let Some(prev) = found.checked_sub(1).and_then(|i| chars.get(i)).copied() {
            if prev == '/' || prev == '.' || prev == '-' || prev.is_alphanumeric() || prev == '_' {
                continue;
            }
        }
        let mut p = found + "hermes".len();
        if p < chars.len() && chars[p] == '.' {
            for suffix in ["exe", "cmd", "bat", "com", "ps1"] {
                if starts_with_ci(chars, p + 1, suffix) {
                    p += 1 + suffix.len();
                    break;
                }
            }
        }
        let after_ws = skip_whitespace(chars, p, true);
        if after_ws == p || !starts_with_ci(chars, after_ws, "gateway") {
            continue;
        }
        let verb_start = skip_whitespace(chars, after_ws + "gateway".len(), true);
        if verb_start == after_ws + "gateway".len() {
            continue;
        }
        if let Some(end) = is_lifecycle_destruction_verb(chars, verb_start) {
            return Some((found, end));
        }
    }
    None
}

const LAUNCHCTL_BRANCH_B_VERBS: &[&str] = &[
    "kickstart",
    "unload",
    "load",
    "stop",
    "restart",
    "submit",
    "bootstrap",
    "bootout",
    "remove",
    "disable",
];
const LAUNCHCTL_ORDER_INDEPENDENT_VERBS: &[&str] = &[
    "kickstart",
    "unload",
    "load",
    "stop",
    "restart",
    "bootout",
    "kill",
    "disable",
    "remove",
];

fn match_launchctl_verb(
    chars: &[char],
    verbs: &[&str],
    require_start_boundary: bool,
) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(found) = find_ci(chars, "launchctl", search, None) {
        search = found + 1;
        if require_start_boundary && !word_boundary(chars, found) {
            continue;
        }
        let mut p = found + "launchctl".len();
        let ws = skip_whitespace(chars, p, true);
        if ws == p {
            continue;
        }
        p = ws;
        for verb in verbs {
            if starts_with_ci(chars, p, verb) {
                let end = p + verb.len();
                if word_boundary(chars, end) {
                    return Some((found, end));
                }
            }
        }
    }
    None
}

fn match_branch_b(chars: &[char]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(start) = find_ci(chars, "launchctl", search, None) {
        search = start + 1;
        let after_name = start + "launchctl".len();
        let after_space = skip_whitespace(chars, after_name, true);
        if after_space == after_name {
            continue;
        }
        for verb in LAUNCHCTL_BRANCH_B_VERBS {
            if starts_with_ci(chars, after_space, verb) {
                let verb_end = after_space + verb.len();
                if word_boundary(chars, verb_end) {
                    if let Some((_, label_end)) = find_last_gateway_label(chars, verb_end, false) {
                        return Some((start, label_end));
                    }
                }
            }
        }
    }
    None
}

fn match_branch_c(chars: &[char]) -> Option<(usize, usize)> {
    let mut search = 0;
    while let Some(found) = find_ci(chars, "systemctl", search, None) {
        search = found + 1;
        let mut p = found + "systemctl".len();
        let ws = skip_whitespace(chars, p, true);
        if ws == p {
            continue;
        }
        p = ws;
        loop {
            // Optional `-\S+\s+` flags
            if p < chars.len()
                && chars[p] == '-'
                && p + 1 < chars.len()
                && !chars[p + 1].is_whitespace()
            {
                let after_flag = skip_nonspace(chars, p);
                let after_space = skip_whitespace(chars, after_flag, true);
                if after_space == after_flag {
                    break;
                }
                p = after_space;
            } else {
                break;
            }
        }
        for verb in ["restart", "stop", "start"] {
            if starts_with_ci(chars, p, verb) {
                let verb_end = p + verb.len();
                if word_boundary(chars, verb_end) {
                    if let Some((_, label_end)) = find_last_gateway_label(chars, verb_end, false) {
                        return Some((found, label_end));
                    }
                }
            }
        }
    }
    None
}

const KILLER_WORDS: &[&str] = &["pkill", "kill", "taskkill", "stop-process"];

fn first_word_after(chars: &[char], needle: &str, from: usize, line_end: usize) -> Option<usize> {
    let mut search = from;
    while let Some(position) = find_ci(chars, needle, search, Some(line_end)) {
        let end = position + needle.len();
        if word_boundary(chars, position) && end <= line_end && word_boundary(chars, end) {
            return Some(end);
        }
        search = position + 1;
    }
    None
}

fn last_word_after(chars: &[char], needle: &str, from: usize, line_end: usize) -> Option<usize> {
    let mut found = find_ci(chars, needle, from, Some(line_end));
    let mut last = None;
    while let Some(position) = found {
        let end = position + needle.len();
        // Branch D's trailing token carries only a leading `\b` (`[^\n]*\bgateway`).
        if word_boundary(chars, position) && end <= line_end {
            last = Some(position);
        }
        found = find_ci(chars, needle, position + 1, Some(line_end));
    }
    last
}

fn match_branch_d(chars: &[char]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for killer in KILLER_WORDS {
        let mut from = 0;
        while let Some(found) = find_ci(chars, killer, from, None) {
            from = found + 1;
            if !word_boundary(chars, found) {
                continue;
            }
            let after = found + killer.len();
            if !word_boundary(chars, after) {
                continue;
            }
            let line_end = line_end_from(chars, after);
            let first_hermes = first_word_after(chars, "hermes", after, line_end);
            let first_gateway = first_word_after(chars, "gateway", after, line_end);
            // Alternative 1: hermes then (greedy) gateway. Alternative 2: gateway then hermes.
            let end = first_hermes
                .and_then(|h_end| last_word_after(chars, "gateway", h_end, line_end))
                .map(|g_start| g_start + "gateway".len())
                .or_else(|| {
                    first_gateway
                        .and_then(|g_end| last_word_after(chars, "hermes", g_end, line_end))
                        .map(|h_start| h_start + "hermes".len())
                });
            if let Some(end) = end {
                let candidate = (found, end);
                match best {
                    Some(existing) if existing.0 <= candidate.0 => {}
                    _ => best = Some(candidate),
                }
                break;
            }
        }
    }
    best
}

/// Find the gateway-lifecycle regex match span in normalized text (branches A-D).
fn gateway_lifecycle_match_span(normalized: &str) -> Option<(usize, usize, String)> {
    let chars = chars_of(normalized);
    let mut best: Option<(usize, usize)> = None;
    for candidate in [
        match_branch_a(&chars),
        match_branch_b(&chars),
        match_branch_c(&chars),
        match_branch_d(&chars),
    ] {
        if let Some((start, end)) = candidate {
            match best {
                Some((best_start, _)) if best_start <= start => {}
                _ => best = Some((start, end)),
            }
        }
    }
    best.map(|(start, end)| (start, end, substr(&chars, start, end)))
}

fn is_global_flag_word(word: &str) -> bool {
    word.len() >= 2 && word.starts_with('-')
}

/// Token-based match of `hermes <flags>* <profile selector> <flags>* gateway restart|stop`.
fn advance_profile_flag_group(chars: &[char], word_end: usize) -> Option<usize> {
    // Matches `-\S++(?:\s++(?!-\S)\S++)?\s++` starting at the end of the flag token.
    let ws = skip_whitespace(chars, word_end, true);
    if ws == word_end || ws >= chars.len() {
        return None;
    }
    let next_end = skip_nonspace(chars, ws);
    let next_word = substr(chars, ws, next_end);
    if !is_global_flag_word(&next_word) {
        let trailing = skip_whitespace(chars, next_end, true);
        if trailing == next_end {
            return None;
        }
        Some(trailing)
    } else {
        Some(ws)
    }
}

fn profile_flag_lifecycle_named_profile(normalized: &str) -> Option<String> {
    let chars = chars_of(normalized);
    let mut search = 0;
    while let Some(found) = find_ci(&chars, "hermes", search, None) {
        search = found + 1;
        let after_name = found + "hermes".len();
        if !chars
            .get(after_name)
            .map(|ch| ch.is_whitespace())
            .unwrap_or(false)
        {
            continue;
        }
        let mut position = skip_whitespace(&chars, after_name, true);
        // The regex's leading `(?:flags)*` is greedy: among all reachable profile selectors
        // whose tail still matches, the rightmost one wins.
        let mut candidates: Vec<(String, usize)> = Vec::new();
        loop {
            if position >= chars.len() {
                break;
            }
            let word_end = skip_nonspace(&chars, position);
            let word = substr(&chars, position, word_end);
            let lower = word.to_ascii_lowercase();
            if lower == "--profile" || lower == "-p" {
                let wp = skip_whitespace(&chars, word_end, true);
                if wp == word_end || wp >= chars.len() {
                    break;
                }
                let val_end = skip_nonspace(&chars, wp);
                candidates.push((substr(&chars, wp, val_end), val_end));
                match advance_profile_flag_group(&chars, word_end) {
                    Some(next) => position = next,
                    None => break,
                }
                continue;
            }
            if lower.starts_with("--profile=") && word_end > position + 10 {
                candidates.push((substr(&chars, position + 10, word_end), word_end));
                match advance_profile_flag_group(&chars, word_end) {
                    Some(next) => position = next,
                    None => break,
                }
                continue;
            }
            if !is_global_flag_word(&word) {
                break;
            }
            match advance_profile_flag_group(&chars, word_end) {
                Some(next) => position = next,
                None => break,
            }
        }
        for (named, tail_position) in candidates.into_iter().rev() {
            if profile_tail_matches(&chars, tail_position) {
                return Some(named);
            }
        }
    }
    None
}

fn profile_tail_matches(chars: &[char], start: usize) -> bool {
    let tail = substr(chars, start, chars.len());
    let words: Vec<&str> = tail.split_whitespace().collect();
    let is_gateway_stop = |i: usize| -> bool {
        if i + 1 >= words.len() || !words[i].eq_ignore_ascii_case("gateway") {
            return false;
        }
        let verb = words[i + 1].to_ascii_lowercase();
        verb.starts_with("restart") || verb.starts_with("stop")
    };
    let mut i = 0;
    loop {
        if i >= words.len() {
            return false;
        }
        if is_gateway_stop(i) {
            return true;
        }
        if !is_global_flag_word(words[i]) {
            return false;
        }
        i += 1;
        if i < words.len() && !is_global_flag_word(words[i]) {
            if is_gateway_stop(i) {
                // The regex backtracks the optional flag value so `gateway` can match.
                return true;
            }
            i += 1;
        }
    }
}

fn expand_path_vars(raw: &str) -> String {
    // os.path.expandvars on POSIX: `$NAME` / `${NAME}`; undefined references stay literal.
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '$' {
            if chars.get(i + 1) == Some(&'{') {
                if let Some(close) = (i + 2..chars.len()).find(|&j| chars[j] == '}') {
                    let name: String = chars[i + 2..close].iter().collect();
                    if !name.is_empty() {
                        match std::env::var(&name) {
                            Ok(value) => {
                                out.push_str(&value);
                                i = close + 1;
                                continue;
                            }
                            Err(_) => {
                                out.extend(&chars[i..=close]);
                                i = close + 1;
                                continue;
                            }
                        }
                    }
                }
            } else if chars
                .get(i + 1)
                .map(|c| c.is_ascii_alphanumeric() || *c == '_')
                .unwrap_or(false)
            {
                let mut end = i + 1;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                let name: String = chars[i + 1..end].iter().collect();
                match std::env::var(&name) {
                    Ok(value) => {
                        out.push_str(&value);
                        i = end;
                        continue;
                    }
                    Err(_) => {
                        out.extend(&chars[i..end]);
                        i = end;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn expand_user_syntax(path: &str) -> Option<String> {
    if !path.starts_with('~') {
        return Some(path.to_owned());
    }
    let rest = &path[1..];
    let split = rest.find('/').unwrap_or(rest.len());
    let user = &rest[..split];
    let tail = &rest[split..];
    let home = if user.is_empty() {
        home_dir()
    } else if cfg!(unix) {
        unix_user_home(user)
    } else {
        None
    };
    // `Path.expanduser()` raises RuntimeError for an unknown `~user` or an unresolvable
    // home directory, which `_expand_candidate_path` turns into "nothing to scan".
    home.map(|home| format!("{}{}", home.to_string_lossy(), tail))
}

#[cfg(unix)]
fn unix_user_home(user: &str) -> Option<PathBuf> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let mut fields = line.split(':');
        if fields.next() == Some(user) {
            let _password = fields.next();
            let _uid = fields.next();
            let _gid = fields.next();
            let _gecos = fields.next();
            if let Some(home) = fields.next() {
                if !home.is_empty() {
                    return Some(PathBuf::from(home));
                }
            }
            return None;
        }
    }
    None
}

#[cfg(not(unix))]
fn unix_user_home(_user: &str) -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn account_home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let uid: u32 = status
            .lines()
            .find(|line| line.starts_with("Uid:"))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse().ok())?;
        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
        for line in passwd.lines() {
            let mut fields = line.split(':');
            let _name = fields.next()?;
            let _password = fields.next()?;
            let line_uid = fields.next()?;
            let _gid = fields.next()?;
            let _gecos = fields.next()?;
            let home = fields.next()?;
            if line_uid.parse::<u32>().ok() == Some(uid) && !home.is_empty() {
                return Some(PathBuf::from(home));
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::var("USER")
            .ok()
            .and_then(|user| unix_user_home(&user))
    }
}

#[cfg(not(unix))]
fn account_home_dir() -> Option<PathBuf> {
    None
}

fn home_dir() -> Option<PathBuf> {
    for var in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(var) {
            if !value.trim().is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    account_home_dir()
}

fn expand_hermes_home(raw: &str) -> PathBuf {
    let expanded = expand_path_vars(raw);
    match expand_user_syntax(&expanded) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(expanded),
    }
}

fn hermes_env_raw(name_primary: &str, name_legacy: &str) -> String {
    if let Ok(value) = std::env::var(name_primary) {
        if !value.trim().is_empty() {
            return value;
        }
    }
    if !cfg!(windows) {
        if let Ok(value) = std::env::var(name_legacy) {
            if !value.trim().is_empty() {
                return value;
            }
        }
    }
    String::new()
}

fn platform_default_hermes_home() -> Option<PathBuf> {
    let suffix = std::env::var("HERMEX_DATA_DIR_SUFFIX")
        .or_else(|_| std::env::var("HERMES_DATA_DIR_SUFFIX"))
        .unwrap_or_default();
    if cfg!(windows) {
        return Some(home_dir()?.join(format!(".hermex{suffix}")));
    }
    Some(home_dir()?.join(format!(".hermes{suffix}")))
}

fn process_hermes_home() -> Option<PathBuf> {
    let raw = hermes_env_raw("HERMEX_HOME", "HERMES_HOME");
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        platform_default_hermes_home()
    } else {
        Some(expand_hermes_home(trimmed))
    }
}

fn profile_layout_root(env_path: &Path) -> PathBuf {
    let home = if env_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        normalize_path(env_path)
    } else {
        env_path.to_path_buf()
    };
    if home
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "profiles")
        .unwrap_or(false)
    {
        if let Some(root) = home.parent().and_then(|p| p.parent()) {
            return root.to_path_buf();
        }
    }
    env_path.to_path_buf()
}

fn default_hermes_root() -> Option<PathBuf> {
    let native = platform_default_hermes_home()?;
    let raw = hermes_env_raw("HERMEX_HOME", "HERMES_HOME");
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(native);
    }
    let env_path = expand_hermes_home(trimmed);
    if resolve_lenient(&env_path)
        .strip_prefix(&resolve_lenient(&native))
        .is_ok()
    {
        return Some(native);
    }
    Some(profile_layout_root(&env_path))
}

fn profile_id_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .unwrap_or(false)
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn active_profile_name() -> Option<String> {
    let hermes_home = process_hermes_home()?;
    let resolved = resolve_lenient(&hermes_home);
    let default_home = platform_default_hermes_home()?;
    if resolved == resolve_lenient(&default_home) {
        return Some("default".to_owned());
    }
    let profiles_root = resolve_lenient(&default_hermes_root()?.join("profiles"));
    if let Ok(relative) = resolved.strip_prefix(&profiles_root) {
        let parts: Vec<_> = relative.components().collect();
        if parts.len() == 1 {
            if let Some(name) = parts[0].as_os_str().to_str() {
                if profile_id_valid(name) {
                    return Some(name.to_owned());
                }
            }
        }
    }
    Some("custom".to_owned())
}

fn current_profile_name() -> Option<String> {
    // Mirrors hermes_cli.profiles.current_profile_name: launcher env pins win; otherwise infer from
    // get_hermes_home() (expanded HERMES_HOME, default when absent) against the derived profile root.
    for env_name in ["HERMES_PROFILE_NAME", "HERMES_PROFILE"] {
        if let Ok(value) = std::env::var(env_name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    active_profile_name()
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn named_profile_is_current(named: &str) -> bool {
    // Oracle strips once before quote stripping, then `_named_profile_is_current` strips again.
    let cleaned = named
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_lowercase();
    match current_profile_name() {
        Some(current) if !current.is_empty() => cleaned == current.trim().to_lowercase(),
        _ => false,
    }
}

fn contains_launchctl_order_independent(normalized: &str) -> bool {
    let chars = chars_of(normalized);
    if match_launchctl_verb(&chars, LAUNCHCTL_ORDER_INDEPENDENT_VERBS, true).is_none() {
        return false;
    }
    let mut search = 0;
    while let Some(found) = find_ci(&chars, "hermes", search, None) {
        search = found + 1;
        if find_gateway_label(&chars, found, true).is_some() {
            // find_gateway_label enforces the label shape after `hermes`.
            return true;
        }
    }
    false
}

const DATA_SINK_EXECUTABLES: &[&str] = &[
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    "journalctl",
    "sqlite3",
    "psql",
];
const UNSAFE_DATA_ARG_MARKERS: &[&str] = &["`", "$(", "<(", ">(", "\\!"];

fn pipe_to_interpreter(line: &str) -> bool {
    // r"\|\s*&?\s*(?:sudo\s+)?(?:sh|bash|dash|ksh|zsh|xargs|eval|source)\b"
    let chars = chars_of(line);
    let mut search = 0;
    while let Some(pipe) = chars[search..]
        .iter()
        .position(|c| *c == '|')
        .map(|i| i + search)
    {
        search = pipe + 1;
        let mut p = skip_whitespace(&chars, pipe + 1, false);
        if p < chars.len() && chars[p] == '&' {
            p += 1;
        }
        p = skip_whitespace(&chars, p, false);
        if starts_with_ci(&chars, p, "sudo") {
            let after = p + 4;
            let ws = skip_whitespace(&chars, after, false);
            if ws > after {
                p = ws;
            }
        }
        for name in [
            "sh", "bash", "dash", "ksh", "zsh", "xargs", "eval", "source",
        ] {
            if starts_with_ci(&chars, p, name) {
                let end = p + name.len();
                if word_boundary(&chars, end) {
                    return true;
                }
            }
        }
    }
    false
}

fn dot_command_argument(argument: &str) -> bool {
    let mut chars = argument.chars();
    match (chars.next(), chars.next()) {
        (Some('.'), Some(second)) if second.is_ascii_alphabetic() => true,
        _ => false,
    }
}

fn mask_data_sink_arguments(text: &str) -> String {
    let mut lines_out: Vec<String> = Vec::new();
    let mut changed = false;
    let lines = python_splitlines(text);
    let lines: Vec<&str> = if lines.is_empty() { vec![text] } else { lines };
    for line in lines {
        if pipe_to_interpreter(line) {
            lines_out.push(line.to_owned());
            continue;
        }
        let Ok(tokens) = shlex_tokens(line, CONTROL_CHARS) else {
            lines_out.push(line.to_owned());
            continue;
        };
        let segments = split_segments(&tokens, true);
        let mut rebuilt: Vec<String> = Vec::new();
        for segment in segments {
            let Some(index) = command_token_index(&segment) else {
                rebuilt.extend(segment);
                continue;
            };
            let base = executable_name(&segment[index]);
            if DATA_SINK_EXECUTABLES.contains(&base.as_str()) {
                let arguments = &segment[index + 1..];
                let unsafe_arg = arguments.iter().any(|argument| {
                    dot_command_argument(argument)
                        || UNSAFE_DATA_ARG_MARKERS
                            .iter()
                            .any(|marker| argument.contains(marker))
                });
                if !unsafe_arg {
                    changed = true;
                    rebuilt.extend(segment[..index + 1].iter().cloned());
                    for _ in arguments {
                        rebuilt.push("arg".to_owned());
                    }
                    continue;
                }
            }
            rebuilt.extend(segment);
        }
        lines_out.push(rebuilt.join(" "));
    }
    if changed {
        lines_out.join("\n")
    } else {
        text.to_owned()
    }
}

fn lifecycle_command_scan_with_data_exemption(text: &str) -> bool {
    if !contains_gateway_lifecycle_command(text) {
        return false;
    }
    let normalized = collapse_shell_continuations(text);
    contains_gateway_lifecycle_command(&mask_data_sink_arguments(&normalized))
}

fn contains_launchctl_submit_command(command: &str) -> bool {
    for segment in iter_command_segments(command) {
        if let Some(index) = executed_command_index(&segment) {
            if executable_name(&segment[index]) == "launchctl" {
                if let Some(first) = segment.get(index + 1) {
                    let lower = first.to_ascii_lowercase();
                    if lower == "submit" || lower == "bootstrap" {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn direct_lifecycle_scan(command: &str) -> bool {
    if lifecycle_command_scan_with_data_exemption(command) {
        return true;
    }
    contains_launchctl_submit_command(command)
}

// ── Branch E: host-interpreter kill detection ────────────────────────────────────────────────

fn host_interpreter_name() -> String {
    if let Ok(value) = std::env::var("HERMES_HOST_INTERPRETER") {
        if !value.is_empty() {
            return value.to_ascii_lowercase();
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_name()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
        })
        .unwrap_or_else(|| "python3".to_owned())
}

fn is_python_image_regex(name: &str) -> bool {
    let rest = if let Some(rest) = name.strip_prefix("pythonw") {
        rest
    } else if let Some(rest) = name.strip_prefix("python") {
        rest
    } else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let chars: Vec<char> = rest.chars().collect();
    let mut index = 0;
    let mut digits = 0;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
        digits += 1;
    }
    if digits == 0 {
        return false;
    }
    while index < chars.len() && chars[index] == '.' {
        index += 1;
        let mut part = 0;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
            part += 1;
        }
        if part == 0 {
            return false;
        }
    }
    index == chars.len()
}

fn is_interpreter_image(value: &str, substring: bool) -> bool {
    let mut name = value
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_ascii_lowercase();
    if let Some(stripped) = name.strip_suffix(".exe") {
        name = stripped.to_owned();
    }
    if name.is_empty() {
        return false;
    }
    let host = host_interpreter_name();
    let host_base = host.strip_suffix(".exe").unwrap_or(&host);
    if let Some(prefix) = name.strip_suffix('*') {
        let prefix = prefix.trim_end_matches('*');
        return "python".starts_with(prefix) || host.starts_with(prefix);
    }
    if is_python_image_regex(&name) || (!host_base.is_empty() && name == host_base) {
        return true;
    }
    substring && name.chars().count() >= 2 && "python".starts_with(&name)
}

fn is_ere_metachar(ch: char) -> bool {
    ".*+?\\[](){}|".contains(ch)
}

fn ere_wildcard_only(rest: &str) -> bool {
    rest.chars()
        .all(|c| ".*+?$".contains(c) || c.is_whitespace())
}

fn contains_gateway_cmdline_token(core: &str) -> bool {
    let chars = chars_of(core);
    if find_ci(&chars, "hermes_cli", 0, None).is_some() {
        return true;
    }
    let mut search = 0;
    while let Some(found) = find_ci(&chars, "hermes", search, None) {
        search = found + 1;
        if word_boundary(&chars, found) {
            let end = found + "hermes".len();
            if end <= chars.len() && word_boundary(&chars, end) {
                let limit = line_end_from(&chars, end);
                if first_word_after(&chars, "gateway", end, limit).is_some() {
                    return true;
                }
            }
        }
    }
    let mut search = 0;
    while let Some(found) = find_ci(&chars, "gateway", search, None) {
        search = found + 1;
        if word_boundary(&chars, found) {
            let end = found + "gateway".len();
            if end <= chars.len() && word_boundary(&chars, end) {
                let limit = line_end_from(&chars, end);
                if first_word_after(&chars, "hermes", end, limit).is_some() {
                    return true;
                }
            }
        }
    }
    false
}

fn pattern_reaches_host_interpreter(pattern: &str, full_cmdline: bool, exact: bool) -> bool {
    let mut core = pattern
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim_start_matches('^')
        .to_owned();
    if let Some(stripped) = core.strip_suffix('$') {
        core = stripped.to_owned();
    }
    let mut head: String;
    let mut rest: String;
    if full_cmdline {
        if let Some((h, r)) = core.split_once(' ') {
            head = h.to_owned();
            rest = r.to_owned();
        } else {
            head = core.clone();
            rest = String::new();
        }
    } else {
        head = core.clone();
        rest = String::new();
    }
    if !is_interpreter_image(&head, !exact) {
        let head_chars = chars_of(&head);
        if let Some(pos) = head_chars.iter().position(|c| is_ere_metachar(*c)) {
            let tail: String = head_chars[pos..].iter().collect();
            rest = format!("{} {}", tail, rest);
            head = substr(&head_chars, 0, pos);
        }
    }
    if !is_interpreter_image(&head, !exact) {
        return full_cmdline && contains_gateway_cmdline_token(&core);
    }
    rest.trim().is_empty()
        || ere_wildcard_only(&rest)
        || rest.to_ascii_lowercase().contains("hermes")
}

fn killer_value_options(name: &str) -> &'static [&'static str] {
    match name {
        "pkill" | "pgrep" => &[
            "-g",
            "--pgroup",
            "-G",
            "--group",
            "-P",
            "--parent",
            "-s",
            "--session",
            "-t",
            "--terminal",
            "-u",
            "--euid",
            "-U",
            "--uid",
            "-F",
            "--pidfile",
            "--ns",
            "--nslist",
            "-d",
            "--delimiter",
            "--signal",
            "-O",
            "--older",
            "-r",
            "--runstates",
            "--cgroup",
            "-A",
            "--ignore-ancestors",
        ],
        "killall" => &[
            "-s",
            "--signal",
            "-u",
            "--user",
            "-o",
            "--older-than",
            "-y",
            "--younger-than",
            "-n",
            "--ns",
            "-Z",
            "--context",
        ],
        "pidof" => &["-o", "--omit-pid", "-S", "--separator"],
        _ => &[],
    }
}

fn killer_targets_host_interpreter(name: &str, args: &[String]) -> bool {
    match name {
        "pkill" | "pgrep" | "killall" | "pidof" => {
            let has_exact_flag = args
                .iter()
                .any(|t| matches!(t.as_str(), "-r" | "--regexp" | "-x" | "--exact"));
            let exact = name == "pidof" || ((name == "killall") != has_exact_flag);
            let full_cmdline = matches!(name, "pkill" | "pgrep")
                && args.iter().any(|t| t == "-f" || t == "--full");
            let mut operands: Vec<String> = Vec::new();
            let value_options = killer_value_options(name);
            let mut position = 0;
            while position < args.len() {
                let token = &args[position];
                if token == "--" {
                    operands.extend(args[position + 1..].iter().cloned());
                    break;
                }
                if value_options.contains(&token.as_str()) {
                    position += 2;
                    continue;
                }
                if !token.starts_with('-') {
                    operands.push(token.clone());
                }
                position += 1;
            }
            operands
                .iter()
                .any(|op| pattern_reaches_host_interpreter(op, full_cmdline, exact))
        }
        "taskkill" => {
            for position in 0..args.len().saturating_sub(1) {
                let option = args[position]
                    .to_ascii_lowercase()
                    .trim_start_matches(|c| c == '/' || c == '-')
                    .to_owned();
                let value = &args[position + 1];
                if option == "im" && is_interpreter_image(value, false) {
                    return true;
                }
                if option == "fi" {
                    let trimmed = value.trim_start();
                    let chars = chars_of(trimmed);
                    let mut p = 0;
                    if p < chars.len() && (chars[p] == '\'' || chars[p] == '"') {
                        p += 1;
                    }
                    let after_name = p + "imagename".len();
                    if starts_with_ci(&chars, p, "imagename") {
                        let mut q = skip_whitespace(&chars, after_name, true);
                        if q > after_name && starts_with_ci(&chars, q, "eq") {
                            q += 2;
                            let wp = skip_whitespace(&chars, q, true);
                            if wp > q && wp < chars.len() {
                                let end = skip_nonspace(&chars, wp);
                                let capture = substr(&chars, wp, end);
                                if is_interpreter_image(&capture, false) {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            false
        }
        _ => {
            // Stop-Process / Get-Process
            let mut values: Vec<String> = Vec::new();
            for (position, token) in args.iter().enumerate() {
                let (option, inline_value) = match token.split_once(':') {
                    Some((o, v)) => (o, v),
                    None => (token.as_str(), ""),
                };
                let lower = option.to_ascii_lowercase();
                if lower == "-name" || lower == "-processname" || lower == "-n" {
                    if !inline_value.is_empty() {
                        values.push(inline_value.to_owned());
                    } else if position + 1 < args.len() {
                        values.push(args[position + 1].clone());
                    } else {
                        values.push(String::new());
                    }
                } else if name == "get-process"
                    && !token.starts_with('-')
                    && (position == 0 || !args[position - 1].starts_with('-'))
                {
                    values.push(token.clone());
                }
            }
            values.iter().any(|value| {
                value
                    .split(',')
                    .any(|part| is_interpreter_image(part, false))
            })
        }
    }
}

fn segment_names_host_interpreter(tokens: &[String], killers: &[&str]) -> bool {
    let mut candidates: Vec<usize> = Vec::new();
    if let Some(index) = executed_command_index(tokens) {
        candidates.push(index);
    }
    for (i, token) in tokens.iter().enumerate() {
        let lower = executable_name(token).to_ascii_lowercase();
        let name = lower.strip_suffix(".exe").unwrap_or(&lower).to_owned();
        if killers.contains(&name.as_str()) {
            candidates.push(i);
        }
    }
    for position in candidates {
        let lower = executable_name(&tokens[position]).to_ascii_lowercase();
        let name = lower.strip_suffix(".exe").unwrap_or(&lower).to_owned();
        if killers.contains(&name.as_str())
            && killer_targets_host_interpreter(&name, &tokens[position + 1..])
        {
            return true;
        }
    }
    false
}

fn strip_argv_punctuation(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        if matches!(ch, '[' | ']' | ',') {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(ch);
        }
    }
    out
}

fn kill_verb_present(normalized: &str) -> bool {
    let chars = chars_of(normalized);
    for verb in ["kill", "taskkill", "stop-process"] {
        let mut from = 0;
        while let Some(found) = find_ci(&chars, verb, from, None) {
            from = found + 1;
            if word_boundary(&chars, found) && word_boundary(&chars, found + verb.len()) {
                return true;
            }
        }
    }
    false
}

/// Branch E entrypoint: a process killer aimed at the interpreter image hosting the gateway, or a
/// name-derived PID feed into one.
pub fn contains_host_interpreter_kill(text: &str) -> bool {
    let normalized = collapse_shell_continuations(text);
    let kill_verb = kill_verb_present(&normalized);
    const NAME_KILLERS: &[&str] = &["pkill", "killall", "taskkill", "stop-process"];
    const NAME_ENUMERATORS: &[&str] = &["pgrep", "pidof", "get-process"];
    for segment in iter_command_segments(&normalized) {
        let joined = segment.join(" ");
        let stripped = strip_argv_punctuation(&joined);
        let mut token_sets: Vec<Vec<String>> = vec![segment.clone()];
        if stripped != joined {
            token_sets.push(stripped.split_whitespace().map(|s| s.to_owned()).collect());
        }
        for tokens in token_sets {
            if segment_names_host_interpreter(&tokens, NAME_KILLERS) {
                return true;
            }
            if kill_verb && segment_names_host_interpreter(&tokens, NAME_ENUMERATORS) {
                return true;
            }
        }
    }
    false
}

/// Return true if *text* contains a gateway lifecycle command pattern.
pub fn contains_gateway_lifecycle_command(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let text = strip_inert_heredoc_bodies(text, false);
    let normalized = collapse_shell_continuations(&text);
    if gateway_lifecycle_match_span(&normalized).is_some() {
        return true;
    }
    if let Some(named) = profile_flag_lifecycle_named_profile(&normalized) {
        if named_profile_is_current(&named) {
            return true;
        }
    }
    for segment in iter_command_segments(&normalized) {
        let joined = segment.join(" ");
        if !joined.is_empty() && gateway_lifecycle_match_span(&joined).is_some() {
            return true;
        }
        let stripped = strip_argv_punctuation(&joined);
        if stripped != joined && gateway_lifecycle_match_span(&stripped).is_some() {
            return true;
        }
    }
    contains_launchctl_order_independent(&normalized) || contains_host_interpreter_kill(&normalized)
}

/// The command-shaped span `contains_gateway_lifecycle_command` keys on, for rejection text.
pub fn first_gateway_lifecycle_match(text: &str) -> Option<String> {
    let stripped = strip_inert_heredoc_bodies(text, true);
    let normalized = collapse_shell_continuations(&stripped);
    if let Some((_, _, span)) = gateway_lifecycle_match_span(&normalized) {
        return Some(span);
    }
    for segment in iter_command_segments(&normalized) {
        let joined = segment.join(" ");
        for candidate in [joined.clone(), strip_argv_punctuation(&joined)] {
            if let Some((_, _, span)) = gateway_lifecycle_match_span(&candidate) {
                return Some(span);
            }
        }
    }
    None
}

// ── whole-walk budget ────────────────────────────────────────────────────────────────────────

struct LifecycleScanBudget {
    accepted_texts: HashSet<String>,
    body_levels: HashMap<(PathBuf, String), i32>,
    bytes_remaining: usize,
    failed_reads: usize,
    lines_remaining: usize,
    paths_remaining: usize,
    read_texts: HashMap<PathBuf, String>,
    refusal: Option<String>,
    remote_reads_remaining: usize,
    scanned_bodies: HashSet<String>,
    limits: LifecycleScanLimits,
}

impl LifecycleScanBudget {
    fn new(limits: LifecycleScanLimits) -> Self {
        Self {
            accepted_texts: HashSet::new(),
            body_levels: HashMap::new(),
            bytes_remaining: limits.max_bytes,
            failed_reads: 0,
            lines_remaining: limits.max_lines,
            paths_remaining: limits.max_paths,
            read_texts: HashMap::new(),
            refusal: None,
            remote_reads_remaining: limits.max_remote_reads,
            scanned_bodies: HashSet::new(),
            limits,
        }
    }

    fn charge_text(&mut self, text: &str, written_body: bool, rescan: bool) -> bool {
        let mut written_body = written_body;
        if rescan {
            if !self.accepted_texts.contains(text) {
                return false;
            }
            written_body = true;
        }
        if written_body && !self.scanned_bodies.contains(text) {
            self.scanned_bodies.insert(text.to_owned());
            return true;
        }
        // UTF-8 is >= one byte per code point, so the char count is a free lower bound.
        if text.chars().count() > self.bytes_remaining {
            return false;
        }
        let encoded = text.as_bytes().len();
        if encoded > self.bytes_remaining {
            return false;
        }
        let lines = text.matches('\n').count() + 1;
        if lines > self.lines_remaining {
            return false;
        }
        let longest = text
            .split('\n')
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        if longest > self.limits.max_line_bytes {
            return false;
        }
        self.bytes_remaining -= encoded;
        self.lines_remaining -= lines;
        if !written_body {
            self.accepted_texts.insert(text.to_owned());
        }
        true
    }

    fn charge_path(&mut self) -> bool {
        if self.paths_remaining == 0 {
            return false;
        }
        self.paths_remaining -= 1;
        true
    }

    fn charge_remote_read(&mut self) -> bool {
        if self.remote_reads_remaining == 0 {
            return false;
        }
        self.remote_reads_remaining -= 1;
        true
    }
}

fn capped_read_limit(max_bytes: Option<usize>) -> usize {
    match max_bytes {
        None => MAX_REFERENCED_SCRIPT_BYTES,
        Some(limit) => limit.min(MAX_REFERENCED_SCRIPT_BYTES),
    }
}

/// Whether *text* may safely enter an optional tokenizer pass (fresh oracle budget).
pub fn lifecycle_scan_root_within_budget(text: &str) -> bool {
    let mut budget = LifecycleScanBudget::new(LifecycleScanLimits::default());
    budget.charge_text(text, false, false)
}

fn budget_exhausted(budget: &mut LifecycleScanBudget, what: &str, depth: usize) -> bool {
    budget.refusal = Some(format!(
        "the scan budget was exhausted ({what} at depth {depth})"
    ));
    true
}

fn refuse_unreadable(budget: &mut LifecycleScanBudget, _path: &Path, reason: String) -> bool {
    budget.refusal = Some(reason);
    true
}

// ── path handling ─────────────────────────────────────────────────────────────────────────────

fn resolve_lenient(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    resolve_lenient_inner(&absolute, 0)
}

fn resolve_lenient_inner(path: &Path, depth: usize) -> PathBuf {
    const MAX_SYMLINK_HOPS: usize = 40;
    if depth > MAX_SYMLINK_HOPS {
        return normalize_path(path);
    }
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    // `Path.resolve(strict=False)` follows a dangling final/middle symlink too.
    if let Ok(target) = fs::read_link(path) {
        let base = if target.is_absolute() {
            target
        } else {
            match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.join(target),
                _ => target,
            }
        };
        return resolve_lenient_inner(&normalize_path(&base), depth + 1);
    }
    if let Some(name) = path.file_name() {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("/"),
        };
        let resolved_parent = resolve_lenient_inner(parent, depth);
        let joined = resolved_parent.join(name);
        if let Ok(target) = fs::read_link(&joined) {
            let base = if target.is_absolute() {
                target
            } else {
                resolved_parent.join(target)
            };
            return resolve_lenient_inner(&normalize_path(&base), depth + 1);
        }
        return normalize_path(&joined);
    }
    normalize_path(path)
}

const CLOUD_PLACEHOLDER_MARKERS: &[&str] = &["Mobile Documents", "CloudStorage"];

fn is_cloud_placeholder_path(path: &Path) -> bool {
    // `Path.parts`: keep `..` as its own component so `Library/../Mobile Documents` does not
    // collapse into the placeholder pair, and do not absolutize/normalize first.
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            Component::ParentDir => Some("..".to_owned()),
            _ => None,
        })
        .collect();
    for index in 1..parts.len() {
        if parts[index - 1] == "Library"
            && CLOUD_PLACEHOLDER_MARKERS.contains(&parts[index].as_str())
        {
            return true;
        }
    }
    false
}

fn on_cloud_path(path: &Path) -> bool {
    is_cloud_placeholder_path(path) || is_cloud_placeholder_path(&resolve_lenient(path))
}

fn expand_candidate_path(candidate: &str) -> Option<PathBuf> {
    if candidate.is_empty() || candidate.contains('\0') {
        return None;
    }
    expand_user_syntax(candidate).map(PathBuf::from)
}

fn resolved_or_nothing(candidate: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = expand_candidate_path(candidate)?;
    if path.is_absolute() {
        return Some(path);
    }
    let base = match cwd {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().ok()?,
    };
    Some(base.join(path))
}

fn hermes_home_dir() -> Option<PathBuf> {
    process_hermes_home()
}

fn resolve_script_path_in(script_path: &str, hermes_home: Option<&Path>) -> Option<PathBuf> {
    let raw = expand_candidate_path(script_path)?;
    if raw.is_absolute() {
        return Some(raw);
    }
    let home = match hermes_home {
        Some(home) => home.to_path_buf(),
        None => hermes_home_dir()?,
    };
    Some(home.join("scripts").join(raw))
}

fn resolve_script_directory_in(script_path: &str, hermes_home: Option<&Path>) -> Option<PathBuf> {
    let path = resolve_script_path_in(script_path, hermes_home)?;
    if !path.is_absolute() {
        return None;
    }
    path.parent().map(|parent| parent.to_path_buf())
}

fn resolve_script_directory(script_path: &str) -> Option<PathBuf> {
    resolve_script_directory_in(script_path, None)
}

// ── bounded local reader (cron/script_reader.py) ───────────────────────────────────────────────

enum LocalReadOutcome {
    Text(String),
    Skip,
    Unsafe(&'static str),
}

fn has_binary_magic(data: &[u8]) -> bool {
    if data.starts_with(b"#!") {
        return false;
    }
    const MAGICS: &[&[u8]] = &[
        b"\x7fELF",
        b"\xfe\xed\xfa\xce",
        b"\xfe\xed\xfa\xcf",
        b"\xce\xfa\xed\xfe",
        b"\xcf\xfa\xed\xfe",
        b"\xca\xfe\xba\xbe",
        b"MZ",
        b"!<arch>",
        b"\x1f\x8b",
        b"PK\x03\x04",
    ];
    MAGICS.iter().any(|magic| data.starts_with(magic))
}

fn sqlite_main_key(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    if let Some(base) = raw
        .strip_suffix("-wal")
        .or_else(|| raw.strip_suffix("-shm"))
    {
        PathBuf::from(base)
    } else {
        path.to_path_buf()
    }
}

fn has_live_connection(path: &Path) -> bool {
    // The oracle tracks live sqlite connections in a process registry. Rust has no such global
    // registry, so inspect this process's open descriptors (Linux) for the database or a sidecar.
    let wanted = normalize_path(&sqlite_main_key(path));
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target
            .to_string_lossy()
            .trim_end_matches(" (deleted)")
            .to_owned();
        let normalized = normalize_path(&sqlite_main_key(Path::new(&target)));
        if normalized == wanted {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn open_read_nonblocking(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // No libc dependency: O_NONBLOCK is stable per target. A FIFO swapped in after the metadata
    // check must not block the guard's read.
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: i32 = 0x0004;
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    const O_NONBLOCK: i32 = 0;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_read_nonblocking(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

fn read_local_script(path: &Path, byte_limit: usize) -> LocalReadOutcome {
    if on_cloud_path(path) {
        return LocalReadOutcome::Unsafe("cloud");
    }
    // Mirror script_reader.py: only a pre-open directory shortcut; the opened descriptor's
    // fstat is authoritative (the path can change between stat and open).
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.is_dir() {
            return LocalReadOutcome::Skip;
        }
    }
    let mut file = match open_read_nonblocking(path) {
        Ok(file) => file,
        Err(_) => return LocalReadOutcome::Skip,
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => return LocalReadOutcome::Skip,
    };
    if metadata.is_dir() {
        return LocalReadOutcome::Skip;
    }
    if !metadata.is_file() {
        return LocalReadOutcome::Unsafe("special");
    }
    let mut data = Vec::new();
    let mut sniff = [0u8; 4096];
    match file.read(&mut sniff) {
        Ok(read) => data.extend_from_slice(&sniff[..read]),
        Err(_) => return LocalReadOutcome::Skip,
    }
    if has_binary_magic(&data) {
        return LocalReadOutcome::Skip;
    }
    let limit = byte_limit as u64;
    if metadata.len() > limit {
        return LocalReadOutcome::Unsafe("size");
    }
    let mut chunk = vec![0u8; 64 * 1024];
    while (data.len() as u64) <= limit {
        let want = (limit + 1)
            .saturating_sub(data.len() as u64)
            .min(chunk.len() as u64) as usize;
        if want == 0 {
            break;
        }
        match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(read) => data.extend_from_slice(&chunk[..read]),
            Err(_) => return LocalReadOutcome::Skip,
        }
    }
    if has_binary_magic(&data) {
        return LocalReadOutcome::Skip;
    }
    if (data.len() as u64) > limit {
        return LocalReadOutcome::Unsafe("size");
    }
    data.retain(|byte| *byte != 0);
    LocalReadOutcome::Text(String::from_utf8_lossy(&data).into_owned())
}

fn reader_reason(code: &str) -> Option<&'static str> {
    match code {
        "size" => Some(READER_SIZE_REASON),
        "special" => Some(READER_SPECIAL_REASON),
        "cloud" => Some(READER_CLOUD_REASON),
        _ => None,
    }
}

fn is_not_a_directory_error(error: &std::io::Error) -> bool {
    // `ErrorKind::NotADirectory` is newer than the crate's MSRV; match the raw OS error.
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    #[cfg(unix)]
    {
        code == 20 // ENOTDIR
    }
    #[cfg(windows)]
    {
        code == 3 || code == 267 // ERROR_PATH_NOT_FOUND / ERROR_DIRECTORY
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = code;
        false
    }
}

fn read_referenced_script_checked(
    path: &Path,
    max_bytes: Option<usize>,
) -> (Option<String>, bool, Option<String>) {
    if path.as_os_str().to_string_lossy().contains('\0') {
        return (None, false, None);
    }
    if on_cloud_path(path) {
        return (
            None,
            true,
            Some(format!("`{}` {READER_CLOUD_REASON}", path.display())),
        );
    }
    if has_live_connection(path) {
        return (
            None,
            true,
            Some(format!(
                "`{}` is a SQLite database open in this gateway process",
                path.display()
            )),
        );
    }
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return (None, false, None);
            }
        }
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound {
                return (None, false, None);
            }
            if is_not_a_directory_error(&error) {
                return (None, false, None);
            }
            // Let the reader try; metadata and open can differ.
        }
    }
    let limit = capped_read_limit(max_bytes);
    match read_local_script(path, limit) {
        LocalReadOutcome::Text(text) => (Some(text), false, None),
        LocalReadOutcome::Skip => (None, false, None),
        LocalReadOutcome::Unsafe(code) => {
            let reason = reader_reason(code).unwrap_or(READER_SIZE_REASON);
            (None, true, Some(format!("`{}` {reason}", path.display())))
        }
    }
}

fn sanitize_remote_script_text(
    text: Option<String>,
    max_bytes: Option<usize>,
) -> (Option<String>, bool) {
    let Some(text) = text else {
        return (None, false);
    };
    if text.is_empty() || text.contains('\0') {
        return (None, false);
    }
    let byte_limit = capped_read_limit(max_bytes);
    if text.chars().count() > byte_limit {
        return (None, true);
    }
    if text.as_bytes().len() > byte_limit {
        return (None, true);
    }
    (Some(text), false)
}

fn read_script_for_scanning_in(
    script_path: &str,
    hermes_home: Option<&Path>,
) -> (String, Option<String>) {
    let Some(resolved) = resolve_script_path_in(script_path, hermes_home) else {
        return (String::new(), None);
    };
    let (text, unsafe_read, reason) = read_referenced_script_checked(&resolved, None);
    if unsafe_read {
        return (String::new(), reason);
    }
    (text.unwrap_or_default(), None)
}

// ── referenced-script discovery ───────────────────────────────────────────────────────────────

fn iter_option_values(segment: &[String], start: usize, option: &str) -> Vec<String> {
    let prefix = format!("{option}=");
    let mut values = Vec::new();
    for position in (start + 1)..segment.len() {
        let token = &segment[position];
        if token == option && position + 1 < segment.len() {
            values.push(segment[position + 1].clone());
        } else if let Some(rest) = token.strip_prefix(&prefix) {
            values.push(rest.to_owned());
        }
    }
    values
}

const SHELL_EXECUTABLES: &[&str] = &["sh", "bash", "dash", "ksh", "zsh"];
const SHELL_OPTIONS_WITH_VALUES: &[&str] = &["-O", "+O", "-o", "+o"];
const SHELL_COMMAND_FLAGS: &[&str] = &["-c", "--command"];

fn references_at(segment: &[String], index: usize, cwd: Option<&Path>) -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    if index >= segment.len() {
        return out;
    }
    let executable = &segment[index];
    let name = executable_name(executable);
    if name == "." || name == "source" {
        if let Some(next) = segment.get(index + 1) {
            if let Some(path) = resolved_or_nothing(next, cwd) {
                out.push((path, true));
            }
        }
        return out;
    }
    if SHELL_EXECUTABLES.contains(&name.as_str()) {
        let arguments = &segment[index + 1..];
        let mut arg_index = 0usize;
        while arg_index < arguments.len() {
            let argument = &arguments[arg_index];
            if argument == "--" {
                arg_index += 1;
                break;
            }
            if SHELL_COMMAND_FLAGS.contains(&argument.as_str()) {
                break;
            }
            if SHELL_OPTIONS_WITH_VALUES.contains(&argument.as_str()) {
                arg_index += 2;
                continue;
            }
            if argument.starts_with('-') {
                arg_index += 1;
                continue;
            }
            break;
        }
        if arg_index < arguments.len()
            && !SHELL_COMMAND_FLAGS.contains(&arguments[arg_index].as_str())
        {
            if let Some(path) = resolved_or_nothing(&arguments[arg_index], cwd) {
                out.push((path, true));
            }
        }
        return out;
    }
    if !executable.trim_matches('/').is_empty()
        && (executable.contains('/')
            || executable.ends_with(".sh")
            || executable.ends_with(".bash")
            || executable.ends_with(".zsh"))
    {
        if let Some(path) = resolved_or_nothing(executable, cwd) {
            out.push((path, false));
        }
    }
    out
}

fn iter_referenced_shell_scripts(command: &str, cwd: Option<&Path>) -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    for segment in iter_command_segments(command) {
        let Some(index) = command_token_index(&segment) else {
            continue;
        };
        out.extend(references_at(&segment, index, cwd));
        let peeled = peel_transparent_prefixes(&segment, index);
        if peeled != index {
            out.extend(references_at(&segment, peeled, cwd));
        }
    }
    out
}

fn iter_shell_command_payloads(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for segment in iter_command_segments(command) {
        let Some(index) = command_token_index(&segment) else {
            continue;
        };
        let original_name = executable_name(&segment[index]);
        let options: &[&str] = match original_name.as_str() {
            "env" => &["-S", "--split-string"],
            "su" | "runuser" => &["-c", "--command"],
            _ => &[],
        };
        for option in options {
            out.extend(iter_option_values(&segment, index, option));
        }
        let Some(executed) = executed_command_index(&segment) else {
            continue;
        };
        if !SHELL_EXECUTABLES.contains(&executable_name(&segment[executed]).as_str()) {
            continue;
        }
        let arguments = &segment[executed + 1..];
        for arg_index in 0..arguments.len().saturating_sub(1) {
            if SHELL_COMMAND_FLAGS.contains(&arguments[arg_index].as_str()) {
                out.push(arguments[arg_index + 1].clone());
                break;
            }
        }
    }
    out
}

// ── interpreter and soft-reference semantics ──────────────────────────────────────────────────

const ENV_OPTIONS_WITH_VALUES: &[&str] = &["-u", "--unset", "-C", "--chdir"];
const ENV_FLAGS: &[&str] = &[
    "-",
    "-i",
    "--ignore-environment",
    "-0",
    "--null",
    "-S",
    "--split-string",
    "-v",
    "--debug",
];

fn is_non_shell_interpreter(name: &str) -> bool {
    if name == "node"
        || name == "nodejs"
        || name == "deno"
        || name == "bun"
        || name == "tsx"
        || name == "ts-node"
    {
        return true;
    }
    for prefix in ["python", "pypy"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if rest.chars().all(|c| c.is_ascii_digit() || c == '.') {
                return true;
            }
        }
    }
    false
}

fn env_interpreter(words: &[String]) -> String {
    let mut index = 0usize;
    while index < words.len() {
        let word = &words[index];
        if ENV_OPTIONS_WITH_VALUES.contains(&word.as_str()) {
            index += 2;
            continue;
        } else if word.starts_with('-') {
            if !ENV_FLAGS.contains(&word.as_str()) {
                return String::new();
            }
        } else if !word.contains('=') {
            return executable_name(word);
        }
        index += 1;
    }
    String::new()
}

fn interpreter_is_shell(script_text: &str) -> bool {
    if !script_text.starts_with("#!") {
        return true;
    }
    let first_line = script_text[2..].split('\n').next().unwrap_or("");
    let words: Vec<String> = first_line
        .split_whitespace()
        .map(|s| s.to_owned())
        .collect();
    let mut interpreter = words
        .first()
        .map(|word| executable_name(word))
        .unwrap_or_default();
    if interpreter == "env" {
        interpreter = env_interpreter(&words[1..]);
    }
    !is_non_shell_interpreter(&interpreter)
}

const SHELL_SUFFIXES: &[&str] = &[".sh", ".bash", ".zsh", ".ksh"];
const NON_SHELL_SUFFIXES: &[&str] = &[
    ".js", ".mjs", ".cjs", ".jsx", ".ts", ".mts", ".cts", ".tsx", ".json", ".map", ".py", ".pyi",
    ".pyw",
];

fn path_suffix_lower(path: &Path) -> String {
    path.extension()
        .filter(|ext| !ext.is_empty())
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn soft_target_is_shell(path: &Path, text: &str, written: bool) -> bool {
    if text.starts_with("#!") {
        return interpreter_is_shell(text);
    }
    let suffix = path_suffix_lower(path);
    if SHELL_SUFFIXES.contains(&suffix.as_str()) || (written && suffix.is_empty()) {
        return true;
    }
    if NON_SHELL_SUFFIXES.contains(&suffix.as_str()) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn heredoc_write_targets(unit: &str) -> Vec<String> {
    let Ok(tokens) = shlex_tokens(unit, ";&|()<>") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for segment in split_segments(&tokens, false) {
        let Some(index) = executed_command_index(&segment) else {
            continue;
        };
        let name = executable_name(&segment[index]);
        if name != "cat" && name != "tee" {
            continue;
        }
        let mut operator: Option<String> = None;
        for token in &segment[index + 1..] {
            if let Some(op) = operator.take() {
                if matches!(op.as_str(), ">" | ">>" | ">|" | "&>" | "&>>") {
                    out.push(token.clone());
                }
                continue;
            }
            if token.chars().all(|ch| "<>|&".contains(ch)) {
                operator = Some(token.clone());
            } else if name == "tee" && !token.starts_with('-') {
                out.push(token.clone());
            }
        }
    }
    out
}

fn collect_heredoc_written_scripts(
    command: &str,
    cwd: Option<&Path>,
    written: &mut HashMap<PathBuf, Vec<String>>,
) {
    for (unit, body) in iter_heredoc_bodies(command) {
        for target in heredoc_write_targets(&unit) {
            if let Some(path) = resolved_or_nothing(&target, cwd) {
                let resolved = resolve_lenient(&path);
                let bodies = written.entry(resolved).or_default();
                if !bodies.contains(&body) {
                    bodies.push(body.clone());
                }
            }
        }
    }
}

fn walk_candidates(
    command: &str,
    walk_command: &str,
    cwd: Option<&Path>,
    executed: bool,
    soft: bool,
) -> Vec<(PathBuf, bool, bool, bool)> {
    let mut candidates: Vec<(PathBuf, bool, bool, bool)> =
        iter_referenced_shell_scripts(walk_command, cwd)
            .into_iter()
            .map(|(path, by_shell)| (path, executed, by_shell, soft))
            .collect();
    if walk_command != command {
        candidates.extend(
            iter_referenced_shell_scripts(command, cwd)
                .into_iter()
                .map(|(path, by_shell)| (path, false, by_shell, false)),
        );
    }
    candidates
}

const CHECKED_AS_MENTION: i32 = 0;
const CHECKED_AS_SOFT: i32 = 1;
const CHECKED_AS_RUN: i32 = 2;
const CHECKED_AS_SHELL: i32 = 3;

fn claim_visit(visited: &mut HashMap<PathBuf, i32>, key: PathBuf, need: i32) -> bool {
    if visited.get(&key).copied().unwrap_or(-1) >= need {
        return false;
    }
    visited.insert(key, need);
    true
}

// ── literal gateway-PID kills (Branch F) ──────────────────────────────────────────────────────

fn redirect_match_end(token: &str) -> Option<usize> {
    let bytes = token.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    for op in ["<<<", "<<-", "<<", "<>", ">>", ">|", "<", ">"] {
        if token[index..].starts_with(op) {
            return Some(index + op.len());
        }
    }
    None
}

const PID_SCAN_SYNTAX_PREFIXES: &[&str] = &[
    "then", "do", "else", "elif", "if", "while", "until", "!", "{", "time",
];
const KILL_LISTING_OPTIONS: &[&str] = &["-l", "-L", "--list", "--table"];
const KILL_SIGNAL_VALUE_OPTIONS: &[&str] = &["-s", "-n", "--signal"];

fn nonlethal_signal_specs() -> Vec<String> {
    let mut specs = vec!["0".to_owned()];
    #[cfg(unix)]
    {
        specs.push("USR2".to_owned());
        let sig = if cfg!(target_os = "macos") { 31 } else { 12 };
        specs.push(sig.to_string());
    }
    specs
}

fn is_nonlethal_signal(spec: &str) -> bool {
    let upper = spec.to_ascii_uppercase();
    let stripped = upper
        .strip_prefix("SIG")
        .unwrap_or(upper.as_str())
        .to_owned();
    nonlethal_signal_specs()
        .iter()
        .any(|item| item == &stripped)
}

fn is_nonlethal_signal_option(arg: &str) -> bool {
    if !arg.starts_with('-') {
        return false;
    }
    let after_long = arg.strip_prefix("--signal=").unwrap_or(arg);
    let trimmed = after_long.trim_start_matches('-');
    if is_nonlethal_signal(trimmed) {
        return true;
    }
    if let Some(rest) = arg.strip_prefix("-s").or_else(|| arg.strip_prefix("-n")) {
        return is_nonlethal_signal(rest);
    }
    false
}

fn is_pid_operand(token: &str, pid: u32, group: bool) -> bool {
    let stripped = if token.starts_with('+') || (group && token.starts_with('-')) {
        &token[1..]
    } else {
        token
    };
    stripped.is_ascii()
        && stripped.chars().all(|ch| ch.is_ascii_digit())
        && stripped.trim_start_matches('0') == pid.to_string()
}

fn kill_targets_pid(args: &[String], pid: u32) -> bool {
    let mut position = 0usize;
    let mut signal_given = false;
    while position < args.len() {
        let arg = &args[position];
        if arg == "--" {
            return args[position + 1..]
                .iter()
                .any(|token| is_pid_operand(token, pid, true));
        }
        if KILL_LISTING_OPTIONS.contains(&arg.as_str())
            || (!signal_given && is_nonlethal_signal_option(arg))
        {
            return false;
        }
        if KILL_SIGNAL_VALUE_OPTIONS.contains(&arg.as_str()) {
            let next = args.get(position + 1).map(|s| s.as_str()).unwrap_or("");
            if is_nonlethal_signal(next) {
                return false;
            }
            signal_given = true;
            position += 2;
            continue;
        }
        if is_pid_operand(arg, pid, signal_given) {
            return true;
        }
        if let Some(end) = redirect_match_end(arg) {
            position += if end == arg.len() { 2 } else { 1 };
            continue;
        }
        if !arg.starts_with('-') {
            return args[position + 1..]
                .iter()
                .any(|token| is_pid_operand(token, pid, true));
        }
        signal_given = true;
        position += 1;
    }
    false
}

const STOP_PROCESS_VALUE_PARAMS: &[&str] = &["-id", "-name", "-n", "-processname", "-inputobject"];
const WHATIF_SWITCHES: &[&str] = &["-whatif", "-wi", "-whatif:$true", "-wi:$true"];
const STOP_PROCESS_SWITCHES: &[&str] = &[
    "-whatif",
    "-wi",
    "-whatif:$true",
    "-wi:$true",
    "-force",
    "-passthru",
    "-confirm",
    "-cf",
    "-verbose",
    "-vb",
    "-debug",
    "-db",
];

fn preview_words(command: &str) -> Option<Vec<(String, bool)>> {
    let mut words: Vec<(String, bool)> = Vec::new();
    let mut current = String::new();
    let mut quote = '\0';
    let mut quoted = false;
    for ch in command.chars() {
        if quote != '\0' || !matches!(ch, ' ' | '\t') {
            if quote == '\0' && matches!(ch, '\'' | '"') {
                quote = ch;
                quoted = true;
            } else if ch == quote {
                quote = '\0';
            }
            current.push(ch);
        } else if !current.is_empty() {
            words.push((std::mem::take(&mut current), quoted));
            quoted = false;
        }
    }
    if quote != '\0' {
        return None;
    }
    if !current.is_empty() {
        words.push((current, quoted));
    }
    Some(words)
}

fn contains_whatif_bound(word: &str) -> bool {
    let lower: Vec<char> = word.to_ascii_lowercase().chars().collect();
    let mut i = 0usize;
    while i < lower.len() {
        if lower[i] == '-' {
            let rest: String = lower[i + 1..].iter().collect();
            if rest.starts_with("wi:") {
                return true;
            }
            if rest.starts_with("wh") {
                let mut j = i + 3;
                while j < lower.len() && lower[j].is_ascii_lowercase() {
                    j += 1;
                }
                if j < lower.len() && lower[j] == ':' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn contains_whatif_disqualifier(word: &str) -> bool {
    for ch in word.chars() {
        if ch.is_whitespace() && ch != ' ' && ch != '\t' {
            return true;
        }
        if matches!(
            ch,
            ';' | '|'
                | '&'
                | '{'
                | '}'
                | '('
                | ')'
                | '@'
                | '$'
                | '#'
                | '`'
                | ','
                | '%'
                | '\\'
                | '<'
                | '>'
        ) {
            return true;
        }
        if ('\u{2010}'..='\u{201f}').contains(&ch) {
            return true;
        }
    }
    let lower = word.to_ascii_lowercase();
    word.contains("--") || lower.contains("powershell") || lower.contains("pwsh")
}

fn is_stop_process_whatif_preview(command: &str) -> bool {
    let Some(words) = preview_words(command) else {
        return false;
    };
    let Some((first, first_quoted)) = words.first() else {
        return false;
    };
    if *first_quoted {
        return false;
    }
    let first_lower = first.to_ascii_lowercase();
    if !matches!(first_lower.as_str(), "stop-process" | "spps" | "kill") {
        return false;
    }
    for (word, _) in &words {
        if WHATIF_SWITCHES.contains(&word.to_ascii_lowercase().as_str()) {
            continue;
        }
        if contains_whatif_bound(word) || contains_whatif_disqualifier(word) {
            return false;
        }
    }
    for pair in words.windows(2) {
        let previous = pair[0].0.to_ascii_lowercase();
        let (word, quoted) = &pair[1];
        let after_value_param = previous.starts_with('-')
            && (previous.ends_with(':')
                || (!previous.contains(':')
                    && !STOP_PROCESS_SWITCHES.contains(&previous.as_str())));
        if !quoted
            && WHATIF_SWITCHES.contains(&word.to_ascii_lowercase().as_str())
            && !after_value_param
        {
            return true;
        }
    }
    false
}

fn collapse_comma_lists(args: &[String]) -> Vec<String> {
    let joined = args.join(" ");
    let mut out = String::new();
    let mut pending_space = false;
    for ch in joined.chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else if ch == ',' {
            while out.ends_with(' ') || out.ends_with('\t') {
                out.pop();
            }
            out.push(',');
            pending_space = false;
        } else {
            if pending_space && !out.is_empty() && !out.ends_with(',') {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out.split_whitespace().map(|s| s.to_owned()).collect()
}

fn windows_killer_targets_pid(name: &str, args: &[String], pid: u32, whatif_preview: bool) -> bool {
    let args = collapse_comma_lists(args);
    let lowered: Vec<String> = args.iter().map(|arg| arg.to_ascii_lowercase()).collect();
    if name == "stop-process" && whatif_preview {
        return false;
    }
    if name == "taskkill" && lowered.iter().any(|arg| arg == "/s") {
        return false;
    }
    let flags: &[&str] = if name == "taskkill" {
        &["/pid", "-pid"]
    } else {
        &["-id"]
    };
    let mut values: Vec<String> = Vec::new();
    let mut position = 0usize;
    while position < args.len() {
        let lowered_token = &lowered[position];
        let (flag, colon, inline) = match lowered_token.split_once(':') {
            Some((flag, inline)) => (flag, true, inline),
            None => (lowered_token.as_str(), false, ""),
        };
        if flags.contains(&flag) {
            if colon {
                values.push(inline.to_owned());
            } else {
                values.push(args.get(position + 1).cloned().unwrap_or_default());
            }
        } else if name == "stop-process" && !lowered_token.starts_with('-') {
            values.push(args[position].clone());
        }
        if name == "stop-process" && STOP_PROCESS_VALUE_PARAMS.contains(&flag) && !colon {
            position += 1;
        }
        position += 1;
    }
    values
        .iter()
        .flat_map(|value| value.split(','))
        .any(|part| is_pid_operand(part, pid, false))
}

fn string_runner_payload(name: &str, args: &[String]) -> Option<String> {
    match name {
        "eval" => Some(args.join(" ")),
        "powershell" | "pwsh" => {
            let lowered: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
            lowered
                .iter()
                .position(|arg| arg == "-c" || arg == "-command")
                .map(|i| args[i + 1..].join(" "))
        }
        "cmd" => {
            let lowered: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
            lowered
                .iter()
                .position(|arg| arg == "/c" || arg == "/k")
                .map(|i| args[i + 1..].join(" "))
        }
        _ => None,
    }
}

fn pid_scan_substitutions(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '`' {
            if let Some(close) = (index + 1..chars.len()).find(|&j| chars[j] == '`') {
                out.push(chars[index + 1..close].iter().collect());
                index = close + 1;
                continue;
            }
        } else if chars[index] == '$' && chars.get(index + 1) == Some(&'(') {
            // Matches `\$\(([^()]*)\)`: a nested '(' invalidates this opener, not a later ')'.
            let mut cursor = index + 2;
            while cursor < chars.len() && chars[cursor] != ')' && chars[cursor] != '(' {
                cursor += 1;
            }
            if cursor < chars.len() && chars[cursor] == ')' {
                out.push(chars[index + 2..cursor].iter().collect());
                index = cursor + 1;
                continue;
            }
        }
        index += 1;
    }
    out
}

fn targets_gateway_pid_default(command: &str, pid: u32, depth: usize) -> bool {
    let mut rescan = |text: &str| targets_gateway_pid_default(text, pid, depth + 1);
    targets_gateway_pid_impl(command, pid, depth, &mut rescan)
}

fn targets_gateway_pid_impl(
    command: &str,
    pid: u32,
    depth: usize,
    rescan: &mut dyn FnMut(&str) -> bool,
) -> bool {
    let whatif_preview = depth == 0 && is_stop_process_whatif_preview(command);
    let stripped = strip_inert_heredoc_bodies(command, true);
    if depth < MAX_REFERENCED_SCRIPT_DEPTH {
        for body in pid_scan_substitutions(&stripped) {
            // The oracle rescans substitution bodies with the PID check alone, not the full walk:
            // a full walk would fail closed on an inert quoted '$(bash /dev/null)'.
            if targets_gateway_pid_default(&body, pid, depth + 1) {
                return true;
            }
        }
    }
    for segment in iter_command_segments(&stripped) {
        let mut offset = 0usize;
        while offset < segment.len() {
            let token = &segment[offset];
            if PID_SCAN_SYNTAX_PREFIXES.contains(&token.as_str()) {
                if token == "time" && segment.get(offset + 1).map(|s| s.as_str()) == Some("-p") {
                    offset += 2;
                } else {
                    offset += 1;
                }
            } else if let Some(end) = redirect_match_end(token) {
                if end == token.len() {
                    offset += 2;
                } else {
                    offset += 1;
                }
            } else {
                break;
            }
        }
        if offset >= segment.len() {
            continue;
        }
        let segment = &segment[offset..];
        let Some(index) = executed_command_index(segment) else {
            continue;
        };
        let mut name = executable_name(&segment[index]).to_ascii_lowercase();
        if let Some(stripped_name) = name.strip_suffix(".exe") {
            name = stripped_name.to_owned();
        }
        if name == "spps" {
            name = "stop-process".to_owned();
        }
        let args = &segment[index + 1..];
        if name == "kill" && kill_targets_pid(args, pid) {
            return true;
        }
        if (name == "taskkill" || name == "stop-process")
            && windows_killer_targets_pid(&name, args, pid, whatif_preview)
        {
            return true;
        }
        if matches!(name.as_str(), "eval" | "powershell" | "pwsh" | "cmd")
            && depth < MAX_REFERENCED_SCRIPT_DEPTH
        {
            if let Some(payload) = string_runner_payload(&name, args) {
                if !payload.is_empty() && rescan(&payload) {
                    return true;
                }
            }
        }
    }
    false
}

// ── recursive referenced-script walk ─────────────────────────────────────────────────────────

struct WalkState<'a> {
    budget: LifecycleScanBudget,
    visited: HashMap<PathBuf, i32>,
    written: HashMap<PathBuf, Vec<String>>,
    read_remote_script: Option<&'a dyn Fn(&str) -> Option<String>>,
    gateway_pid: Option<u32>,
}

impl<'a> WalkState<'a> {
    fn pending_written_bodies(&mut self, resolved: &Path, need: i32) -> Vec<String> {
        let bodies = self.written.get(resolved).cloned().unwrap_or_default();
        let mut pending = Vec::new();
        for body in bodies {
            let key = (resolved.to_path_buf(), body.clone());
            let covered = self.budget.body_levels.get(&key).copied().unwrap_or(-1) >= need;
            if !covered {
                self.budget.body_levels.insert(key, need);
                pending.push(body);
            }
        }
        pending
    }

    fn read_walk_candidate(
        &mut self,
        script_path: &Path,
        candidate_executed: bool,
        depth: usize,
    ) -> (Option<String>, Option<bool>) {
        if !self.budget.charge_path() {
            if candidate_executed {
                return (
                    None,
                    Some(budget_exhausted(&mut self.budget, "paths", depth)),
                );
            }
            return (None, Some(false));
        }
        let failed_before = self.budget.failed_reads;
        let read_cap = self
            .budget
            .bytes_remaining
            .min(self.budget.limits.max_referenced_script_bytes);
        let (script_text, unsafe_read, reason) =
            read_referenced_script_checked(script_path, Some(read_cap));
        if unsafe_read {
            let refusal_applies = candidate_executed || self.budget.failed_reads > failed_before;
            if refusal_applies {
                let reason = reason
                    .unwrap_or_else(|| format!("`{}` could not be read", script_path.display()));
                let verdict = refuse_unreadable(&mut self.budget, script_path, reason);
                return (None, Some(verdict));
            }
            return (None, None);
        }
        if script_text.is_none() {
            if let Some(callback) = self.read_remote_script {
                if !self.budget.charge_remote_read() {
                    if candidate_executed {
                        return (
                            None,
                            Some(budget_exhausted(&mut self.budget, "remote reads", depth)),
                        );
                    }
                    return (None, Some(false));
                }
                let path_text = script_path.to_string_lossy().into_owned();
                let remote = callback(&path_text);
                let remote_cap = self
                    .budget
                    .bytes_remaining
                    .min(self.budget.limits.max_referenced_script_bytes);
                let (text, remote_unsafe) = sanitize_remote_script_text(remote, Some(remote_cap));
                if remote_unsafe {
                    if candidate_executed {
                        let reason = format!(
                            "`{}` read from the backend exceeds the scan cap ({} bytes) or the remaining walk budget",
                            script_path.display(),
                            MAX_REFERENCED_SCRIPT_BYTES
                        );
                        let verdict = refuse_unreadable(&mut self.budget, script_path, reason);
                        return (None, Some(verdict));
                    }
                    return (None, None);
                }
                return (text, None);
            }
        }
        (script_text, None)
    }

    fn scan_written_bodies(
        &mut self,
        bodies: &[String],
        cwd: Option<&Path>,
        executed: bool,
        depth: usize,
    ) -> bool {
        let mut unique: Vec<String> = Vec::new();
        for body in bodies {
            if !body.is_empty() && !unique.contains(body) {
                unique.push(body.clone());
            }
        }
        for body in &unique {
            if self.contains_unsafe(body, cwd, depth + 1, executed, false, false, false) {
                return true;
            }
        }
        if unique.len() > 1 {
            let joined = unique.concat();
            if self.contains_unsafe(&joined, cwd, depth + 1, executed, true, false, false) {
                return true;
            }
        }
        false
    }

    fn contains_unsafe(
        &mut self,
        command: &str,
        cwd: Option<&Path>,
        depth: usize,
        executed: bool,
        charge: bool,
        soft_refs: bool,
        rescan: bool,
    ) -> bool {
        if !self.budget.charge_text(command, !charge, rescan) {
            if executed {
                return budget_exhausted(&mut self.budget, "text", depth);
            }
            return false;
        }
        collect_heredoc_written_scripts(command, cwd, &mut self.written);

        if direct_lifecycle_scan(command) {
            return true;
        }
        if executed {
            if let Some(pid) = self.gateway_pid {
                if targets_gateway_pid_impl(command, pid, depth, &mut |text| {
                    self.contains_unsafe(text, cwd, depth + 1, true, true, false, false)
                }) {
                    return true;
                }
            }
        }
        if depth >= self.budget.limits.max_depth {
            return executed;
        }

        // Lenient masked view: separates executed from mentioned path candidates.
        let walk_command = strip_inert_heredoc_bodies(command, true);

        for payload in iter_shell_command_payloads(&walk_command) {
            if self.contains_unsafe(&payload, cwd, depth + 1, executed, true, false, false) {
                return true;
            }
        }

        let candidates = walk_candidates(
            command,
            &walk_command,
            cwd,
            executed && !soft_refs,
            soft_refs,
        );
        for (script_path, candidate_executed, by_shell, soft) in candidates {
            let resolved = resolve_lenient(&script_path);
            let body_run = candidate_executed
                || (soft
                    && self
                        .written
                        .get(&resolved)
                        .map(|bodies| {
                            bodies
                                .iter()
                                .any(|body| soft_target_is_shell(&resolved, body, true))
                        })
                        .unwrap_or(false));
            let bodies = self.pending_written_bodies(&resolved, if body_run { 1 } else { 0 });
            if self.scan_written_bodies(&bodies, cwd, body_run, depth) {
                return true;
            }
            // Do not touch a FileProvider path even to discover whether the file is hydrated.
            if on_cloud_path(&script_path) {
                if candidate_executed {
                    let reason = format!("`{}` {READER_CLOUD_REASON}", script_path.display());
                    return refuse_unreadable(&mut self.budget, &script_path, reason);
                }
                continue;
            }
            let need = if candidate_executed {
                if by_shell {
                    CHECKED_AS_SHELL
                } else {
                    CHECKED_AS_RUN
                }
            } else if soft {
                CHECKED_AS_SOFT
            } else {
                CHECKED_AS_MENTION
            };
            if !claim_visit(&mut self.visited, resolved.clone(), need) {
                continue;
            }
            let cached = self.budget.read_texts.get(&resolved).cloned();
            let rescan = cached.is_some();
            let script_text = match cached {
                Some(text) => text,
                None => {
                    let (text, stop) =
                        self.read_walk_candidate(&script_path, candidate_executed, depth);
                    if let Some(stop_verdict) = stop {
                        if stop_verdict {
                            return true;
                        }
                        break;
                    }
                    let Some(text) = text else {
                        continue;
                    };
                    if text.is_empty() {
                        continue;
                    }
                    self.budget
                        .read_texts
                        .insert(resolved.clone(), text.clone());
                    text
                }
            };
            let as_shell = if by_shell {
                true
            } else if soft {
                soft_target_is_shell(&resolved, &script_text, false)
            } else {
                interpreter_is_shell(&script_text)
            };
            let run = candidate_executed || (soft && as_shell);
            if run && as_shell {
                self.visited.insert(resolved.clone(), CHECKED_AS_SHELL);
            }
            let next_dir = resolve_script_directory(&resolved.to_string_lossy())
                .or_else(|| cwd.map(|path| path.to_path_buf()));
            let child_soft_refs = (candidate_executed || soft) && !as_shell;
            if self.contains_unsafe(
                &script_text,
                next_dir.as_deref(),
                depth + 1,
                run,
                true,
                child_soft_refs,
                rescan,
            ) {
                return true;
            }
        }
        false
    }
}

// ── public walk / cron guard APIs ─────────────────────────────────────────────────────────────

/// Scan *command* (lenient masked heredoc view, recursive script walk). Returns `(unsafe, refusal)`.
pub fn scan_gateway_lifecycle(command: &str) -> (bool, Option<String>) {
    scan_gateway_lifecycle_with(command, None, None, None, LifecycleScanLimits::default())
}

/// Full walk with explicit cwd, optional remote reader callback, gateway PID and tunable limits.
pub fn scan_gateway_lifecycle_with(
    command: &str,
    cwd: Option<&Path>,
    read_remote_script: Option<&dyn Fn(&str) -> Option<String>>,
    gateway_pid: Option<u32>,
    limits: LifecycleScanLimits,
) -> (bool, Option<String>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut state = WalkState {
            budget: LifecycleScanBudget::new(limits),
            visited: HashMap::new(),
            written: HashMap::new(),
            read_remote_script,
            gateway_pid,
        };
        let unsafe_verdict = state.contains_unsafe(command, cwd, 0, true, true, false, false);
        let refusal = if unsafe_verdict {
            state.budget.refusal.clone()
        } else {
            None
        };
        (unsafe_verdict, refusal)
    }));
    match result {
        Ok(verdict) => verdict,
        Err(_) => {
            let direct = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                direct_lifecycle_scan(command)
                    || (gateway_pid
                        .map(|pid| targets_gateway_pid_default(command, pid, 0))
                        .unwrap_or(false))
            }))
            .unwrap_or(false);
            if direct {
                return (true, None);
            }
            let raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                contains_gateway_lifecycle_command(command)
                    || contains_launchctl_submit_command(command)
            }))
            .unwrap_or(false);
            (raw, None)
        }
    }
}

/// `scan_gateway_lifecycle(command).0`.
pub fn contains_gateway_lifecycle_command_or_referenced_script(command: &str) -> bool {
    scan_gateway_lifecycle(command).0
}

/// Full-walk boolean variant with explicit cwd and remote reader callback.
pub fn contains_gateway_lifecycle_command_or_referenced_script_with(
    command: &str,
    cwd: Option<&Path>,
    read_remote_script: Option<&dyn Fn(&str) -> Option<String>>,
) -> bool {
    scan_gateway_lifecycle_with(
        command,
        cwd,
        read_remote_script,
        None,
        LifecycleScanLimits::default(),
    )
    .0
}

/// Guard a cron job's prompt and optional script path. Returns the oracle-shaped rejection.
pub fn check_gateway_lifecycle(
    prompt: Option<&str>,
    script: Option<&str>,
) -> Result<(), GatewayLifecycleBlocked> {
    check_gateway_lifecycle_in(prompt, script, None)
}

/// Like [`check_gateway_lifecycle`], resolving a relative cron script under `hermes_home/scripts`
/// (the profile's own home, not whichever `HERMES_HOME` the process environment holds).
pub fn check_gateway_lifecycle_for_home(
    prompt: Option<&str>,
    script: Option<&str>,
    hermes_home: &Path,
) -> Result<(), GatewayLifecycleBlocked> {
    check_gateway_lifecycle_in(prompt, script, Some(hermes_home))
}

fn check_gateway_lifecycle_in(
    prompt: Option<&str>,
    script: Option<&str>,
    hermes_home: Option<&Path>,
) -> Result<(), GatewayLifecycleBlocked> {
    let mut combined = prompt.unwrap_or("").to_owned();
    let mut python_script = false;
    let mut refusal: Option<String> = None;

    if let Some(script) = script.filter(|value| !value.is_empty()) {
        let resolved_script = resolve_script_path_in(script, hermes_home);
        if let Some(resolved) = resolved_script.as_ref() {
            if on_cloud_path(resolved) {
                return Err(GatewayLifecycleBlocked::new(CLOUD_REJECTION));
            }
        }
        python_script = resolved_script
            .as_ref()
            .map(|path| path.extension().and_then(|ext| ext.to_str()) == Some("py"))
            .unwrap_or(false);
        let (script_text, script_refusal) = read_script_for_scanning_in(script, hermes_home);
        if !script_text.is_empty() {
            combined = format!("{combined}\n{script_text}");
        }
        refusal = script_refusal;
    }

    let (unsafe_verdict, final_refusal) = if refusal.is_some() {
        (true, refusal)
    } else if python_script {
        let mut budget = LifecycleScanBudget::new(LifecycleScanLimits::default());
        if !budget.charge_text(&combined, false, false) {
            let verdict = budget_exhausted(&mut budget, "text", 0);
            (verdict, budget.refusal.clone())
        } else {
            (lifecycle_command_scan_with_data_exemption(&combined), None)
        }
    } else {
        let cwd = script
            .filter(|value| !value.is_empty())
            .and_then(|value| resolve_script_directory_in(value, hermes_home));
        scan_gateway_lifecycle_with(
            &combined,
            cwd.as_deref(),
            None,
            None,
            LifecycleScanLimits::default(),
        )
    };

    if unsafe_verdict && final_refusal.is_some() {
        let refusal = final_refusal.unwrap_or_default();
        return Err(GatewayLifecycleBlocked::new(format!(
            "{REFUSAL_PREFIX}{refusal}{REFUSAL_SUFFIX}"
        )));
    }
    if unsafe_verdict {
        return Err(GatewayLifecycleBlocked::new(GENERIC_REJECTION));
    }
    Ok(())
}
