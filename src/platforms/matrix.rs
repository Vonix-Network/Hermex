use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::discord::chunk_message;
use super::webhook::http_request;
use super::whatsapp::{backoff, summarize_body};
use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, OutboundMessage, PlatformAdapter,
    TurnRequest,
};

pub const MATRIX_MAX_MESSAGE_LENGTH: usize = 15_000;
pub const MATRIX_MAX_CONTENT_BYTES: usize = 45_000;
pub const MATRIX_MEDIA_MAX_BYTES: u64 = 100 * 1024 * 1024;

fn ascii_lower(text: &str) -> String {
    text.trim().to_ascii_lowercase()
}

fn user_localpart(user_id: &str) -> String {
    let trimmed = user_id.trim();
    let without_at = trimmed.strip_prefix('@').unwrap_or(trimmed);
    without_at.split(':').next().unwrap_or("").to_string()
}

fn server_of(room_id: &str) -> Option<String> {
    room_id
        .split_once(':')
        .map(|(_, server)| server.trim().to_string())
        .filter(|server| !server.is_empty())
}

pub fn content_bytes(content: &Value) -> usize {
    serde_json::to_string(content)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

fn is_self_sender(bot_user_id: &str, sender: &str) -> bool {
    let own = ascii_lower(bot_user_id);
    own.is_empty() || ascii_lower(sender) == own
}

fn is_system_or_bridge_sender(sender: &str) -> bool {
    let localpart = sender
        .trim()
        .trim_start_matches('@')
        .split(':')
        .next()
        .unwrap_or("");
    localpart.is_empty() || localpart.starts_with('_')
}

pub fn is_bot_mentioned(
    bot_user_id: &str,
    body: &str,
    formatted_body: Option<&str>,
    mention_user_ids: &[String],
) -> bool {
    let bot = bot_user_id.trim();
    if bot.is_empty() {
        return false;
    }
    if mention_user_ids.iter().any(|id| id == bot) {
        return true;
    }
    if body.is_empty() && formatted_body.unwrap_or("").is_empty() {
        return false;
    }
    if body.contains(bot) {
        return true;
    }
    let localpart = user_localpart(bot);
    if !localpart.is_empty() && contains_word_case_insensitive(body, &localpart) {
        return true;
    }
    formatted_body.is_some_and(|html| html.contains(&format!("matrix.to/#/{bot}")))
}

fn contains_word_case_insensitive(haystack: &str, needle: &str) -> bool {
    let lower_hay = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    if lower_needle.is_empty() {
        return false;
    }
    let mut cursor = 0usize;
    while let Some(relative) = lower_hay[cursor..].find(&lower_needle) {
        let start = cursor + relative;
        let end = start + lower_needle.len();
        let boundary_before = lower_hay[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
        let boundary_after = lower_hay[end..]
            .chars()
            .next()
            .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
        if boundary_before && boundary_after {
            return true;
        }
        cursor = start + lower_needle.len().max(1);
    }
    false
}

pub fn strip_mention(text: &str, bot_user_id: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let bot = bot_user_id.trim();
    let mut body = text.to_string();
    if !bot.is_empty() {
        body = body.replace(bot, "");
    }
    let localpart = user_localpart(bot);
    if !localpart.is_empty() {
        body = remove_localpart_mention(&body, &localpart);
    }
    while body.contains("  ") || body.contains("\t\t") {
        body = body.replace("  ", " ").replace("\t\t", "\t");
    }
    body = remove_space_before_punctuation(&body);
    body.trim().to_string()
}

fn remove_localpart_mention(text: &str, localpart: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = format!("@{}", localpart.to_ascii_lowercase());
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(relative) = lower[cursor..].find(&needle) {
        let start = cursor + relative;
        let after = start + needle.len();
        let before_word = lower[..start]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
        let after_boundary = lower[after..]
            .chars()
            .next()
            .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
        if before_word || !after_boundary {
            out.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }
        out.push_str(&text[cursor..start]);
        cursor = after;
    }
    out.push_str(&text[cursor..]);
    out
}

fn remove_space_before_punctuation(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], ',' | '.' | ';' | ':' | '!' | '?') {
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn normalize_bang_command(text: &str, known_commands: &[String]) -> String {
    if !text.starts_with('!') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut index = 1usize;
    if index >= chars.len() || !chars[index].is_ascii_alphabetic() {
        return text.to_string();
    }
    let mut name = String::new();
    while index < chars.len()
        && (chars[index].is_ascii_alphanumeric() || chars[index] == '_' || chars[index] == '-')
    {
        name.push(chars[index]);
        index += 1;
    }
    if index < chars.len() && !chars[index].is_whitespace() {
        return text.to_string();
    }
    let rest: String = chars[index..].iter().collect();
    let resolved = name.to_ascii_lowercase().replace('_', "-");
    let allowed = known_commands.is_empty()
        || known_commands.iter().any(|command| {
            let normalized = command
                .trim()
                .trim_start_matches('/')
                .to_ascii_lowercase()
                .replace('_', "-");
            normalized == resolved || normalized == name.to_ascii_lowercase()
        });
    if allowed {
        format!("/{resolved}{rest}")
    } else {
        text.to_string()
    }
}

fn pill_match(line: &str) -> Option<(String, String)> {
    let trimmed = line.strip_prefix('>')?;
    let trimmed = trimmed.trim_start();
    if !trimmed.starts_with('<') {
        return None;
    }
    let close = trimmed.find('>')?;
    let inner = &trimmed[1..close];
    if !inner.starts_with('@') {
        return None;
    }
    let rest = trimmed[close + 1..].trim_start();
    Some((inner.to_string(), rest.to_string()))
}

pub fn extract_reply_fallback(body: &str) -> (Option<String>, Option<String>) {
    if body.is_empty() || !body.starts_with("> ") {
        return (None, None);
    }
    let mut quoted_lines = Vec::new();
    let mut author: Option<String> = None;
    for line in body.split('\n') {
        if !line.starts_with("> ") {
            break;
        }
        let mut content = line[2..].to_string();
        if author.is_none() {
            if let Some((pill_author, rest)) = pill_match(line) {
                author = Some(pill_author);
                content = rest;
            }
        }
        quoted_lines.push(content);
    }
    let joined = quoted_lines.join("\n");
    let trimmed = joined.trim();
    (
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        },
        author,
    )
}

pub fn strip_reply_fallback(body: &str) -> String {
    if body.is_empty() || !body.starts_with("> ") {
        return body.to_string();
    }
    let mut stripped = Vec::new();
    let mut past_fallback = false;
    for line in body.split('\n') {
        if !past_fallback {
            if line.starts_with("> ") || line == ">" {
                continue;
            }
            past_fallback = true;
            if line.is_empty() {
                continue;
            }
        }
        stripped.push(line);
    }
    if stripped.is_empty() {
        body.to_string()
    } else {
        stripped.join("\n")
    }
}

pub fn split_reply_fallback(body: &str) -> (String, String) {
    if body.is_empty() || !body.starts_with("> ") {
        return (String::new(), body.to_string());
    }
    let lines: Vec<&str> = body.split('\n').collect();
    let mut idx = 0usize;
    while idx < lines.len() && (lines[idx].starts_with("> ") || lines[idx] == ">") {
        idx += 1;
    }
    if idx < lines.len() && lines[idx].is_empty() {
        idx += 1;
    }
    let head = lines[..idx].join("\n");
    if idx >= lines.len() {
        (head, String::new())
    } else {
        (format!("{head}\n"), lines[idx..].join("\n"))
    }
}

pub fn mxc_to_http(api_base: &str, mxc: &str) -> String {
    let Some(rest) = mxc.strip_prefix("mxc://") else {
        return mxc.to_string();
    };
    let Some((server, media_id)) = rest.split_once('/') else {
        return mxc.to_string();
    };
    format!(
        "{}/_matrix/client/v1/media/download/{server}/{media_id}",
        api_base.trim_end_matches('/')
    )
}

pub fn markdown_to_html(markdown: &str) -> String {
    if markdown.trim().is_empty() {
        return String::new();
    }
    // Protect fenced code blocks and inline code first.
    let mut placeholders: Vec<String> = Vec::new();
    let mut text = String::new();
    let chars: Vec<char> = markdown.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            let mut ticks = 0usize;
            while chars.get(i + ticks) == Some(&'`') {
                ticks += 1;
            }
            if ticks >= 3 {
                let open_end = i + ticks;
                let mut lang = String::new();
                let mut content_start = open_end;
                while content_start < chars.len()
                    && (chars[content_start].is_ascii_alphanumeric()
                        || matches!(chars[content_start], '_' | '+' | '-'))
                {
                    lang.push(chars[content_start]);
                    content_start += 1;
                }
                if chars.get(content_start) == Some(&'\n') {
                    content_start += 1;
                }
                let mut close = None;
                let mut scan = content_start;
                while scan < chars.len() {
                    if chars[scan] == '`' {
                        let mut count = 0usize;
                        while chars.get(scan + count) == Some(&'`') {
                            count += 1;
                        }
                        if count >= ticks {
                            close = Some(scan);
                            break;
                        }
                        scan += count;
                        continue;
                    }
                    scan += 1;
                }
                if let Some(close_start) = close {
                    let mut content_end = close_start;
                    if content_end > content_start && chars[content_end - 1] == '\n' {
                        content_end -= 1;
                    }
                    let mut inner: String = chars[content_start..content_end].iter().collect();
                    inner = inner
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    let html = if lang.is_empty() {
                        format!("<pre><code>{inner}</code></pre>")
                    } else {
                        format!("<pre><code class=\"language-{lang}\">{inner}</code></pre>")
                    };
                    let token = format!("\u{E000}{}\u{E001}", placeholders.len());
                    placeholders.push(html);
                    text.push_str(&token);
                    i = close_start + ticks;
                    continue;
                }
            }
            // inline code
            let mut j = i + 1;
            let mut found = None;
            while j < chars.len() {
                if chars[j] == '\n' {
                    break;
                }
                if chars[j] == '`' && j > i + 1 {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close) = found {
                let inner: String = chars[i + 1..close].iter().collect();
                let escaped = inner
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let token = format!("\u{E000}{}\u{E001}", placeholders.len());
                placeholders.push(format!("<code>{escaped}</code>"));
                text.push_str(&token);
                i = close + 1;
                continue;
            }
        }
        text.push(chars[i]);
        i += 1;
    }
    // Escape raw HTML.
    text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    // Links [display](url)
    text = convert_markdown_links(&text);
    // Inline emphasis.
    text = convert_inline_pairs(&text, "**", "<strong>", "</strong>");
    text = convert_inline_pairs(&text, "__", "<strong>", "</strong>");
    text = convert_inline_pairs(&text, "~~", "<del>", "</del>");
    text = convert_single_star_italic(&text);
    text = convert_underscore_italic(&text);
    // Line-level blocks.
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        if let Some(heading) = heading_line(trimmed) {
            out.push(heading);
            continue;
        }
        if trimmed.trim() == "---" || trimmed.trim() == "***" || trimmed.trim() == "___" {
            out.push("<hr>".into());
            continue;
        }
        if let Some(quote) = trimmed.strip_prefix("> ") {
            out.push(format!("<blockquote>{quote}</blockquote>"));
            continue;
        }
        out.push(line.to_string());
    }
    let mut html = out.join("<br>\n");
    // Cleanup `<br>` immediately after block opens/before closes.
    for block in [
        "<blockquote>",
        "<h1>",
        "<h2>",
        "<h3>",
        "<h4>",
        "<h5>",
        "<h6>",
    ] {
        html = html.replace(&format!("{block}<br>\n"), block);
    }
    for block in [
        "</blockquote>",
        "</h1>",
        "</h2>",
        "</h3>",
        "</h4>",
        "</h5>",
        "</h6>",
        "<hr>",
    ] {
        html = html.replace(&format!("<br>\n{block}"), block);
    }
    // Restore placeholders.
    for (index, value) in placeholders.iter().enumerate() {
        html = html.replace(&format!("\u{E000}{index}\u{E001}"), value);
    }
    html
}

