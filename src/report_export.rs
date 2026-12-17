//! `/api/fs/export-report` and `/api/fs/export-report/preflight` ported from the
//! v1.0.5 oracle report-export router + Markdown report validator/exporter.
//!
//! This crate has no Word/PDF converters, so `md` is available and `docx`/`pdf`
//! are honestly reported as `documents_env_missing`. The approved Markdown copy,
//! manifest, citations and image/protected-file guards match the oracle contract.

use crate::home::ProfileHome;
use crate::web_fs;
use crate::web_server::{Request, Response};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

const FORMATS: [&str; 3] = ["md", "docx", "pdf"];
const DOCUMENTS_MISSING: &str = "documents_env_missing";
const CONTENT_LIMIT: usize = crate::web_fs::FS_TEXT_WRITE_MAX_BYTES;
const IMAGE_EXTENSIONS: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".bmp"];
const IMAGE_BYTES_MAX: u64 = 32 * 1024 * 1024;
const IMAGE_PIXELS_MAX: u64 = 25_000_000;
const IMAGE_FRAMES_MAX: u32 = 256;

fn detail(status: u16, message: impl Into<String>) -> Response {
    Response::json(status, &json!({ "detail": message.into() }))
}

fn parse_formats(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(FORMATS.iter().map(|format| (*format).to_owned()).collect());
    };
    let Some(items) = value.as_array() else {
        return Err("formats must be chosen from ['md', 'docx', 'pdf']".to_owned());
    };
    let mut formats = Vec::new();
    for item in items {
        let Some(format) = item.as_str() else {
            return Err("formats must be chosen from ['md', 'docx', 'pdf']".to_owned());
        };
        if !FORMATS.contains(&format) {
            return Err("formats must be chosen from ['md', 'docx', 'pdf']".to_owned());
        }
        if !formats.iter().any(|existing| existing == format) {
            formats.push(format.to_owned());
        }
    }
    if formats.is_empty() {
        return Err("formats must be chosen from ['md', 'docx', 'pdf']".to_owned());
    }
    Ok(formats)
}

// ---------------------------------------------------------------------------
// Markdown report parsing (report_md.py subset)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ParsedReport {
    sources: BTreeMap<u32, String>,
    cited_ids: Vec<u32>,
    images: Vec<String>,
    links: Vec<(String, String)>,
    problems: Vec<String>,
    inline_problems: Vec<String>,
}

fn is_sources_heading(line: &str) -> bool {
    let trimmed = line.trim();
    let text = if let Some(rest) = trimmed.strip_prefix('#') {
        let hashes = 1 + rest.chars().take_while(|ch| *ch == '#').count();
        if hashes > 6 {
            return false;
        }
        let after = &rest[hashes - 1..];
        if !after.starts_with(char::is_whitespace) {
            return false;
        }
        after.trim()
    } else {
        trimmed
    };
    let text = text.trim_end();
    let text = text.strip_suffix(':').unwrap_or(text).trim_end();
    let lower = text.to_ascii_lowercase();
    lower == "sources" || lower == "references"
}

fn source_prefix_rest(after_marker: &str) -> Option<&str> {
    let first = after_marker.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    Some(after_marker.trim_start())
}

fn parse_source_line(line: &str) -> Option<(u32, String, String)> {
    let trimmed = line.trim_start();
    let (id, after_marker) = if trimmed.starts_with('[') {
        let close = trimmed.find(']')?;
        let inside = &trimmed[1..close];
        let inside = inside.strip_prefix('^').unwrap_or(inside);
        if inside.is_empty() || !inside.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let id: u32 = inside.parse().ok()?;
        let mut rest = &trimmed[close + 1..];
        if let Some(stripped) = rest.strip_prefix(':') {
            rest = stripped;
        }
        (id, rest)
    } else {
        let digits_end = trimmed
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits_end == 0 {
            return None;
        }
        let id: u32 = trimmed[..digits_end].parse().ok()?;
        let after = &trimmed[digits_end..];
        let first = after.chars().next()?;
        if first != '.' && first != ')' {
            return None;
        }
        (id, &after[first.len_utf8()..])
    };
    let rest = source_prefix_rest(after_marker)?;
    let rest = rest.strip_prefix('<').unwrap_or(rest);
    let end = rest
        .find(|ch: char| ch.is_whitespace() || ch == '>')
        .unwrap_or(rest.len());
    let url = &rest[..end];
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let mut remainder = &rest[end..];
    if let Some(stripped) = remainder.strip_prefix('>') {
        remainder = stripped;
    }
    remainder = remainder.trim_start();
    if remainder.is_empty() {
        return Some((id, url.to_owned(), String::new()));
    }
    let first = remainder.chars().next()?;
    if !matches!(first, '—' | '–' | '-') {
        return None;
    }
    let title = remainder[first.len_utf8()..].trim();
    Some((id, url.to_owned(), title.to_owned()))
}

/// Opening code fence: `^ {0,3}(`{3,}|~{3,})`.
fn fence_open(line: &str) -> Option<(char, usize)> {
    let leading = line.chars().take_while(|ch| *ch == ' ').count();
    if leading > 3 {
        return None;
    }
    let rest = &line[leading..];
    let ch = rest.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = rest.chars().take_while(|current| *current == ch).count();
    if count >= 3 {
        Some((ch, count))
    } else {
        None
    }
}

/// Closing fence: `^ {0,3}<char>{len,}\s*$`.
fn fence_closes(line: &str, ch: char, count: usize) -> bool {
    let leading = line.chars().take_while(|current| *current == ' ').count();
    if leading > 3 {
        return false;
    }
    let rest = &line[leading..];
    let chars = rest.chars().take_while(|current| *current == ch).count();
    if chars < count {
        return false;
    }
    rest.chars()
        .skip(chars)
        .all(|current| current.is_whitespace())
}

fn is_atx_heading(line: &str) -> bool {
    let leading = line.chars().take_while(|ch| *ch == ' ').count();
    if leading > 3 {
        return false;
    }
    let rest = &line[leading..];
    let hashes = rest.chars().take_while(|ch| *ch == '#').count();
    if hashes == 0 || hashes > 6 {
        return false;
    }
    rest.chars()
        .nth(hashes)
        .is_some_and(|ch| ch.is_whitespace())
}

