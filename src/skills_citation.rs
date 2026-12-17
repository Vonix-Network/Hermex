//! Port of the `grounded-citations` skill scripts: `citation_ledger.py`,
//! `citation_provenance.py`, `citation_reports.py` and the non-CLI helpers of
//! `sources.py`. The ledger is a JSON document (`{version, sources[]}`) stored
//! under an OS file lock; all text transforms mirror the oracle string-for-string.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use chrono::Local;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const SCHEMA_VERSION: i64 = 1;
pub const READ_STATES: [&str; 4] = ["discovered", "partial", "retrieved", "unavailable"];
pub const EVIDENCE_CLASSES: [&str; 8] = [
    "primary",
    "government",
    "academic",
    "conference",
    "vendor",
    "news",
    "community",
    "other",
];
const PUBLIC_LABELS: [(&str, &str); 3] = [
    ("discovered", "search result only"),
    ("partial", "read in part"),
    ("retrieved", "retrieved"),
];
const PRIVATE_LABELS: [(&str, &str); 3] = [
    ("discovered", "listed, not read"),
    ("partial", "read in part"),
    ("retrieved", "read"),
];
const TRUNCATION_MARKERS: [&str; 3] = [
    "[TRUNCATED]",
    "[... middle omitted",
    "stored copy truncated at",
];

pub fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn now_stamp() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

pub fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn expanduser(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

fn as_id(value: &Value) -> Option<u64> {
    value.as_u64()
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn error_list(ids: &[u64]) -> String {
    ids.iter()
        .map(|id| format!("[{id}]"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// Tiny scanners that stand in for the oracle's regular expressions
// ---------------------------------------------------------------------------

/// Byte positions and value of every citation marker `\[(\d{1,4})\](?![(:])`.
pub fn find_citations(text: &str) -> Vec<(usize, usize, u64)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() && j - i <= 4 {
                j += 1;
            }
            let digits = j - i - 1;
            if digits >= 1
                && digits <= 4
                && j < bytes.len()
                && bytes[j] == b']'
                && bytes.get(j + 1).is_none_or(|b| *b != b'(' && *b != b':')
            {
                let value = text[i + 1..j].parse::<u64>().unwrap_or(0);
                out.push((i, j + 1, value));
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn line_rest_whitespace(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

/// `^\s*(?:#{1,6}\s*)?(?:\*\*)?sources:?(?:\*\*)?\s*$` (case-insensitive).
fn is_sources_header(line: &str) -> bool {
    let mut rest = line.trim_start();
    if rest.starts_with('#') {
        let hashes = rest.chars().take_while(|ch| *ch == '#').count();
        if hashes > 6 {
            return false;
        }
        rest = rest[hashes..].trim_start();
    }
    if let Some(tail) = rest.strip_prefix("**") {
        rest = tail;
    }
    if rest.len() < 7 || !rest[..7].eq_ignore_ascii_case("sources") {
        return false;
    }
    rest = &rest[7..];
    if let Some(tail) = rest.strip_prefix(':') {
        rest = tail;
    }
    if let Some(tail) = rest.strip_prefix("**") {
        rest = tail;
    }
    line_rest_whitespace(rest)
}

/// `^\s*\[(\d{1,4})\]\s*[-–:]?\s*(\S+)` → (id, token, url_match_or_token).
fn match_source_line(line: &str) -> Option<(u64, String)> {
    let mut rest = line.trim_start();
    rest = rest.strip_prefix('[')?;
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let id: u64 = rest[..digits].parse().ok()?;
    rest = &rest[digits..];
    rest = rest.strip_prefix(']')?;
    rest = rest.trim_start();
    if let Some(tail) = rest.strip_prefix(['-', '–', ':']) {
        rest = tail;
    }
    rest = rest.trim_start();
    let token: String = rest.chars().take_while(|ch| !ch.is_whitespace()).collect();
    if token.is_empty() {
        return None;
    }
    let url = find_url_in_text(line).unwrap_or(token);
    Some((id, url))
}

/// `https?://[^\s\"'<>)\]}]+`
fn find_url_in_text(line: &str) -> Option<String> {
    let mut search = 0usize;
    while let Some(rel) = line[search..].find("http") {
        let at = search + rel;
        let tail = &line[at..];
        let scheme_len = if tail.starts_with("https://") {
            8
        } else if tail.starts_with("http://") {
            7
        } else {
            search = at + 4;
            continue;
        };
        let after = &tail[scheme_len..];
        let taken_len: usize = after
            .chars()
            .take_while(|ch| {
                !ch.is_whitespace() && !matches!(ch, '"' | '\'' | '<' | '>' | ')' | ']' | '}')
            })
            .map(char::len_utf8)
            .sum();
        if taken_len > 0 {
            return Some(line[at..at + scheme_len + taken_len].to_owned());
        }
        search = at + 4;
    }
    None
}

fn fence_marker(content: &str) -> Option<(String, usize)> {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    let ch = *bytes.get(i)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let mut j = i;
    while j < bytes.len() && bytes[j] == ch {
        j += 1;
    }
    if j - i >= 3 {
        Some((content[i..j].to_owned(), j))
    } else {
        None
    }
}

fn quote_prefix(line: &str) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut count = 0;
    loop {
        let mut j = i;
        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'>' {
            count += 1;
            i = j + 1;
        } else {
            break;
        }
    }
    (i, count)
}

// ---------------------------------------------------------------------------
// citation_ledger.py
// ---------------------------------------------------------------------------

pub fn normalize_url(url: &str) -> String {
    let mut value = url.trim().to_owned();
    if let Some((before, _)) = value.split_once('#') {
        value = before.to_owned();
    }
    let stripped = value.trim_end_matches('/');
    if stripped.is_empty() {
        value
    } else {
        stripped.to_owned()
    }
}

pub fn load_ledger(path: &Path) -> Result<Value, String> {
    if !path.exists() {
        return Ok(json!({"version": SCHEMA_VERSION, "sources": []}));
    }
    let text = fs::read_to_string(path).map_err(|_| {
        format!(
            "error: ledger at {} is unreadable; run `reset` to start over",
            path.display()
        )
    })?;
    let data: Value = serde_json::from_str(&text).map_err(|_| {
        format!(
            "error: ledger at {} is unreadable; run `reset` to start over",
            path.display()
        )
    })?;
    let valid = data.is_object() && data.get("sources").is_some_and(Value::is_array);
    if !valid {
        return Err(format!(
            "error: ledger at {} has an unexpected shape; run `reset`",
            path.display()
        ));
    }
    Ok(data)
}

pub fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "ledger".to_owned());
    let tmp = path.with_file_name(format!(".{file_name}.tmp{}", std::process::id()));
    let result = (|| -> Result<(), String> {
        let mut file = fs::File::create(&tmp).map_err(|err| err.to_string())?;
        file.write_all(text.as_bytes())
            .map_err(|err| err.to_string())?;
        file.sync_all().ok();
        fs::rename(&tmp, path).map_err(|err| err.to_string())
    })();
    let _ = fs::remove_file(&tmp);
    result
}

pub fn save_ledger(path: &Path, data: &Value) -> Result<(), String> {
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(data).map_err(|err| err.to_string())?
    );
    write_atomic(path, &text)
}

/// Stable sibling lock: `<path>.lock`. Dropping the handle releases the lock.
pub struct LedgerLock {
    _file: fs::File,
}

impl LedgerLock {
    pub fn acquire(path: &Path) -> Result<Self, String> {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let lock_path = match path.extension() {
            Some(ext) => path.with_extension(format!("{}.lock", ext.to_string_lossy())),
            None => path.with_file_name(format!("{file_name}.lock")),
        };
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|err| err.to_string())?;
        #[cfg(target_os = "linux")]
        {
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
                .map_err(|err| std::io::Error::from_raw_os_error(err.raw_os_error()).to_string())?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = &file;
        }
        Ok(Self { _file: file })
    }

    pub fn lock_path(path: &Path) -> PathBuf {
        match path.extension() {
            Some(ext) => path.with_extension(format!("{}.lock", ext.to_string_lossy())),
            None => path.with_extension("lock"),
        }
    }
}

pub fn by_url(sources: &[Value]) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    for (idx, source) in sources.iter().enumerate() {
        if let Some(url) = source.get("url").and_then(Value::as_str) {
            map.insert(url.to_owned(), idx);
        }
    }
    map
}

fn sources_array_mut(data: &mut Value) -> &mut Vec<Value> {
    data.get_mut("sources")
        .and_then(Value::as_array_mut)
        .expect("validated ledger")
}

pub fn add_sources(
    path: &Path,
    urls: &[String],
    title: Option<&str>,
    accessed: Option<&str>,
) -> Result<Vec<Value>, String> {
    let urls: Vec<String> = urls
        .iter()
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
        .collect();
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    let _lock = LedgerLock::acquire(path)?;
    let mut data = load_ledger(path)?;
    let mut out = Vec::new();
    let mut changed = false;
    for raw in urls {
        let key = normalize_url(&raw);
        let existing_idx = data["sources"].as_array().and_then(|sources| {
            sources
                .iter()
                .position(|s| s["url"].as_str() == Some(key.as_str()))
        });
        if let Some(idx) = existing_idx {
            if let Some(title) = title.filter(|t| !t.is_empty()) {
                let entry = &mut sources_array_mut(&mut data)[idx];
                let missing = entry.get("title").map(|v| !py_truthy(v)).unwrap_or(true);
                if missing {
                    entry["title"] = json!(title);
                    changed = true;
                }
            }
            out.push(data["sources"][idx].clone());
            continue;
        }
        let sources = sources_array_mut(&mut data);
        let entry = json!({
            "id": sources.len() + 1,
            "url": key,
            "title": title.unwrap_or("").trim(),
            "accessed": accessed.map(str::to_owned).unwrap_or_else(today),
        });
        sources.push(entry.clone());
        out.push(entry);
        changed = true;
    }
    if changed {
        save_ledger(path, &data)?;
    }
    Ok(out)
}

pub fn update_entries<T>(
    path: &Path,
    mutate: impl FnOnce(&mut Value) -> Result<T, String>,
) -> Result<T, String> {
    let _lock = LedgerLock::acquire(path)?;
    let mut data = load_ledger(path)?;
    let result = mutate(&mut data)?;
    save_ledger(path, &data)?;
    Ok(result)
}

pub fn entry_by_id<'a>(data: &'a mut Value, sid: u64) -> Result<&'a mut Value, String> {
    data.get_mut("sources")
        .and_then(Value::as_array_mut)
        .and_then(|sources| {
            sources
                .iter_mut()
                .find(|source| source.get("id").and_then(Value::as_u64) == Some(sid))
        })
        .ok_or_else(|| format!("error: no source [{sid}] in the ledger"))
}

pub fn record_reads(
    path: &Path,
    events: &[(String, String, String)],
    via: &str,
) -> Result<(), String> {
    update_entries(path, |data| {
        let mut index: BTreeMap<String, usize> = BTreeMap::new();
        if let Some(sources) = data["sources"].as_array() {
            for (idx, source) in sources.iter().enumerate() {
                if let Some(url) = source["url"].as_str() {
                    index.insert(url.to_owned(), idx);
                }
            }
        }
        let mut touched = Vec::new();
        for (url, state, note) in events {
            let key = normalize_url(url);
            if let Some(idx) = index.get(&key) {
                touched.push((*idx, state.clone(), note.clone()));
            }
        }
        if let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) {
            for (idx, state, note) in touched {
                record_read(&mut sources[idx], &state, via, &note, "tool")?;
            }
        }
        Ok(())
    })
}

