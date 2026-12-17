//! `optional-skills/research/parallel-cli/scripts/cohort_table.py` ported to Rust.
//!
//! Reconciles wide-study worker result records into one coverage row per cohort entity:
//! aliases fold into stable IDs, missing entities still get rows, and a row is `complete`
//! only with a successful result, every required field, a rubric maturity level and at
//! least `evidence_floor` distinct normalized source URLs. Unresolved rows feed a retry
//! cohort and the Markdown/JSON renderers match the oracle's shapes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::IpAddr;
use std::path::Path;

use serde_json::{json, Map, Value};

pub const COMPLETE: &str = "complete";
pub const UNRESOLVED_REASONS: [&str; 5] = [
    "not-run",
    "failed",
    "missing-data",
    "below-evidence-floor",
    "unrated",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entity {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cohort {
    pub entities: Vec<Entity>,
    pub required_fields: Vec<String>,
    pub maturity_levels: Vec<String>,
    pub evidence_floor: i64,
    pub intent: String,
}

pub type ResourceKey = (String, String, u16, String, String);

#[derive(Debug, Clone)]
pub struct Row {
    pub entity: Entity,
    pub ok: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    pub fields: BTreeMap<String, String>,
    pub conflicts: Vec<String>,
    pub sources: BTreeMap<ResourceKey, String>,
    pub maturity: String,
    pub matched_as: BTreeSet<String>,
    pub status: String,
    pub missing: Vec<String>,
}

impl Row {
    fn new(entity: Entity) -> Self {
        Self {
            entity,
            ok: 0,
            failed: 0,
            errors: Vec::new(),
            fields: BTreeMap::new(),
            conflicts: Vec::new(),
            sources: BTreeMap::new(),
            maturity: String::new(),
            matched_as: BTreeSet::new(),
            status: "not-run".to_owned(),
            missing: Vec::new(),
        }
    }
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

/// Case-, punctuation- and whitespace-insensitive matching key. Unicode letters and
/// digits are kept; combining marks attached to a previous letter are kept too.
pub fn normalize(name: &str) -> String {
    let mut key: Vec<char> = Vec::new();
    for ch in name.to_lowercase().chars() {
        let attach_mark = is_combining_mark(ch) && key.last().is_some_and(|last| *last != ' ');
        if ch.is_alphanumeric() || attach_mark {
            key.push(ch);
        } else if key.last().is_some_and(|last| *last != ' ') {
            key.push(' ');
        }
    }
    while key.last() == Some(&' ') {
        key.pop();
    }
    key.into_iter().collect()
}

/// Field values differ unless equal up to case and spacing: signs and symbols are facts.
pub fn same_value(a: &str, b: &str) -> bool {
    let norm = |value: &str| {
        value
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    norm(a) == norm(b)
}

/// One Markdown table cell: pipes escaped, line breaks folded to spaces.
pub fn cell(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

fn strings_field(item: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = item.get(key) else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = value.as_array() else {
        return Err(format!("{key} must be a list of nonblank strings"));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(text) if !text.trim().is_empty() => out.push(text.to_owned()),
            _ => return Err(format!("{key} must be a list of nonblank strings")),
        }
    }
    Ok(out)
}

/// Validate a cohort JSON value (the shape `load_cohort` accepts).
pub fn load_cohort_value(raw: &Value) -> Result<Cohort, String> {
    let Some(object) = raw.as_object() else {
        return Err("cohort needs a list of entities".to_owned());
    };
    let Some(entity_items) = object.get("entities").and_then(Value::as_array) else {
        return Err("cohort needs a list of entities".to_owned());
    };
    let maturity_levels: Vec<String> = strings_field(object, "maturity_levels")?
        .into_iter()
        .map(|level| normalize(&level))
        .collect();
    if maturity_levels.iter().any(String::is_empty) {
        return Err("each maturity level needs letters or digits".to_owned());
    }
    let mut entities = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for item in entity_items {
        let Some(item) = item.as_object() else {
            return Err(format!(
                "cohort entity needs a stable id and a name: {item}"
            ));
        };
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || name.is_empty() {
            return Err(format!(
                "cohort entity needs a stable id and a name: {item:?}"
            ));
        }
        if !seen.insert(id.to_owned()) {
            return Err(format!(
                "duplicate entity id '{id}': every entity needs its own stable id"
            ));
        }
        entities.push(Entity {
            id: id.to_owned(),
            name: name.to_owned(),
            aliases: strings_field(item, "aliases")?,
        });
    }
    if entities.is_empty() {
        return Err("cohort has no entities".to_owned());
    }
    let evidence_floor = match object.get("evidence_floor") {
        None => 1,
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if value >= 0 => value,
            None => match number.as_u64() {
                Some(value) if value <= i64::MAX as u64 => value as i64,
                _ => return Err("evidence_floor must be a nonnegative integer".to_owned()),
            },
            _ => return Err("evidence_floor must be a nonnegative integer".to_owned()),
        },
        Some(_) => return Err("evidence_floor must be a nonnegative integer".to_owned()),
    };
    Ok(Cohort {
        entities,
        required_fields: strings_field(object, "required_fields")?,
        maturity_levels,
        evidence_floor,
        intent: match object.get("intent").and_then(Value::as_str) {
            Some(text) => text.to_owned(),
            None => String::new(),
        },
    })
}

pub fn load_cohort(path: &Path) -> Result<Cohort, String> {
    let text = fs::read_to_string(path).map_err(|err| err.to_string())?;
    let raw: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    load_cohort_value(&raw)
}

/// Map every normalized id, name and alias to one stable entity id.
pub fn build_index(cohort: &Cohort) -> Result<BTreeMap<String, String>, String> {
    let mut index: BTreeMap<String, String> = BTreeMap::new();
    for entity in &cohort.entities {
        let mut labels = vec![entity.id.as_str(), entity.name.as_str()];
        labels.extend(entity.aliases.iter().map(String::as_str));
        for label in labels {
            let key = normalize(label);
            if key.is_empty() {
                return Err(format!(
                    "label '{label}' of '{}' has no letters or digits to match on",
                    entity.id
                ));
            }
            match index.get(&key) {
                Some(owner) if owner != &entity.id => {
                    return Err(format!(
                        "label '{label}' names both '{owner}' and '{}'",
                        entity.id
                    ));
                }
                Some(_) => {}
                None => {
                    index.insert(key, entity.id.clone());
                }
            }
        }
    }
    Ok(index)
}

pub fn parse_results_text(text: &str) -> Result<Vec<Value>, String> {
    let trimmed = text.trim();
    let mut records = Vec::new();
    if trimmed.is_empty() {
        return Ok(records);
    }
    if trimmed.starts_with('[') {
        let value: Value = serde_json::from_str(trimmed).map_err(|err| err.to_string())?;
        match value {
            Value::Array(items) => records.extend(items),
            _ => return Err("results JSON must be an array".to_owned()),
        }
    } else {
        for line in trimmed.lines() {
            if line.trim().is_empty() {
                continue;
            }
            records.push(serde_json::from_str::<Value>(line).map_err(|err| err.to_string())?);
        }
    }
    for (index, record) in records.iter().enumerate() {
        let number = index + 1;
        if !record.is_object() {
            return Err(format!("result {number} must be an object"));
        }
        if let Some(fields) = record.get("fields") {
            if !fields.is_object() {
                return Err(format!("fields for result {number} must be an object"));
            }
        }
        if let Some(sources) = record.get("sources") {
            if !sources.is_array() {
                return Err(format!(
                    "sources for result {number} must be a list of URLs"
                ));
            }
        }
    }
    Ok(records)
}

pub fn load_results(paths: &[std::path::PathBuf]) -> Result<Vec<Value>, String> {
    let mut records = Vec::new();
    for path in paths {
        let text = fs::read_to_string(path).map_err(|err| err.to_string())?;
        records.extend(parse_results_text(&text)?);
    }
    Ok(records)
}

fn resource_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for part in path.split('/').skip(1) {
        if part == ".." {
            segments.pop();
        } else if part != "." {
            segments.push(part);
        }
    }
    if path.ends_with("/.") || path.ends_with("/..") {
        segments.push("");
    }
    format!("/{}", segments.join("/"))
}

fn normalize_percent(component: &str) -> Result<String, String> {
    let bytes = component.as_bytes();
    let mut out = String::with_capacity(component.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err("invalid percent escape".to_owned());
            }
            let hex = &component[i + 1..i + 3];
            let value = u8::from_str_radix(hex, 16).map_err(|err| err.to_string())?;
            let ch = value as char;
            if value.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') {
                out.push(ch);
            } else {
                out.push('%');
                out.push_str(&hex.to_ascii_uppercase());
            }
            i += 3;
        } else {
            let ch = component[i..].chars().next().ok_or("invalid UTF-8")?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn split_authority(authority: &str) -> Result<(String, Option<u16>), String> {
    let hostport = match authority.rsplit_once('@') {
        Some((_, rest)) => rest,
        None => authority,
    };
    if let Some(rest) = hostport.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err("invalid host".to_owned());
        };
        let port = if let Some(port_text) = tail.strip_prefix(':') {
            Some(
                port_text
                    .parse::<u16>()
                    .map_err(|_| "invalid port".to_owned())?,
            )
        } else if tail.is_empty() {
            None
        } else {
            return Err("invalid host".to_owned());
        };
        return Ok((format!("[{host}]"), port));
    }
    match hostport.rsplit_once(':') {
        Some((host, port_text)) if !host.contains(':') => {
            let port = port_text
                .parse::<u16>()
                .map_err(|_| "invalid port".to_owned())?;
            Ok((host.to_owned(), Some(port)))
        }
        _ => Ok((hostport.to_owned(), None)),
    }
}