fn bracket_is_citation(chars: &[char], open: usize) -> bool {
    if chars.get(open) != Some(&'[') {
        return false;
    }
    let mut cursor = open + 1;
    if chars.get(cursor) == Some(&'^') {
        cursor += 1;
    }
    let start = cursor;
    while cursor < chars.len() && chars[cursor].is_ascii_digit() {
        cursor += 1;
    }
    cursor > start && chars.get(cursor) == Some(&']')
}

fn parse_inline_segments(text: &str, report: &mut ParsedReport, allow_citations: bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '`' {
            let mut end = index;
            while end < chars.len() && chars[end] == '`' {
                end += 1;
            }
            let ticks = end - index;
            let mut scan = end;
            let mut closed = None;
            while scan < chars.len() {
                if chars[scan] == '`' {
                    let mut run_end = scan;
                    while run_end < chars.len() && chars[run_end] == '`' {
                        run_end += 1;
                    }
                    if run_end - scan == ticks && scan > end {
                        closed = Some(run_end);
                        break;
                    }
                    scan = run_end;
                } else {
                    scan += 1;
                }
            }
            if let Some(next) = closed {
                index = next;
                continue;
            }
        }
        // Image: ![alt](target)
        if chars[index] == '!' && chars.get(index + 1) == Some(&'[') {
            if let Some((_label, target, next)) = parse_link_like(&chars, index + 1) {
                report.images.push(target);
                index = next;
                continue;
            }
            report.inline_problems.push(
                "unsupported Markdown image or link; use an inline image or web link".to_owned(),
            );
            index += 2;
            continue;
        }
        if chars[index] == '<' {
            let mut probe = index + 1;
            let lower_char = |ch: char| ch.to_ascii_lowercase();
            let mut tag = String::new();
            for _ in 0..3 {
                if let Some(ch) = chars.get(probe) {
                    tag.push(lower_char(*ch));
                    probe += 1;
                }
            }
            if tag.starts_with("img") && chars.get(index + 3).is_some_and(|ch| ch.is_whitespace()) {
                report.inline_problems.push(
                    "unsupported Markdown image or link; use an inline image or web link"
                        .to_owned(),
                );
                index += 1;
                continue;
            }
            if tag.starts_with("a") && chars.get(index + 2).is_some_and(|ch| ch.is_whitespace()) {
                report.inline_problems.push(
                    "unsupported Markdown image or link; use an inline image or web link"
                        .to_owned(),
                );
                index += 1;
                continue;
            }
            // Autolinks: <https://host/path>
            if let Some(close) = chars[index + 1..].iter().position(|ch| *ch == '>') {
                let close = close + index + 1;
                let inner: String = chars[index + 1..close].iter().collect();
                if inner.starts_with("http://") || inner.starts_with("https://") {
                    if inner.contains(char::is_whitespace) {
                        // Not an autolink run: the regex cannot match whitespace.
                    } else if !valid_http_link(&inner) {
                        report.inline_problems.push(
                            "only labelled HTTP(S) links can be exported; use an absolute web address"
                                .to_owned(),
                        );
                    } else {
                        report.links.push((inner.clone(), inner.clone()));
                    }
                    if !inner.contains(char::is_whitespace) {
                        index = close + 1;
                        continue;
                    }
                }
            }
        }
        if chars[index] == '[' {
            if let Some((label, target, next)) = parse_link_like(&chars, index) {
                if label.is_empty() || !valid_http_link(&target) {
                    report.inline_problems.push(
                        "only labelled HTTP(S) links can be exported; use an absolute web address"
                            .to_owned(),
                    );
                } else {
                    report.links.push((label, target));
                }
                index = next;
                continue;
            }
            let rest: String = chars[index..].iter().collect();
            if rest.starts_with("[^") || rest.starts_with('[') {
                // Citation or footnote reference: [n] / [^n], not followed by '('.
                if let Some(next) = parse_citation(&chars, index, allow_citations, report) {
                    index = next;
                    continue;
                }
            }
            // `[label](broken)`, `[label][ref]` and `[label]: http://...` are unsupported links.
            if let Some(close) = chars[index + 1..].iter().position(|ch| *ch == ']') {
                let close = close + index + 1;
                let label: String = chars[index + 1..close].iter().collect();
                if !label.is_empty() {
                    let after = close + 1;
                    if chars.get(after) == Some(&'(') {
                        report.inline_problems.push(
                            "unsupported Markdown image or link; use an inline image or web link"
                                .to_owned(),
                        );
                    } else if chars.get(after) == Some(&'[') {
                        if !bracket_is_citation(&chars, after) {
                            report.inline_problems.push(
                                "unsupported Markdown image or link; use an inline image or web link"
                                    .to_owned(),
                            );
                        }
                    } else if chars.get(after) == Some(&':') {
                        let after_text: String = chars[after + 1..].iter().collect();
                        let trimmed = after_text.trim_start();
                        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                            report.inline_problems.push(
                                "unsupported Markdown image or link; use an inline image or web link"
                                    .to_owned(),
                            );
                        }
                    }
                }
            }
        }
        if chars[index] == 'h' {
            let rest: String = chars[index..].iter().collect();
            let scheme = if rest.starts_with("https://") {
                Some("https://")
            } else if rest.starts_with("http://") {
                Some("http://")
            } else {
                None
            };
            if let Some(scheme) = scheme {
                let mut end = index + scheme.chars().count();
                while end < chars.len() {
                    let ch = chars[end];
                    if ch.is_whitespace() || matches!(ch, '<' | '>' | '[' | ']' | '*' | '"') {
                        break;
                    }
                    end += 1;
                }
                if end > index + scheme.chars().count() {
                    let mut url: String = chars[index..end].iter().collect();
                    while url.ends_with(['.', ',', ';', ':', '!', '?', '\'', '”']) {
                        url.pop();
                    }
                    if url.ends_with(')')
                        && url.chars().filter(|ch| *ch == ')').count()
                            > url.chars().filter(|ch| *ch == '(').count()
                    {
                        url.pop();
                    }
                    if !valid_http_link(&url) {
                        report.inline_problems.push(
                            "only labelled HTTP(S) links can be exported; use an absolute web address"
                                .to_owned(),
                        );
                    } else {
                        report.links.push((url.clone(), url));
                    }
                    index = end;
                    continue;
                }
            }
        }
        index += 1;
    }
}