fn heading_line(trimmed: &str) -> Option<String> {
    let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        let inner = trimmed[hashes..].trim();
        Some(format!("<h{hashes}>{inner}</h{hashes}>"))
    } else {
        None
    }
}

fn sanitize_url(url: &str) -> String {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let dangerous = ["javascript:", "data:", "vbscript:"]
        .iter()
        .any(|prefix| lower.starts_with(prefix));
    if dangerous {
        return String::new();
    }
    trimmed
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn convert_markdown_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close) = (i + 1..chars.len()).find(|idx| chars[*idx] == ']') {
                if chars.get(close + 1) == Some(&'(') {
                    if let Some(paren) = (close + 2..chars.len()).find(|idx| chars[*idx] == ')') {
                        let display: String = chars[i + 1..close].iter().collect();
                        let url: String = chars[close + 2..paren].iter().collect();
                        if !url.contains('\n') && !display.contains('\n') {
                            let safe = sanitize_url(&url);
                            if !safe.is_empty() {
                                // Undo escaping of display ampersands? Display was already escaped.
                                out.push_str(&format!("<a href=\"{safe}\">{display}</a>"));
                                i = paren + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn convert_inline_pairs(text: &str, marker: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(relative) = text[cursor..].find(marker) else {
            out.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + relative;
        let inner_start = start + marker.len();
        let Some(close_rel) = text[inner_start..].find(marker) else {
            out.push_str(&text[cursor..]);
            break;
        };
        let inner_end = inner_start + close_rel;
        let inner = &text[inner_start..inner_end];
        if inner.is_empty() || inner.contains('\n') {
            out.push_str(&text[cursor..inner_start]);
            cursor = inner_start;
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(open);
        out.push_str(inner);
        out.push_str(close);
        cursor = inner_end + marker.len();
    }
    out
}

fn convert_single_star_italic(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '*'
            && chars
                .get(i + 1)
                .is_some_and(|c| !c.is_whitespace() && *c != '*')
        {
            let mut j = i + 1;
            let mut close = None;
            while j < chars.len() {
                if chars[j] == '\n' {
                    break;
                }
                if chars[j] == '*' && chars[j - 1] != '*' && chars.get(j + 1) != Some(&'*') {
                    close = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = close {
                let inner: String = chars[i + 1..end].iter().collect();
                out.push_str("<em>");
                out.push_str(&inner);
                out.push_str("</em>");
                i = end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn convert_underscore_italic(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        let prev_ok = i == 0 || !is_word(chars[i - 1]);
        if chars[i] == '_'
            && prev_ok
            && chars
                .get(i + 1)
                .is_some_and(|ch| *ch != '_' && !ch.is_whitespace())
        {
            let mut j = i + 1;
            let mut close = None;
            while j < chars.len() {
                if chars[j] == '_'
                    && chars[j - 1] != '_'
                    && chars.get(j + 1).is_none_or(|ch| !is_word(*ch))
                {
                    close = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = close {
                let inner: String = chars[i + 1..end].iter().collect();
                out.push_str("<em>");
                out.push_str(&inner);
                out.push_str("</em>");
                i = end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn protected_ranges_for_mentions(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            let mut ticks = 0usize;
            while chars.get(i + ticks) == Some(&'`') {
                ticks += 1;
            }
            if ticks >= 3 {
                let mut scan = i + ticks;
                while scan < chars.len() {
                    if chars[scan] == '`' {
                        let mut count = 0usize;
                        while chars.get(scan + count) == Some(&'`') {
                            count += 1;
                        }
                        if count >= ticks {
                            ranges.push((i, scan + ticks));
                            i = scan + ticks;
                            break;
                        }
                        scan += count;
                        continue;
                    }
                    scan += 1;
                }
                if ranges.last().is_some_and(|(s, _)| *s == i) {
                    continue;
                }
            }
            let mut scan = i + 1;
            let mut found = None;
            while scan < chars.len() && chars[scan] != '\n' {
                if chars[scan] == '`' {
                    found = Some(scan + 1);
                    break;
                }
                scan += 1;
            }
            if let Some(end) = found {
                ranges.push((i, end));
                i = end;
                continue;
            }
        }
        if chars[i] == '[' {
            if let Some(close) = (i + 1..chars.len()).find(|idx| chars[*idx] == ']') {
                if chars.get(close + 1) == Some(&'(') {
                    if let Some(paren) = (close + 2..chars.len()).find(|idx| chars[*idx] == ')') {
                        ranges.push((i, paren + 1));
                        i = paren + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    ranges
}

fn in_ranges(ranges: &[(usize, usize)], pos: usize) -> bool {
    ranges.iter().any(|&(s, e)| pos >= s && pos < e)
}

fn is_mention_localpart_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '=' | '/' | '-')
}

fn is_server_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '.' || ch == '-'
}

fn extract_outbound_mentions(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let ranges = protected_ranges_for_mentions(text);
    let mut mentions: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '@' && !in_ranges(&ranges, i) {
            let before_ok = i == 0
                || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '/');
            if before_ok {
                let mut j = i + 1;
                while j < chars.len() && is_mention_localpart_char(chars[j]) {
                    j += 1;
                }
                if j > i + 1 && chars.get(j) == Some(&':') {
                    let mut k = j + 1;
                    while k < chars.len() && is_server_char(chars[k]) {
                        k += 1;
                    }
                    if k > j + 1 {
                        // optional :port
                        if chars.get(k) == Some(&':') {
                            let mut p = k + 1;
                            while p < chars.len() && chars[p].is_ascii_digit() {
                                p += 1;
                            }
                            if p > k + 1 {
                                k = p;
                            }
                        }
                        let mention: String = chars[i..k].iter().collect();
                        if mention != "@room" && !mentions.contains(&mention) {
                            mentions.push(mention);
                        }
                        i = k;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    mentions
}

fn has_room_mention(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let ranges = protected_ranges_for_mentions(text);
    let needle: Vec<char> = "@room".chars().collect();
    let mut i = 0usize;
    while i + needle.len() <= chars.len() {
        if !in_ranges(&ranges, i) && chars[i..i + needle.len()] == needle[..] {
            let before_ok = i == 0
                || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '/');
            let after = chars.get(i + needle.len()).copied();
            let after_ok = after.is_none_or(|ch| {
                !(ch.is_alphanumeric() || ch == '_' || ch == ':' || ch == '.' || ch == '-')
            });
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn inject_outbound_mention_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let ranges = protected_ranges_for_mentions(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '@' && !in_ranges(&ranges, i) {
            let before_ok = i == 0
                || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '/');
            if before_ok {
                let mut j = i + 1;
                while j < chars.len() && is_mention_localpart_char(chars[j]) {
                    j += 1;
                }
                if j > i + 1 && chars.get(j) == Some(&':') {
                    let mut k = j + 1;
                    while k < chars.len() && is_server_char(chars[k]) {
                        k += 1;
                    }
                    if k > j + 1 {
                        if chars.get(k) == Some(&':') {
                            let mut p = k + 1;
                            while p < chars.len() && chars[p].is_ascii_digit() {
                                p += 1;
                            }
                            if p > k + 1 {
                                k = p;
                            }
                        }
                        let mention: String = chars[i..k].iter().collect();
                        out.push_str(&format!("[{mention}](https://matrix.to/#/{mention})"));
                        i = k;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn build_text_message_content(text: &str) -> Value {
    build_text_message_content_with(text, "m.text", true)
}

pub fn build_text_message_content_with(
    text: &str,
    msgtype: &str,
    allow_room_mentions: bool,
) -> Value {
    let mentions = extract_outbound_mentions(text);
    let mut content = Map::new();
    content.insert("msgtype".into(), Value::String(msgtype.to_string()));
    content.insert("body".into(), Value::String(text.to_string()));
    let mut mention_obj = Map::new();
    if !mentions.is_empty() {
        mention_obj.insert(
            "user_ids".into(),
            Value::Array(mentions.iter().cloned().map(Value::String).collect()),
        );
    }
    if allow_room_mentions && has_room_mention(text) {
        mention_obj.insert("room".into(), Value::Bool(true));
    }
    if !mention_obj.is_empty() {
        content.insert("m.mentions".into(), Value::Object(mention_obj));
    }
    let injected = inject_outbound_mention_links(text);
    let html = markdown_to_html(&injected);
    if !html.is_empty() && html != text {
        content.insert(
            "format".into(),
            Value::String("org.matrix.custom.html".into()),
        );
        content.insert("formatted_body".into(), Value::String(html));
    }
    let mut value = Value::Object(content);
    if content_bytes(&value) > MATRIX_MAX_CONTENT_BYTES {
        if let Some(map) = value.as_object_mut() {
            map.remove("format");
            map.remove("formatted_body");
        }
    }
    value
}

pub fn apply_relation_metadata(
    content: &mut Value,
    reply_to: Option<&str>,
    thread_id: Option<&str>,
) {
    let Some(map) = content.as_object_mut() else {
        return;
    };
    if let Some(reply) = reply_to.filter(|value| !value.is_empty()) {
        map.insert(
            "m.relates_to".into(),
            json!({"m.in_reply_to": {"event_id": reply}}),
        );
    }
    if let Some(thread) = thread_id.filter(|value| !value.is_empty()) {
        let relates = map
            .entry("m.relates_to".to_string())
            .or_insert_with(|| json!({}));
        if let Some(relates_map) = relates.as_object_mut() {
            relates_map.insert("rel_type".into(), Value::String("m.thread".into()));
            relates_map.insert("event_id".into(), Value::String(thread.to_string()));
            relates_map.insert("is_falling_back".into(), Value::Bool(true));
            if !relates_map.contains_key("m.in_reply_to") {
                let fallback = reply_to.filter(|value| !value.is_empty()).unwrap_or(thread);
                relates_map.insert("m.in_reply_to".into(), json!({"event_id": fallback}));
            }
        }
    }
}

fn percent_encode_path_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub struct MatrixAdapter {
    config: AdapterConfig,
    dm_rooms: HashSet<String>,
    seen: VecDeque<String>,
    deliveries: HashMap<String, DeliveryAck>,
    delivery_order: VecDeque<String>,
    txn_counter: u64,
}

impl MatrixAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        Self {
            config,
            dm_rooms: HashSet::new(),
            seen: VecDeque::new(),
            deliveries: HashMap::new(),
            delivery_order: VecDeque::new(),
            txn_counter: 0,
        }
    }

    pub fn with_dm_rooms(mut self, rooms: &[&str]) -> Self {
        self.dm_rooms = rooms.iter().map(|room| (*room).to_string()).collect();
        self
    }

    fn remember_seen(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        if self.seen.iter().any(|existing| existing == id) {
            return true;
        }
        self.seen.push_back(id.to_string());
        let capacity = self.config.dedupe_capacity.max(1);
        while self.seen.len() > capacity {
            self.seen.pop_front();
        }
        false
    }

    fn room_allowed(&self, room_id: &str) -> bool {
        let allow = &self.config.allowed_channels;
        if allow.is_empty() {
            return true;
        }
        allow.iter().any(|entry| {
            let entry = entry.trim();
            entry == "*" || entry == room_id
        })
    }

    fn next_txn_id(&mut self) -> String {
        self.txn_counter = self.txn_counter.wrapping_add(1);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let mut bytes = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut bytes);
        let mut suffix = String::new();
        for byte in bytes {
            suffix.push_str(&format!("{byte:02x}"));
        }
        format!("hermes_{nanos}_{suffix}")
    }
}

use rand::RngCore;

fn matrix_retry_after(
    response: &super::webhook::HttpResponse,
    ceiling: Duration,
) -> Option<Duration> {
    if let Some(value) = response.header("Retry-After") {
        if let Ok(seconds) = value.trim().parse::<f64>() {
            if seconds.is_finite() && seconds >= 0.0 {
                return Some(Duration::from_secs_f64(seconds).min(ceiling));
            }
        }
    }
    let body = serde_json::from_str::<Value>(&response.body).ok()?;
    if let Some(ms) = body.get("retry_after_ms").and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
    }) {
        if ms.is_finite() && ms >= 0.0 {
            return Some(Duration::from_millis(ms as u64).min(ceiling));
        }
    }
    if let Some(seconds) = body.get("retry_after").and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
    }) {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some(Duration::from_secs_f64(seconds).min(ceiling));
        }
    }
    None
}

impl PlatformAdapter for MatrixAdapter {
    fn platform(&self) -> &'static str {
        "matrix"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let sender = message
            .get("sender")
            .and_then(Value::as_str)?
            .trim()
            .to_string();
        if is_self_sender(&self.config.bot_user_id, &sender) {
            return None;
        }
        if is_system_or_bridge_sender(&sender) {
            return None;
        }
        let room_id = message
            .get("room_id")
            .and_then(Value::as_str)?
            .trim()
            .to_string();
        if room_id.is_empty() {
            return None;
        }
        let event_id = message
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content = message.get("content").filter(|value| value.is_object())?;
        let msgtype = content.get("msgtype").and_then(Value::as_str).unwrap_or("");
        let is_direct_flag = message
            .get("is_direct")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || content
                .get("is_direct")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let is_dm = is_direct_flag || self.dm_rooms.contains(&room_id);
        if !is_dm && !self.room_allowed(&room_id) {
            return None;
        }
        if self.remember_seen(&event_id) {
            return None;
        }
        let relates_to = content.get("m.relates_to");
        if relates_to
            .and_then(|value| value.get("rel_type"))
            .and_then(Value::as_str)
            == Some("m.replace")
        {
            return None;
        }
        if msgtype == "m.notice" {
            return None;
        }
        let mut body = content
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut attachments = Vec::new();
        if matches!(msgtype, "m.image" | "m.audio" | "m.video" | "m.file") {
            let default_mime = match msgtype {
                "m.image" => "image/png",
                "m.audio" => "audio/ogg",
                "m.video" => "video/mp4",
                _ => "application/octet-stream",
            };
            let size = content
                .pointer("/info/size")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if size > MATRIX_MEDIA_MAX_BYTES {
                return None;
            }
            let raw_url = content.get("url").and_then(Value::as_str).unwrap_or("");
            if raw_url.starts_with("mxc://") {
                let mime = content
                    .pointer("/info/mimetype")
                    .and_then(Value::as_str)
                    .or_else(|| content.get("mimetype").and_then(Value::as_str))
                    .map(str::to_string)
                    .unwrap_or_else(|| default_mime.to_string());
                attachments.push(InboundAttachment {
                    id: event_id.clone(),
                    filename: if body.is_empty() {
                        "media".into()
                    } else {
                        body.clone()
                    },
                    mime: Some(mime),
                    url: mxc_to_http(&self.config.api_base, raw_url),
                    size,
                });
            } else if !raw_url.is_empty() {
                // Non-mxc download URLs are rejected: never fetch arbitrary remote URLs.
                return None;
            }
        } else if msgtype == "m.text" {
            // plain body
        } else if msgtype.is_empty() {
            // tolerate missing msgtype as text
        } else {
            return None;
        }
        if body.trim().is_empty() && attachments.is_empty() {
            return None;
        }
        let mention_ids: Vec<String> = content
            .pointer("/m.mentions/user_ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let formatted_body = content
            .get("formatted_body")
            .and_then(Value::as_str)
            .map(str::to_string);
        let thread_root = relates_to.and_then(|value| {
            (value.get("rel_type").and_then(Value::as_str) == Some("m.thread"))
                .then(|| {
                    value
                        .get("event_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .flatten()
        });
        let mentioned = is_bot_mentioned(
            &self.config.bot_user_id,
            &body,
            formatted_body.as_deref(),
            &mention_ids,
        );
        if !is_dm
            && self.config.trigger.require_mention
            && thread_root.is_none()
            && !mentioned
            && !body.trim_start().starts_with('/')
        {
            return None;
        }
        if mentioned && self.config.trigger.require_mention {
            let reply_to = relates_to
                .and_then(|value| value.pointer("/m.in_reply_to/event_id"))
                .and_then(Value::as_str);
            if reply_to.is_some() {
                let (head, tail) = split_reply_fallback(&body);
                let stripped_tail = strip_mention(&tail, &self.config.bot_user_id);
                body = format!("{head}{stripped_tail}");
            } else {
                body = strip_mention(&body, &self.config.bot_user_id);
            }
        }
        let reply_to = relates_to
            .and_then(|value| value.pointer("/m.in_reply_to/event_id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if reply_to.is_some() && body.starts_with("> ") {
            let (_quoted, _author) = extract_reply_fallback(&body);
            body = strip_reply_fallback(&body);
        }
        body = normalize_bang_command(&body, &self.config.known_commands);
        if body.trim().is_empty() && attachments.is_empty() {
            return None;
        }
        let session_key = match &thread_root {
            Some(root) => format!("matrix:{room_id}:{root}"),
            None => format!("matrix:{room_id}"),
        };
        let raw_id = if event_id.is_empty() {
            message
                .get("origin_server_ts")
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default()
        } else {
            event_id.clone()
        };
        let author_name = user_localpart(&sender);
        let command = {
            let trimmed = body.trim();
            if trimmed.starts_with('/') {
                trimmed
                    .split_whitespace()
                    .next()
                    .and_then(|token| token.strip_prefix('/'))
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            } else {
                None
            }
        };
        Some(TurnRequest {
            platform: "matrix".into(),
            source: "matrix".into(),
            session_key,
            guild_id: server_of(&room_id),
            channel_id: room_id,
            parent_channel_id: thread_root,
            author_id: sender,
            author_name,
            text: body,
            attachments,
            reply_to,
            raw_id,
            command,
        })
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        if outbound.text.trim().is_empty() && outbound.tool_output.is_none() {
            return Ok(DeliveryAck {
                message_ids: Vec::new(),
                chunks: 0,
            });
        }
        if let Some(key) = outbound.delivery_id.as_deref() {
            if let Some(ack) = self.deliveries.get(key) {
                return Ok(ack.clone());
            }
        }
        let room_id = outbound.channel_id.trim();
        if room_id.is_empty() {
            return Err(DeliveryError::InvalidMessage("room_id is empty".into()));
        }
        let mut text = outbound.text.clone();
        if let Some(tool) = &outbound.tool_output {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            if !tool.title.trim().is_empty() {
                text.push_str(tool.title.trim());
                text.push('\n');
            }
            text.push_str(&tool.body);
        }
        if text.trim().is_empty() {
            return Ok(DeliveryAck {
                message_ids: Vec::new(),
                chunks: 0,
            });
        }
        // Chunk by character length, then enforce the event content byte cap.
        let mut chunks: Vec<String> = Vec::new();
        for piece in chunk_message(&text, MATRIX_MAX_MESSAGE_LENGTH) {
            let mut remaining: Vec<char> = piece.chars().collect();
            while !remaining.is_empty() {
                let mut content = build_text_message_content(&remaining.iter().collect::<String>());
                apply_relation_metadata(&mut content, outbound.reply_to.as_deref(), None);
                if content_bytes(&content) <= MATRIX_MAX_CONTENT_BYTES {
                    chunks.push(remaining.iter().collect());
                    break;
                }
                // Binary search the largest prefix that fits the content byte cap.
                let mut low = 1usize;
                let mut high = remaining.len();
                while low < high {
                    let mid = (low + high).div_ceil(2);
                    let candidate: String = remaining[..mid].iter().collect();
                    let mut content = build_text_message_content(&candidate);
                    apply_relation_metadata(&mut content, outbound.reply_to.as_deref(), None);
                    if content_bytes(&content) <= MATRIX_MAX_CONTENT_BYTES {
                        low = mid;
                    } else {
                        high = mid - 1;
                    }
                }
                let split = low.max(1);
                chunks.push(remaining[..split].iter().collect());
                remaining = remaining[split..].to_vec();
            }
        }
        if chunks.is_empty() {
            chunks.push(text);
        }
        let encoded_room = percent_encode_path_component(room_id);
        let token = self.config.bot_token.expose().to_string();
        let headers = vec![
            ("Authorization".to_string(), format!("Bearer {token}")),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let mut message_ids = Vec::new();
        for chunk in &chunks {
            let mut content = build_text_message_content(chunk);
            apply_relation_metadata(&mut content, outbound.reply_to.as_deref(), None);
            let body = serde_json::to_string(&content)
                .map_err(|error| DeliveryError::InvalidMessage(error.to_string()))?;
            let max_attempts = self.config.max_attempts.max(1);
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                let txn = self.next_txn_id();
                let path =
                    format!("/_matrix/client/v3/rooms/{encoded_room}/send/m.room.message/{txn}");
                match http_request(
                    "PUT",
                    &self.config.api_base,
                    &path,
                    &headers,
                    Some(&body),
                    self.config.http_timeout,
                ) {
                    Ok(response) if (200..300).contains(&response.status) => {
                        let event_id = serde_json::from_str::<Value>(&response.body)
                            .ok()
                            .and_then(|value| value.get("event_id").cloned())
                            .and_then(|value| value.as_str().map(str::to_string))
                            .filter(|value| !value.is_empty());
                        if let Some(event_id) = event_id {
                            message_ids.push(event_id);
                        }
                        break;
                    }
                    Ok(response) if response.status == 429 => {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::RateLimited {
                                attempts: attempt,
                                body: summarize_body(&response.body),
                            });
                        }
                        let delay = matrix_retry_after(&response, self.config.retry_after_ceiling)
                            .unwrap_or_else(|| backoff(&self.config, attempt));
                        std::thread::sleep(delay);
                    }
                    Ok(response) if (500..600).contains(&response.status) => {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::ServerError {
                                status: response.status,
                                attempts: attempt,
                                body: summarize_body(&response.body),
                            });
                        }
                        std::thread::sleep(backoff(&self.config, attempt));
                    }
                    Ok(response) => {
                        return Err(DeliveryError::Permanent {
                            status: response.status,
                            body: summarize_body(&response.body),
                        });
                    }
                    Err(DeliveryError::Transport(message)) => {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::Transport(message));
                        }
                        std::thread::sleep(backoff(&self.config, attempt));
                    }
                    Err(other) => return Err(other),
                }
            }
        }
        let ack = DeliveryAck {
            message_ids,
            chunks: chunks.len(),
        };
        if let Some(key) = outbound.delivery_id.as_deref() {
            self.deliveries.insert(key.to_string(), ack.clone());
            self.delivery_order.push_back(key.to_string());
            let capacity = self.config.dedupe_capacity.max(1);
            while self.delivery_order.len() > capacity {
                if let Some(oldest) = self.delivery_order.pop_front() {
                    self.deliveries.remove(&oldest);
                }
            }
        }
        Ok(ack)
    }
}
