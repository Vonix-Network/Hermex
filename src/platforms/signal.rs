use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{json, Value};

use super::webhook::http_request;
use super::whatsapp::{backoff, retry_after_delay, summarize_body};
use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, OutboundMessage, PlatformAdapter,
    TurnRequest,
};

pub const SIGNAL_MAX_MESSAGE_LENGTH: usize = 8000;
pub const SIGNAL_ATTACHMENT_MAX_BYTES: u64 = 100 * 1024 * 1024;

pub const STYLE_BOLD: &str = "BOLD";
pub const STYLE_ITALIC: &str = "ITALIC";
pub const STYLE_STRIKETHROUGH: &str = "STRIKETHROUGH";
pub const STYLE_MONOSPACE: &str = "MONOSPACE";

type CharStyle = (usize, usize, &'static str);

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn clamp_style(style: CharStyle, start: usize, end: usize) -> Option<CharStyle> {
    let (s, e, tag) = style;
    let (ns, ne) = (s.max(start), e.min(end));
    if ns < ne {
        Some((ns, ne, tag))
    } else {
        None
    }
}

fn splice(
    chars: &mut Vec<char>,
    styles: &mut Vec<CharStyle>,
    start: usize,
    end: usize,
    replacement: &str,
    add: Option<CharStyle>,
) {
    let old_len = end.saturating_sub(start);
    let new_chars: Vec<char> = replacement.chars().collect();
    let new_len = new_chars.len();
    if end > chars.len() || start > end {
        return;
    }
    chars.splice(start..end, new_chars);
    let delta = new_len as isize - old_len as isize;
    let mut updated = Vec::with_capacity(styles.len() + usize::from(add.is_some()));
    for &(s, e, tag) in styles.iter() {
        if e <= start {
            updated.push((s, e, tag));
        } else if s >= end {
            let shifted_s = (s as isize + delta).max(0) as usize;
            let shifted_e = (e as isize + delta).max(0) as usize;
            updated.push((shifted_s, shifted_e, tag));
        } else {
            // A style overlapping an edit (only code block ranges are edited around
            // headings/inline delimiters outside them).
            let new_s = if s < start { s } else { start };
            let new_e = if e > end {
                ((e as isize + delta).max(new_s as isize)) as usize
            } else {
                start
            };
            if new_s < new_e {
                updated.push((new_s, new_e, tag));
            }
        }
    }
    if let Some((s, e, tag)) = add {
        if s < e && e <= chars.len() {
            updated.push((s, e, tag));
        }
    }
    *styles = updated;
}

fn normalize_bullets(chars: &mut Vec<char>, styles: &mut Vec<CharStyle>) {
    let mut text: String = chars.iter().collect();
    // Operate line by line without regex; preserve trailing newline shape.
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<usize> = None;
    let mut first = true;
    for line in text.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let trimmed = line.trim_start();
        let ticks = trimmed.chars().take_while(|ch| *ch == '`').count();
        if ticks >= 3 {
            if let Some(open) = fence {
                if ticks >= open {
                    fence = None;
                }
            } else {
                fence = Some(ticks);
            }
            out.push_str(line);
            continue;
        }
        if fence.is_some() {
            out.push_str(line);
            continue;
        }
        let bytes = line.as_bytes();
        let mut leading = 0usize;
        while leading < bytes.len()
            && leading < 3
            && (bytes[leading] == b' ' || bytes[leading] == b'\t')
        {
            leading += 1;
        }
        let rest = &line[leading..];
        let mut marker_len = 0usize;
        if rest.starts_with('-') || rest.starts_with('*') || rest.starts_with('+') {
            marker_len = 1;
        }
        if marker_len == 1
            && rest[1..].starts_with(|ch: char| ch == ' ' || ch == '\t')
            && !rest[1..].trim().is_empty()
        {
            let after = rest[1..].trim_start_matches([' ', '\t']);
            out.push_str(&line[..leading]);
            out.push_str("• ");
            out.push_str(after);
        } else {
            out.push_str(line);
        }
    }
    text = out;
    let new_chars: Vec<char> = text.chars().collect();
    let delta = new_chars.len() as isize - chars.len() as isize;
    if delta != 0 {
        *styles = styles
            .iter()
            .filter_map(|&(s, e, tag)| clamp_style((s, e, tag), 0, chars.len()))
            .collect();
    }
    // Bullet replacement changes offsets after the line when line length changes;
    // recompute is overkill here: bullets only change `- ` (2 chars) to `• ` (2 chars),
    // so offset deltas are zero except the marker itself maps `-`→`•` (1 char → 1 char).
    *chars = new_chars;
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or_else(|| trimmed.strip_prefix('|').unwrap_or(trimmed));
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                current.push(ch);
            }
            '`' => {
                in_code = !in_code;
                current.push(ch);
            }
            '|' if !in_code => {
                cells.push(current.trim().to_string());
                current.clear();
            }
            other => current.push(other),
        }
    }
    cells.push(current.trim().to_string());
    cells
}