fn valid_http_link(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    let rest = match lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        Some(rest) => rest,
        None => return false,
    };
    match rest.chars().next() {
        Some(ch) if !ch.is_whitespace() && ch != '/' => true,
        _ => false,
    }
}

fn parse_citation(
    chars: &[char],
    index: usize,
    allow_citations: bool,
    report: &mut ParsedReport,
) -> Option<usize> {
    let mut cursor = index + 1;
    let mut footnote = false;
    if chars.get(cursor) == Some(&'^') {
        footnote = true;
        cursor += 1;
    }
    let start = cursor;
    while cursor < chars.len() && chars[cursor].is_ascii_digit() {
        cursor += 1;
    }
    if cursor == start || chars.get(cursor) != Some(&']') {
        return None;
    }
    if chars.get(cursor + 1) == Some(&'(') {
        return None;
    }
    let _ = footnote;
    if allow_citations {
        let digits: String = chars[start..cursor].iter().collect();
        if let Ok(id) = digits.parse::<u32>() {
            if !report.cited_ids.contains(&id) {
                report.cited_ids.push(id);
            }
        }
    }
    Some(cursor + 1)
}

fn parse_link_like(chars: &[char], open: usize) -> Option<(String, String, usize)> {
    if chars.get(open) != Some(&'[') {
        return None;
    }
    let close = chars[open + 1..].iter().position(|ch| *ch == ']')? + open + 1;
    let label: String = chars[open + 1..close].iter().collect();
    if label.contains('[') {
        return None;
    }
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let mut cursor = close + 2;
    while cursor < chars.len() && chars[cursor].is_whitespace() {
        cursor += 1;
    }
    let (target, mut cursor_after) = if chars.get(cursor) == Some(&'<') {
        let end = chars[cursor + 1..].iter().position(|ch| *ch == '>')? + cursor + 1;
        if end == cursor + 1 {
            return None;
        }
        let target: String = chars[cursor + 1..end].iter().collect();
        (target, end + 1)
    } else {
        let start = cursor;
        while cursor < chars.len() {
            let ch = chars[cursor];
            if ch == '(' {
                // One level of balanced parentheses is allowed inside a target.
                cursor += 1;
                let mut inner_ok = false;
                while cursor < chars.len() {
                    let inner = chars[cursor];
                    if inner == ')' {
                        break;
                    }
                    if inner == '(' || inner.is_whitespace() || inner == '<' || inner == '>' {
                        return None;
                    }
                    inner_ok = true;
                    cursor += 1;
                }
                let _ = inner_ok;
                if chars.get(cursor) != Some(&')') {
                    return None;
                }
                cursor += 1;
                continue;
            }
            if ch == ')' || ch.is_whitespace() || ch == '<' || ch == '>' {
                break;
            }
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        (chars[start..cursor].iter().collect(), cursor)
    };
    if cursor_after < chars.len() && chars[cursor_after].is_whitespace() {
        while cursor_after < chars.len() && chars[cursor_after].is_whitespace() {
            cursor_after += 1;
        }
        if matches!(chars.get(cursor_after), Some('"') | Some('\'')) {
            let quote = chars[cursor_after];
            let end = chars[cursor_after + 1..]
                .iter()
                .position(|ch| *ch == quote)?
                + cursor_after
                + 1;
            cursor_after = end + 1;
        } else if chars.get(cursor_after) == Some(&'(') {
            let end =
                chars[cursor_after + 1..].iter().position(|ch| *ch == ')')? + cursor_after + 1;
            if chars[cursor_after + 1..end].iter().any(|ch| *ch == '(') {
                return None;
            }
            cursor_after = end + 1;
        }
        while cursor_after < chars.len() && chars[cursor_after].is_whitespace() {
            cursor_after += 1;
        }
    }
    if chars.get(cursor_after) != Some(&')') {
        return None;
    }
    Some((label, target, cursor_after + 1))
}

fn starts_sources(lines: &[&str], index: usize) -> bool {
    if !is_sources_heading(lines[index]) {
        return false;
    }
    let mut probe = index + 1;
    while probe < lines.len() && lines[probe].trim().is_empty() {
        probe += 1;
    }
    probe < lines.len() && parse_source_line(lines[probe]).is_some()
}

fn count_only_marker(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("    > ") else {
        return false;
    };
    rest.starts_with("[evidence:") || (rest.starts_with('|') && !rest[1..].starts_with(' '))
}

fn parse_report(text: &str) -> ParsedReport {
    let mut report = ParsedReport::default();
    let lines: Vec<&str> = text.lines().collect();
    let mut in_sources = false;
    let mut evidence_source = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some((id, url, title)) = parse_source_line(line) {
            let footnote_definition = line.trim_start().starts_with("[^");
            if in_sources || footnote_definition {
                if report.sources.contains_key(&id) {
                    report.problems.push(format!("duplicate source ID [{id}]"));
                }
                if !valid_http_link(&url) {
                    report.inline_problems.push(
                        "only labelled HTTP(S) links can be exported; use an absolute web address"
                            .to_owned(),
                    );
                }
                report.sources.insert(id, url);
                evidence_source = in_sources;
                parse_inline_segments(&title, &mut report, false);
                index += 1;
                continue;
            }
        }
        if let Some((ch, count)) = fence_open(line) {
            index += 1;
            while index < lines.len() && !fence_closes(lines[index], ch, count) {
                index += 1;
            }
            if index < lines.len() {
                index += 1;
            }
            continue;
        }
        if evidence_source
            && (line.starts_with("    > \"") || line.starts_with("    <!--hermes-evidence:"))
        {
            if line.starts_with("    <!--hermes-evidence:") {
                let frame = parse_evidence_frame(line);
                let mut end = index + 1;
                while end < lines.len() && lines[end].starts_with("    <!--hermes-evidence-line-->")
                {
                    end += 1;
                }
                let valid_frame = frame.is_some_and(|(count, _)| {
                    count == end - index
                        && end < lines.len()
                        && lines[end].trim_end() == "    <!--/hermes-evidence-->"
                });
                if !valid_frame {
                    report.problems.push(format!(
                        "invalid evidence frame at line {}; re-render with sources.py render --style evidence",
                        index + 1
                    ));
                    index += 1;
                    continue;
                }
                let (_, start) = frame.unwrap();
                let mut quote = String::from(&line[start..]);
                for continuation in &lines[index + 1..end] {
                    quote.push('\n');
                    quote.push_str(
                        continuation
                            .strip_prefix("    <!--hermes-evidence-line-->")
                            .unwrap_or(continuation),
                    );
                }
                let quote = quote.trim_end().to_owned();
                if quote.len() < 2 || !quote.ends_with('"') {
                    report.problems.push(format!(
                        "unterminated evidence quote at line {}; re-render with sources.py render --style evidence",
                        index + 1
                    ));
                    index += 1;
                    continue;
                }
                parse_inline_segments(&quote, &mut report, false);
                index = end + 1;
                continue;
            }
            let quote = line
                .strip_prefix("    > ")
                .unwrap_or(line)
                .trim_end()
                .to_owned();
            let mut error: Option<&str> = None;
            for future in &lines[index + 1..] {
                let candidate = future.trim_end();
                if is_atx_heading(candidate)
                    || parse_source_line(candidate).is_some()
                    || candidate.starts_with("    > \"")
                    || candidate.starts_with("    <!--hermes-evidence:")
                {
                    break;
                }
                if candidate.ends_with('"') {
                    error = Some("ambiguous");
                    break;
                }
            }
            if quote.len() < 2 || !quote.ends_with('"') {
                error = error.or(Some("unterminated"));
            }
            if let Some(error) = error {
                report.problems.push(format!(
                    "{error} evidence quote at line {}; re-render with sources.py render --style evidence",
                    index + 1
                ));
            } else {
                parse_inline_segments(&quote, &mut report, false);
            }
            index += 1;
            continue;
        }
        let lstrip = line.trim_start();
        if lstrip.starts_with("<!--hermes-evidence")
            || lstrip.starts_with("<!--/hermes-evidence")
            || (in_sources && count_only_marker(line))
        {
            report.problems.push(format!(
                "unmatched evidence marker at line {}; re-render with sources.py render --style evidence",
                index + 1
            ));
            index += 1;
            continue;
        }
        if lstrip.starts_with('>') {
            let trimmed = line.trim();
            let inner = trimmed.strip_prefix('>').unwrap_or(trimmed).trim();
            parse_inline_segments(inner, &mut report, true);
            index += 1;
            continue;
        }
        if starts_sources(&lines, index) {
            parse_inline_segments(line, &mut report, true);
            in_sources = true;
            evidence_source = false;
            index += 1;
            continue;
        }
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        if is_atx_heading(line) {
            in_sources = false;
            evidence_source = false;
        }
        parse_inline_segments(line, &mut report, true);
        index += 1;
    }
    report
        .problems
        .extend(std::mem::take(&mut report.inline_problems));
    report
}

