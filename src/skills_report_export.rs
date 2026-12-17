//! v1.0.5 Microsoft Office skill report tooling: cited Markdown report parser
//! (`report_md.py`) and the Markdown-only export driver (`report_export.py`).
//!
//! Word/PDF writers depend on python-docx, pypdf, LibreOffice and Pillow, which
//! are not available in this Rust port. Those formats are reported honestly as
//! `documents_env_missing`; Markdown is always ready and written byte-identically.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

// ---------------------------------------------------------------------------
// report_md.py
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub link: Option<String>,
    pub cite: Option<u64>,
    pub problem: Option<String>,
    pub image: Option<String>,
}

impl Run {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub kind: String,
    pub runs: Vec<Run>,
    pub level: u32,
    pub rows: Vec<Vec<Vec<Run>>>,
    pub source_id: Option<u64>,
}

impl Block {
    fn new(kind: &str, runs: Vec<Run>) -> Self {
        Self {
            kind: kind.to_owned(),
            runs,
            level: 0,
            rows: Vec::new(),
            source_id: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Source {
    pub url: String,
    pub title: String,
    pub quotes: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub blocks: Vec<Block>,
    pub sources: BTreeMap<u64, Source>,
    pub problems: Vec<String>,
}

fn block_runs(block: &Block) -> Vec<&Run> {
    let mut out: Vec<&Run> = block.runs.iter().collect();
    for row in &block.rows {
        for cell in row {
            out.extend(cell.iter());
        }
    }
    out
}

impl Report {
    pub fn cited_ids(&self) -> Vec<u64> {
        let mut seen = Vec::new();
        for block in &self.blocks {
            for run in block_runs(block) {
                if let Some(cid) = run.cite {
                    if !seen.contains(&cid) {
                        seen.push(cid);
                    }
                }
            }
        }
        seen
    }

    pub fn citation_count(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| block_runs(b).iter().filter(|r| r.cite.is_some()).count())
            .sum()
    }

    pub fn all_runs(&self) -> Vec<&Run> {
        self.blocks.iter().flat_map(block_runs).collect()
    }

    pub fn images(&self) -> Vec<String> {
        self.all_runs()
            .into_iter()
            .filter_map(|r| r.image.clone())
            .filter(|i| !i.is_empty())
            .collect()
    }

    pub fn link_urls(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for run in self.all_runs() {
            if let Some(link) = &run.link {
                if !run.text.is_empty() && !out.contains(link) {
                    out.push(link.clone());
                }
            }
        }
        out
    }
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn char_before(text: &str, i: usize) -> Option<char> {
    text[..i].chars().next_back()
}

fn char_after(text: &str, end: usize) -> Option<char> {
    text[end..].chars().next()
}

fn next_char_boundary(text: &str, i: usize) -> usize {
    let len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
    i + len
}

fn starts_http(text: &str) -> bool {
    text.starts_with("http://") || text.starts_with("https://")
}

/// Try one `_INLINE` alternative at byte position `i`.
/// Returns `(end_byte, produced_runs)`.
fn match_inline_at(text: &str, i: usize, citations: bool) -> Option<(usize, Vec<Run>)> {
    let bytes = text.as_bytes();
    let ch = text[i..].chars().next()?;

    // 1. inline code: `+ .+? `+
    if ch == '`' {
        let mut n = 0;
        while bytes.get(i + n) == Some(&b'`') {
            n += 1;
        }
        let content_start = i + n;
        let mut j = content_start;
        while j < text.len() {
            if text[j..].starts_with('\n') {
                break;
            }
            if bytes[j] == b'`' {
                let mut run = 0;
                while bytes.get(j + run) == Some(&b'`') {
                    run += 1;
                }
                if run == n || run >= n {
                    if j > content_start {
                        return Some((j + n, vec![Run::plain(&text[content_start..j])]));
                    }
                }
            }
            j = next_char_boundary(text, j);
        }
    }

    // 2. image / link
    {
        let mut p = i;
        let is_image = bytes.get(p) == Some(&b'!');
        if is_image {
            p += 1;
        }
        if bytes.get(p) == Some(&b'[') {
            let label_start = p + 1;
            let mut j = label_start;
            while j < text.len() && !matches!(bytes[j], b'[' | b']') {
                j = next_char_boundary(text, j);
            }
            if bytes.get(j) == Some(&b']') && bytes.get(j + 1) == Some(&b'(') {
                let mut q = j + 2;
                while q < text.len() && text[q..].chars().next().is_some_and(char::is_whitespace) {
                    q = next_char_boundary(text, q);
                }
                let target: Option<(String, usize)> = if bytes.get(q) == Some(&b'<') {
                    let start = q + 1;
                    let mut end = start;
                    while end < text.len() && !matches!(bytes[end], b'<' | b'>') {
                        end = next_char_boundary(text, end);
                    }
                    if end > start && bytes.get(end) == Some(&b'>') {
                        Some((text[start..end].to_owned(), end + 1))
                    } else {
                        None
                    }
                } else {
                    let start = q;
                    let mut end = q;
                    loop {
                        let Some(c) = char_after(text, end) else {
                            break;
                        };
                        if c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')') {
                            if c == '(' {
                                // balanced single-level parens: \( [^()\s]* \)
                                let mut k = end + 1;
                                let mut ok = false;
                                while k < text.len() {
                                    let Some(inner) = char_after(text, k) else {
                                        break;
                                    };
                                    if inner == ')' {
                                        ok = true;
                                        break;
                                    }
                                    if inner == '(' || inner.is_whitespace() {
                                        break;
                                    }
                                    k = next_char_boundary(text, k);
                                }
                                if ok {
                                    end = k + 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        end += c.len_utf8();
                    }
                    if end > start {
                        Some((text[start..end].to_owned(), end))
                    } else {
                        None
                    }
                };
                if let Some((target, mut r)) = target {
                    // optional title: \s+ ("..."|'...'|( ... )) then \s* \)
                    let save = r;
                    let mut handled = false;
                    let mut s = r;
                    let mut skipped = 0;
                    while s < text.len()
                        && text[s..].chars().next().is_some_and(char::is_whitespace)
                    {
                        s = next_char_boundary(text, s);
                        skipped += 1;
                    }
                    if skipped > 0 {
                        match bytes.get(s) {
                            Some(b'"') | Some(b'\'') => {
                                let quote = bytes[s];
                                let mut k = s + 1;
                                while k < text.len() && bytes[k] != quote {
                                    k = next_char_boundary(text, k);
                                }
                                if bytes.get(k) == Some(&quote) {
                                    r = k + 1;
                                    handled = true;
                                }
                            }
                            Some(b'(') => {
                                let mut k = s + 1;
                                let mut ok = false;
                                while k < text.len() {
                                    let c = bytes[k];
                                    if c == b')' {
                                        ok = true;
                                        break;
                                    }
                                    if c == b'(' {
                                        break;
                                    }
                                    k = next_char_boundary(text, k);
                                }
                                if ok {
                                    r = k + 1;
                                    handled = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    if !handled {
                        r = save;
                    }
                    while r < text.len()
                        && text[r..].chars().next().is_some_and(char::is_whitespace)
                    {
                        r = next_char_boundary(text, r);
                    }
                    if bytes.get(r) == Some(&b')') {
                        let label = text[label_start..j].to_owned();
                        let run = if is_image {
                            Run {
                                text: label,
                                image: Some(target),
                                ..Run::default()
                            }
                        } else {
                            Run {
                                text: label,
                                link: Some(target),
                                ..Run::default()
                            }
                        };
                        return Some((r + 1, vec![run]));
                    }
                }
            }
        }
    }

    // 3. unsupported
    if text[i..].starts_with("![") {
        return Some((
            i + 2,
            vec![Run {
                text: "![".to_owned(),
                problem: Some(
                    "unsupported Markdown image or link; use an inline image or web link"
                        .to_owned(),
                ),
                ..Run::default()
            }],
        ));
    }
    if text[i..].starts_with("<img")
        || text[i..].starts_with("<IMG")
        || text[i..].starts_with("<Img")
    {
        if let Some(c) = char_after(text, i + 4) {
            if c.is_whitespace() {
                let piece = &text[i..i + 4 + c.len_utf8()];
                return Some((
                    i + piece.len(),
                    vec![Run {
                        text: piece.to_owned(),
                        problem: Some(
                            "unsupported Markdown image or link; use an inline image or web link"
                                .to_owned(),
                        ),
                        ..Run::default()
                    }],
                ));
            }
        }
    }
    if bytes.get(i) == Some(&b'<') {
        let rest = &text[i + 1..];
        let lower: String = rest.chars().take(3).collect::<String>().to_lowercase();
        let tag_len = if lower.starts_with("img") {
            Some(3)
        } else if lower.starts_with("a") {
            Some(1)
        } else {
            None
        };
        if let Some(tag_len) = tag_len {
            let after = i + 1 + tag_len;
            if let Some(c) = char_after(text, after) {
                if c.is_whitespace() {
                    let end = after + c.len_utf8();
                    return Some((end, vec![Run {
                        text: text[i..end].to_owned(),
                        problem: Some("unsupported Markdown image or link; use an inline image or web link".to_owned()),
                        ..Run::default()
                    }]));
                }
            }
        }
    }
    if ch == '[' {
        let mut j = i + 1;
        let mut ok_nonempty = false;
        while j < text.len() && !matches!(bytes[j], b'[' | b']') {
            j = next_char_boundary(text, j);
            ok_nonempty = true;
        }
        if ok_nonempty && bytes.get(j) == Some(&b']') {
            let after = text[j + 1..].to_owned();
            let is_link_like = if after.starts_with('(') {
                true
            } else if after.starts_with('[') {
                let inner = &after[1..];
                let mut k = 0;
                let b = inner.as_bytes();
                if b.first() == Some(&b'^') {
                    k = 1;
                }
                let digit_start = k;
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                !(k > digit_start && b.get(k) == Some(&b']'))
            } else if let Some(rest) = after.strip_prefix(':') {
                let trimmed = rest.trim_start();
                starts_http(trimmed)
            } else {
                false
            };
            if is_link_like {
                return Some((
                    j + 1,
                    vec![Run {
                        text: text[i..j + 1].to_owned(),
                        problem: Some(
                            "unsupported Markdown image or link; use an inline image or web link"
                                .to_owned(),
                        ),
                        ..Run::default()
                    }],
                ));
            }
        }
    }

    // 4. bold **...**
    if text[i..].starts_with("**") {
        let start = i + 2;
        let mut j = start;
        while j + 1 < text.len() {
            if text[j..].starts_with('\n') {
                break;
            }
            if text[j..].starts_with("**") && j > start {
                let inner = &text[start..j];
                let runs = parse_inline(inner, citations)
                    .into_iter()
                    .map(|mut r| {
                        r.bold = true;
                        r
                    })
                    .collect();
                return Some((j + 2, runs));
            }
            j = next_char_boundary(text, j);
        }
    }

    // 5/6. italic *...* and _..._
    if ch == '*' || ch == '_' {
        let prev_ok = match char_before(text, i) {
            None => true,
            Some(c) => !is_word(c) && c != ch,
        };
        if prev_ok {
            let start = i + 1;
            if let Some(first) = char_after(text, start) {
                if !first.is_whitespace() && first != ch {
                    let mut j = start + 1;
                    while j < text.len() {
                        if bytes[j] == ch as u8 {
                            let closing_ok = match char_after(text, j + 1) {
                                None => true,
                                Some(c) => !is_word(c) && c != ch,
                            };
                            if closing_ok {
                                let inner = &text[start..j];
                                let runs = parse_inline(inner, citations)
                                    .into_iter()
                                    .map(|mut r| {
                                        r.italic = true;
                                        r
                                    })
                                    .collect();
                                return Some((j + 1, runs));
                            }
                        }
                        j = next_char_boundary(text, j);
                    }
                }
            }
        }
    }

    // 7. autolink <https://...>
    if ch == '<' && starts_http(&text[i + 1..]) {
        let start = i + 1;
        let mut j = start;
        while j < text.len() {
            let b = bytes[j];
            if b == b'>' || b == b'<' || (b as char).is_ascii_whitespace() || b >= 0x80 {
                if b == b'>' {
                    let url = text[start..j].to_owned();
                    return Some((
                        j + 1,
                        vec![Run {
                            text: url.clone(),
                            link: Some(url),
                            ..Run::default()
                        }],
                    ));
                }
                break;
            }
            j += 1;
        }
    }

    // 8. bare url
    if starts_http(&text[i..]) {
        let mut j = i;
        while j < text.len() {
            let c = char_after(text, j).unwrap();
            if c.is_whitespace() || matches!(c, '<' | '>' | '[' | ']' | '*' | '"') {
                break;
            }
            j += c.len_utf8();
        }
        let raw = &text[i..j];
        let mut url = raw
            .trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '”'])
            .to_owned();
        if url.ends_with(')') && url.matches(')').count() > url.matches('(').count() {
            url.pop();
        }
        let mut runs = vec![Run {
            text: url.clone(),
            link: Some(url.clone()),
            ..Run::default()
        }];
        if url.len() < raw.len() {
            runs.push(Run::plain(&raw[url.len()..]));
        }
        return Some((j, runs));
    }

    // 9. citation [n] or [^n]
    if ch == '[' {
        let mut k = i + 1;
        if bytes.get(k) == Some(&b'^') {
            k += 1;
        }
        let digits_start = k;
        while k < text.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k > digits_start && bytes.get(k) == Some(&b']') && bytes.get(k + 1) != Some(&b'(') {
            let token = &text[i..k + 1];
            let run = if !citations {
                Run::plain(token)
            } else {
                let cid: u64 = text[digits_start..k].parse().unwrap_or(0);
                Run {
                    text: format!("[{cid}]"),
                    cite: Some(cid),
                    ..Run::default()
                }
            };
            return Some((k + 1, vec![run]));
        }
    }

    None
}

pub fn parse_inline(text: &str, citations: bool) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        match match_inline_at(text, i, citations) {
            Some((end, produced)) => {
                if i > pos {
                    runs.push(Run::plain(&text[pos..i]));
                }
                runs.extend(produced);
                pos = end;
                i = end;
            }
            None => {
                i = next_char_boundary(text, i);
            }
        }
    }
    if pos < text.len() {
        runs.push(Run::plain(&text[pos..]));
    }
    runs
}

fn cells(line: &str) -> Vec<String> {
    let mut row = line.trim();
    if let Some(stripped) = row.strip_prefix('|') {
        row = stripped;
    }
    if row.ends_with('|') && !row.ends_with("\\|") {
        row = &row[..row.len() - 1];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = row.as_bytes();
    for idx in 0..bytes.len() {
        if bytes[idx] == b'|' && (idx == 0 || bytes[idx - 1] != b'\\') {
            out.push(row[start..idx].to_owned());
            start = idx + 1;
        }
    }
    out.push(row[start..].to_owned());
    out
}

fn split_row(line: &str) -> Vec<Vec<Run>> {
    cells(line)
        .iter()
        .map(|cell| parse_inline(cell.trim().replace("\\|", "|").as_str(), true))
        .collect()
}

fn source_entry(line: &str) -> Option<(u64, Source)> {
    let trimmed = line.trim_start();
    let bytes = trimmed.as_bytes();
    let (sid, mut p): (u64, usize);
    if bytes.first() == Some(&b'[') {
        let mut k = 1;
        if bytes.get(k) == Some(&b'^') {
            k += 1;
        }
        let start = k;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k == start || bytes.get(k) != Some(&b']') {
            return None;
        }
        sid = trimmed[start..k].parse().ok()?;
        k += 1;
        if bytes.get(k) == Some(&b':') {
            k += 1;
        }
        p = k;
    } else {
        let start = 0;
        let mut k = 0;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k == start || !matches!(bytes.get(k), Some(b'.') | Some(b')')) {
            return None;
        }
        sid = trimmed[start..k].parse().ok()?;
        p = k + 1;
    }
    let ws_start = p;
    while p < bytes.len() && trimmed[p..].chars().next().is_some_and(char::is_whitespace) {
        p = next_char_boundary(trimmed, p);
    }
    if p == ws_start {
        return None;
    }
    let (url, mut q): (String, usize);
    if bytes.get(p) == Some(&b'<') {
        let start = p + 1;
        if !starts_http(&trimmed[start..]) {
            return None;
        }
        let mut end = start;
        while end < bytes.len()
            && !trimmed[end..].chars().next().unwrap().is_whitespace()
            && bytes[end] != b'>'
        {
            end = next_char_boundary(trimmed, end);
        }
        if end == start {
            return None;
        }
        url = trimmed[start..end].to_owned();
        q = end;
        if bytes.get(q) == Some(&b'>') {
            q += 1;
        }
    } else {
        if !starts_http(&trimmed[p..]) {
            return None;
        }
        let mut end = p;
        while end < bytes.len() {
            let c = trimmed[end..].chars().next().unwrap();
            if c.is_whitespace() || c == '>' {
                break;
            }
            end += c.len_utf8();
        }
        let scheme_len = if trimmed[p..].starts_with("https://") {
            8
        } else {
            7
        };
        if end < p + scheme_len || end == p + scheme_len {
            return None;
        }
        url = trimmed[p..end].to_owned();
        q = end;
    }
    while q < bytes.len() && trimmed[q..].chars().next().is_some_and(char::is_whitespace) {
        q = next_char_boundary(trimmed, q);
    }
    if q == bytes.len() {
        return Some((
            sid,
            Source {
                url,
                title: String::new(),
                quotes: Vec::new(),
            },
        ));
    }
    let dash = trimmed[q..].chars().next()?;
    if !matches!(dash, '—' | '–' | '-') {
        return None;
    }
    q += dash.len_utf8();
    while q < bytes.len() && trimmed[q..].chars().next().is_some_and(char::is_whitespace) {
        q = next_char_boundary(trimmed, q);
    }
    let title = trimmed[q..].trim().to_owned();
    Some((
        sid,
        Source {
            url,
            title,
            quotes: Vec::new(),
        },
    ))
}

fn heading(line: &str) -> Option<(usize, String)> {
    let lead = line.len() - line.trim_start_matches(' ').len();
    if lead > 3 {
        return None;
    }
    let rest = &line[lead..];
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    let first = after.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    let mut text = after.trim_start().trim_end().to_owned();
    while text.ends_with('#') {
        text.pop();
    }
    Some((hashes, text.trim_end().to_owned()))
}

fn bullet(line: &str) -> Option<String> {
    let t = line.trim_start();
    let mut chars = t.chars();
    let first = chars.next()?;
    if !matches!(first, '-' | '*' | '+') {
        return None;
    }
    let rest = &t[1..];
    let ws = rest.len() - rest.trim_start().len();
    if ws == 0 {
        return None;
    }
    Some(rest.trim_start().trim_end().to_owned())
}

fn numbered(line: &str) -> Option<String> {
    let t = line.trim_start();
    let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    let rest = &t[digits..];
    let first = rest.chars().next()?;
    if !matches!(first, '.' | ')') {
        return None;
    }
    let tail = &rest[1..];
    let ws = tail.len() - tail.trim_start().len();
    if ws == 0 {
        return None;
    }
    Some(tail.trim_start().trim_end().to_owned())
}

fn thematic_break(line: &str) -> bool {
    let lead = line.len() - line.trim_start_matches(' ').len();
    if lead > 3 {
        return false;
    }
    let rest = &line[lead..];
    let Some(c) = rest.chars().next() else {
        return false;
    };
    if !matches!(c, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0;
    for ch in rest.chars() {
        if ch == c {
            count += 1;
        } else if ch != ' ' && ch != '\t' {
            return false;
        }
    }
    count >= 3
}

fn table_rule_ok(rule: &str) -> bool {
    let cells = cells(rule);
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let t = cell.trim();
        let t = t.strip_prefix(':').unwrap_or(t);
        let t = t.strip_suffix(':').unwrap_or(t);
        t.len() >= 3 && t.chars().all(|c| c == '-')
    })
}

fn table_candidate(line: &str) -> bool {
    let has_sep = cells_sep(line);
    if !has_sep {
        return false;
    }
    let lstripped = line.trim_start();
    if lstripped.starts_with('>')
        || lstripped.starts_with("<!--hermes-evidence")
        || lstripped.starts_with("<!--/hermes-evidence")
    {
        return false;
    }
    if heading(line).is_some() || bullet(line).is_some() || numbered(line).is_some() {
        return false;
    }
    if fence_marker(line).is_some() || source_entry(line).is_some() {
        return false;
    }
    true
}

fn cells_sep(line: &str) -> bool {
    let bytes = line.as_bytes();
    for idx in 0..bytes.len() {
        if bytes[idx] == b'|' && (idx == 0 || bytes[idx - 1] != b'\\') {
            return true;
        }
    }
    false
}

fn starts_table(lines: &[String], i: usize) -> bool {
    if i + 1 >= lines.len() || !table_candidate(&lines[i]) {
        return false;
    }
    table_rule_ok(&lines[i + 1]) && cells(&lines[i]).len() == cells(&lines[i + 1]).len()
}

fn take_table(lines: &[String], i: usize, blocks: &mut Vec<Block>) -> usize {
    let mut rows = vec![split_row(&lines[i])];
    let mut k = i + 2;
    while k < lines.len() && table_candidate(&lines[k]) {
        rows.push(split_row(&lines[k]));
        k += 1;
    }
    blocks.push(Block {
        kind: "table".to_owned(),
        runs: Vec::new(),
        level: 0,
        rows,
        source_id: None,
    });
    k
}

fn fence_marker(line: &str) -> Option<String> {
    let lead = line.len() - line.trim_start_matches(' ').len();
    if lead > 3 {
        return None;
    }
    let rest = &line[lead..];
    let ch = rest.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let n = rest.len() - rest.trim_start_matches(ch).len();
    if n >= 3 {
        Some(rest[..n].to_owned())
    } else {
        None
    }
}

fn is_fence_close(line: &str, marker: &str) -> bool {
    let lead = line.len() - line.trim_start_matches(' ').len();
    if lead > 3 {
        return false;
    }
    let rest = &line[lead..];
    let ch = marker.chars().next().unwrap();
    let n = rest.len() - rest.trim_start_matches(ch).len();
    n >= marker.len() && rest[n..].trim().is_empty()
}

fn take_code(lines: &[String], i: usize, marker: &str, blocks: &mut Vec<Block>) -> usize {
    let mut k = i + 1;
    while k < lines.len() && !is_fence_close(&lines[k], marker) {
        blocks.push(Block::new("paragraph", vec![Run::plain(lines[k].clone())]));
        k += 1;
    }
    k + 1
}

fn list_or_heading(line: &str) -> Option<Block> {
    if let Some((level, text)) = heading(line) {
        return Some(Block {
            kind: "heading".to_owned(),
            runs: parse_inline(&text, true),
            level: level as u32,
            rows: Vec::new(),
            source_id: None,
        });
    }
    if let Some(text) = bullet(line) {
        return Some(Block::new("bullet", parse_inline(&text, true)));
    }
    if let Some(text) = numbered(line) {
        return Some(Block::new("numbered", parse_inline(&text, true)));
    }
    None
}

fn strip_inline_code(line: &str) -> String {
    let mut out = String::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < line.len() {
        if bytes[i] == b'`' {
            let mut n = 0;
            while bytes.get(i + n) == Some(&b'`') {
                n += 1;
            }
            let content_start = i + n;
            let mut found = None;
            let mut j = content_start;
            while j < line.len() {
                if bytes[j] == b'`' {
                    let mut run = 0;
                    while bytes.get(j + run) == Some(&b'`') {
                        run += 1;
                    }
                    if run >= n && j > content_start {
                        found = Some(j + n);
                        break;
                    }
                }
                j = next_char_boundary(line, j);
            }
            if let Some(end) = found {
                i = end;
                continue;
            }
        }
        let c = line[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

pub fn raw_link_targets(text: &str) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some(marker) = fence_marker(&lines[i]) {
            i = take_code(&lines, i, &marker, &mut Vec::new());
            continue;
        }
        let line = strip_inline_code(&lines[i]);
        let bytes = line.as_bytes();
        let mut k = 0;
        while k + 1 < bytes.len() {
            if bytes[k] == b']' && bytes[k + 1] == b'(' {
                let mut q = k + 2;
                while q < bytes.len() && (line.as_bytes()[q] as char).is_ascii_whitespace() {
                    q += 1;
                }
                if bytes.get(q) == Some(&b'<') {
                    q += 1;
                }
                if starts_http(&line[q..]) {
                    let mut end = q;
                    loop {
                        let Some(c) = char_after(&line, end) else {
                            break;
                        };
                        if c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')') {
                            if c == '(' {
                                let mut m = end + 1;
                                let mut ok = false;
                                while let Some(inner) = char_after(&line, m) {
                                    if inner == ')' {
                                        ok = true;
                                        break;
                                    }
                                    if inner == '(' || inner.is_whitespace() {
                                        break;
                                    }
                                    m += inner.len_utf8();
                                }
                                if ok {
                                    end = m + 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        end += c.len_utf8();
                    }
                    let next_ok = match char_after(&line, end) {
                        Some(c) => c == '>' || c.is_whitespace() || c == ')',
                        None => false,
                    };
                    if end > q && next_ok {
                        found.push(line[q..end].to_owned());
                        k = end;
                        continue;
                    }
                }
            }
            k += 1;
        }
        i += 1;
    }
    found
}

fn source_block(sid: u64, source: &Source) -> Block {
    let mut runs = vec![
        Run::plain(format!("[{sid}] ")),
        Run {
            text: source.url.clone(),
            link: Some(source.url.clone()),
            ..Run::default()
        },
    ];
    if !source.title.is_empty() {
        runs.push(Run::plain(" — "));
        runs.extend(parse_inline(&source.title, false));
    }
    Block {
        kind: "source".to_owned(),
        runs,
        level: 0,
        rows: Vec::new(),
        source_id: Some(sid),
    }
}

const LEGACY_PREFIX: &str = "    > \"";
const EVIDENCE_PREFIX: &str = "    <!--hermes-evidence:";
const EVIDENCE_CONTINUATION: &str = "    <!--hermes-evidence-line-->";
const EVIDENCE_END: &str = "    <!--/hermes-evidence-->";

fn count_only(line: &str) -> bool {
    if let Some(rest) = line.strip_prefix("    > ") {
        rest.starts_with("[evidence:") || (rest.starts_with('|') && !rest.starts_with("| "))
    } else {
        false
    }
}

fn evidence_frame(line: &str) -> Option<(u64, usize)> {
    let rest = line.strip_prefix("    <!--hermes-evidence:")?;
    let bytes = rest.as_bytes();
    let mut k = 0;
    while k < bytes.len() && bytes[k].is_ascii_digit() {
        k += 1;
    }
    if k == 0 || k > 9 || bytes[0] == b'0' {
        return None;
    }
    if !rest[k..].starts_with("--> > \"") {
        return None;
    }
    let count: u64 = rest[..k].parse().ok()?;
    // frame.end() excludes the lookahead quote
    Some((count, EVIDENCE_PREFIX.len() + k + "--> > ".len()))
}

fn take_evidence(
    lines: &[String],
    i: usize,
    source_id: u64,
    sources: &mut BTreeMap<u64, Source>,
    blocks: &mut Vec<Block>,
    problems: &mut Vec<String>,
) -> usize {
    let line = &lines[i];
    let mut end = i;
    let mut error: Option<&str> = None;
    let quote: String;
    if line.starts_with(EVIDENCE_PREFIX) {
        let frame = evidence_frame(line);
        end = i + 1;
        while end < lines.len() && lines[end].starts_with(EVIDENCE_CONTINUATION) {
            end += 1;
        }
        let frame_ok = match frame {
            Some((count, frame_end)) => {
                (end - i) as u64 == count
                    && end != lines.len()
                    && lines[end].trim_end() == EVIDENCE_END
                    && {
                        // parts built below only if frame_end aligns
                        let _ = frame_end;
                        true
                    }
            }
            None => false,
        };
        if !frame_ok {
            problems.push(format!(
                "invalid evidence frame at line {}; re-render with sources.py render --style evidence",
                i + 1
            ));
            return i;
        }
        let frame_end = frame.unwrap().1;
        let mut parts: Vec<String> = vec![line[frame_end..].to_owned()];
        for item in &lines[i + 1..end] {
            parts.push(
                item.strip_prefix(EVIDENCE_CONTINUATION)
                    .unwrap_or(item)
                    .to_owned(),
            );
        }
        quote = parts.join("\n").trim_end().to_owned();
    } else {
        quote = {
            let q = line
                .strip_prefix("    > ")
                .unwrap_or(line)
                .trim_end()
                .to_owned();
            q
        };
        for n in (i + 1)..lines.len() {
            let candidate = lines[n].trim_end();
            if heading(candidate).is_some()
                || source_entry(candidate).is_some()
                || candidate.starts_with(LEGACY_PREFIX)
                || candidate.starts_with(EVIDENCE_PREFIX)
            {
                break;
            }
            if candidate.ends_with('"') {
                error = Some("ambiguous");
                break;
            }
        }
    }
    if quote.chars().count() < 2 || !quote.ends_with('"') {
        if error.is_none() {
            error = Some("unterminated");
        }
    }
    if let Some(error) = error {
        problems.push(format!(
            "{error} evidence quote at line {}; re-render with sources.py render --style evidence",
            i + 1
        ));
        return i;
    }
    if let Some(source) = sources.get_mut(&source_id) {
        source.quotes.push(quote.clone());
    }
    blocks.push(Block::new("quote", parse_inline(&quote, false)));
    end
}

fn starts_sources(lines: &[String], i: usize) -> bool {
    let trimmed = lines[i].trim();
    let mut candidate = trimmed;
    let hashes = candidate.len() - candidate.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) {
        let rest = &candidate[hashes..];
        match rest.chars().next() {
            Some(c) if c.is_whitespace() => candidate = rest.trim_start(),
            _ => return false,
        }
    }
    let core = candidate.trim_end_matches(':').trim();
    let matched = core.eq_ignore_ascii_case("sources") || core.eq_ignore_ascii_case("references");
    if !matched {
        return false;
    }
    let mut k = i + 1;
    while k < lines.len() && lines[k].trim().is_empty() {
        k += 1;
    }
    k < lines.len() && source_entry(&lines[k]).is_some()
}

fn http_link_ok(link: &str) -> bool {
    let lower = link.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    match rest.chars().next() {
        Some(c) => c != '/' && !c.is_whitespace(),
        None => false,
    }
}

pub fn parse_report(text: &str) -> Report {
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut blocks: Vec<Block> = Vec::new();
    let mut sources: BTreeMap<u64, Source> = BTreeMap::new();
    let mut para: Vec<String> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut in_sources = false;
    let mut evidence_source: Option<u64> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i].clone();
        let entry = source_entry(&line);
        if let Some(marker) = fence_marker(&line) {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            i = take_code(&lines, i, &marker, &mut blocks);
            continue;
        }
        if let Some((sid, source)) = entry {
            if in_sources || line.trim_start().starts_with("[^") {
                if !para.is_empty() {
                    blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                    para.clear();
                }
                if sources.contains_key(&sid) {
                    problems.push(format!("duplicate source ID [{sid}]"));
                }
                blocks.push(source_block(sid, &source));
                sources.insert(sid, source);
                evidence_source = if in_sources { Some(sid) } else { None };
                i += 1;
                continue;
            }
            // fall through: unreachable in Python? entry exists but not consumed as source
            // Python falls through to later branches with `entry` set; parse as ordinary line.
        }
        let source_entry_line = source_entry(&line).is_some();
        if !source_entry_line {
            // handled above
        }
        let is_evidence_line = evidence_source.is_some()
            && (line.starts_with(LEGACY_PREFIX) || line.starts_with(EVIDENCE_PREFIX));
        if is_evidence_line {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            i = take_evidence(
                &lines,
                i,
                evidence_source.unwrap(),
                &mut sources,
                &mut blocks,
                &mut problems,
            );
            i += 1;
            continue;
        }
        if line.trim_start().starts_with("<!--hermes-evidence")
            || line.trim_start().starts_with("<!--/hermes-evidence")
            || (in_sources && count_only(&line))
        {
            problems.push(format!(
                "unmatched evidence marker at line {}; re-render with sources.py render --style evidence",
                i + 1
            ));
            i += 1;
            continue;
        }
        if line.trim_start().starts_with('>') {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            let trimmed = line.trim();
            let quote_text = trimmed.strip_prefix('>').unwrap_or("").trim();
            blocks.push(Block::new("quote", parse_inline(quote_text, true)));
            i += 1;
            continue;
        }
        if starts_sources(&lines, i) {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            blocks.push(list_or_heading(&line).unwrap_or(Block {
                kind: "heading".to_owned(),
                runs: parse_inline(line.trim(), true),
                level: 2,
                rows: Vec::new(),
                source_id: None,
            }));
            in_sources = true;
            evidence_source = None;
            i += 1;
            continue;
        }
        if line.trim().is_empty() {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            i += 1;
            continue;
        }
        if thematic_break(&line) {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            blocks.push(Block::new("rule", Vec::new()));
            i += 1;
            continue;
        }
        if starts_table(&lines, i) {
            if !para.is_empty() {
                blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                para.clear();
            }
            i = take_table(&lines, i, &mut blocks);
            continue;
        }
        match list_or_heading(&line) {
            None => para.push(line.trim().to_owned()),
            Some(block) => {
                if !para.is_empty() {
                    blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
                    para.clear();
                }
                if block.kind == "heading" {
                    in_sources = false;
                    evidence_source = None;
                }
                blocks.push(block);
            }
        }
        i += 1;
    }
    if !para.is_empty() {
        blocks.push(Block::new("paragraph", parse_inline(&para.join(" "), true)));
    }
    let mut report = Report {
        blocks,
        sources,
        problems,
    };
    let mut run_problems: Vec<String> = Vec::new();
    for block in &report.blocks {
        for run in block_runs(block) {
            if let Some(problem) = &run.problem {
                run_problems.push(problem.clone());
            }
            if let Some(link) = &run.link {
                if run.text.is_empty() || !http_link_ok(link) {
                    run_problems.push(
                        "only labelled HTTP(S) links can be exported; use an absolute web address"
                            .to_owned(),
                    );
                }
            }
        }
    }
    report.problems.extend(run_problems);
    report
}

pub fn missing_sources(report: &Report) -> Vec<u64> {
    report
        .cited_ids()
        .into_iter()
        .filter(|cid| !report.sources.contains_key(cid))
        .collect()
}

// ---------------------------------------------------------------------------
// report_export.py (Markdown export driver)
// ---------------------------------------------------------------------------

pub const FORMATS: [&str; 3] = ["md", "docx", "pdf"];
pub const IMAGE_TYPES: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".bmp"];
const MAX_CHART_BYTES: u64 = 32 * 1024 * 1024;

fn reason(code: &str) -> &'static str {
    match code {
        "python_docx_missing" => "python-docx is not importable in this interpreter",
        "needs_word" => "PDF is converted from the Word file, which needs python-docx",
        "documents_env_missing" => {
            "the documents environment with python-docx and pypdf is required"
        }
        "libreoffice_missing" => "LibreOffice (soffice) is not installed",
        other => Box::leak(other.to_owned().into_boxed_str()),
    }
}

/// Return `({format: reason code}, soffice path)` for requested formats.
/// The Rust port cannot run python-docx/LibreOffice, so docx/pdf are always
/// unavailable with the honest `documents_env_missing` code.
pub fn preflight_codes(
    formats: &[String],
    without_documents: bool,
) -> (BTreeMap<String, String>, Option<String>) {
    let mut codes = BTreeMap::new();
    let wants_documents = formats.iter().any(|f| f == "docx" || f == "pdf");
    if !wants_documents {
        return (codes, None);
    }
    let _ = without_documents;
    for format in ["docx", "pdf"] {
        if formats.iter().any(|f| f == format) {
            codes.insert(format.to_owned(), "documents_env_missing".to_owned());
        }
    }
    (codes, None)
}

fn python_string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| format!("'{}'", item.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn format_id_list(ids: &[u64]) -> String {
    let joined: Vec<String> = ids.iter().map(u64::to_string).collect();
    format!("[{}]", joined.join(", "))
}

fn file_ext(rel: &str) -> String {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    match base.rfind('.') {
        Some(idx) if idx > 0 => base[idx..].to_owned(),
        _ => String::new(),
    }
}

fn scheme_prefix(rel: &str) -> bool {
    let mut chars = rel.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for ch in chars {
        if ch == ':' {
            return true;
        }
        if !(ch.is_alphanumeric() || matches!(ch, '_' | '+' | '-' | '.')) {
            return false;
        }
    }
    false
}

fn image_file_problem(base_dir: &Path, parts: &[&str]) -> Option<String> {
    let mut path = base_dir.to_path_buf();
    for part in parts {
        path.push(part);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Some("is a link; only plain files are exported".to_owned());
        }
    }
    match fs::symlink_metadata(&path) {
        Err(_) => Some("file not found beside the report".to_owned()),
        Ok(meta) if !meta.file_type().is_file() => Some("is not a regular file".to_owned()),
        Ok(_) => None,
    }
}

pub fn image_problems(report: &Report, base_dir: Option<&Path>) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut problems = Vec::new();
    let image_types = IMAGE_TYPES.join(", ");
    for target in report.images() {
        if !seen.insert(target.clone()) {
            continue;
        }
        let rel = target.replace('\\', "/");
        let parts: Vec<&str> = rel.split('/').collect();
        if scheme_prefix(&rel) || rel.starts_with('/') || parts.contains(&"..") {
            problems.push(format!(
                "{target}: only images in the report's folder are exported (no URLs or ../)"
            ));
        } else if target.contains('\\') || parts.iter().any(|part| part.contains(':')) {
            problems.push(format!(
                "{target}: use a relative path with forward slashes"
            ));
        } else {
            let ext = file_ext(&rel);
            let lower = ext.to_lowercase();
            if !IMAGE_TYPES.contains(&lower.as_str()) {
                let shown = if ext.is_empty() {
                    "no extension".to_owned()
                } else {
                    ext
                };
                problems.push(format!("{target}: {shown} is not one of {image_types}"));
            } else if let Some(base) = base_dir {
                if let Some(problem) = image_file_problem(base, &parts) {
                    problems.push(format!("{target}: {problem}"));
                }
            }
        }
    }
    problems
}

fn refusal(report: &Report, base_dir: Option<&Path>) -> Option<String> {
    if !report.problems.is_empty() {
        return Some(report.problems.join("; "));
    }
    let missing = missing_sources(report);
    if !missing.is_empty() {
        return Some(format!(
            "citations without a Sources entry: {}",
            format_id_list(&missing)
        ));
    }
    let images = image_problems(report, base_dir);
    if !images.is_empty() {
        return Some(format!(
            "images that cannot be exported: {}",
            python_string_list(&images)
        ));
    }
    None
}

fn planned_files(report: &Report, stem: &str, ready: &[String]) -> Vec<String> {
    let mut files: Vec<String> = ready.iter().map(|fmt| format!("{stem}.{fmt}")).collect();
    files.push(format!("{stem}.export.json"));
    if ready.iter().any(|fmt| fmt == "md") {
        let mut seen = BTreeSet::new();
        for image in report.images() {
            if seen.insert(image.clone()) {
                files.push(image);
            }
        }
    }
    files
}

pub fn plan(source: &Path, formats: &[String], without_documents: bool) -> Value {
    let raw = match fs::read_to_string(source) {
        Ok(text) => text,
        Err(error) => {
            return json!({"ok": false, "error": error.to_string(), "writes": [], "reads": [], "unavailable_codes": {}});
        }
    };
    let report = parse_report(&raw);
    let (codes, _) = preflight_codes(formats, without_documents);
    let ready: Vec<String> = formats
        .iter()
        .filter(|fmt| !codes.contains_key(*fmt))
        .cloned()
        .collect();
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut error = refusal(&report, None);
    if ready.is_empty() && error.is_none() {
        let mut seen = BTreeSet::new();
        let messages: Vec<&str> = codes
            .values()
            .filter(|code| seen.insert((*code).clone()))
            .map(|code| reason(code))
            .collect();
        error = Some(messages.join("; "));
    }
    let writes = if error.is_none() {
        json!(planned_files(&report, &stem, &ready))
    } else {
        json!([])
    };
    let reads = if error.is_none() {
        let mut seen = BTreeSet::new();
        let mut reads = Vec::new();
        for image in report.images() {
            let forward = image.replace('\\', "/");
            if seen.insert(forward.clone()) {
                reads.push(forward);
            }
        }
        json!(reads)
    } else {
        json!([])
    };
    let unavailable_codes: Map<String, Value> =
        codes.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    let mut out = Map::new();
    out.insert("ok".to_owned(), json!(error.is_none()));
    if let Some(error) = &error {
        out.insert("error".to_owned(), json!(error));
    }
    out.insert("writes".to_owned(), writes);
    out.insert("reads".to_owned(), reads);
    out.insert(
        "unavailable_codes".to_owned(),
        Value::Object(unavailable_codes),
    );
    Value::Object(out)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn check_chart_end(path: &Path, kind: &str, size: u64) -> Result<(), String> {
    let data = fs::read(path).map_err(|error| error.to_string())?;
    let head = &data[..data.len().min(6)];
    let tail_start = data.len().saturating_sub(12);
    let tail = &data[tail_start..];
    let ok = match kind {
        "PNG" => tail.ends_with(b"IEND\xae\x42\x60\x82"),
        "GIF" => tail.ends_with(b";"),
        "JPG" | "JPEG" => tail.windows(2).any(|pair| pair == [0xff, 0xd9]),
        "BMP" => {
            head.len() >= 6
                && u32::from_le_bytes([head[2], head[3], head[4], head[5]]) as u64 == size
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{}: incomplete {kind} image",
            path.file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ))
    }
}

fn snapshot_image(src: &Path, dst: &Path) -> Result<(), String> {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let meta = fs::symlink_metadata(src).map_err(|error| error.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("{name}: image changed while opening"));
    }
    if meta.len() > MAX_CHART_BYTES {
        return Err(format!("{name}: chart exceeds the file size limit"));
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let bytes = fs::read(src).map_err(|error| error.to_string())?;
    fs::write(dst, &bytes).map_err(|error| error.to_string())?;
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().to_uppercase())
        .unwrap_or_default();
    let kind = if ext == "JPG" { "JPEG".to_owned() } else { ext };
    check_chart_end(dst, &kind, bytes.len() as u64)
}

fn publish(
    mut base: Map<String, Value>,
    report: &Report,
    raw: &[u8],
    source: &str,
    target: &Path,
    ready: &[String],
    base_dir: &Path,
    fresh: bool,
) -> Result<(Value, i32), String> {
    let stem = Path::new(source)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut target = target.to_path_buf();
    if target
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err("export directory cannot be a link".to_owned());
    }
    if target.exists() {
        if fresh || !target.is_dir() {
            return Err("export destination already exists; retry with a new folder".to_owned());
        }
        target = target.join(format!("{stem}-export-{}", &random_hex(5)));
    }
    let parent = target
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&parent).map_err(|error| error.to_string())?;
    let staging = parent.join(format!(".report-{}", random_hex(8)));
    fs::create_dir(&staging).map_err(|error| error.to_string())?;
    let result: Result<(Value, i32), String> = (|| {
        let delivery = staging.join("delivery");
        fs::create_dir(&delivery).map_err(|error| error.to_string())?;
        let images_dir = if ready.iter().any(|fmt| fmt == "md") {
            delivery.clone()
        } else {
            staging.join("images")
        };
        let mut seen_images: BTreeSet<String> = BTreeSet::new();
        for name in report.images() {
            if !seen_images.insert(name.clone()) {
                continue;
            }
            snapshot_image(&base_dir.join(&name), &images_dir.join(&name))?;
        }
        let mut outputs: Map<String, Value> = Map::new();
        if ready.iter().any(|fmt| fmt == "md") {
            let md_name = format!("{stem}.md");
            let md_path = delivery.join(&md_name);
            fs::write(&md_path, raw).map_err(|error| error.to_string())?;
            let same = fs::read(&md_path).ok().as_deref() == Some(raw)
                && report
                    .images()
                    .iter()
                    .all(|image| images_dir.join(image).is_file());
            outputs.insert(
                "md".to_owned(),
                json!({"path": md_name, "verified": same, "images": report.images().len()}),
            );
        }
        for (name, output) in &outputs {
            if output.get("verified").and_then(Value::as_bool) != Some(true) {
                return Err(format!("{name} verification failed: {output}"));
            }
        }
        let source_name = Path::new(source)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| source.to_owned());
        let mut record = base.clone();
        record.insert("ok".to_owned(), json!(true));
        record.insert("source".to_owned(), json!(source_name));
        record.insert("outputs".to_owned(), Value::Object(outputs.clone()));
        let manifest = serde_json::to_string_pretty(&Value::Object(record))
            .map_err(|error| error.to_string())?;
        fs::write(delivery.join(format!("{stem}.export.json")), manifest)
            .map_err(|error| error.to_string())?;
        fs::rename(&delivery, &target).map_err(|error| error.to_string())?;
        let absolute: Map<String, Value> = outputs
            .iter()
            .map(|(name, output)| {
                let mut copy = output.as_object().cloned().unwrap_or_default();
                let rel = output
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                copy.insert(
                    "path".to_owned(),
                    json!(target.join(rel).to_string_lossy().to_string()),
                );
                (name.clone(), Value::Object(copy))
            })
            .collect();
        base.insert("ok".to_owned(), json!(true));
        base.insert(
            "out_dir".to_owned(),
            json!(target.to_string_lossy().to_string()),
        );
        base.insert("outputs".to_owned(), Value::Object(absolute));
        Ok((Value::Object(base), 0))
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

fn refusal_result(base: Map<String, Value>, error: String, code: i32) -> (Value, i32) {
    let mut out = base;
    out.insert("ok".to_owned(), json!(false));
    out.insert("error".to_owned(), json!(error));
    (Value::Object(out), code)
}

pub fn export(
    source: &Path,
    out_dir: &Path,
    formats: &[String],
    require_all: bool,
    base_dir: Option<&Path>,
    fresh: bool,
    without_documents: bool,
) -> (Value, i32) {
    let source_str = source.to_string_lossy().to_string();
    let raw = match fs::read(source) {
        Ok(raw) => raw,
        Err(error) => {
            return refusal_result(Map::new(), error.to_string(), 2);
        }
    };
    let text = match String::from_utf8(raw.clone()) {
        Ok(text) => text,
        Err(error) => {
            return refusal_result(Map::new(), format!("invalid UTF-8: {error}"), 2);
        }
    };
    let report = parse_report(&text);
    let default_base = source
        .canonicalize()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| source.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let base_dir_buf = base_dir.map(Path::to_path_buf).unwrap_or(default_base);
    let mut base = Map::new();
    base.insert("source".to_owned(), json!(source_str));
    base.insert("snapshot_sha256".to_owned(), json!(sha256_hex(&raw)));
    base.insert("requested".to_owned(), json!(formats));
    if let Some(error) = refusal(&report, Some(&base_dir_buf)) {
        return refusal_result(base, error, 2);
    }
    let (codes, _) = preflight_codes(formats, without_documents);
    let ready: Vec<String> = formats
        .iter()
        .filter(|fmt| !codes.contains_key(*fmt))
        .cloned()
        .collect();
    let unavailable: Map<String, Value> = codes
        .iter()
        .map(|(format, code)| (format.clone(), json!(reason(code))))
        .collect();
    let unavailable_codes: Map<String, Value> = codes
        .iter()
        .map(|(format, code)| (format.clone(), json!(code)))
        .collect();
    base.insert("unavailable".to_owned(), Value::Object(unavailable));
    base.insert(
        "unavailable_codes".to_owned(),
        Value::Object(unavailable_codes),
    );
    if ready.is_empty() || (!codes.is_empty() && require_all) {
        return refusal_result(
            base,
            "required format unavailable; nothing written".to_owned(),
            3,
        );
    }
    match publish(
        base.clone(),
        &report,
        &raw,
        &source_str,
        out_dir,
        &ready,
        &base_dir_buf,
        fresh,
    ) {
        Ok(result) => result,
        Err(error) => refusal_result(base, format!("nothing published: {error}"), 2),
    }
}