fn is_table_divider(line: &str) -> bool {
    let cells = split_table_row(line);
    cells.len() > 1
        && cells.iter().all(|cell| {
            let trimmed = cell.trim();
            let core = trimmed.trim_matches(':');
            trimmed.starts_with(':')
                || trimmed.ends_with(':')
                || true && core.len() >= 3 && core.chars().all(|ch| ch == '-')
        })
}

fn disp_width(text: &str) -> usize {
    text.chars().count()
}

fn render_vertical(rows: &[Vec<String>], width: usize) -> String {
    let headers: Vec<String> = if rows
        .first()
        .is_some_and(|first| first.len() > 1 && !first.iter().all(|cell| is_table_divider(cell)))
    {
        rows[0].clone()
    } else {
        (0..rows.iter().map(Vec::len).max().unwrap_or(0))
            .map(|index| format!("Column {}", index + 1))
            .collect()
    };
    let labels: Vec<String> = if rows
        .first()
        .is_some_and(|first| first.len() > 1 && !first.iter().all(|cell| is_table_divider(cell)))
    {
        headers.clone()
    } else {
        (0..rows.first().map(Vec::len).unwrap_or(0))
            .map(|index| format!("Column {}", index + 1))
            .collect()
    };
    let body_rows: &[Vec<String>] = if rows
        .first()
        .is_some_and(|first| first.len() > 1 && !first.iter().all(|cell| is_table_divider(cell)))
    {
        &rows[1..]
    } else {
        rows
    };
    let sep_count = width.clamp(20, 40).saturating_sub(2).max(20);
    let sep: String = "─".repeat(sep_count);
    let mut out = String::new();
    let labels_for_first = if headers.len() == body_rows.first().map(Vec::len).unwrap_or(0) {
        labels
    } else {
        (0..body_rows.first().map(Vec::len).unwrap_or(0))
            .map(|index| format!("Column {}", index + 1))
            .collect()
    };
    let first_row_labels = labels_for_first;
    for (row_index, row) in body_rows.iter().enumerate() {
        if row_index > 0 {
            out.push_str(&sep);
            out.push('\n');
        }
        for (cell_index, cell) in row.iter().enumerate() {
            let label = first_row_labels
                .get(cell_index)
                .cloned()
                .unwrap_or_else(|| format!("Column {}", cell_index + 1));
            if cell_index == 0 {
                out.push_str(&format!("{label}: {cell}\n"));
            } else {
                out.push_str(&format!("  {label}: {cell}\n"));
            }
        }
    }
    out.trim_end_matches('\n').to_string()
}

pub fn realign_markdown_tables(block: &str, available_width: usize) -> String {
    let rows: Vec<Vec<String>> = block
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(split_table_row)
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let mut widths = vec![3usize; cols];
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            if index < cols {
                widths[index] = widths[index].max(disp_width(cell));
            }
        }
    }
    let total: usize = widths.iter().sum::<usize>() + 3 * cols + 1;
    if total > available_width.max(20) {
        return render_vertical(&rows, available_width);
    }
    let mut out = String::new();
    for (row_index, row) in rows.iter().enumerate() {
        let mut line = String::from("|");
        for col in 0..cols {
            let cell = row.get(col).map(String::as_str).unwrap_or("");
            let pad = widths[col].saturating_sub(disp_width(cell));
            line.push(' ');
            line.push_str(cell);
            line.push_str(&" ".repeat(pad));
            line.push_str(" |");
        }
        out.push_str(&line);
        out.push('\n');
        if row_index == 0 {
            let mut divider = String::from("|");
            for col in 0..cols {
                divider.push(' ');
                divider.push_str(&"-".repeat(widths[col]));
                divider.push_str(" |");
            }
            out.push_str(&divider);
            out.push('\n');
        }
    }
    out.trim_end_matches('\n').to_string()
}

fn fence_tables(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut fence = false;
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        let ticks = trimmed.chars().take_while(|ch| *ch == '`').count();
        if ticks >= 3 {
            fence = !fence;
            out.push(line.to_string());
            index += 1;
            continue;
        }
        if fence {
            out.push(line.to_string());
            index += 1;
            continue;
        }
        if line.contains('|')
            && index + 1 < lines.len()
            && lines[index + 1].contains('|')
            && is_table_divider(lines[index + 1])
        {
            let start = index;
            while index < lines.len()
                && !lines[index].trim().is_empty()
                && lines[index].contains('|')
            {
                index += 1;
            }
            let block = lines[start..index].join("\n");
            out.push("```".into());
            out.push(realign_markdown_tables(&block, 40));
            out.push("```".into());
            continue;
        }
        out.push(line.to_string());
        index += 1;
    }
    out.join("\n")
}