/// Matches `    <!--hermes-evidence:<count>--> > "` and returns the line count
/// and byte offset of the opening quote. Mirrors `_EVIDENCE_FRAME` in report_md.py.
fn parse_evidence_frame(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("    <!--hermes-evidence:")?;
    let digits = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 || digits > 9 {
        return None;
    }
    if rest[..digits].starts_with('0') {
        return None;
    }
    let count: usize = rest[..digits].parse().ok()?;
    let after = rest[digits..].strip_prefix("--> > ")?;
    if !after.starts_with('"') {
        return None;
    }
    Some((count, line.len() - after.len()))
}

fn missing_sources(report: &ParsedReport) -> Vec<u32> {
    report
        .cited_ids
        .iter()
        .copied()
        .filter(|id| !report.sources.contains_key(id))
        .collect()
}

fn format_id_list(ids: &[u32]) -> String {
    let joined = ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{joined}]")
}

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------

fn has_unsafe_image_target(target: &str) -> bool {
    let rel = target.replace('\\', "/");
    if let Some((scheme, _)) = rel.split_once(':') {
        let mut chars = scheme.chars();
        if chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
            && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '+' | '.' | '-'))
        {
            return true;
        }
    }
    rel.starts_with('/') || rel.split('/').any(|part| part == "..")
}

fn python_splitext_extension(rel: &str) -> String {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    let Some(index) = base.rfind('.') else {
        return String::new();
    };
    if index == 0 || base[..index].chars().all(|ch| ch == '.') {
        return String::new();
    }
    base[index..].to_ascii_lowercase()
}

fn image_format_error(target: &str) -> Option<String> {
    let rel = target.replace('\\', "/");
    let parts: Vec<&str> = rel.split('/').collect();
    if has_unsafe_image_target(target) {
        return Some(format!(
            "{target}: only images in the report's folder are exported (no URLs or ../)"
        ));
    }
    if target.contains('\\') || parts.iter().any(|part| part.contains(':')) {
        return Some(format!(
            "{target}: use a relative path with forward slashes"
        ));
    }
    let extension = python_splitext_extension(&rel);
    if !IMAGE_EXTENSIONS.contains(&extension.as_str()) {
        return Some(format!(
            "{target}: {} is not one of .png, .jpg, .jpeg, .gif, .bmp",
            if extension.is_empty() {
                "no extension"
            } else {
                &extension
            }
        ));
    }
    None
}