/// RFC 3986 syntax normalization without decoding reserved delimiters.
pub fn resource_key(url: &str) -> Result<ResourceKey, String> {
    if url.chars().any(|ch| ch.is_control())
        || url.chars().any(char::is_whitespace)
        || url.contains('%') && {
            let bytes = url.as_bytes();
            let mut bad = false;
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' {
                    if i + 2 >= bytes.len()
                        || !bytes[i + 1].is_ascii_hexdigit()
                        || !bytes[i + 2].is_ascii_hexdigit()
                    {
                        bad = true;
                        break;
                    }
                    i += 3;
                } else {
                    i += 1;
                }
            }
            bad
        }
    {
        return Err("invalid URL characters".to_owned());
    }
    let Some((scheme_raw, rest)) = url.split_once("://") else {
        return Err("invalid scheme".to_owned());
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("invalid scheme".to_owned());
    }
    let (before_fragment, _fragment) = match rest.split_once('#') {
        Some((before, fragment)) => (before, Some(fragment)),
        None => (rest, None),
    };
    let (before_query, query) = match before_fragment.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (before_fragment, None),
    };
    let (authority, path) = match before_query.find('/') {
        Some(idx) => (&before_query[..idx], &before_query[idx..]),
        None => (before_query, ""),
    };
    let (raw_host, port) = split_authority(authority)?;
    let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    let mut host = raw_host;
    let is_ip_literal = host.starts_with('[')
        || (!host.is_empty() && host.chars().all(|ch| ch.is_ascii_digit() || ch == '.'));
    if is_ip_literal {
        let inner = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host.as_str());
        let parsed: IpAddr = inner.parse().map_err(|_| "invalid host".to_owned())?;
        host = parsed.to_string();
    } else {
        host = normalize_percent(&host)?;
        host = host.trim_end_matches('.').to_lowercase();
        if host.is_empty()
            || host.len() > 253
            || !host.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                    && !label.starts_with('-')
                    && !label.ends_with('-')
            })
        {
            return Err("invalid host".to_owned());
        }
    }
    let path = resource_path(&normalize_percent(path)?);
    let query = normalize_percent(query.unwrap_or(""))?;
    Ok((scheme, host.to_lowercase(), port, path, query))
}

fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

fn value_as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

fn merge_sources(row: &mut Row, record: &Value) -> Result<(), String> {
    let entity_label = record
        .get("entity")
        .map(value_as_text)
        .unwrap_or_else(|| "None".to_owned());
    let Some(sources) = record.get("sources").and_then(Value::as_array) else {
        return Ok(());
    };
    for item in sources {
        let trimmed = match item.as_str() {
            Some(text) => text.trim().to_owned(),
            None => String::new(),
        };
        let key = resource_key(&trimmed).map_err(|_| {
            format!(
                "source '{}' for '{entity_label}' is not an http(s) URL",
                item.as_str().unwrap_or("")
            )
        })?;
        row.sources.entry(key).or_insert(trimmed);
    }
    Ok(())
}

fn rated(maturity: &str, cohort: &Cohort) -> bool {
    cohort.maturity_levels.is_empty() || cohort.maturity_levels.contains(&normalize(maturity))
}

fn merge_ok(row: &mut Row, record: &Value, cohort: &Cohort) -> Result<(), String> {
    row.ok += 1;
    if let Some(fields) = record.get("fields").and_then(Value::as_object) {
        for (name, value) in fields {
            if is_blank(value) {
                continue;
            }
            let value = value_as_text(value).trim().to_owned();
            match row.fields.get(name) {
                Some(previous) => {
                    if !same_value(previous, &value) {
                        row.conflicts
                            .push(format!("{name}: '{previous}' vs '{value}'"));
                    }
                }
                None => {
                    row.fields.insert(name.clone(), value);
                }
            }
        }
    }
    merge_sources(row, record)?;
    let maturity = match record.get("maturity") {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(value) if !value.is_null() && value.as_bool() != Some(false) => {
            value_as_text(value).trim().to_owned()
        }
        _ => String::new(),
    };
    if !maturity.is_empty()
        && (row.maturity.is_empty() || (rated(&maturity, cohort) && !rated(&row.maturity, cohort)))
    {
        row.maturity = maturity;
    }
    Ok(())
}