pub fn normalize_ws(text: &str) -> String {
    collapse_ws(text)
}

/// Strip markdown links to their label, drop emphasis/escape noise, collapse
/// whitespace and casefold. Hand-rolled equivalent of the oracle's regexes.
fn strip_markdown_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != ']' && chars[j] != '[' {
                j += 1;
            }
            if j < chars.len() && chars[j] == ']' && chars.get(j + 1) == Some(&'(') {
                // Target: one or more of non-space/non-paren chars, or balanced () group.
                let mut k = j + 2;
                let mut depth = 1usize;
                let mut ok = true;
                while k < chars.len() {
                    match chars[k] {
                        '(' => {
                            depth += 1;
                            if depth > 2 {
                                ok = false;
                                break;
                            }
                        }
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        ch if ch.is_whitespace() && depth == 1 => {
                            ok = false;
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                if ok && depth == 0 && k < chars.len() {
                    out.extend(&chars[i + 1..j]);
                    i = k + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn match_key(text: &str) -> String {
    let collapsed = strip_markdown_links(text);
    let mut cleaned = String::with_capacity(collapsed.len());
    let chars: Vec<char> = collapsed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '*' | '_' | '`' | '~') {
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if !is_word_char(next) && !next.is_whitespace() {
                // `\\(?=[^\w\s])` drops the backslash only.
                i += 1;
                continue;
            }
        }
        cleaned.push(ch);
        i += 1;
    }
    collapse_ws(&cleaned).to_lowercase()
}

pub fn render_sources(sources: &[Value], style: &str, only: Option<&BTreeSet<u64>>) -> String {
    let mut picked: Vec<&Value> = sources
        .iter()
        .filter(|s| {
            only.is_none_or(|set| {
                s.get("id")
                    .and_then(Value::as_u64)
                    .is_some_and(|id| set.contains(&id))
            })
        })
        .collect();
    picked.sort_by_key(|s| s.get("id").and_then(Value::as_u64).unwrap_or(0));
    if picked.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    if style == "bibtex" {
        for s in picked {
            let id = s["id"].as_u64().unwrap_or(0);
            let url = s["url"].as_str().unwrap_or("");
            let title = s
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or(url);
            let accessed = s.get("accessed").and_then(Value::as_str).unwrap_or("");
            lines.push(format!(
                "@misc{{source{id},\n  title = {{{title}}},\n  howpublished = {{\\url{{{url}}}}},\n  note = {{Accessed {accessed}}}\n}}"
            ));
        }
        return lines.join("\n");
    }
    if style == "footnotes" {
        for s in picked {
            let title = s
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            let suffix = title.map(|t| format!(" — {t}")).unwrap_or_default();
            lines.push(format!(
                "[^{}]: {}{}",
                s["id"],
                s["url"].as_str().unwrap_or(""),
                suffix
            ));
        }
        return lines.join("\n");
    }
    lines.push(if style == "plain" {
        "Sources:".to_owned()
    } else {
        "## Sources".to_owned()
    });
    if style != "plain" {
        lines.push(String::new());
    }
    for s in picked {
        let mut suffix = s
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(|t| format!(" — {t}"))
            .unwrap_or_default();
        if s.get("kind").and_then(Value::as_str) == Some("private") {
            suffix.push_str(" (private input)");
        }
        lines.push(format!(
            "[{}] {}{}",
            s["id"],
            s["url"].as_str().unwrap_or(""),
            suffix
        ));
        if style == "evidence" {
            if let Some(quotes) = s.get("quotes").and_then(Value::as_array) {
                for q in quotes {
                    let raw = q.get("text").map(py_str).unwrap_or_default();
                    let excerpt: Vec<&str> = raw.split('\n').collect();
                    let excerpt = if excerpt.is_empty() {
                        vec![""]
                    } else {
                        excerpt
                    };
                    let framed = excerpt
                        .iter()
                        .map(|line| line.trim_end_matches('\r'))
                        .collect::<Vec<_>>()
                        .join("\n    <!--hermes-evidence-line-->");
                    lines.push(format!(
                        "    <!--hermes-evidence:{}--> > \"{}\"",
                        excerpt.len(),
                        framed
                    ));
                    lines.push("    <!--/hermes-evidence-->".to_owned());
                }
            }
        }
    }
    lines.join("\n")
}

/// Pair each line with whether it may contain citations.
pub fn draft_lines(lines: &[String]) -> Vec<(String, bool)> {
    let mut out = Vec::with_capacity(lines.len());
    let mut fence = String::new();
    let mut fence_depth = 0usize;
    for line in lines {
        let (prefix_end, depth) = quote_prefix(line);
        if depth < fence_depth {
            fence.clear();
        }
        let content = &line[prefix_end..];
        let marker = fence_marker(content);
        if !fence.is_empty() {
            if depth == fence_depth {
                if let Some((run, end)) = &marker {
                    if run.starts_with(&fence)
                        && content[*end..]
                            .trim_matches(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'))
                            .is_empty()
                    {
                        fence.clear();
                    }
                }
            }
            out.push((line.clone(), false));
        } else if let Some((run, end)) = marker {
            if run.starts_with('~') || !content[end..].contains('`') {
                fence = run;
                fence_depth = depth;
                out.push((line.clone(), false));
            } else {
                out.push((line.clone(), true));
            }
        } else {
            out.push((line.clone(), true));
        }
    }
    out
}

pub fn draft_parts(lines: &[String], include_code: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (line, visible) in draft_lines(lines) {
        if visible {
            out.extend(annotation_parts(&line));
        } else if include_code {
            out.push((String::new(), line));
        }
    }
    out
}

fn split_lines_keepends(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'\n' {
            out.push(text[start..=i].to_owned());
            start = i + 1;
        }
    }
    if start < text.len() {
        out.push(text[start..].to_owned());
    }
    out
}

fn sources_header_index(lines: &[String]) -> Option<usize> {
    let mut found = None;
    for (idx, (line, visible)) in draft_lines(lines).into_iter().enumerate() {
        if visible && is_sources_header(&line) {
            found = Some(idx);
        }
    }
    found
}

/// Split a draft into (prose, sources_block_map).
pub fn split_draft(text: &str) -> (String, BTreeMap<u64, String>) {
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let header_idx = sources_header_index(&lines);
    let mut listed = BTreeMap::new();
    let body_lines: &[String] = match header_idx {
        Some(idx) => {
            for line in &lines[idx + 1..] {
                if let Some((id, url)) = match_source_line(line) {
                    listed.insert(id, url);
                }
            }
            &lines[..idx]
        }
        None => &lines[..],
    };
    let with_newlines: Vec<String> = body_lines.iter().map(|line| format!("{line}\n")).collect();
    let parts = draft_parts(&with_newlines, false);
    let mut prose = String::new();
    for (part, url) in parts {
        prose.push_str(&part);
        prose.push_str(&url.replace('[', "%5B"));
    }
    if let Some(stripped) = prose.strip_suffix('\n') {
        prose = stripped.to_owned();
    }
    (prose, listed)
}

pub fn strip_sources_block(text: &str) -> String {
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    match sources_header_index(&lines) {
        Some(idx) => lines[..idx].join("\n"),
        None => text.to_owned(),
    }
}

pub fn cited_ids(text: &str) -> BTreeSet<u64> {
    let (prose, _) = split_draft(text);
    find_citations(&prose)
        .into_iter()
        .map(|(_, _, id)| id)
        .collect()
}

fn split_sentences_line(stripped: &str) -> Vec<String> {
    let chars: Vec<char> = stripped.chars().collect();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        if matches!(chars[i], '.' | '!' | '?')
            && i + 1 < chars.len()
            && chars[i + 1].is_whitespace()
        {
            out.push(chars[start..=i].iter().collect::<String>());
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    if start < chars.len() {
        out.push(chars[start..].iter().collect::<String>());
    }
    out
}

pub fn sentences(prose: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in prose.lines() {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') || stripped.starts_with('|') {
            continue;
        }
        let stripped = if stripped.starts_with('>') {
            stripped.trim_start_matches(['>', ' ']).trim()
        } else {
            stripped
        };
        for part in split_sentences_line(stripped) {
            let part = part.trim();
            if part.split_whitespace().count() >= 4 {
                out.push(part.to_owned());
            }
        }
    }
    out
}

fn parse_number(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(f64::NAN)
}

fn block_errors(
    cited: &BTreeSet<u64>,
    listed: &BTreeMap<u64, String>,
    by_id: &BTreeMap<u64, &Value>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let unknown: Vec<u64> = cited
        .iter()
        .copied()
        .filter(|id| !by_id.contains_key(id))
        .collect();
    if !unknown.is_empty() {
        errors.push(format!(
            "citations not in the ledger (hallucinated or renumbered): {}",
            error_list(&unknown)
        ));
    }
    if !cited.is_empty() && listed.is_empty() {
        errors.push(
            "draft cites sources but has no `Sources:` block — run `render --cited-in`".to_owned(),
        );
    }
    if !listed.is_empty() {
        let missing: Vec<u64> = cited
            .iter()
            .copied()
            .filter(|id| !listed.contains_key(id))
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "cited but absent from the Sources block: {}",
                error_list(&missing)
            ));
        }
    }
    for (sid, url) in listed {
        let Some(entry) = by_id.get(sid) else {
            errors.push(format!(
                "Sources block lists [{sid}], which is not in the ledger"
            ));
            continue;
        };
        let ledger_url = entry["url"].as_str().unwrap_or("");
        if normalize_url(url) != ledger_url {
            errors.push(format!(
                "Sources block URL for [{sid}] does not match the ledger (block: {url} / ledger: {ledger_url}) — re-run `render`"
            ));
        }
    }
    errors
}