fn image_file_problem(base_dir: &Path, target: &str) -> Option<String> {
    let rel = target.replace('\\', "/");
    let parts: Vec<&str> = rel.split('/').collect();
    let mut path = base_dir.to_path_buf();
    for part in &parts {
        path.push(part);
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Some("is a link; only plain files are exported".to_owned());
        }
    }
    match fs::symlink_metadata(&path) {
        Err(_) => Some("file not found beside the report".to_owned()),
        Ok(meta) if !meta.file_type().is_file() => Some("is not a regular file".to_owned()),
        Ok(_) => None,
    }
}

fn image_problems(base_dir: Option<&Path>, images: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut problems = Vec::new();
    for target in images {
        if !seen.insert(target.clone()) {
            continue;
        }
        if let Some(error) = image_format_error(target) {
            problems.push(error);
        } else if let Some(base_dir) = base_dir {
            if let Some(problem) = image_file_problem(base_dir, target) {
                problems.push(format!("{target}: {problem}"));
            }
        }
    }
    problems
}

fn python_string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| format!("'{}'", item.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn image_basename(target: &str) -> &str {
    target.rsplit('/').next().unwrap_or(target)
}

fn corrupt_image(name: &str, kind: &str) -> String {
    format!("{name}: is not a {kind} image or has corrupt image data")
}

fn incomplete_image(name: &str, kind: &str) -> String {
    format!("{name}: incomplete {kind} image")
}

fn image_limit(name: &str) -> String {
    format!("{name}: chart exceeds pixel or frame limit")
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn tail_last_12(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.len().saturating_sub(12)..]
}

fn validate_png(name: &str, kind: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 33 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(corrupt_image(name, kind));
    }
    let first_len = be_u32(bytes, 8).unwrap_or(0) as usize;
    if bytes.get(12..16) != Some(b"IHDR".as_slice()) || first_len != 13 {
        return Err(corrupt_image(name, kind));
    }
    let width0 = be_u32(bytes, 16).unwrap_or(0) as u64;
    let height0 = be_u32(bytes, 20).unwrap_or(0) as u64;
    if width0 == 0 || height0 == 0 {
        return Err(corrupt_image(name, kind));
    }
    if !tail_last_12(bytes).ends_with(b"IEND\xae\x42\x60\x82") {
        return Err(incomplete_image(name, kind));
    }
    let mut offset = 8;
    let mut width = 0_u64;
    let mut height = 0_u64;
    let mut frames = 1_u32;
    let mut saw_idat = false;
    let mut saw_iend = false;
    while offset + 12 <= bytes.len() {
        let length = be_u32(bytes, offset).ok_or_else(|| corrupt_image(name, kind))? as usize;
        let kind_bytes = bytes
            .get(offset + 4..offset + 8)
            .ok_or_else(|| corrupt_image(name, kind))?;
        let data_start = offset + 8;
        let data_end = data_start
            .checked_add(length)
            .ok_or_else(|| corrupt_image(name, kind))?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| corrupt_image(name, kind))?;
        if crc_end > bytes.len() {
            return Err(corrupt_image(name, kind));
        }
        let stored_crc = be_u32(bytes, data_end).unwrap_or(0);
        if crc32(&bytes[offset + 4..data_end]) != stored_crc {
            return Err(corrupt_image(name, kind));
        }
        match kind_bytes {
            b"IHDR" => {
                if offset != 8 || length != 13 {
                    return Err(corrupt_image(name, kind));
                }
                width = be_u32(bytes, data_start).unwrap_or(0) as u64;
                height = be_u32(bytes, data_start + 4).unwrap_or(0) as u64;
                if width == 0 || height == 0 {
                    return Err(corrupt_image(name, kind));
                }
                let compression = bytes[data_start + 10];
                let filter = bytes[data_start + 11];
                let interlace = bytes[data_start + 12];
                if compression != 0 || filter != 0 || interlace > 1 {
                    return Err(corrupt_image(name, kind));
                }
            }
            b"acTL" => {
                if length >= 8 {
                    frames = be_u32(bytes, data_start).unwrap_or(1).max(1);
                }
            }
            b"IDAT" => saw_idat = true,
            b"IEND" => {
                if length != 0 {
                    return Err(corrupt_image(name, kind));
                }
                saw_iend = true;
            }
            _ => {}
        }
        offset = crc_end;
    }
    if !saw_iend || !saw_idat || width == 0 || height == 0 {
        return Err(corrupt_image(name, kind));
    }
    if frames > IMAGE_FRAMES_MAX
        || width.saturating_mul(height).saturating_mul(frames as u64) > IMAGE_PIXELS_MAX
    {
        return Err(image_limit(name));
    }
    Ok(())
}

fn validate_jpeg(name: &str, kind: &str, bytes: &[u8]) -> Result<(), String> {
    let corrupt = || corrupt_image(name, kind);
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(corrupt());
    }
    let mut width = 0_u64;
    let mut height = 0_u64;
    let mut saw_sos = false;
    let mut index = 2;
    while index + 1 < bytes.len() {
        if bytes[index] != 0xFF {
            return Err(corrupt());
        }
        while index < bytes.len() && bytes[index] == 0xFF {
            index += 1;
        }
        let Some(marker) = bytes.get(index).copied() else {
            return Err(corrupt());
        };
        index += 1;
        if marker == 0xD9 {
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if index + 2 > bytes.len() {
            return Err(corrupt());
        }
        let length = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
        if length < 2 || index + length > bytes.len() {
            return Err(corrupt());
        }
        let segment = &bytes[index + 2..index + length];
        if marker == 0xDA {
            saw_sos = true;
            break;
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            if segment.len() < 6 {
                return Err(corrupt());
            }
            let h = u16::from_be_bytes([segment[1], segment[2]]) as u64;
            let w = u16::from_be_bytes([segment[3], segment[4]]) as u64;
            if w == 0 || h == 0 {
                return Err(corrupt());
            }
            width = w;
            height = h;
        }
        index += length;
    }
    if !saw_sos || width == 0 || height == 0 {
        return Err(corrupt());
    }
    if !tail_last_12(bytes)
        .windows(2)
        .any(|pair| pair == [0xFF, 0xD9])
    {
        return Err(incomplete_image(name, kind));
    }
    if width.saturating_mul(height) > IMAGE_PIXELS_MAX {
        return Err(image_limit(name));
    }
    Ok(())
}