fn classify(row: &mut Row, cohort: &Cohort) {
    row.missing = cohort
        .required_fields
        .iter()
        .filter(|name| !row.fields.contains_key(*name))
        .cloned()
        .collect();
    if row.ok == 0 {
        row.status = if row.failed > 0 { "failed" } else { "not-run" }.to_owned();
    } else if !row.missing.is_empty() {
        row.status = "missing-data".to_owned();
    } else if (row.sources.len() as i64) < cohort.evidence_floor {
        row.status = "below-evidence-floor".to_owned();
    } else if !rated(&row.maturity, cohort) {
        row.status = "unrated".to_owned();
    } else {
        row.status = COMPLETE.to_owned();
    }
}

/// Fold worker records into one row per cohort entity; return (rows, off-cohort records).
pub fn reconcile(cohort: &Cohort, records: &[Value]) -> Result<(Vec<Row>, Vec<Value>), String> {
    let index = build_index(cohort)?;
    let mut rows: BTreeMap<String, Row> = cohort
        .entities
        .iter()
        .map(|entity| (entity.id.clone(), Row::new(entity.clone())))
        .collect();
    let mut unmatched = Vec::new();
    for record in records {
        let label = record
            .get("entity")
            .or_else(|| record.get("id"))
            .filter(|value| !value.is_null() && value_as_text(value) != "0")
            .map(value_as_text)
            .unwrap_or_default();
        let Some(entity_id) = index.get(&normalize(&label)) else {
            unmatched.push(record.clone());
            continue;
        };
        let row = rows.get_mut(entity_id).expect("indexed entity has row");
        row.matched_as.insert(label);
        let status = record
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ok")
            .to_lowercase();
        if matches!(status.as_str(), "ok" | "success" | "completed" | "complete") {
            merge_ok(row, record, cohort)?;
        } else {
            row.failed += 1;
            let error = record
                .get("error")
                .filter(|value| !value.is_null() && !value.as_str().is_some_and(str::is_empty))
                .or_else(|| {
                    record.get("status").filter(|value| {
                        !value.is_null() && !value.as_str().is_some_and(str::is_empty)
                    })
                })
                .map(value_as_text)
                .unwrap_or_else(|| "failed".to_owned());
            row.errors.push(error);
        }
    }
    let ordered: Vec<Row> = cohort
        .entities
        .iter()
        .map(|entity| rows.remove(&entity.id).expect("row exists"))
        .collect();
    let mut ordered = ordered;
    for row in &mut ordered {
        classify(row, cohort);
    }
    Ok((ordered, unmatched))
}