pub fn verify_text(
    text: &str,
    sources: &[Value],
    strict: bool,
    min_coverage: Option<f64>,
    require_evidence: bool,
) -> (i32, Vec<String>, Vec<String>) {
    let (prose, listed) = split_draft(text);
    let by_id: BTreeMap<u64, &Value> = sources
        .iter()
        .filter_map(|s| s.get("id").and_then(Value::as_u64).map(|id| (id, s)))
        .collect();
    let cite_marks = find_citations(&prose);
    let cited: BTreeSet<u64> = cite_marks.iter().map(|(_, _, id)| *id).collect();
    let mut errors = block_errors(&cited, &listed, &by_id);
    let mut warnings: Vec<String> = Vec::new();

    let extra: Vec<u64> = listed
        .keys()
        .copied()
        .filter(|id| !cited.contains(id))
        .collect();
    if !extra.is_empty() {
        warnings.push(format!(
            "listed in Sources but never cited inline: {}",
            error_list(&extra)
        ));
    }
    let registered: Vec<u64> = by_id
        .keys()
        .copied()
        .filter(|id| !cited.contains(id))
        .collect();
    if !registered.is_empty() {
        warnings.push(format!(
            "registered in the ledger but not cited in this draft: {}",
            error_list(&registered)
        ));
    }

    let sentence_list = sentences(&prose);
    let mut cited_sentences = 0usize;
    let mut unverified_sentences = 0usize;
    let mut covered = 0usize;
    let mut over_cited = 0usize;
    for sentence in &sentence_list {
        let cites = find_citations(sentence);
        let has_cite = !cites.is_empty();
        let has_unverified = contains_unverified(sentence);
        if has_cite {
            cited_sentences += 1;
        }
        if has_unverified {
            unverified_sentences += 1;
        }
        if has_cite || has_unverified {
            covered += 1;
        }
        if cites.len() > 3 {
            over_cited += 1;
        }
    }
    let coverage = if sentence_list.is_empty() {
        0.0
    } else {
        covered as f64 / sentence_list.len() as f64
    };
    if let Some(required) = min_coverage {
        if !sentence_list.is_empty() && coverage < required {
            errors.push(format!(
                "citation coverage {:.0}% is below the required {:.0}% ({}/{} sentences cited or marked [unverified])",
                coverage * 100.0,
                required * 100.0,
                covered,
                sentence_list.len()
            ));
        }
    }
    if require_evidence {
        let unevidenced: Vec<u64> = cited
            .iter()
            .copied()
            .filter(|id| {
                by_id
                    .get(id)
                    .is_some_and(|entry| !py_truthy(entry.get("quotes").unwrap_or(&Value::Null)))
            })
            .collect();
        if !unevidenced.is_empty() {
            errors.push(format!(
                "cited sources carry no verbatim evidence quote (run `quote` with the fetched page text): {}",
                error_list(&unevidenced)
            ));
        }
    }
    let not_read: Vec<u64> = cited
        .iter()
        .copied()
        .filter(|id| {
            by_id.get(id).is_some_and(|entry| {
                py_truthy(entry.get("reads").unwrap_or(&Value::Null)) && !fully_read(entry)
            })
        })
        .collect();
    if !not_read.is_empty() {
        let details = not_read
            .iter()
            .map(|id| format!("[{id}] {}", read_badge(by_id[id])))
            .collect::<Vec<_>>()
            .join("; ");
        warnings.push(format!(
            "cited but not read in full ({details}) — the claim rests on what was actually returned"
        ));
    }
    if over_cited > 0 {
        warnings.push(format!(
            "{over_cited} sentence(s) carry more than 3 citations"
        ));
    }
    let quoted = sources
        .iter()
        .filter(|s| py_truthy(s.get("quotes").unwrap_or(&Value::Null)))
        .count();
    let stats = format!(
        "{} prose sentence(s), {} with declared provenance ({:.0}%) — {} cited, {} marked [unverified] (a sentence may be both); {} distinct source(s) cited, {} in ledger ({} with evidence quotes)",
        sentence_list.len(),
        covered,
        coverage * 100.0,
        cited_sentences,
        unverified_sentences,
        cited.len(),
        by_id.len(),
        quoted
    );
    warnings.insert(0, format!("stats: {stats}"));
    let code = if !errors.is_empty() || (strict && !warnings.is_empty()) {
        1
    } else {
        0
    };
    (code, errors, warnings)
}

fn contains_unverified(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("[unverified]")
}

pub fn verify_draft(
    draft_path: &Path,
    sources: &[Value],
    strict: bool,
    min_coverage: Option<f64>,
    require_evidence: bool,
) -> Result<(i32, Vec<String>, Vec<String>), String> {
    let text = fs::read_to_string(draft_path).map_err(|err| err.to_string())?;
    Ok(verify_text(
        &text,
        sources,
        strict,
        min_coverage,
        require_evidence,
    ))
}

// ---------------------------------------------------------------------------
// citation_provenance.py
// ---------------------------------------------------------------------------

/// `_span_end`: end byte index of the URL or link target starting at `start`.
fn span_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut depth = 0i32;
    let mut brackets = 0i32;
    while i < bytes.len() {
        let rest = &text[i..];
        let ch = rest.chars().next().expect("boundary");
        if ch.is_whitespace() || "\"`<>{}|".contains(ch) {
            break;
        }
        if ch == '[' {
            if let Some(cite_len) = citation_at(rest) {
                let after = rest[cite_len..].chars().next();
                if after != Some('=') && after != Some('&') {
                    break;
                }
            }
            brackets += 1;
        } else if ch == ']' {
            if brackets == 0 {
                break;
            }
            brackets -= 1;
        }
        if ch == ')' {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if ch == '(' {
            depth += 1;
        }
        i += ch.len_utf8();
    }
    while i > start && depth == 0 {
        let prev = text[..i].chars().next_back().unwrap_or('\0');
        if ".,;:!?*".contains(prev) {
            i -= prev.len_utf8();
        } else {
            break;
        }
    }
    if start > 0 && bytes.get(start - 1) == Some(&b'\'') && i > start {
        let prev = text[..i].chars().next_back().unwrap_or('\0');
        if prev == '\'' {
            i -= 1;
        }
    }
    i
}

/// If `text` starts with `[digits]{1,4}]`, return its byte length.
fn citation_at(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut j = 1;
    while j < bytes.len() && bytes[j].is_ascii_digit() && j <= 4 {
        j += 1;
    }
    let digits = j - 1;
    if digits >= 1 && j < bytes.len() && bytes[j] == b']' {
        Some(j + 1)
    } else {
        None
    }
}

fn host_re_match(text: &str, idx: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut j = idx;
    while j < bytes.len()
        && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b'.')
    {
        j += 1;
    }
    let token = &text[idx..j];
    if token.is_empty() || token.contains("..") || token.starts_with('.') || token.starts_with('-')
    {
        return None;
    }
    let labels: Vec<&str> = token.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let last = labels[labels.len() - 1];
    if last.len() < 2 || !last.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    for label in &labels[..labels.len() - 1] {
        if label.is_empty()
            || !label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            return None;
        }
    }
    let mut end = j;
    if bytes.get(end) == Some(&b':') {
        let mut k = end + 1;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k > end + 1 {
            end = k;
        } else {
            return None;
        }
    }
    let look = text[end..].chars().next();
    let allowed = match look {
        None => true,
        Some(ch) => matches!(ch, '/' | '?' | '#' | ')' | ']') || ch.is_whitespace(),
    };
    if allowed {
        Some(end)
    } else {
        None
    }
}

/// Leftmost `(?<![\w.+-])https?://|(?<![\w:/\\])//(?=HOST)` at or after `from`.
fn find_url_start(text: &str, from: usize) -> Option<usize> {
    let mut indices: Vec<usize> = text[from..]
        .char_indices()
        .map(|(offset, _)| from + offset)
        .collect();
    indices.push(text.len());
    for idx in indices.into_iter().take_while(|idx| *idx < text.len()) {
        let prev = text[..idx].chars().next_back();
        let rest = &text[idx..];
        let lower: String = rest.chars().take(8).collect::<String>().to_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let scheme_len = if lower.starts_with("https://") { 8 } else { 7 };
            // Case folding can change byte length for exotic chars, but ASCII scheme keeps length.
            let prev_ok = prev.is_none_or(|ch| !is_word_char(ch) && !matches!(ch, '.' | '+' | '-'));
            if prev_ok && rest.len() >= scheme_len && rest.is_char_boundary(scheme_len) {
                return Some(idx);
            }
        }
        if rest.starts_with("//") {
            let prev_ok =
                prev.is_none_or(|ch| !is_word_char(ch) && !matches!(ch, ':' | '/' | '\\'));
            if prev_ok && host_re_match(text, idx + 2).is_some() {
                return Some(idx);
            }
        }
    }
    None
}

fn public_target_at(text: &str) -> bool {
    let lower: String = text.chars().take(8).collect::<String>().to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    text.starts_with("//") && host_re_match(text, 2).is_some()
}

fn is_path_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !matches!(
            ch,
            '\'' | '"' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '|' | '*'
        )
}

/// `_PATH_TAIL` after `start`: path chars with trailing `.,;:!?` trimmed.
fn path_tail(text: &str, start: usize) -> usize {
    let mut end = start;
    for ch in text[start..].chars() {
        if is_path_char(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    while end > start {
        let prev = text[..end].chars().next_back().unwrap_or('\0');
        if ".,;:!?".contains(prev) {
            end -= prev.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn match_local_at(text: &str, idx: usize, include_file: bool) -> Option<usize> {
    let rest = &text[idx..];
    let prev = text[..idx].chars().next_back();
    // file: URI
    if include_file
        && rest.len() >= 5
        && rest[..5].eq_ignore_ascii_case("file:")
        && prev.is_none_or(|ch| !is_word_char(ch) && ch != '.')
    {
        return Some(path_tail(text, idx + 5));
    }
    // `_ABS_PATH_RE`: lookbehind (?<![\w./\\~])
    let prev_ok = prev.is_none_or(|ch| !is_word_char(ch) && !matches!(ch, '.' | '/' | '\\' | '~'));
    if !prev_ok {
        return None;
    }
    if rest.starts_with("~/") || rest.starts_with("~\\") {
        return Some(path_tail(text, idx + 2));
    }
    // Drive path: [A-Za-z]:[\\/]
    if rest.len() >= 3 {
        let b = rest.as_bytes();
        if b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
            return Some(path_tail(text, idx + 3));
        }
    }
    // UNC \\server\share
    if rest.starts_with("\\\\") {
        let mut j = idx + 2;
        for ch in text[j..].chars() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '\\' | '\'' | '"' | '`' | '<' | '>' | '(' | ')' | '[' | ']'
                )
            {
                break;
            }
            j += ch.len_utf8();
        }
        if j > idx + 2 && text[j..].starts_with('\\') {
            return Some(path_tail(text, j + 1));
        }
    }
    // //server/share (not preceded by ':')
    if rest.starts_with("//") && prev != Some(':') {
        let mut j = idx + 2;
        for ch in text[j..].chars() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '/' | '\'' | '"' | '`' | '<' | '>' | '(' | ')' | '[' | ']'
                )
            {
                break;
            }
            j += ch.len_utf8();
        }
        if j > idx + 2 && text[j..].starts_with('/') {
            return Some(path_tail(text, j + 1));
        }
    }
    // /any/root/x
    if rest.starts_with('/') && !rest.starts_with("//") {
        let mut j = idx + 1;
        let mut count = 0;
        for ch in text[j..].chars() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '/' | '\'' | '"' | '`' | '<' | '>' | '(' | ')' | '[' | ']'
                )
            {
                break;
            }
            j += ch.len_utf8();
            count += 1;
        }
        if count > 0 && text[j..].starts_with('/') {
            return Some(path_tail(text, j + 1));
        }
    }
    None
}