fn validate_gif(name: &str, kind: &str, bytes: &[u8]) -> Result<(), String> {
    let corrupt = || corrupt_image(name, kind);
    if bytes.len() < 13 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return Err(corrupt());
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u64;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u64;
    if width == 0 || height == 0 {
        return Err(corrupt());
    }
    if !bytes.ends_with(b";") {
        return Err(incomplete_image(name, kind));
    }
    let packed = bytes[10];
    let mut offset: usize = 13;
    if packed & 0x80 != 0 {
        let table = 3usize * (1usize << ((packed & 0x07) + 1));
        offset = offset.checked_add(table).ok_or_else(corrupt)?;
    }
    let skip_sub_blocks = |mut cursor: usize| -> Option<usize> {
        loop {
            let size = *bytes.get(cursor)? as usize;
            cursor += 1;
            if size == 0 {
                return Some(cursor);
            }
            cursor = cursor.checked_add(size)?;
            if cursor > bytes.len() {
                return None;
            }
        }
    };
    let mut frames = 0_u32;
    let mut pixels = 0_u64;
    loop {
        let block = *bytes.get(offset).ok_or_else(corrupt)?;
        offset += 1;
        match block {
            0x3B => break,
            0x21 => {
                // Extension label + sub-blocks.
                if bytes.get(offset).is_none() {
                    return Err(corrupt());
                }
                offset = skip_sub_blocks(offset + 1).ok_or_else(corrupt)?;
            }
            0x2C => {
                let descriptor = bytes.get(offset..offset + 9).ok_or_else(corrupt)?;
                let frame_w = u16::from_le_bytes([descriptor[4], descriptor[5]]) as u64;
                let frame_h = u16::from_le_bytes([descriptor[6], descriptor[7]]) as u64;
                let flags = descriptor[8];
                offset += 9;
                if flags & 0x80 != 0 {
                    let table = 3usize * (1usize << ((flags & 0x07) + 1));
                    offset = offset.checked_add(table).ok_or_else(corrupt)?;
                    if offset > bytes.len() {
                        return Err(corrupt());
                    }
                }
                if bytes.get(offset).is_none() {
                    return Err(corrupt());
                }
                offset = skip_sub_blocks(offset + 1).ok_or_else(corrupt)?;
                frames += 1;
                pixels = pixels.saturating_add(frame_w.max(1).saturating_mul(frame_h.max(1)));
                if frames > IMAGE_FRAMES_MAX || pixels > IMAGE_PIXELS_MAX {
                    return Err(image_limit(name));
                }
            }
            _ => return Err(corrupt()),
        }
    }
    if frames == 0 {
        return Err(corrupt());
    }
    Ok(())
}

fn validate_bmp(name: &str, kind: &str, bytes: &[u8]) -> Result<(), String> {
    let corrupt = || corrupt_image(name, kind);
    if bytes.len() < 26 || &bytes[..2] != b"BM" {
        return Err(corrupt());
    }
    let declared = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize;
    let data_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]) as usize;
    if dib_size < 12 || 14usize.saturating_add(dib_size) > bytes.len() {
        return Err(corrupt());
    }
    let (width, height, bpp) = if dib_size == 12 {
        let w = u16::from_le_bytes([bytes[18], bytes[19]]) as u64;
        let h = u16::from_le_bytes([bytes[20], bytes[21]]) as u64;
        (w, h, 24u32)
    } else {
        if 14 + dib_size < 30 {
            return Err(corrupt());
        }
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
        let planes = u16::from_le_bytes([bytes[26], bytes[27]]);
        let bpp = u16::from_le_bytes([bytes[28], bytes[29]]) as u32;
        if planes != 1 || !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
            return Err(corrupt());
        }
        (w.unsigned_abs() as u64, h.unsigned_abs() as u64, bpp)
    };
    if width == 0 || height == 0 || bpp == 0 {
        return Err(corrupt());
    }
    if data_offset < 14 + dib_size || data_offset > bytes.len() {
        return Err(corrupt());
    }
    if declared != bytes.len() {
        return Err(incomplete_image(name, kind));
    }
    if width.saturating_mul(height) > IMAGE_PIXELS_MAX {
        return Err(image_limit(name));
    }
    Ok(())
}