pub fn totals(rows: &[Row], records: &[Value], unmatched: &[Value]) -> Value {
    let mut by_reason = Map::new();
    let mut unresolved = 0usize;
    for reason in UNRESOLVED_REASONS {
        let count = rows.iter().filter(|row| row.status == reason).count();
        if count > 0 {
            by_reason.insert(reason.to_owned(), json!(count));
            unresolved += count;
        }
    }
    let alias_merges: usize = rows
        .iter()
        .map(|row| row.matched_as.len().saturating_sub(1))
        .sum();
    json!({
        "entities": rows.len(),
        "results": records.len(),
        "complete": rows.iter().filter(|row| row.status == COMPLETE).count(),
        "unresolved": unresolved,
        "by_reason": by_reason,
        "alias_merges": alias_merges,
        "off_cohort": unmatched.len(),
    })
}

fn note(row: &Row, cohort: &Cohort) -> String {
    let mut notes = Vec::new();
    if row.status == "failed" {
        let mut seen = BTreeSet::new();
        let unique: Vec<&str> = row
            .errors
            .iter()
            .map(String::as_str)
            .filter(|item| seen.insert(*item))
            .collect();
        notes.push(format!("error: {}", unique.join("; ")));
    }
    if row.status == "below-evidence-floor" {
        notes.push(format!(
            "{}/{} sources",
            row.sources.len(),
            cohort.evidence_floor
        ));
    }
    if row.status == "unrated" {
        let label = if row.maturity.is_empty() {
            "missing"
        } else {
            row.maturity.as_str()
        };
        notes.push(format!("maturity '{label}' not in rubric"));
    }
    if row.matched_as.len() > 1 {
        let merged: Vec<&str> = row.matched_as.iter().map(String::as_str).collect();
        notes.push(format!("merged: {}", merged.join(", ")));
    }
    if !row.conflicts.is_empty() {
        notes.push(format!("conflict: {}", row.conflicts.join("; ")));
    }
    notes.join(" · ")
}

fn unmatched_labels(unmatched: &[Value]) -> Vec<String> {
    let labels: BTreeSet<String> = unmatched
        .iter()
        .map(|record| {
            record
                .get("entity")
                .or_else(|| record.get("id"))
                .filter(|value| !value.is_null() && value.as_str() != Some(""))
                .map(value_as_text)
                .unwrap_or_else(|| "?".to_owned())
        })
        .collect();
    labels.into_iter().collect()
}

pub fn render_markdown(
    rows: &[Row],
    summary: &Value,
    cohort: &Cohort,
    unmatched: &[Value],
) -> String {
    let reasons = summary
        .get("by_reason")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(reason, count)| format!("{} {reason}", count.as_u64().unwrap_or(0)))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    let mut lines = vec![
        format!(
            "**{}/{} entities complete** · {} unresolved ({reasons}) · {} worker results, {} alias merge(s), {} off-cohort",
            summary.get("complete").and_then(Value::as_u64).unwrap_or(0),
            summary.get("entities").and_then(Value::as_u64).unwrap_or(0),
            summary.get("unresolved").and_then(Value::as_u64).unwrap_or(0),
            summary.get("results").and_then(Value::as_u64).unwrap_or(0),
            summary.get("alias_merges").and_then(Value::as_u64).unwrap_or(0),
            summary.get("off_cohort").and_then(Value::as_u64).unwrap_or(0),
        ),
        String::new(),
        "| ID | Entity | Status | Maturity | Sources | Missing | Notes |".to_owned(),
        "|---|---|---|---|---|---|---|".to_owned(),
    ];
    for row in rows {
        let status = if row.status == COMPLETE {
            "✅ complete".to_owned()
        } else {
            format!("⚠️ {}", row.status)
        };
        let cells = [
            row.entity.id.clone(),
            row.entity.name.clone(),
            status,
            if row.maturity.is_empty() {
                "—".to_owned()
            } else {
                row.maturity.clone()
            },
            row.sources.len().to_string(),
            if row.missing.is_empty() {
                "—".to_owned()
            } else {
                row.missing.join(", ")
            },
            {
                let rendered = note(row, cohort);
                if rendered.is_empty() {
                    "—".to_owned()
                } else {
                    rendered
                }
            },
        ];
        let rendered: Vec<String> = cells.iter().map(|value| cell(value)).collect();
        lines.push(format!("| {} |", rendered.join(" | ")));
    }
    if !unmatched.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Off-cohort results (not counted): {}",
            unmatched_labels(unmatched).join(", ")
        ));
    }
    lines.join("\n")
}