fn normalize_newlines(text: &str) -> String {
    let mut out = text.trim().to_string();
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

fn unwrap_fences(chars: &mut Vec<char>, styles: &mut Vec<CharStyle>) -> Vec<(usize, usize)> {
    let mut code_blocks: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while cursor < chars.len() {
        if chars.get(cursor) == Some(&'`') {
            let mut ticks = 0usize;
            while chars.get(cursor + ticks) == Some(&'`') {
                ticks += 1;
            }
            if ticks >= 3 {
                let open_end = cursor + ticks;
                // optional language [A-Za-z0-9_+-]* then optional newline
                let mut content_start = open_end;
                while content_start < chars.len()
                    && (chars[content_start].is_ascii_alphanumeric()
                        || matches!(chars[content_start], '_' | '+' | '-'))
                {
                    content_start += 1;
                }
                if chars.get(content_start) == Some(&'\n') {
                    content_start += 1;
                }
                // find closing fence of at least `ticks` backticks
                let mut close = None;
                let mut scan = content_start;
                while scan < chars.len() {
                    if chars[scan] == '`' {
                        let mut count = 0usize;
                        while chars.get(scan + count) == Some(&'`') {
                            count += 1;
                        }
                        if count >= ticks {
                            close = Some((scan, count));
                            break;
                        }
                        scan += count;
                        continue;
                    }
                    scan += 1;
                }
                let Some((close_start, close_count)) = close else {
                    cursor += ticks;
                    continue;
                };
                let mut content_end = close_start;
                if content_end > content_start && chars[content_end - 1] == '\n' {
                    content_end -= 1;
                }
                let inner: String = chars[content_start..content_end].iter().collect();
                let block_start = cursor;
                let delta_before = block_start;
                splice(
                    chars,
                    styles,
                    cursor,
                    close_start + close_count,
                    &inner,
                    None,
                );
                let end = block_start + inner.chars().count();
                if end > delta_before {
                    code_blocks.push((block_start, end));
                    styles.push((block_start, end, STYLE_MONOSPACE));
                }
                cursor = end;
                continue;
            }
        }
        cursor += 1;
    }
    code_blocks
}

fn protected_ranges(styles: &[CharStyle], code_blocks: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = styles.iter().map(|&(s, e, _)| (s, e)).collect();
    ranges.extend_from_slice(code_blocks);
    ranges.sort();
    ranges
}

fn in_ranges(ranges: &[(usize, usize)], pos: usize) -> bool {
    ranges.iter().any(|&(s, e)| pos >= s && pos < e)
}

fn find_inline_matches(
    chars: &[char],
    ranges: &[(usize, usize)],
    pattern: usize,
) -> Vec<(usize, usize, usize, usize, &'static str)> {
    // Returns (outer_start, outer_end, inner_start, inner_end, style)
    let mut matches = Vec::new();
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        if in_ranges(ranges, i) {
            i += 1;
            continue;
        }
        let found = match pattern {
            // inline code `...` (no newline)
            0 => {
                if chars[i] != '`' {
                    None
                } else {
                    let mut j = i + 1;
                    while j < n && chars[j] != '`' && chars[j] != '\n' && !in_ranges(ranges, j) {
                        j += 1;
                    }
                    if j > i + 1 && j < n && chars[j] == '`' && !in_ranges(ranges, j) {
                        Some((i, j + 1, i + 1, j, STYLE_MONOSPACE))
                    } else {
                        None
                    }
                }
            }
            // **bold**
            1 => {
                if chars.get(i) == Some(&'*')
                    && chars.get(i + 1) == Some(&'*')
                    && !in_ranges(ranges, i + 1)
                {
                    let mut j = i + 2;
                    while j + 1 < n {
                        if in_ranges(ranges, j) {
                            break;
                        }
                        if chars[j] == '*' && chars[j + 1] == '*' && j > i + 2 {
                            break;
                        }
                        if chars[j] == '\n' {
                            j = n;
                            break;
                        }
                        j += 1;
                    }
                    if j > i + 2
                        && j + 1 < n
                        && chars[j] == '*'
                        && chars[j + 1] == '*'
                        && !in_ranges(ranges, j)
                    {
                        Some((i, j + 2, i + 2, j, STYLE_BOLD))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            // __bold__
            2 => {
                if chars.get(i) == Some(&'_')
                    && chars.get(i + 1) == Some(&'_')
                    && !in_ranges(ranges, i + 1)
                {
                    let mut j = i + 2;
                    while j + 1 < n {
                        if in_ranges(ranges, j) {
                            break;
                        }
                        if chars[j] == '\n' {
                            j = n;
                            break;
                        }
                        if chars[j] == '_' && chars[j + 1] == '_' && j > i + 2 {
                            break;
                        }
                        j += 1;
                    }
                    if j > i + 2
                        && j + 1 < n
                        && chars[j] == '_'
                        && chars[j + 1] == '_'
                        && !in_ranges(ranges, j)
                    {
                        Some((i, j + 2, i + 2, j, STYLE_BOLD))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            // ~~strike~~
            3 => {
                if chars.get(i) == Some(&'~')
                    && chars.get(i + 1) == Some(&'~')
                    && !in_ranges(ranges, i + 1)
                {
                    let mut j = i + 2;
                    while j + 1 < n {
                        if in_ranges(ranges, j) {
                            break;
                        }
                        if chars[j] == '\n' {
                            j = n;
                            break;
                        }
                        if chars[j] == '~' && chars[j + 1] == '~' && j > i + 2 {
                            break;
                        }
                        j += 1;
                    }
                    if j > i + 2
                        && j + 1 < n
                        && chars[j] == '~'
                        && chars[j + 1] == '~'
                        && !in_ranges(ranges, j)
                    {
                        Some((i, j + 2, i + 2, j, STYLE_STRIKETHROUGH))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            // *italic*
            4 => {
                let prev_ok = i == 0 || chars[i - 1] != '*';
                let next_ok = chars.get(i + 1).is_some_and(|ch| *ch != '*' && *ch != ' ');
                if chars[i] == '*' && prev_ok && next_ok && !in_ranges(ranges, i) {
                    let mut j = i + 1;
                    let mut found = None;
                    while j < n {
                        if in_ranges(ranges, j) {
                            break;
                        }
                        if chars[j] == '*'
                            && chars[j - 1] != '*'
                            && chars.get(j + 1) != Some(&'*')
                            && j > i + 1
                        {
                            found = Some(j);
                            break;
                        }
                        j += 1;
                    }
                    found.map(|j| (i, j + 1, i + 1, j, STYLE_ITALIC))
                } else {
                    None
                }
            }
            // _italic_
            _ => {
                let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
                let prev_ok = i == 0 || !is_word(chars[i - 1]);
                let next_ok = chars.get(i + 1).is_some_and(|ch| *ch != '_');
                if chars[i] == '_' && prev_ok && next_ok {
                    let mut j = i + 1;
                    let mut found = None;
                    while j < n {
                        if in_ranges(ranges, j) {
                            break;
                        }
                        if chars[j] == '_'
                            && chars[j - 1] != '_'
                            && chars.get(j + 1).is_none_or(|ch| !is_word(*ch))
                            && j > i + 1
                        {
                            found = Some(j);
                            break;
                        }
                        j += 1;
                    }
                    found.map(|j| (i, j + 1, i + 1, j, STYLE_ITALIC))
                } else {
                    None
                }
            }
        };
        if let Some((start, end, inner_start, inner_end, _style)) = found {
            matches.push((start, end, inner_start, inner_end, found.unwrap().4));
            i = end;
        } else {
            i += 1;
        }
    }
    matches
}

/// Convert markdown into Signal plain text and Signal text-style spans
/// (`"{utf16_start}:{utf16_len}:{STYLE}"`).
pub fn markdown_to_signal(text: &str) -> (String, Vec<String>) {
    let normalized = normalize_newlines(text);
    let mut chars: Vec<char> = normalized.chars().collect();
    let mut styles: Vec<CharStyle> = Vec::new();
    normalize_bullets(&mut chars, &mut styles);
    let table_text: String = chars.iter().collect();
    let fenced = fence_tables(&table_text);
    if fenced != table_text {
        chars = fenced.chars().collect();
    }
    let code_blocks = unwrap_fences(&mut chars, &mut styles);

    // Headings outside code blocks.
    let mut cursor = 0usize;
    while cursor < chars.len() {
        if in_ranges(&code_blocks, cursor) {
            cursor += 1;
            continue;
        }
        let line_start = cursor;
        let mut line_end = cursor;
        while line_end < chars.len() && chars[line_end] != '\n' {
            line_end += 1;
        }
        let mut hashes = 0usize;
        while line_start + hashes < line_end && chars[line_start + hashes] == '#' && hashes < 6 {
            hashes += 1;
        }
        if hashes >= 1
            && line_start + hashes < line_end
            && (chars[line_start + hashes] == ' ' || chars[line_start + hashes] == '\t')
        {
            let mut content_start = line_start + hashes;
            while content_start < line_end
                && (chars[content_start] == ' ' || chars[content_start] == '\t')
            {
                content_start += 1;
            }
            let content: String = chars[content_start..line_end].iter().collect();
            let content_len = content.chars().count();
            let removed_start = line_start;
            let removed_end = content_start;
            let styles_before = styles.len();
            let _ = styles_before;
            // Remove prefix in one splice and record bold over replacement.
            splice(
                &mut chars,
                &mut styles,
                removed_start,
                removed_end,
                "",
                None,
            );
            if content_len > 0 {
                styles.push((line_start, line_start + content_len, STYLE_BOLD));
            }
            cursor = line_start + content_len;
        } else {
            cursor = line_end + usize::from(line_end < chars.len());
        }
    }

    for pattern in 0..6 {
        loop {
            let ranges = protected_ranges(&styles, &code_blocks);
            let matches = find_inline_matches(&chars, &ranges, pattern);
            if matches.is_empty() {
                break;
            }
            // Apply only the first match per pass so later scans see updated ranges.
            let (start, end, inner_start, inner_end, style) = matches[0];
            let inner: String = chars[inner_start..inner_end].iter().collect();
            let inner_len = inner.chars().count();
            splice(&mut chars, &mut styles, start, end, &inner, None);
            if inner_len > 0 {
                styles.push((start, start + inner_len, style));
            }
            if pattern == 0 {
                // Inline code ranges were added to styles, effectively protecting them.
            }
        }
    }

    // Convert char offsets to UTF-16 offsets.
    let mut utf16_prefix = Vec::with_capacity(chars.len() + 1);
    utf16_prefix.push(0usize);
    for ch in &chars {
        let last = *utf16_prefix.last().unwrap();
        utf16_prefix.push(last + ch.len_utf16());
    }
    let mut encoded: Vec<(usize, usize, &'static str)> = styles
        .into_iter()
        .filter_map(|(s, e, tag)| {
            if s >= e || e > chars.len() || e <= s {
                return None;
            }
            let start = utf16_prefix[s];
            let end = utf16_prefix[e];
            if start >= end {
                None
            } else {
                Some((start, end - start, tag))
            }
        })
        .collect();
    encoded.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
    let plain: String = chars.iter().collect();
    let styles_out = encoded
        .into_iter()
        .map(|(start, len, tag)| format!("{start}:{len}:{tag}"))
        .collect();
    (plain, styles_out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalMention {
    pub start: usize,
    pub length: usize,
    pub number: Option<String>,
    pub uuid: Option<String>,
}

pub fn mention_from_json(value: &Value) -> Option<SignalMention> {
    let start = value.get("start").and_then(Value::as_u64)? as usize;
    let length = value.get("length").and_then(Value::as_u64)? as usize;
    let field = |name: &str| {
        value.get(name).and_then(|item| match item {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    };
    Some(SignalMention {
        start,
        length,
        number: field("number"),
        uuid: field("uuid"),
    })
}

pub fn render_mentions(text: &str, mentions: &[SignalMention]) -> String {
    if mentions.is_empty() || !text.contains('\u{fffc}') {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    let mut ordered: Vec<&SignalMention> = mentions.iter().collect();
    ordered.sort_by(|a, b| b.start.cmp(&a.start));
    for mention in ordered {
        let replacement: String = mention
            .number
            .clone()
            .or_else(|| mention.uuid.clone())
            .unwrap_or_else(|| "user".into());
        let replacement = format!("@{replacement}");
        let end = mention
            .start
            .saturating_add(mention.length)
            .min(chars.len());
        if mention.start > end || mention.start > chars.len() {
            continue;
        }
        let new_chars: Vec<char> = replacement.chars().collect();
        chars.splice(mention.start..end, new_chars);
    }
    chars.iter().collect()
}

pub struct SignalChunk {
    pub text: String,
    pub styles: Vec<String>,
}

fn parse_style(style: &str) -> Option<(usize, usize, String)> {
    let mut parts = style.splitn(3, ':');
    let start: usize = parts.next()?.parse().ok()?;
    let len: usize = parts.next()?.parse().ok()?;
    let tag = parts.next()?.to_string();
    Some((start, len, tag))
}

pub fn split_signal_formatted_message(
    plain: &str,
    styles: &[String],
    limit: usize,
) -> Vec<SignalChunk> {
    let limit = limit.max(1);
    if utf16_len(plain) <= limit {
        return vec![SignalChunk {
            text: plain.to_string(),
            styles: styles.to_vec(),
        }];
    }
    let chars: Vec<char> = plain.chars().collect();
    let mut utf16_prefix = Vec::with_capacity(chars.len() + 1);
    utf16_prefix.push(0usize);
    for ch in &chars {
        let last = *utf16_prefix.last().unwrap();
        utf16_prefix.push(last + ch.len_utf16());
    }
    let max_chunk = limit.saturating_sub(10).max(1);
    let mut chunk_ranges: Vec<(usize, usize, usize, usize)> = Vec::new(); // char_start, char_end, u16_start, u16_end
    let mut cursor = 0usize;
    while cursor < chars.len() {
        let start_u16 = utf16_prefix[cursor];
        let target = start_u16 + max_chunk;
        let mut end = cursor;
        while end < chars.len() && utf16_prefix[end + 1] <= target {
            end += 1;
        }
        if end == cursor {
            end = cursor + 1;
        }
        let end_u16 = utf16_prefix[end];
        chunk_ranges.push((cursor, end, start_u16, end_u16));
        cursor = end;
    }
    let total = chunk_ranges.len();
    let parsed: Vec<(usize, usize, String)> = styles
        .iter()
        .filter_map(|style| parse_style(style))
        .collect();
    chunk_ranges
        .iter()
        .enumerate()
        .map(|(index, &(char_start, char_end, u16_start, u16_end))| {
            let mut text: String = chars[char_start..char_end].iter().collect();
            if total > 1 {
                text.push_str(&format!(" ({}/{total})", index + 1));
            }
            let chunk_styles = parsed
                .iter()
                .filter_map(|(s, len, tag)| {
                    let e = s + len;
                    let ns = (*s).max(u16_start);
                    let ne = e.min(u16_end);
                    if ns < ne {
                        Some(format!("{}:{}:{tag}", ns - u16_start, ne - ns))
                    } else {
                        None
                    }
                })
                .collect();
            SignalChunk {
                text,
                styles: chunk_styles,
            }
        })
        .collect()
}

pub struct SignalAdapter {
    config: AdapterConfig,
    seen: VecDeque<String>,
}

impl SignalAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        Self {
            config,
            seen: VecDeque::new(),
        }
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

    fn account(&self) -> String {
        self.config.bot_user_id.trim().to_string()
    }

    fn group_allowed(&self, group_id: &str) -> bool {
        let allow = &self.config.allowed_guilds;
        if allow.is_empty() {
            return false;
        }
        if allow.iter().any(|entry| entry.trim() == "*") {
            return true;
        }
        allow.iter().any(|entry| entry.trim() == group_id)
    }

    fn dm_allowed(&self, sender: &str) -> bool {
        let allow = &self.config.allowed_channels;
        if allow.is_empty() {
            return true;
        }
        allow.iter().any(|entry| {
            let entry = entry.trim();
            entry == "*" || entry == sender
        })
    }

    fn send_rpc(&self, params: Value) -> Result<(Option<String>, bool), SendRpcError> {
        let body = json!({
            "jsonrpc": "2.0",
            "method": "send",
            "params": params,
            "id": format!("send_{}", super::webhook::unix_now().saturating_mul(1000)),
        })
        .to_string();
        let headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        let response = http_request(
            "POST",
            &self.config.api_base,
            "/api/v1/rpc",
            &headers,
            Some(&body),
            self.config.http_timeout,
        )
        .map_err(|error| SendRpcError::Transport(error))?;
        match response.status {
            200..=299 => {
                let value: Value = serde_json::from_str(&response.body).map_err(|_| {
                    SendRpcError::Permanent(format!(
                        "invalid JSON-RPC response: {}",
                        summarize_body(&response.body)
                    ))
                })?;
                if let Some(error) = value.get("error") {
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let lower = message.to_ascii_lowercase();
                    let rate_limited = code == -5
                        || lower.contains("[429]")
                        || lower.contains("ratelimit")
                        || lower.contains("retrylaterexception")
                        || lower.contains("retry after");
                    if rate_limited {
                        let retry = error
                            .pointer("/data/response/results")
                            .and_then(Value::as_array)
                            .and_then(|results| {
                                results
                                    .iter()
                                    .filter_map(|item| {
                                        item.get("retryAfterSeconds").and_then(|v| {
                                            v.as_f64()
                                                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                        })
                                    })
                                    .max_by(|a, b| {
                                        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                                    })
                            })
                            .or_else(|| parse_retry_after_seconds(&message));
                        return Err(SendRpcError::RateLimited {
                            body: message,
                            retry_after: retry.map(Duration::from_secs_f64),
                        });
                    }
                    return Err(SendRpcError::Permanent(format!(
                        "signal error {code}: {message}"
                    )));
                }
                if let Some(results) = value.pointer("/result/results").and_then(Value::as_array) {
                    for entry in results {
                        if let Some(kind) = entry.get("type").and_then(Value::as_str) {
                            if !kind.eq_ignore_ascii_case("SUCCESS") {
                                let message =
                                    entry.get("failure").and_then(Value::as_str).unwrap_or(kind);
                                let lower = message.to_ascii_lowercase();
                                if lower.contains("ratelimit")
                                    || lower.contains("retry after")
                                    || lower.contains("[429]")
                                {
                                    return Err(SendRpcError::RateLimited {
                                        body: message.to_string(),
                                        retry_after: parse_retry_after_seconds(message)
                                            .map(Duration::from_secs_f64),
                                    });
                                }
                                return Err(SendRpcError::Permanent(message.to_string()));
                            }
                        }
                        if let Some(success) = entry.get("success").and_then(Value::as_bool) {
                            if !success {
                                let message = entry
                                    .get("failure")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Recipient delivery failed")
                                    .to_string();
                                return Err(SendRpcError::Permanent(message));
                            }
                        }
                    }
                }
                let timestamp = value
                    .pointer("/result/timestamp")
                    .and_then(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .filter(|s| !s.is_empty());
                Ok((timestamp, true))
            }
            429 => {
                let delay = retry_after_delay(&response, self.config.retry_after_ceiling);
                Err(SendRpcError::RateLimited {
                    body: summarize_body(&response.body),
                    retry_after: delay,
                })
            }
            500..=599 => Err(SendRpcError::Server(
                response.status,
                summarize_body(&response.body),
            )),
            status => Err(SendRpcError::Permanent(format!(
                "HTTP {status}: {}",
                summarize_body(&response.body)
            ))),
        }
    }
}

enum SendRpcError {
    Transport(DeliveryError),
    RateLimited {
        body: String,
        retry_after: Option<Duration>,
    },
    Server(u16, String),
    Permanent(String),
}

fn parse_retry_after_seconds(message: &str) -> Option<f64> {
    let lower = message.to_ascii_lowercase();
    let index = lower.find("retry after")?;
    let rest = lower[index + "retry after".len()..].trim_start();
    let number: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    number.parse::<f64>().ok()
}

impl PlatformAdapter for SignalAdapter {
    fn platform(&self) -> &'static str {
        "signal"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let envelope = message
            .get("envelope")
            .filter(|value| value.is_object())
            .unwrap_or(message);
        let account = self.account();
        let is_note_to_self = envelope.get("syncMessage").is_some();
        let mut data = envelope.clone();
        if let Some(sync) = envelope.get("syncMessage") {
            let sent = sync.get("sentMessage").or_else(|| {
                sync.pointer("/sentMessage/dataMessage")
                    .and_then(|_| sync.get("sentMessage"))
            })?;
            if sent.is_null() {
                return None;
            }
            let dest = sent
                .get("destinationNumber")
                .or_else(|| sent.get("destination"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let group_info = sent.get("groupInfo");
            let group_id = group_info
                .and_then(|info| info.get("groupId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if group_id.is_empty() && !account.is_empty() && dest != account {
                return None;
            }
            let mut merged = serde_json::Map::new();
            if let Some(map) = envelope.as_object() {
                for (key, value) in map {
                    merged.insert(key.clone(), value.clone());
                }
            }
            for key in [
                "dataMessage",
                "groupInfo",
                "sourceNumber",
                "sourceUuid",
                "sourceName",
                "source",
                "timestamp",
            ] {
                if let Some(value) = sent.get(key) {
                    merged.insert(key.to_string(), value.clone());
                }
            }
            if !data
                .get("dataMessage")
                .is_some_and(|value| value.is_object())
            {
                if let Some(sent_data) = sent.get("dataMessage") {
                    merged.insert("dataMessage".to_string(), sent_data.clone());
                }
            }
            data = Value::Object(merged);
        }
        if data.get("storyMessage").is_some() {
            return None;
        }
        let sender = {
            let number = data
                .get("sourceNumber")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !number.is_empty() {
                number.to_string()
            } else {
                let uuid = data.get("sourceUuid").and_then(Value::as_str).unwrap_or("");
                if !uuid.is_empty() {
                    uuid.to_string()
                } else {
                    data.get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                }
            }
        };
        if sender.is_empty() {
            return None;
        }
        if !account.is_empty() && sender == account && !is_note_to_self {
            return None;
        }
        let data_message = data
            .get("dataMessage")
            .filter(|value| value.is_object())
            .or_else(|| {
                data.pointer("/editMessage/dataMessage")
                    .filter(|value| value.is_object())
            });
        let Some(data_message) = data_message else {
            return None;
        };
        let group_id = data_message
            .get("groupInfo")
            .or_else(|| data.get("groupInfo"))
            .and_then(|info| info.get("groupId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let is_group = group_id.is_some();
        if let Some(group) = &group_id {
            if !self.group_allowed(group) {
                return None;
            }
        } else if !self.dm_allowed(&sender) {
            return None;
        }
        let chat_id = match &group_id {
            Some(group) => format!("group:{group}"),
            None => sender.clone(),
        };
        let mut text = data_message
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mentions: Vec<SignalMention> = data_message
            .get("mentions")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(mention_from_json).collect())
            .unwrap_or_default();
        if !mentions.is_empty() && text.contains('\u{fffc}') {
            text = render_mentions(&text, &mentions);
        }
        if is_group {
            if self.config.trigger.require_mention {
                let mentioned = (!account.is_empty() && text.contains(&format!("@{account}")))
                    || mentions.iter().any(|mention| {
                        mention.number.as_deref() == Some(account.as_str())
                            || mention.uuid.as_deref() == Some(account.as_str())
                    });
                if !mentioned {
                    return None;
                }
            }
            if !text.is_empty() && !account.is_empty() {
                text = text.replace(&format!("@{account}"), "");
                if let Some(uuid) = data.get("sourceUuid").and_then(Value::as_str) {
                    let _ = uuid;
                }
                let bot_uuid = self.config.bot_user_id.trim().to_string();
                if !bot_uuid.is_empty() && bot_uuid != account {
                    text = text.replace(&format!("@{bot_uuid}"), "");
                }
                text = text.replace("  ", " ");
                text = text.trim().to_string();
            }
        }
        let mut attachments = Vec::new();
        if let Some(items) = data_message.get("attachments").and_then(Value::as_array) {
            for (index, item) in items.iter().enumerate() {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("attachment-{index}"));
                let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                if size > SIGNAL_ATTACHMENT_MAX_BYTES {
                    return None;
                }
                let is_voice = item
                    .get("isVoiceNote")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mime = item
                    .get("contentType")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| is_voice.then(|| "audio/ogg".into()));
                attachments.push(InboundAttachment {
                    id,
                    filename: format!("signal-attachment-{index}"),
                    mime,
                    url: String::new(),
                    size,
                });
            }
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return None;
        }
        let reply_to = data_message
            .pointer("/quote/id")
            .and_then(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|value| !value.is_empty());
        let raw_id = data
            .get("timestamp")
            .and_then(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .unwrap_or_default();
        if self.remember_seen(&raw_id) {
            return None;
        }
        let sender_name = data
            .get("sourceName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| sender.clone());
        let command = {
            let trimmed = text.trim();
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
            platform: "signal".into(),
            source: "signal".into(),
            session_key: format!("signal:{chat_id}"),
            guild_id: group_id,
            channel_id: chat_id,
            parent_channel_id: None,
            author_id: sender,
            author_name: sender_name,
            text,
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
        let (plain, styles) = markdown_to_signal(&text);
        let chunks = split_signal_formatted_message(&plain, &styles, SIGNAL_MAX_MESSAGE_LENGTH);
        let account = self.account();
        let mut message_ids = Vec::new();
        for chunk in &chunks {
            let mut params = serde_json::Map::new();
            let target = outbound.channel_id.trim();
            if let Some(group) = target.strip_prefix("group:") {
                params.insert("groupId".into(), Value::String(group.to_string()));
            } else {
                params.insert(
                    "recipient".into(),
                    Value::Array(vec![Value::String(target.to_string())]),
                );
            }
            if !account.is_empty() {
                params.insert("account".into(), Value::String(account.clone()));
            }
            params.insert("message".into(), Value::String(chunk.text.clone()));
            if chunk.styles.len() == 1 {
                params.insert("textStyle".into(), Value::String(chunk.styles[0].clone()));
            } else if chunk.styles.len() > 1 {
                params.insert(
                    "textStyles".into(),
                    Value::Array(chunk.styles.iter().cloned().map(Value::String).collect()),
                );
            }
            let max_attempts = self.config.max_attempts.max(1);
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                match self.send_rpc(Value::Object(params.clone())) {
                    Ok((timestamp, _)) => {
                        if let Some(timestamp) = timestamp {
                            message_ids.push(timestamp);
                        }
                        break;
                    }
                    Err(SendRpcError::RateLimited { body, retry_after }) => {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::RateLimited {
                                attempts: attempt,
                                body,
                            });
                        }
                        let delay = retry_after
                            .unwrap_or_else(|| backoff(&self.config, attempt))
                            .min(self.config.retry_after_ceiling);
                        std::thread::sleep(delay);
                    }
                    Err(SendRpcError::Server(status, body)) => {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::ServerError {
                                status,
                                attempts: attempt,
                                body,
                            });
                        }
                        std::thread::sleep(backoff(&self.config, attempt));
                    }
                    Err(SendRpcError::Transport(DeliveryError::Transport(message))) => {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::Transport(message));
                        }
                        std::thread::sleep(backoff(&self.config, attempt));
                    }
                    Err(SendRpcError::Transport(other)) => return Err(other),
                    Err(SendRpcError::Permanent(message)) => {
                        return Err(DeliveryError::Permanent {
                            status: 200,
                            body: message,
                        });
                    }
                }
            }
        }
        Ok(DeliveryAck {
            message_ids,
            chunks: chunks.len(),
        })
    }
}