fn validate_image_file(base_dir: &Path, target: &str) -> Result<Vec<u8>, String> {
    let name = image_basename(target);
    let metadata =
        fs::symlink_metadata(base_dir.join(target)).map_err(|error| format!("{name}: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{name}: image changed while opening"));
    }
    if metadata.len() > IMAGE_BYTES_MAX {
        return Err(format!("{name}: chart exceeds the file size limit"));
    }
    let bytes = fs::read(base_dir.join(target)).map_err(|error| format!("{name}: {error}"))?;
    let extension = python_splitext_extension(&target.replace('\\', "/"));
    let kind = extension.trim_start_matches('.').to_ascii_uppercase();
    match extension.as_str() {
        ".png" => validate_png(name, &kind, &bytes)?,
        ".jpg" | ".jpeg" => validate_jpeg(name, &kind, &bytes)?,
        ".gif" => validate_gif(name, &kind, &bytes)?,
        ".bmp" => validate_bmp(name, &kind, &bytes)?,
        _ => {}
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Safe delivery
// ---------------------------------------------------------------------------

fn path_is_suspicious_link(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || !meta.file_type().is_file(),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn relative_image_is_safe(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

fn guard_target(target: &Path, base: &Path, home: &ProfileHome) -> Result<(), String> {
    if !relative_image_is_safe(target.strip_prefix(base).unwrap_or(target)) {
        return Err("Export path escapes the delivery folder".to_owned());
    }
    if let Some(relative) = target.strip_prefix(base).ok() {
        let mut current = base.to_path_buf();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err("Export path escapes the delivery folder".to_owned());
            };
            current.push(part);
            if let Ok(meta) = fs::symlink_metadata(&current) {
                if meta.file_type().is_symlink() {
                    return Err("Export destination is not a plain file".to_owned());
                }
                if current != target && !meta.file_type().is_dir() {
                    return Err("Export destination is not a plain folder".to_owned());
                }
            }
        }
    }
    if path_is_suspicious_link(target) {
        return Err("Export destination is not a plain file".to_owned());
    }
    if web_fs::is_sensitive_local(target, home) {
        return Err("Export destination is protected".to_owned());
    }
    if fs::symlink_metadata(target)
        .ok()
        .is_some_and(|meta| meta.file_type().is_file())
    {
        if web_fs::is_sensitive_local(&web_fs::resolve_lexical(target), home) {
            return Err("Export destination is protected".to_owned());
        }
    }
    Ok(())
}

fn guard_delivery_folder(
    source_parent: &Path,
    stem: &str,
    names: &[String],
    home: &ProfileHome,
) -> Result<PathBuf, String> {
    let base = source_parent.join(format!("{stem}-export"));
    for name in names {
        let target = base.join(name);
        let parent = target.parent().unwrap_or(&base);
        if parent != base
            && fs::symlink_metadata(parent).is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err("Export destination is not a plain folder".to_owned());
        }
        guard_target(&target, &base, home)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&base) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err("Export destination is not a plain folder".to_owned());
        }
    }
    let mut folder = base.clone();
    if folder.exists() {
        for _ in 0..64 {
            let mut suffix = [0_u8; 5];
            rand::thread_rng().fill_bytes(&mut suffix);
            let candidate = source_parent.join(format!(
                "{stem}-export-{}",
                suffix
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            ));
            if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
                folder = candidate;
                break;
            }
        }
        if folder == base {
            return Err("Could not allocate an export folder".to_owned());
        }
    }
    for name in names {
        guard_target(&folder.join(name), &folder, home)?;
    }
    Ok(folder)
}

fn write_file_verified(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(path, bytes).map_err(|error| error.to_string())?;
    let read_back = fs::read(path).map_err(|error| error.to_string())?;
    if read_back != bytes {
        return Err(
            "Export verification failed: written file differs from the snapshot".to_owned(),
        );
    }
    Ok(())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unavailable_reason(format: &str) -> Option<&'static str> {
    match format {
        "md" => None,
        "docx" | "pdf" => Some(DOCUMENTS_MISSING),
        _ => Some("unsupported_format"),
    }
}

fn availability_for(requested: &[String]) -> Value {
    let mut map = serde_json::Map::new();
    for format in requested {
        match unavailable_reason(format) {
            None => {
                map.insert(format.clone(), json!({ "available": true }));
            }
            Some(reason) => {
                map.insert(
                    format.clone(),
                    json!({ "available": false, "reason": reason }),
                );
            }
        }
    }
    Value::Object(map)
}

fn preflight_route(request: &Request) -> Response {
    if request.method != "GET" && request.method != "HEAD" {
        return crate::web_server::method_not_allowed(&request.method, "GET, HEAD");
    }
    let formats = FORMATS
        .iter()
        .map(|format| (*format).to_owned())
        .collect::<Vec<_>>();
    Response::json(200, &json!({ "formats": availability_for(&formats) }))
}