fn find_local_matches(
    text: &str,
    start: usize,
    end: usize,
    include_file: bool,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = start;
    while i < end {
        if let Some(match_end) = match_local_at(text, i, include_file).filter(|e| *e <= end) {
            if match_end > i {
                out.push((i, match_end));
                i = match_end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    out
}

fn redact_plain(text: &str, start: usize, end: usize) -> String {
    let matches = find_local_matches(text, start, end, true);
    let mut out = String::new();
    let mut pos = start;
    for (m_start, m_end) in matches {
        out.push_str(&text[pos..m_start]);
        out.push_str("[local path]");
        pos = m_end;
    }
    out.push_str(&text[pos..end]);
    out
}

pub fn annotation_parts(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(found) = find_url_start(text, start) {
        let end = span_end(text, found);
        if end <= found {
            break;
        }
        out.push((text[start..found].to_owned(), text[found..end].to_owned()));
        start = end;
    }
    out.push((text[start..].to_owned(), String::new()));
    out
}

pub fn authored_note(event: &Value) -> bool {
    if let Some(obj) = event.as_object() {
        if let Some(kind) = obj.get("note_kind") {
            return kind.as_str() == Some("annotation");
        }
        let state = obj.get("state").and_then(Value::as_str);
        let note = obj.get("note").and_then(Value::as_str);
        return state != Some("unavailable") && note != Some("page truncated at extraction");
    }
    false
}

fn read_identity(event: &Value) -> Value {
    let obj = event.as_object();
    let get = |key: &str| -> Value {
        obj.and_then(|o| o.get(key))
            .cloned()
            .unwrap_or_else(|| json!(""))
    };
    json!([
        obj.and_then(|o| o.get("state"))
            .cloned()
            .unwrap_or(Value::Null),
        get("via"),
        get("note"),
        authored_note(event),
    ])
}

fn note_text(text: &str) -> String {
    let collapsed = collapse_ws(text);
    redact_text(&collapsed).chars().take(160).collect()
}

pub fn record_read(
    entry: &mut Value,
    state: &str,
    via: &str,
    note: &str,
    note_kind: &str,
) -> Result<bool, String> {
    if !READ_STATES.contains(&state) {
        return Err(format!(
            "error: unknown read state '{state}' (use one of {})",
            READ_STATES.join(", ")
        ));
    }
    let note = note_text(note);
    let mut event = Map::new();
    event.insert("state".to_owned(), json!(state));
    event.insert("via".to_owned(), json!(via));
    event.insert("note".to_owned(), json!(note));
    if !note.is_empty() {
        event.insert("note_kind".to_owned(), json!(note_kind));
    }
    let event_value = Value::Object(event);
    let Some(obj) = entry.as_object_mut() else {
        return Err("error: ledger entry is not an object".to_owned());
    };
    let reads = obj
        .entry("reads".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !reads.is_array() {
        return Err("error: ledger entry reads is not a list".to_owned());
    }
    let identity = read_identity(&event_value);
    if reads
        .as_array()
        .is_some_and(|items| items.iter().any(|r| read_identity(r) == identity))
    {
        return Ok(false);
    }
    let mut stored = event_value.as_object().cloned().unwrap_or_default();
    stored.insert("at".to_owned(), json!(today()));
    reads
        .as_array_mut()
        .expect("checked array")
        .push(Value::Object(stored));
    Ok(true)
}

pub fn classify_tool_entry(node: &Value) -> (String, String) {
    if let Some(error) = node.get("error").filter(|value| py_truthy(value)) {
        return ("unavailable".to_owned(), py_str(error));
    }
    if let Some(content) = node.get("content").and_then(Value::as_str) {
        if !content.trim().is_empty() {
            if TRUNCATION_MARKERS
                .iter()
                .any(|marker| content.contains(marker))
            {
                return (
                    "partial".to_owned(),
                    "page truncated at extraction".to_owned(),
                );
            }
            return ("retrieved".to_owned(), String::new());
        }
    }
    ("discovered".to_owned(), String::new())
}

pub fn read_badge(entry: &Value) -> String {
    let reads: Vec<&Value> = entry
        .get("reads")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default();
    let private = entry.get("kind").and_then(Value::as_str) == Some("private");
    let labels = if private {
        &PRIVATE_LABELS
    } else {
        &PUBLIC_LABELS
    };
    let rank = |state: &str| match state {
        "discovered" => Some(1),
        "partial" => Some(2),
        "retrieved" => Some(3),
        _ => None,
    };
    let mut best: Option<&str> = None;
    let mut best_rank = 0;
    let mut failed = false;
    for read in &reads {
        match read.get("state").and_then(Value::as_str) {
            Some(state) => {
                if let Some(r) = rank(state) {
                    if r > best_rank {
                        best_rank = r;
                        best = Some(state);
                    }
                }
                if state == "unavailable" {
                    failed = true;
                }
            }
            None => {}
        }
    }
    let label = if best.is_none() && !failed {
        "read state not recorded".to_owned()
    } else if best.is_none() {
        "unavailable".to_owned()
    } else if best == Some("discovered") && failed {
        "unavailable — search result only".to_owned()
    } else {
        let state = best.unwrap_or("discovered");
        labels
            .iter()
            .find(|(key, _)| *key == state)
            .map(|(_, value)| (*value).to_owned())
            .unwrap_or_else(|| state.to_owned())
    };
    let mut label = label;
    if entry.get("quotes").is_some_and(py_truthy)
        && matches!(best, Some("partial") | Some("retrieved"))
    {
        label.push_str(", excerpt matched");
    }
    label
}

pub fn fully_read(entry: &Value) -> bool {
    entry
        .get("reads")
        .and_then(Value::as_array)
        .is_some_and(|reads| {
            reads
                .iter()
                .any(|r| r.get("state").and_then(Value::as_str) == Some("retrieved"))
        })
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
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

fn resolve_path(path: &Path) -> PathBuf {
    let expanded = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    fs::canonicalize(&expanded).unwrap_or_else(|_| normalize_lexical(&expanded))
}

pub fn private_key(path: &str) -> String {
    let resolved = resolve_path(&expanduser(path));
    format!("private:{}", &sha256_hex(&resolved.to_string_lossy())[..12])
}

pub fn require_reason(reason: Option<&str>, what: &str) -> Result<String, String> {
    let text = collapse_ws(reason.unwrap_or(""));
    if text.split_whitespace().count() < 2 {
        return Err(format!(
            "error: {what} needs a reason of at least two words (--reason)"
        ));
    }
    Ok(text)
}

pub fn set_class(entry: &mut Value, name: &str, reason: Option<&str>) -> Result<(), String> {
    if !EVIDENCE_CLASSES.contains(&name) {
        return Err(format!(
            "error: unknown class '{name}' (use one of {})",
            EVIDENCE_CLASSES.join(", ")
        ));
    }
    let why = require_reason(reason, "a classification")?;
    if let Some(obj) = entry.as_object_mut() {
        obj.insert("class".to_owned(), json!({"name": name, "reason": why}));
    }
    Ok(())
}

pub fn origin_root(by_id: &BTreeMap<u64, Value>, sid: u64) -> u64 {
    let mut seen = BTreeSet::new();
    let mut current = sid;
    while let Some(entry) = by_id.get(&current) {
        let origin = entry.get("origin").and_then(Value::as_u64);
        match origin {
            Some(origin) if origin != current && seen.insert(current) => {
                current = origin;
            }
            _ => break,
        }
    }
    current
}

pub fn set_origin(
    by_id: &mut BTreeMap<u64, Value>,
    copies: &[u64],
    root: u64,
    reason: Option<&str>,
) -> Result<(), String> {
    let why = require_reason(reason, "grouping copies under one origin")?;
    if !by_id.contains_key(&root) {
        return Err(format!("error: no source [{root}] in the ledger"));
    }
    let final_root = origin_root(by_id, root);
    for sid in copies {
        if !by_id.contains_key(sid) {
            return Err(format!("error: no source [{sid}] in the ledger"));
        }
        if *sid == final_root {
            continue;
        }
        if let Some(entry) = by_id.get_mut(sid).and_then(Value::as_object_mut) {
            entry.insert("origin".to_owned(), json!(final_root));
            entry.insert("origin_reason".to_owned(), json!(why));
        }
    }
    for entry in by_id.values_mut() {
        if let Some(obj) = entry.as_object_mut() {
            let origin = obj.get("origin").and_then(Value::as_u64);
            let id = obj.get("id").and_then(Value::as_u64);
            if let Some(origin) = origin {
                if copies.contains(&origin) && id != Some(final_root) {
                    obj.insert("origin".to_owned(), json!(final_root));
                }
            }
        }
    }
    Ok(())
}

pub fn add_claim(
    data: &mut Value,
    text: &str,
    accounts: &[u64],
    reason: Option<&str>,
) -> Result<Value, String> {
    let existing_ids: BTreeSet<u64> = data["sources"]
        .as_array()
        .map(|sources| {
            sources
                .iter()
                .filter_map(|s| s.get("id").and_then(Value::as_u64))
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<u64> = accounts
        .iter()
        .copied()
        .filter(|a| !existing_ids.contains(a))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "error: accounts not in the ledger: {}",
            error_list(&missing)
        ));
    }
    let unique: BTreeSet<u64> = accounts.iter().copied().collect();
    if unique.len() < 2 {
        return Err("error: an open claim links at least two accounts (--accounts 2,5)".to_owned());
    }
    let why = require_reason(reason, "an open claim")?;
    let obj = data
        .as_object_mut()
        .ok_or("error: ledger is not an object")?;
    let claims = obj
        .entry("claims".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let list = claims
        .as_array_mut()
        .ok_or("error: ledger claims is not a list")?;
    let claim = json!({
        "id": format!("C{}", list.len() + 1),
        "text": collapse_ws(text),
        "accounts": unique.into_iter().collect::<Vec<_>>(),
        "status": "unresolved",
        "reason": why,
        "added": today(),
    });
    list.push(claim.clone());
    Ok(claim)
}

pub fn resolve_claim(
    data: &mut Value,
    claim_id: &str,
    by: u64,
    reason: Option<&str>,
) -> Result<Value, String> {
    let target = claim_id.to_lowercase();
    let Some(list) = data.get_mut("claims").and_then(Value::as_array_mut) else {
        return Err(format!("error: no claim {claim_id} in the ledger"));
    };
    let Some(claim) = list.iter_mut().find(|c| {
        c.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.to_lowercase() == target)
    }) else {
        return Err(format!("error: no claim {claim_id} in the ledger"));
    };
    let accounts = claim["accounts"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_u64).collect::<Vec<_>>())
        .unwrap_or_default();
    if !accounts.contains(&by) {
        return Err(format!(
            "error: [{by}] is not one of {}'s accounts",
            claim["id"].as_str().unwrap_or(claim_id)
        ));
    }
    let why = require_reason(reason, "a resolution")?;
    if let Some(obj) = claim.as_object_mut() {
        obj.insert("status".to_owned(), json!("resolved"));
        obj.insert("resolved_by".to_owned(), json!(by));
        obj.insert("resolution".to_owned(), json!(why));
    }
    Ok(claim.clone())
}

// ---------------------------------------------------------------------------
// Reader-safe redaction
// ---------------------------------------------------------------------------

fn secret_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    [
        "token",
        "key",
        "sig",
        "signature",
        "auth",
        "session",
        "secret",
        "password",
        "passwd",
        "code",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hex = &raw[i + 1..i + 3];
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                }
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn quote_plus(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.as_bytes() {
        let ch = *byte as char;
        if byte.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '~' | '/' | ':') {
            out.push(ch);
        } else if *byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn mask_pairs(raw: &str) -> Option<String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for piece in raw.split('&') {
        if piece.is_empty() {
            continue;
        }
        let (key_raw, value_raw) = piece.split_once('=').unwrap_or((piece, ""));
        pairs.push((percent_decode(key_raw), percent_decode(value_raw)));
    }
    if !pairs.iter().any(|(key, _)| secret_key(key)) {
        return None;
    }
    let encoded: Vec<String> = pairs
        .iter()
        .map(|(key, value)| {
            let masked = if secret_key(key) {
                "REDACTED"
            } else {
                value.as_str()
            };
            format!("{}={}", quote_plus(key), quote_plus(masked))
        })
        .collect();
    Some(encoded.join("&"))
}

struct UrlParts {
    scheme: String,
    netloc: String,
    path: String,
    query: String,
    fragment: String,
}

fn split_url(url: &str) -> UrlParts {
    let mut scheme = String::new();
    let mut rest = url;
    if let Some(colon) = url.find(':') {
        let candidate = &url[..colon];
        let valid_scheme = !candidate.is_empty()
            && candidate
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
            && candidate
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'));
        let before_delimiter = !url[..colon].contains(['/', '?', '#']);
        if valid_scheme && before_delimiter {
            scheme = candidate.to_ascii_lowercase();
            rest = &url[colon + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after_slashes) = rest.strip_prefix("//") {
        let end = after_slashes
            .find(['/', '?', '#'])
            .unwrap_or(after_slashes.len());
        netloc = after_slashes[..end].to_owned();
        rest = &after_slashes[end..];
    }
    let (before_frag, fragment) = match rest.split_once('#') {
        Some((before, frag)) => (before, frag.to_owned()),
        None => (rest, String::new()),
    };
    let (path, query) = match before_frag.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (before_frag.to_owned(), String::new()),
    };
    UrlParts {
        scheme,
        netloc,
        path,
        query,
        fragment,
    }
}

fn urlunsplit(parts: &UrlParts) -> String {
    let mut url = String::new();
    if !parts.scheme.is_empty() {
        url.push_str(&parts.scheme);
        url.push(':');
    }
    let uses_netloc = matches!(parts.scheme.as_str(), "http" | "https" | "ftp" | "file");
    if !parts.netloc.is_empty() || (uses_netloc && !parts.path.starts_with("//")) {
        url.push_str("//");
        url.push_str(&parts.netloc);
    }
    url.push_str(&parts.path);
    if !parts.query.is_empty() {
        url.push('?');
        url.push_str(&parts.query);
    }
    if !parts.fragment.is_empty() {
        url.push('#');
        url.push_str(&parts.fragment);
    }
    url
}

fn replace_abs_paths(text: &str) -> String {
    let matches = find_local_matches(text, 0, text.len(), false);
    let mut out = String::new();
    let mut pos = 0;
    for (start, end) in matches {
        out.push_str(&text[pos..start]);
        out.push_str("[local path]");
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

pub fn redact_url(url: &str) -> String {
    let parts = split_url(url);
    if parts.scheme == "file" {
        return "[local path]".to_owned();
    }
    let is_http = parts.scheme == "http" || parts.scheme == "https";
    if (!parts.scheme.is_empty() && !is_http)
        || (match_local_at(url, 0, true).is_some() && !public_target_at(url))
    {
        return replace_abs_paths(url);
    }
    let query = mask_pairs(&parts.query);
    let fragment = mask_pairs(&parts.fragment);
    if !parts.netloc.contains('@') && query.is_none() && fragment.is_none() {
        return url.to_owned();
    }
    let netloc = match parts.netloc.rsplit_once('@') {
        Some((_, after)) => after.to_owned(),
        None => parts.netloc.clone(),
    };
    let rebuilt = UrlParts {
        scheme: parts.scheme,
        netloc,
        path: parts.path,
        query: query.unwrap_or(parts.query),
        fragment: fragment.unwrap_or(parts.fragment),
    };
    urlunsplit(&rebuilt)
}

fn find_link_open(text: &str, from: usize) -> Option<(usize, usize, String)> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'!' || bytes[i] == b'[' {
            let mut idx = i;
            if bytes[idx] == b'!' {
                idx += 1;
            }
            if bytes.get(idx) == Some(&b'[') {
                let label_start = idx + 1;
                let mut j = label_start;
                while j < bytes.len() && !matches!(bytes[j], b'[' | b']' | b'\n') {
                    j += 1;
                }
                if j < bytes.len()
                    && bytes[j] == b']'
                    && bytes.get(j + 1) == Some(&b'(')
                    && text.is_char_boundary(label_start)
                    && text.is_char_boundary(j)
                {
                    return Some((i, j + 2, text[label_start..j].to_owned()));
                }
            }
        }
        i += text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
    }
    None
}

fn match_link_close(text: &str, j: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = j;
    if bytes.get(i) == Some(&b'>') {
        i += 1;
    }
    let save = i;
    let mut k = i;
    while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
        k += 1;
    }
    if k > i && bytes.get(k) == Some(&b'"') {
        let mut m = k + 1;
        while m < bytes.len() && bytes[m] != b'"' && bytes[m] != b'\n' {
            m += 1;
        }
        if bytes.get(m) == Some(&b'"') {
            i = m + 1;
        } else {
            i = save;
        }
    } else {
        i = save;
    }
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if bytes.get(i) == Some(&b')') {
        Some(i + 1)
    } else {
        None
    }
}

fn link_at(
    text: &str,
    link_start: usize,
    m_end: usize,
    label_raw: &str,
) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    let mut i = m_end;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    let target_start;
    let j;
    if bytes.get(i) == Some(&b'<') {
        i += 1;
        target_start = i;
        match text[i..].find('>') {
            Some(offset) => j = i + offset,
            None => return None,
        }
    } else {
        target_start = i;
        j = span_end(text, i);
    }
    let target = &text[target_start..j];
    let close_end = match_link_close(text, j)?;
    if target.is_empty() {
        return None;
    }
    let label = redact_text(label_raw);
    let starts_local =
        target.starts_with('~') || target.starts_with('/') || target.starts_with('\\');
    if !public_target_at(target) && (match_local_at(target, 0, true).is_some() || starts_local) {
        return Some((close_end, label));
    }
    let target = redact_url(target);
    let bang = if bytes.get(link_start) == Some(&b'!') {
        "!"
    } else {
        ""
    };
    let suffix = redact_text(&text[j..close_end]);
    Some((
        close_end,
        format!("{bang}[{label}]({}{target}{suffix}", &text[m_end..i]),
    ))
}

pub fn redact_text(text: &str) -> String {
    let mut out = String::new();
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let link = find_link_open(text, i);
        let url = find_url_start(text, i);
        let use_link = match (&link, &url) {
            (Some(link), Some(url)) => link.0 < *url,
            (Some(_), None) => true,
            _ => false,
        };
        let (start, end, safe) = if use_link {
            let (link_start, m_end, label) = link.expect("checked");
            match link_at(text, link_start, m_end, &label) {
                Some((end, safe)) => (link_start, end, safe),
                None => {
                    let ch = text[link_start..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(1);
                    i = link_start + ch;
                    continue;
                }
            }
        } else if let Some(url_start) = url {
            let end = span_end(text, url_start);
            if end <= url_start {
                break;
            }
            (url_start, end, redact_url(&text[url_start..end]))
        } else {
            break;
        };
        out.push_str(&redact_plain(text, pos, start));
        out.push_str(&safe);
        pos = end;
        i = end;
    }
    out.push_str(&redact_plain(text, pos, text.len()));
    out
}

pub fn display_name(entry: &Value) -> String {
    if entry.get("kind").and_then(Value::as_str) == Some("private") {
        let alias = entry
            .get("alias")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("private input");
        return redact_text(alias);
    }
    let title = redact_text(entry.get("title").and_then(Value::as_str).unwrap_or(""));
    let url = redact_url(entry["url"].as_str().unwrap_or(""));
    if title.is_empty() {
        url
    } else {
        format!("{url} — {title}")
    }
}

#[derive(Default)]
pub struct AppendixRefs {
    pub ids: BTreeSet<u64>,
    pub track_citations: bool,
}

impl AppendixRefs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tracking_citations() -> Self {
        Self {
            ids: BTreeSet::new(),
            track_citations: true,
        }
    }

    pub fn ref_id(&mut self, sid: u64) -> String {
        self.ids.insert(sid);
        format!("[{sid}]")
    }

    pub fn annotation(&mut self, text: &str) -> String {
        let rendered = redact_text(text);
        if self.track_citations {
            self.ids.extend(cited_ids(&rendered));
        }
        rendered
    }
}

fn class_name(entry: &Value) -> String {
    entry
        .get("class")
        .and_then(|class| class.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn by_id_map(data: &Value) -> BTreeMap<u64, Value> {
    let mut by_id = BTreeMap::new();
    if let Some(sources) = data.get("sources").and_then(Value::as_array) {
        for source in sources {
            if let Some(id) = source.get("id").and_then(Value::as_u64) {
                by_id.insert(id, source.clone());
            }
        }
    }
    by_id
}

fn pick<'a>(
    data: &'a Value,
    only: Option<&BTreeSet<u64>>,
) -> (Vec<&'a Value>, BTreeMap<u64, Value>) {
    let by_id = by_id_map(data);
    let mut picked: Vec<&Value> = data
        .get("sources")
        .and_then(Value::as_array)
        .map(|sources| {
            sources
                .iter()
                .filter(|s| {
                    only.is_none_or(|set| {
                        s.get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| set.contains(&id))
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    picked.sort_by_key(|s| s.get("id").and_then(Value::as_u64).unwrap_or(0));
    (picked, by_id)
}

fn origin_lines(
    picked: &[&Value],
    by_id: &BTreeMap<u64, Value>,
    refs: &mut AppendixRefs,
) -> Vec<String> {
    let mut groups: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for source in picked {
        let id = source["id"].as_u64().unwrap_or(0);
        let root = origin_root(by_id, id);
        groups.entry(root).or_default().push(id);
    }
    let mut lines = vec![format!(
        "Independent origins: {} across {} source(s).",
        groups.len(),
        picked.len()
    )];
    for (root, members) in &groups {
        if members.len() < 2 && members.contains(root) {
            continue;
        }
        let copies: Vec<u64> = members.iter().copied().filter(|id| id != root).collect();
        let reason = copies
            .first()
            .and_then(|first| by_id.get(first))
            .and_then(|entry| entry.get("origin_reason"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let root_ref = refs.ref_id(*root);
        let copy_refs: Vec<String> = copies.iter().map(|id| refs.ref_id(*id)).collect();
        let mut line = format!("- One origin {root_ref}: copies {}", copy_refs.join(", "));
        if !reason.is_empty() {
            let note = refs.annotation(&reason);
            line.push_str(&format!(" ({note})"));
        }
        lines.push(line);
    }
    lines
}

fn origin_class(root: u64, members: &[&Value], by_id: &BTreeMap<u64, Value>) -> String {
    if let Some(entry) = by_id.get(&root) {
        let name = class_name(entry);
        if !name.is_empty() {
            return name;
        }
    }
    for member in members {
        let name = class_name(member);
        if !name.is_empty() {
            return name;
        }
    }
    String::new()
}

fn class_lines(
    picked: &[&Value],
    by_id: &BTreeMap<u64, Value>,
    refs: &mut AppendixRefs,
) -> Vec<String> {
    let mut groups: BTreeMap<u64, Vec<&Value>> = BTreeMap::new();
    for source in picked {
        let id = source["id"].as_u64().unwrap_or(0);
        groups
            .entry(origin_root(by_id, id))
            .or_default()
            .push(source);
    }
    let mut origins_by_class: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    let mut unclassified: Vec<u64> = Vec::new();
    for (root, members) in &groups {
        let name = origin_class(*root, members, by_id);
        if !name.is_empty() {
            origins_by_class.entry(name).or_default().insert(*root);
        } else {
            unclassified.extend(members.iter().map(|m| m["id"].as_u64().unwrap_or(0)));
        }
    }
    let mut lines = Vec::new();
    if !origins_by_class.is_empty() {
        let parts: Vec<String> = origins_by_class
            .iter()
            .map(|(name, origins)| format!("{name} {} origin(s)", origins.len()))
            .collect();
        lines.push(format!("Evidence classes: {}.", parts.join("; ")));
        if origins_by_class.keys().all(|name| name == "vendor") {
            lines.push(
                "- All classified evidence comes from vendors; no independent account.".to_owned(),
            );
        }
    }
    if !unclassified.is_empty() {
        let rendered: Vec<String> = unclassified.iter().map(|id| refs.ref_id(*id)).collect();
        lines.push(format!("Unclassified: {}.", rendered.join(", ")));
    }
    lines
}

fn read_lines(picked: &[&Value], refs: &mut AppendixRefs) -> Vec<String> {
    let mut lines = Vec::new();
    for source in picked {
        if fully_read(source) {
            continue;
        }
        let mut notes = Vec::new();
        if let Some(reads) = source.get("reads").and_then(Value::as_array) {
            for event in reads {
                let Some(note) = event
                    .get("note")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                else {
                    continue;
                };
                if authored_note(event) {
                    notes.push(refs.annotation(note));
                } else {
                    notes.push(note.to_owned());
                }
            }
        }
        let detail = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        };
        let id = source["id"].as_u64().unwrap_or(0);
        let reference = refs.ref_id(id);
        lines.push(format!("- {reference} {}{detail}", read_badge(source)));
    }
    if lines.is_empty() {
        lines
    } else {
        let mut out = vec!["Not fully read:".to_owned()];
        out.extend(lines);
        out
    }
}

fn claim_lines(
    claims: &[Value],
    by_id: &BTreeMap<u64, Value>,
    heading: &str,
    refs: &mut AppendixRefs,
) -> Vec<String> {
    let open: Vec<&Value> = claims
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) != Some("resolved"))
        .collect();
    if open.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![heading.to_owned()];
    for claim in open {
        let accounts_list: Vec<u64> = claim
            .get("accounts")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        let rendered_accounts: Vec<String> = accounts_list
            .iter()
            .map(|account| {
                let reference = refs.ref_id(*account);
                let name = by_id
                    .get(account)
                    .map(class_name)
                    .filter(|name| !name.is_empty());
                match name {
                    Some(name) => format!("{reference} ({name})"),
                    None => reference,
                }
            })
            .collect();
        let shared = accounts_list
            .iter()
            .map(|account| origin_root(by_id, *account))
            .collect::<BTreeSet<_>>()
            .len()
            < 2;
        let note = if shared {
            "; all accounts share one origin"
        } else {
            ""
        };
        let text = claim.get("text").and_then(Value::as_str).unwrap_or("");
        let reason = claim.get("reason").and_then(Value::as_str).unwrap_or("");
        let text = refs.annotation(text);
        let reason = refs.annotation(reason);
        lines.push(format!(
            "- {} {text}: {}. {reason}{note}",
            claim.get("id").and_then(Value::as_str).unwrap_or(""),
            rendered_accounts.join(" vs ")
        ));
    }
    lines
}

pub fn render_limitations(
    data: &Value,
    only: Option<&BTreeSet<u64>>,
    refs: Option<&mut AppendixRefs>,
) -> String {
    let (picked, by_id) = pick(data, only);
    if picked.is_empty() {
        return String::new();
    }
    let mut owned = AppendixRefs::new();
    let refs = refs.unwrap_or(&mut owned);
    let mut body = origin_lines(&picked, &by_id, refs);
    body.extend(class_lines(&picked, &by_id, refs));
    body.extend(read_lines(&picked, refs));
    let claims = data
        .get("claims")
        .and_then(Value::as_array)
        .map(|items| items.to_vec())
        .unwrap_or_default();
    body.extend(claim_lines(&claims, &by_id, "Unresolved claims:", refs));
    let mut lines = vec!["## Source limitations".to_owned(), String::new()];
    lines.extend(body);
    lines.join("\n")
}

pub fn render_receipt(data: &Value, cited: Option<&BTreeSet<u64>>) -> String {
    let (picked, by_id) = pick(data, None);
    let mut refs = AppendixRefs::new();
    let mut public: Vec<String> = Vec::new();
    let mut private: Vec<String> = Vec::new();
    let mut listed = 0usize;
    for source in picked {
        let reads: Vec<&Value> = source
            .get("reads")
            .and_then(Value::as_array)
            .map(|items| items.iter().collect())
            .unwrap_or_default();
        let id = source["id"].as_u64().unwrap_or(0);
        let was_cited = cited.is_some_and(|set| set.contains(&id));
        if source.get("kind").and_then(Value::as_str) == Some("private")
            && !was_cited
            && !reads.iter().any(|r| {
                matches!(
                    r.get("state").and_then(Value::as_str),
                    Some("partial") | Some("retrieved")
                )
            })
        {
            if !reads.is_empty() {
                listed += 1;
            }
            continue;
        }
        if reads.is_empty() && !was_cited {
            continue;
        }
        let reference = refs.ref_id(id);
        let mut line = format!(
            "- {reference} {}: {}",
            display_name(source),
            read_badge(source)
        );
        if was_cited {
            line.push_str(" (cited)");
        }
        if source.get("kind").and_then(Value::as_str) == Some("private") {
            private.push(line);
        } else {
            public.push(line);
        }
    }
    let mut out = vec!["## Inputs used".to_owned(), String::new()];
    if !public.is_empty() {
        out.push("Public sources:".to_owned());
        out.extend(public);
    }
    if !private.is_empty() {
        out.push("Private inputs (named by alias):".to_owned());
        out.extend(private);
    }
    if listed > 0 {
        out.push(format!("Listed but not read: {listed} private input(s)."));
    }
    let claims = data
        .get("claims")
        .and_then(Value::as_array)
        .map(|items| items.to_vec())
        .unwrap_or_default();
    out.extend(claim_lines(
        &claims,
        &by_id,
        "Unresolved questions:",
        &mut refs,
    ));
    if out.len() > 2 {
        out.join("\n")
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// citation_reports.py
// ---------------------------------------------------------------------------

const REPORT_DIR: &str = ".citations";

fn expanduser_path(report: &Path) -> PathBuf {
    expanduser(&report.to_string_lossy())
}

pub fn report_store(report: &Path) -> PathBuf {
    expanduser_path(report).join(REPORT_DIR)
}

fn valid_worker(worker: &str) -> bool {
    let mut chars = worker.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() || worker.len() > 64 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

pub fn report_ledger_path(report: &Path, worker: Option<&str>) -> Result<PathBuf, String> {
    let store = report_store(report);
    match worker {
        None => Ok(store.join("ledger.json")),
        Some(worker) => {
            if !valid_worker(worker) {
                return Err("error: --worker takes letters, digits, '.', '_' or '-'".to_owned());
            }
            Ok(store.join("fragments").join(format!("{worker}.json")))
        }
    }
}

fn manifest_path(report: &Path) -> PathBuf {
    report_store(report).join("manifest.json")
}

pub fn report_lock(report: &Path) -> Result<LedgerLock, String> {
    let store = report_store(report);
    fs::create_dir_all(&store).map_err(|err| err.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&store, fs::Permissions::from_mode(0o700));
    }
    LedgerLock::acquire(&manifest_path(report))
}

pub fn ensure_report(report: &Path) -> Result<Value, String> {
    let store = report_store(report);
    fs::create_dir_all(store.join("fragments")).map_err(|err| err.to_string())?;
    let path = manifest_path(report);
    if path.exists() {
        let text = fs::read_to_string(&path).map_err(|err| err.to_string())?;
        let mut manifest: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
        if manifest
            .as_object()
            .is_some_and(|obj| obj.contains_key("pending_reset"))
        {
            finish_reset(report, &mut manifest)?;
        }
        return Ok(manifest);
    }
    let manifest = json!({
        "version": 1,
        "created": now_stamp(),
        "merges": {},
        "rewritten": {},
    });
    save_ledger(&path, &manifest)?;
    Ok(manifest)
}

pub fn reset_report(report: &Path, worker: Option<&str>) -> Result<(), String> {
    let mut manifest = ensure_report(report)?;
    let mut fragments = Vec::new();
    if worker.is_none() {
        let dir = report_store(report).join("fragments");
        let mut names: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.push((stem.to_owned(), path));
                    }
                }
            }
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (stem, frag) in names {
            report_ledger_path(report, Some(&stem))?;
            load_ledger(&frag)?;
            fragments.push(stem);
        }
    }
    manifest["pending_reset"] = json!({
        "worker": worker,
        "fragments": fragments,
    });
    save_ledger(&manifest_path(report), &manifest)?;
    finish_reset(report, &mut manifest)
}

fn finish_reset(report: &Path, manifest: &mut Value) -> Result<(), String> {
    let pending = manifest
        .as_object_mut()
        .and_then(|obj| obj.remove("pending_reset"))
        .ok_or("error: report manifest has no pending reset")?;
    let worker = pending
        .get("worker")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut paths = vec![report_ledger_path(report, worker.as_deref())?];
    match &worker {
        None => {
            if let Some(names) = pending.get("fragments").and_then(Value::as_array) {
                for name in names {
                    let name = name
                        .as_str()
                        .ok_or("error: invalid pending fragment list")?;
                    paths.push(report_ledger_path(report, Some(name))?);
                }
            }
            let generation = manifest
                .get("generation")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            manifest["generation"] = json!(generation);
            manifest["merges"] = json!({});
            manifest["rewritten"] = json!({});
        }
        Some(worker) => {
            if let Some(merges) = manifest.get_mut("merges").and_then(Value::as_object_mut) {
                merges.remove(worker);
            }
            let kept: Map<String, Value> = manifest
                .get("rewritten")
                .and_then(Value::as_object)
                .map(|rewritten| {
                    rewritten
                        .iter()
                        .filter(|(_, record)| {
                            record.get("worker").and_then(Value::as_str) != Some(worker.as_str())
                        })
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            manifest["rewritten"] = Value::Object(kept);
        }
    }
    for path in paths {
        let _lock = LedgerLock::acquire(&path)?;
        save_ledger(&path, &json!({"version": SCHEMA_VERSION, "sources": []}))?;
    }
    save_ledger(&manifest_path(report), manifest)
}

fn annotations(
    record: &Value,
    local_map: &BTreeMap<u64, u64>,
    fields: &[&str],
) -> Result<Value, String> {
    let mut result = record.clone();
    for field in fields {
        let Some(value) = record.get(*field).filter(|value| py_truthy(value)) else {
            continue;
        };
        let text = value.as_str().unwrap_or("");
        let (rewritten, unknown) = rewrite_citations(text, local_map);
        if !unknown.is_empty() {
            return Err(format!(
                "error: worker {field} cites unassigned ids: {}",
                error_list(&unknown)
            ));
        }
        if let Some(obj) = result.as_object_mut() {
            obj.insert((*field).to_owned(), json!(rewritten));
        }
    }
    Ok(result)
}

fn merge_list(
    target: &mut Value,
    key: &str,
    items: &[Value],
    ident: impl Fn(&Value) -> Value,
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    let obj = target
        .as_object_mut()
        .ok_or("error: ledger entry is not an object")?;
    let list = obj
        .entry(key.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| format!("error: ledger field {key} is not a list"))?;
    let mut have: Vec<Value> = list.iter().map(&ident).collect();
    for item in items {
        let identity = ident(item);
        if !have.contains(&identity) {
            list.push(item.clone());
            have.push(identity);
        }
    }
    Ok(())
}

fn merge_entry(
    by_id: &mut BTreeMap<u64, Value>,
    src: &Value,
    local_map: &BTreeMap<u64, u64>,
) -> Result<(), String> {
    let src_id = src["id"].as_u64().ok_or("error: worker source has no id")?;
    let target_id = *local_map
        .get(&src_id)
        .ok_or_else(|| format!("error: worker source [{src_id}] has no report id"))?;
    let mut src = annotations(src, local_map, &["origin_reason"])?;
    if src.get("class").is_some_and(py_truthy) {
        let class = src["class"].clone();
        src["class"] = annotations(&class, local_map, &["reason"])?;
    }
    let reads: Vec<Value> = src
        .get("reads")
        .and_then(Value::as_array)
        .map(|events| {
            events
                .iter()
                .map(|event| {
                    if authored_note(event) {
                        annotations(event, local_map, &["note"])
                    } else {
                        Ok(event.clone())
                    }
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .transpose()?
        .unwrap_or_default();
    let quotes: Vec<Value> = src
        .get("quotes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let origin_info = match src.get("origin").and_then(Value::as_u64) {
        Some(origin) => Some((
            origin,
            src.get("origin_reason")
                .and_then(Value::as_str)
                .ok_or("error: worker origin_reason missing")?
                .to_owned(),
        )),
        None => None,
    };
    {
        let target = by_id
            .get_mut(&target_id)
            .ok_or_else(|| format!("error: no source [{target_id}] in the ledger"))?;
        merge_list(target, "reads", &reads, read_identity)?;
        merge_list(target, "quotes", &quotes, |quote| {
            json!(match_key(
                quote.get("text").and_then(Value::as_str).unwrap_or("")
            ))
        })?;
        if let Some(obj) = target.as_object_mut() {
            for key in ["class", "kind", "alias", "path"] {
                if let Some(value) = src.get(key) {
                    if !obj.contains_key(key) {
                        obj.insert(key.to_owned(), value.clone());
                    }
                }
            }
        }
    }
    if let Some((origin_local, reason)) = origin_info {
        let mapped = *local_map
            .get(&origin_local)
            .ok_or_else(|| format!("error: worker origin [{origin_local}] has no report id"))?;
        let copy_root = origin_root(by_id, target_id);
        let root = origin_root(by_id, mapped);
        if root != copy_root {
            set_origin(by_id, &[copy_root], root, Some(&reason))?;
        }
    }
    Ok(())
}

fn merge_claims(
    data: &mut Value,
    claims: &[Value],
    local_map: &BTreeMap<u64, u64>,
) -> Result<(), String> {
    if claims.is_empty() {
        return Ok(());
    }
    let existing = data
        .as_object_mut()
        .ok_or("error: ledger is not an object")?
        .entry("claims".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or("error: ledger claims is not a list")?;
    let mut seen: BTreeMap<(String, Vec<u64>), usize> = BTreeMap::new();
    for (idx, claim) in existing.iter().enumerate() {
        let text = claim
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let accounts: Vec<u64> = claim
            .get("accounts")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        seen.insert((text, accounts), idx);
    }
    for raw in claims {
        let mut claim = annotations(raw, local_map, &["text", "reason", "resolution"])?;
        let accounts: Vec<u64> = {
            let set: BTreeSet<u64> = raw
                .get("accounts")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|id| local_map.get(&id).copied())
                        .collect()
                })
                .unwrap_or_default();
            set.into_iter().collect()
        };
        if let Some(resolved_by) = claim.get("resolved_by").filter(|v| !v.is_null()) {
            let local = resolved_by.as_u64().ok_or("error: invalid resolved_by")?;
            let mapped = local_map
                .get(&local)
                .ok_or_else(|| format!("error: resolved_by [{local}] is not in the fragment"))?;
            claim["resolved_by"] = json!(mapped);
        }
        let text = claim
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let key = (text, accounts);
        if let Some(&idx) = seen.get(&key) {
            let current = &mut existing[idx];
            let currently_unresolved =
                current.get("status").and_then(Value::as_str) == Some("unresolved");
            let incoming_resolved = claim.get("status").and_then(Value::as_str) == Some("resolved");
            if currently_unresolved && incoming_resolved {
                current["status"] = json!("resolved");
                current["resolved_by"] = claim.get("resolved_by").cloned().unwrap_or(Value::Null);
                current["resolution"] = claim.get("resolution").cloned().unwrap_or(Value::Null);
            }
        } else {
            let new_id = format!("C{}", existing.len() + 1);
            claim["id"] = json!(new_id);
            claim["accounts"] = json!(key.1);
            seen.insert(key, existing.len());
            existing.push(claim);
        }
    }
    Ok(())
}

pub fn merge_fragments(report: &Path) -> Result<BTreeMap<String, BTreeMap<u64, u64>>, String> {
    ensure_report(report)?;
    let canonical = report_ledger_path(report, None)?;
    let fragments_dir = report_store(report).join("fragments");
    let mut fragments: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&fragments_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    fragments.push((stem.to_owned(), path));
                }
            }
        }
    }
    fragments.sort_by(|a, b| a.0.cmp(&b.0));
    let mut mapping: BTreeMap<String, BTreeMap<u64, u64>> = BTreeMap::new();
    for (worker, frag) in fragments {
        let fdata = load_ledger(&frag)?;
        let frag_sources: Vec<Value> = {
            let mut list: Vec<Value> = fdata["sources"].as_array().cloned().unwrap_or_default();
            list.sort_by_key(|s| s.get("id").and_then(Value::as_u64).unwrap_or(0));
            list
        };
        if frag_sources.is_empty() {
            continue;
        }
        let mut local_map: BTreeMap<u64, u64> = BTreeMap::new();
        for source in &frag_sources {
            let local_id = source["id"]
                .as_u64()
                .ok_or("error: fragment source has no id")?;
            let url = source["url"]
                .as_str()
                .ok_or("error: fragment source has no url")?;
            let title = source
                .get("title")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            let accessed = source.get("accessed").and_then(Value::as_str);
            let added = add_sources(&canonical, &[url.to_owned()], title, accessed)?;
            let report_id = added[0]["id"]
                .as_u64()
                .ok_or("error: added source has no id")?;
            local_map.insert(local_id, report_id);
        }
        let fclaims: Vec<Value> = fdata
            .get("claims")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let frag_sources_for_mutation = frag_sources.clone();
        update_entries(&canonical, |data| {
            let mut by_id: BTreeMap<u64, Value> = data["sources"]
                .as_array()
                .map(|sources| {
                    sources
                        .iter()
                        .filter_map(|s| {
                            s.get("id")
                                .and_then(Value::as_u64)
                                .map(|id| (id, s.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            for source in &frag_sources_for_mutation {
                merge_entry(&mut by_id, source, &local_map)?;
            }
            if let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) {
                for source in sources.iter_mut() {
                    if let Some(id) = source.get("id").and_then(Value::as_u64) {
                        if let Some(updated) = by_id.remove(&id) {
                            *source = updated;
                        }
                    }
                }
            }
            merge_claims(data, &fclaims, &local_map)?;
            Ok(())
        })?;
        mapping.insert(worker, local_map);
    }
    let mut manifest = ensure_report(report)?;
    let merges: Map<String, Value> = mapping
        .iter()
        .map(|(worker, local_map)| {
            let obj: Map<String, Value> = local_map
                .iter()
                .map(|(local, report_id)| (local.to_string(), json!(report_id)))
                .collect();
            (worker.clone(), Value::Object(obj))
        })
        .collect();
    manifest["merges"] = Value::Object(merges);
    save_ledger(&manifest_path(report), &manifest)?;
    Ok(mapping)
}

pub fn rewrite_citations(text: &str, local_map: &BTreeMap<u64, u64>) -> (String, Vec<u64>) {
    let mut unknown: BTreeSet<u64> = BTreeSet::new();
    let lines = split_lines_keepends(text);
    let parts = draft_parts(&lines, true);
    let mut rewritten = String::new();
    for (prose, literal) in parts {
        let marks = find_citations(&prose);
        let mut cursor = 0usize;
        let mut out = String::new();
        for (start, end, local) in marks {
            out.push_str(&prose[cursor..start]);
            match local_map.get(&local) {
                Some(mapped) => {
                    out.push('[');
                    out.push_str(&mapped.to_string());
                    out.push(']');
                }
                None => {
                    unknown.insert(local);
                    out.push_str(&prose[start..end]);
                }
            }
            cursor = end;
        }
        out.push_str(&prose[cursor..]);
        out.push_str(&literal);
        rewritten.push_str(&out);
    }
    (rewritten, unknown.into_iter().collect())
}

pub fn rewrite_worker_draft(
    report: &Path,
    worker: &str,
    draft: &Path,
    local_map: &BTreeMap<u64, u64>,
) -> Result<String, String> {
    let manifest_file = manifest_path(report);
    let mut manifest = ensure_report(report)?;
    let target = fs::canonicalize(draft).map_err(|err| err.to_string())?;
    let key = target.to_string_lossy().to_string();
    let draft_name = draft
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| draft.display().to_string());
    let record = manifest
        .get("rewritten")
        .and_then(|rewritten| rewritten.get(&key))
        .cloned();
    if let Some(record) = &record {
        let has_pending = record
            .as_object()
            .is_some_and(|obj| obj.contains_key("pending"));
        if !has_pending {
            return Ok(format!(
                "{draft_name}: already rewritten to report ids ({}, {}); left unchanged",
                record.get("worker").and_then(Value::as_str).unwrap_or(""),
                record.get("at").and_then(Value::as_str).unwrap_or(""),
            ));
        }
    }
    let text = fs::read_to_string(&target).map_err(|err| err.to_string())?;
    let before = sha256_hex(&text);
    if let Some(record) = &record {
        let pending = record.get("pending").cloned().unwrap_or(Value::Null);
        let after_hash = pending.get("after").and_then(Value::as_str).unwrap_or("");
        if before == after_hash {
            if let Some(obj) = manifest
                .get_mut("rewritten")
                .and_then(|rewritten| rewritten.get_mut(&key))
                .and_then(Value::as_object_mut)
            {
                obj.remove("pending");
            }
            save_ledger(&manifest_file, &manifest)?;
            return Ok(format!(
                "{draft_name}: already rewritten to report ids; recovered interrupted save"
            ));
        }
        let pending_before = pending.get("before").and_then(Value::as_str).unwrap_or("");
        let recorded_worker = record.get("worker").and_then(Value::as_str).unwrap_or("");
        if before != pending_before || worker != recorded_worker {
            return Err(format!(
                "error: {draft_name}: interrupted rewrite; check the draft's citation ids before retrying"
            ));
        }
    }
    let (new_text, unknown) = rewrite_citations(&text, local_map);
    if !unknown.is_empty() {
        return Err(format!(
            "error: {draft_name} cites ids that {worker}'s fragment never assigned: {}",
            error_list(&unknown)
        ));
    }
    let intent = json!({"before": before, "after": sha256_hex(&new_text)});
    if let Some(record) = &record {
        if record.get("pending") != Some(&intent) {
            return Err(format!(
                "error: {draft_name}: id mapping changed during interrupted rewrite"
            ));
        }
    }
    {
        let records = manifest
            .as_object_mut()
            .ok_or("error: report manifest is not an object")?
            .entry("rewritten".to_owned())
            .or_insert_with(|| json!({}));
        let map = records
            .as_object_mut()
            .ok_or("error: manifest rewritten field is not an object")?;
        map.insert(
            key.clone(),
            json!({"worker": worker, "at": now_stamp(), "pending": intent}),
        );
    }
    save_ledger(&manifest_file, &manifest)?;
    write_atomic(&target, &new_text)?;
    if let Some(obj) = manifest
        .get_mut("rewritten")
        .and_then(|rewritten| rewritten.get_mut(&key))
        .and_then(Value::as_object_mut)
    {
        obj.remove("pending");
    }
    save_ledger(&manifest_file, &manifest)?;
    Ok(format!("{draft_name}: citations rewritten to report ids"))
}

fn reader_safe(source: &Value) -> Value {
    let mut safe = source.as_object().cloned().unwrap_or_default();
    let url = source.get("url").and_then(Value::as_str).unwrap_or("");
    safe.insert("url".to_owned(), json!(redact_url(url)));
    let title = source.get("title").and_then(Value::as_str).unwrap_or("");
    safe.insert("title".to_owned(), json!(redact_text(title)));
    if let Some(alias) = source
        .get("alias")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
    {
        safe.insert("alias".to_owned(), json!(redact_text(alias)));
    }
    let quotes: Vec<Value> = source
        .get("quotes")
        .and_then(Value::as_array)
        .map(|quotes| {
            quotes
                .iter()
                .map(|quote| {
                    let mut copy = quote.as_object().cloned().unwrap_or_default();
                    let text = quote.get("text").and_then(Value::as_str).unwrap_or("");
                    copy.insert("text".to_owned(), json!(redact_text(text)));
                    Value::Object(copy)
                })
                .collect()
        })
        .unwrap_or_default();
    safe.insert("quotes".to_owned(), Value::Array(quotes));
    Value::Object(safe)
}

pub fn compose_publication(
    data: &Value,
    draft_text: &str,
    style: &str,
    limitations: bool,
    receipt: bool,
    redact: bool,
) -> String {
    let cited = cited_ids(draft_text);
    let mut refs = AppendixRefs::tracking_citations();
    let appendix = if limitations {
        render_limitations(data, Some(&cited), Some(&mut refs))
    } else {
        String::new()
    };
    let mut listed: BTreeSet<u64> = cited.clone();
    listed.extend(refs.ids.iter().copied());
    let mut sources: Vec<Value> = data
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    sources.sort_by_key(|s| s.get("id").and_then(Value::as_u64).unwrap_or(0));
    let mut body = strip_sources_block(draft_text)
        .trim_end_matches('\n')
        .to_owned();
    if redact {
        sources = sources.iter().map(reader_safe).collect();
        body = redact_text(&body);
    }
    let mut parts: Vec<String> = vec![body];
    let block = render_sources(&sources, style, Some(&listed));
    if !block.is_empty() {
        parts.push(block);
    }
    if !appendix.is_empty() {
        parts.push(appendix);
    }
    if receipt {
        let page = render_receipt(data, Some(&cited));
        if !page.is_empty() {
            parts.push(page);
        }
    }
    format!("{}\n", parts.join("\n\n"))
}

pub fn publish(
    data: &Value,
    draft_text: &str,
    out: &Path,
    style: &str,
    limitations: bool,
    receipt: bool,
) -> Result<Vec<String>, String> {
    let mut sources: Vec<Value> = data
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    sources.sort_by_key(|s| s.get("id").and_then(Value::as_u64).unwrap_or(0));
    let private = compose_publication(data, draft_text, style, limitations, receipt, false);
    let (code, errors, _) = verify_text(&private, &sources, false, None, false);
    if code != 0 {
        return Ok(errors);
    }
    let shared = compose_publication(data, draft_text, style, limitations, receipt, true);
    let private_prose = split_draft(&private).0;
    let shared_prose = split_draft(&shared).0;
    let private_cites: Vec<u64> = find_citations(&private_prose)
        .into_iter()
        .map(|(_, _, id)| id)
        .collect();
    let shared_cites: Vec<u64> = find_citations(&shared_prose)
        .into_iter()
        .map(|(_, _, id)| id)
        .collect();
    if private_cites != shared_cites {
        return Ok(vec![
            "redaction would change the draft's citations; move the citation away from the local path"
                .to_owned(),
        ]);
    }
    write_atomic(out, &shared)?;
    Ok(Vec::new())
}

// ---------------------------------------------------------------------------
// sources.py (non-CLI helpers)
// ---------------------------------------------------------------------------

pub fn resolve_ledger_path(
    explicit: Option<&str>,
    report: Option<&str>,
    worker: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit.filter(|p| !p.is_empty()) {
        return Ok(expanduser(path));
    }
    if worker.is_some_and(|w| !w.is_empty()) && report.is_none_or(|r| r.is_empty()) {
        return Err("error: --worker needs --report DIR".to_owned());
    }
    if let Some(report) = report.filter(|r| !r.is_empty()) {
        let worker = worker.filter(|w| !w.is_empty());
        return report_ledger_path(&expanduser(report), worker);
    }
    if let Ok(env_path) = std::env::var("HERMES_CITATION_LEDGER") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return Ok(expanduser(trimmed));
        }
    }
    let home = std::env::var("HERMES_HOME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".hermes"));
    Ok(home.join("cache").join("citations").join("ledger.json"))
}

fn node_url(node: &Map<String, Value>) -> Option<String> {
    let value = ["url", "link", "source_url"]
        .iter()
        .find_map(|key| node.get(*key).filter(|value| py_truthy(value)))?;
    match value.as_str() {
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
            Some(url.to_owned())
        }
        _ => None,
    }
}

pub fn urls_from_json(payload: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    fn walk(node: &Value, found: &mut Vec<(String, String)>, seen: &mut BTreeSet<String>) {
        match node {
            Value::Object(map) => {
                if let Some(url) = node_url(map) {
                    let key = normalize_url(&url);
                    if seen.insert(key) {
                        let raw_title = ["title", "name"]
                            .iter()
                            .find_map(|key| map.get(*key).filter(|value| py_truthy(value)))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        found.push((url, raw_title));
                    }
                }
                for value in map.values() {
                    walk(value, found, seen);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, found, seen);
                }
            }
            _ => {}
        }
    }
    walk(payload, &mut found, &mut seen);
    found
}

pub fn read_events_from_json(payload: &Value) -> Vec<(String, String, String)> {
    let mut events = Vec::new();
    fn walk(node: &Value, events: &mut Vec<(String, String, String)>) {
        match node {
            Value::Object(map) => {
                if let Some(url) = node_url(map) {
                    if ["content", "error", "description", "snippet"]
                        .iter()
                        .any(|key| map.contains_key(*key))
                    {
                        let (state, note) = classify_tool_entry(node);
                        events.push((url, state, note));
                    }
                }
                for value in map.values() {
                    walk(value, events);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, events);
                }
            }
            _ => {}
        }
    }
    walk(payload, &mut events);
    events
}

pub fn add_private_input(
    path: &Path,
    file_path: &str,
    alias: &str,
    state: &str,
    via: &str,
) -> Result<Value, String> {
    let alias = collapse_ws(alias);
    if alias.is_empty() {
        return Err("error: a private input needs --alias, the name readers will see".to_owned());
    }
    let key = private_key(file_path);
    let entries = add_sources(path, &[key], Some(&alias), None)?;
    let source_id = entries[0]["id"]
        .as_u64()
        .ok_or("error: added source has no id")?;
    update_entries(path, |data| {
        let resolved = resolve_path(&expanduser(file_path));
        let stored = entry_by_id(data, source_id)?;
        if let Some(obj) = stored.as_object_mut() {
            obj.insert("kind".to_owned(), json!("private"));
            obj.insert("alias".to_owned(), json!(alias));
            obj.insert(
                "path".to_owned(),
                json!(resolved.to_string_lossy().to_string()),
            );
        }
        record_read(stored, state, via, "", "annotation")?;
        Ok(stored.clone())
    })
}

pub fn quote_in_evidence(quote: &str, evidence: &str) -> bool {
    let q = match_key(quote);
    !q.is_empty() && match_key(evidence).contains(&q)
}

pub fn attach_quote(
    path: &Path,
    source_id: u64,
    quote: &str,
    evidence: &str,
) -> Result<Value, String> {
    let quote = quote.trim();
    if normalize_ws(quote).split_whitespace().count() < 3 {
        return Err("error: quote too short — use at least 3 words of verbatim text".to_owned());
    }
    if !quote_in_evidence(quote, evidence) {
        return Err(
            "error: quote not found verbatim in the evidence text — copy the exact wording from the fetched page, do not paraphrase"
                .to_owned(),
        );
    }
    let _lock = LedgerLock::acquire(path)?;
    let mut data = load_ledger(path)?;
    let entry = {
        let sources = data["sources"]
            .as_array_mut()
            .ok_or("error: ledger sources is not a list")?;
        let entry = sources
            .iter_mut()
            .find(|source| source.get("id").and_then(Value::as_u64) == Some(source_id))
            .ok_or_else(|| format!("error: no source [{source_id}] in the ledger"))?;
        if !entry
            .as_object()
            .is_some_and(|obj| obj.contains_key("quotes"))
        {
            entry["quotes"] = json!([]);
        }
        let norm = match_key(quote);
        let existing = entry["quotes"]
            .as_array()
            .map(|quotes| {
                quotes
                    .iter()
                    .any(|q| match_key(q.get("text").and_then(Value::as_str).unwrap_or("")) == norm)
            })
            .unwrap_or(false);
        let mut changed = false;
        if !existing {
            if let Some(quotes) = entry["quotes"].as_array_mut() {
                quotes.push(json!({"text": quote, "added": today()}));
                changed = true;
            }
        }
        (entry.clone(), changed)
    };
    if entry.1 {
        save_ledger(path, &data)?;
    }
    Ok(entry.0)
}

pub fn parse_only(spec: Option<&str>) -> Option<BTreeSet<u64>> {
    let spec = spec?.replace(' ', "");
    if spec.is_empty() {
        return None;
    }
    let mut out = BTreeSet::new();
    for chunk in spec.split(',') {
        if chunk.is_empty() {
            continue;
        }
        if let Some((lo, hi)) = chunk.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (lo.parse::<u64>(), hi.parse::<u64>()) {
                for id in lo..=hi {
                    out.insert(id);
                }
            }
        } else if let Ok(id) = chunk.parse::<u64>() {
            out.insert(id);
        }
    }
    Some(out)
}