/// The original cohort narrowed to unresolved entities, each tagged with why.
pub fn retry_cohort(rows: &[Row], source: &Value) -> Value {
    let pending: BTreeMap<&str, &Row> = rows
        .iter()
        .filter(|row| row.status != COMPLETE)
        .map(|row| (row.entity.id.as_str(), row))
        .collect();
    let mut out = source.as_object().cloned().unwrap_or_default();
    let entities: Vec<Value> = source
        .get("entities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_str)?;
                    let row = pending.get(id)?;
                    let mut updated = item.as_object().cloned().unwrap_or_default();
                    updated.insert("retry_reason".to_owned(), json!(row.status));
                    updated.insert("missing".to_owned(), json!(row.missing));
                    Some(Value::Object(updated))
                })
                .collect()
        })
        .unwrap_or_default();
    out.insert("entities".to_owned(), Value::Array(entities));
    Value::Object(out)
}

pub fn retry_hint(retry: &Value, retry_path: &Path, cohort: &Cohort) -> String {
    let names: Vec<&str> = retry
        .get("entities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("name")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .or_else(|| item.get("id").and_then(Value::as_str))
                })
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        return format!(
            "\nTargeted retry: none, every entity is complete ({} cleared)",
            retry_path.display()
        );
    }
    let mut lines = vec![
        String::new(),
        format!(
            "Targeted retry: {} {} → {}",
            names.len(),
            if names.len() == 1 {
                "entity"
            } else {
                "entities"
            },
            retry_path.display()
        ),
    ];
    if !cohort.intent.is_empty() {
        let data = serde_json::to_string(
            &names
                .iter()
                .map(|name| json!({ "entity": name }))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".to_owned());
        lines.push(format!(
            "  parallel-cli enrich run --data {} --intent {} --json",
            shell_quote(&data),
            shell_quote(&cohort.intent)
        ));
    }
    lines.push(
        "  Re-run the same workers on the retry cohort only, then rebuild the table with every results file."
            .to_owned(),
    );
    lines.join("\n")
}

fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '_' | '@' | '%' | '+' | '=' | ':' | ',' | '-' | '.' | '/'
                )
        })
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// Reconcile one cohort file with result files, returning the JSON payload the CLI's
/// `--json` mode prints plus the Markdown table and retry cohort.
pub fn run(
    cohort_path: &Path,
    result_paths: &[std::path::PathBuf],
) -> Result<(Cohort, Value, Vec<Row>, Vec<Value>, Value), String> {
    let source_text = fs::read_to_string(cohort_path).map_err(|err| err.to_string())?;
    let source: Value = serde_json::from_str(&source_text).map_err(|err| err.to_string())?;
    let cohort = load_cohort_value(&source)?;
    let records = load_results(result_paths)?;
    let (rows, unmatched) = reconcile(&cohort, &records)?;
    let summary = totals(&rows, &records, &unmatched);
    let payload = json!({
        "totals": summary,
        "rows": rows.iter().map(|row| json!({
            "id": row.entity.id,
            "name": row.entity.name,
            "status": row.status,
            "maturity": row.maturity,
            "sources": row.sources.values().collect::<Vec<_>>(),
            "missing": row.missing,
            "fields": row.fields,
            "note": note(row, &cohort),
        })).collect::<Vec<_>>(),
        "off_cohort": unmatched_labels(&unmatched),
    });
    let retry = retry_cohort(&rows, &source);
    Ok((cohort, payload, rows, unmatched, retry))
}