fn export_route(request: &Request, home: &ProfileHome) -> Response {
    if request.method != "POST" {
        return crate::web_server::method_not_allowed(&request.method, "POST");
    }
    let payload: Value = match serde_json::from_slice(&request.body) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(_) => return detail(400, "request body must be a JSON object"),
        Err(_) => return detail(400, "invalid JSON body"),
    };
    let Some(object) = payload.as_object() else {
        return detail(400, "request body must be a JSON object");
    };
    let formats = match parse_formats(object.get("formats")) {
        Ok(formats) => formats,
        Err(message) => return detail(400, message),
    };
    let Some(content) = object.get("content").and_then(|value| value.as_str()) else {
        return detail(400, "content is required");
    };
    let Some(raw_path) = object.get("path").and_then(|value| value.as_str()) else {
        return detail(400, "path is required");
    };
    if content.len() > CONTENT_LIMIT {
        return detail(413, "Content too large");
    }
    let source = match web_fs::fs_path(raw_path, false) {
        Ok(path) => path,
        Err((status, message)) => return detail(status, message),
    };
    let Some(source_parent) = source.parent().map(Path::to_path_buf) else {
        return detail(400, "Parent directory does not exist");
    };
    if !source_parent.is_dir() {
        return detail(400, "Parent directory does not exist");
    }
    if web_fs::is_sensitive_local(&source, home) {
        return detail(403, "Export source is protected");
    }
    let parsed = parse_report(content);
    if !parsed.problems.is_empty() {
        return detail(422, parsed.problems.join("; "));
    }
    let missing = missing_sources(&parsed);
    if !missing.is_empty() {
        return detail(
            422,
            format!(
                "citations without a Sources entry: {}",
                format_id_list(&missing)
            ),
        );
    }
    let plan_image_problems = image_problems(None, &parsed.images);
    if !plan_image_problems.is_empty() {
        return detail(
            422,
            format!(
                "images that cannot be exported: {}",
                python_string_list(&plan_image_problems)
            ),
        );
    }
    if !formats.iter().any(|format| format == "md") {
        let mut seen = BTreeSet::new();
        let reasons: Vec<&str> = formats
            .iter()
            .filter_map(|format| unavailable_reason(format))
            .filter(|reason| seen.insert(*reason))
            .collect();
        let message = reasons
            .iter()
            .map(|reason| match *reason {
                DOCUMENTS_MISSING => {
                    "the documents environment with python-docx and pypdf is required"
                }
                "python_docx_missing" => "python-docx is not importable in this interpreter",
                "needs_word" => "PDF is converted from the Word file, which needs python-docx",
                "libreoffice_missing" => "LibreOffice (soffice) is not installed",
                other => other,
            })
            .collect::<Vec<_>>()
            .join("; ");
        return detail(422, message);
    }
    // The gateway read guard runs before the delivery folder is reserved.
    let mut seen_images = BTreeSet::new();
    for target in &parsed.images {
        if !seen_images.insert(target.as_str()) {
            continue;
        }
        let image_path = source_parent.join(target);
        let metadata = match fs::metadata(&image_path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return detail(404, "File not found");
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return detail(403, "File is not readable");
            }
            Err(error) => return detail(400, error.to_string()),
        };
        if metadata.is_dir() {
            return detail(400, "Path points to a directory");
        }
        if !metadata.is_file() {
            return detail(400, "Only regular files can be read");
        }
        if web_fs::is_sensitive_local(&image_path, home) {
            return detail(403, "Access to sensitive files is not allowed");
        }
    }
    let Some(stem) = source.file_stem().and_then(|stem| stem.to_str()) else {
        return detail(400, "Invalid report path");
    };
    let md_name = format!("{stem}.md");
    let manifest_name = format!("{stem}.export.json");
    let unique_images: Vec<String> = {
        let mut generator = BTreeSet::new();
        let mut ordered = Vec::new();
        for target in &parsed.images {
            if generator.insert(target.replace('\\', "/")) {
                ordered.push(target.clone());
            }
        }
        ordered
    };
    let mut names: Vec<String> = vec![md_name.clone(), manifest_name.clone()];
    names.extend(unique_images.iter().cloned());
    let out_dir = match guard_delivery_folder(&source_parent, stem, &names, home) {
        Ok(folder) => folder,
        Err(message) => return detail(403, message),
    };
    // The snapshot cannot be carried into every format as it is: write nothing.
    let refusal_images = image_problems(Some(&source_parent), &parsed.images);
    if !refusal_images.is_empty() {
        return detail(
            422,
            format!(
                "images that cannot be exported: {}",
                python_string_list(&refusal_images)
            ),
        );
    }
    let mut image_bytes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut image_errors = Vec::new();
    for target in &unique_images {
        match validate_image_file(&source_parent, target) {
            Ok(bytes) => {
                image_bytes.insert(target.clone(), bytes);
            }
            Err(error) => image_errors.push(error),
        }
    }
    if !image_errors.is_empty() {
        return detail(
            422,
            format!("nothing published: {}", image_errors.join("; ")),
        );
    }
    let content_bytes = content.as_bytes();
    let mut unavailable_codes = serde_json::Map::new();
    let mut unavailable = serde_json::Map::new();
    for format in &formats {
        if let Some(reason) = unavailable_reason(format) {
            unavailable_codes.insert(format.clone(), Value::String(reason.to_owned()));
            unavailable.insert(
                format.clone(),
                Value::String(
                    match reason {
                        DOCUMENTS_MISSING => {
                            "the documents environment with python-docx and pypdf is required"
                        }
                        other => other,
                    }
                    .to_owned(),
                ),
            );
        }
    }
    let md_output_manifest = json!({
        "path": md_name,
        "verified": true,
        "images": parsed.images.len(),
    });
    let mut output_map = serde_json::Map::new();
    output_map.insert("md".to_owned(), md_output_manifest);
    let record = json!({
        "snapshot_sha256": hex_sha256(content_bytes),
        "requested": formats.clone(),
        "unavailable": Value::Object(unavailable.clone()),
        "unavailable_codes": Value::Object(unavailable_codes.clone()),
        "ok": true,
        "source": md_name.clone(),
        "outputs": Value::Object(output_map),
    });
    let manifest_bytes = serde_json::to_vec_pretty(&record).unwrap_or_else(|_| b"{}".to_vec());
    // Build the complete delivery in a private sibling folder, then rename it into place.
    let mut staging: Option<PathBuf> = None;
    for _ in 0..64 {
        let mut suffix = [0_u8; 8];
        rand::thread_rng().fill_bytes(&mut suffix);
        let candidate = source_parent.join(format!(
            ".report-{}",
            suffix
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                staging = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return detail(500, format!("nothing published: {error}")),
        }
    }
    let Some(staging_dir) = staging else {
        return detail(500, "nothing published: could not create staging folder");
    };
    let delivery = staging_dir.join("delivery");
    let publish = (|| -> Result<PathBuf, String> {
        fs::create_dir(&delivery).map_err(|error| error.to_string())?;
        let md_path = delivery.join(&md_name);
        write_file_verified(&md_path, content_bytes)?;
        for (target, bytes) in &image_bytes {
            let destination = delivery.join(target);
            write_file_verified(&destination, bytes)?;
        }
        let manifest_path = delivery.join(&manifest_name);
        write_file_verified(&manifest_path, &manifest_bytes)?;
        if fs::read(&md_path).ok().as_deref() != Some(content_bytes) {
            return Err(
                "Export verification failed: reopened Markdown differs from the snapshot"
                    .to_owned(),
            );
        }
        fs::rename(&delivery, &out_dir).map_err(|error| error.to_string())?;
        Ok(out_dir.join(&md_name))
    })();
    let _ = fs::remove_dir_all(&staging_dir);
    let md_path = match publish {
        Ok(path) => path,
        Err(error) => return detail(500, format!("nothing published: {error}")),
    };
    // Return absolute output paths while the manifest names files relative to the folder.
    let absolute_outputs = json!({
        "md": {
            "path": md_path.to_string_lossy(),
            "verified": true,
            "images": parsed.images.len(),
        }
    });
    Response::json(
        200,
        &json!({
            "snapshot_sha256": hex_sha256(content_bytes),
            "requested": formats.clone(),
            "unavailable": Value::Object(unavailable),
            "unavailable_codes": Value::Object(unavailable_codes),
            "ok": true,
            "out_dir": out_dir.to_string_lossy(),
            "outputs": absolute_outputs,
            "formats": availability_for(&formats),
        }),
    )
}

/// Entrypoint wired from `web_server::dispatch` before the generic `/api/fs/*` router.
pub(crate) fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    match request.path.as_str() {
        "/api/fs/export-report/preflight" => Some(preflight_route(request)),
        "/api/fs/export-report" => Some(export_route(request, home)),
        _ => None,
    }
}
