//! Advisory SKILL.md linter, ported from the v1.0.4 oracle's `tools/skill_linter.py`.
//! Findings never block the caller; `severity` advertises whether a rule is an error or warning.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const ERROR: &str = "error";
pub const WARNING: &str = "warning";
pub const SKILL_PROMPT_DESC_LIMIT: usize = 60;

const SHELL_UTIL_TO_TOOL: &[(&str, &str)] = &[
    ("grep", "search_files"),
    ("rg", "search_files"),
    ("cat", "read_file"),
    ("head", "read_file"),
    ("tail", "read_file"),
    ("sed", "patch"),
    ("awk", "patch"),
    ("find", "search_files (target='files')"),
    ("ls", "search_files (target='files')"),
];

const MARKETING_WORDS: &[&str] = &[
    "powerful",
    "comprehensive",
    "seamless",
    "advanced",
    "cutting-edge",
    "state-of-the-art",
    "revolutionary",
    "robust",
];

const POSIX_PRIMITIVES: &[&str] = &[
    "fcntl",
    "termios",
    "os.setsid",
    "signal.SIGKILL",
    "osascript",
    "/proc/",
    "apt-get",
    "systemctl",
];

const FORBIDDEN_FILES: &[&str] = &[
    "README.md",
    "CHANGELOG.md",
    "install.sh",
    ".env",
    ".env.example",
    ".gitignore",
];

const EXPECTED_SECTIONS: &[&str] = &["When to Use", "When to use"];
const INCIDENT_REF_MIN: usize = 4;
const INCIDENT_REF_PER_KCHAR: f64 = 0.5;
const MAX_REFERENCE_FILES: usize = 60;
const BODY_SOFT_BUDGET_CHARS: usize = 24_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFinding {
    /// `error` or `warning`
    pub severity: String,
    pub rule: String,
    pub message: String,
}

impl LintFinding {
    fn error(rule: &str, message: impl Into<String>) -> Self {
        Self {
            severity: ERROR.to_string(),
            rule: rule.to_string(),
            message: message.into(),
        }
    }

    fn warning(rule: &str, message: impl Into<String>) -> Self {
        Self {
            severity: WARNING.to_string(),
            rule: rule.to_string(),
            message: message.into(),
        }
    }
}

fn strip_code_blocks(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find("```") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        match after.find("```") {
            Some(end) => rest = &after[end + 3..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

fn split_frontmatter(content: &str) -> Option<(serde_yaml::Value, &str)> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let content = content.strip_prefix('\r').unwrap_or(content);
    let stripped = content.strip_prefix("---")?;
    let after_open = stripped
        .strip_prefix("\r\n")
        .or_else(|| stripped.strip_prefix('\n'))?;
    let mut in_fence = false;
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && (trimmed == "---" || trimmed == "...") {
            let body_start = offset + line.len();
            let yaml_text = &after_open[..offset];
            let body = &after_open[body_start.min(after_open.len())..];
            match serde_yaml::from_str::<serde_yaml::Value>(yaml_text) {
                Ok(value @ serde_yaml::Value::Mapping(_)) => return Some((value, body)),
                _ => return Some((serde_yaml::Value::Mapping(Default::default()), body)),
            }
        }
        offset += line.len();
    }
    None
}

fn yaml_str<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a str> {
    map.get(serde_yaml::Value::String(key.to_string()))
        .and_then(|v| v.as_str())
}

fn yaml_has(map: &serde_yaml::Mapping, key: &str) -> bool {
    map.contains_key(serde_yaml::Value::String(key.to_string()))
}

fn check_frontmatter(fm: &serde_yaml::Mapping, skill_dir: Option<&Path>) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    let name = yaml_str(fm, "name").unwrap_or("").trim();
    if !name.is_empty() {
        let mut chars = name.chars();
        let first_ok =
            matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit());
        let rest_ok =
            chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !first_ok || !rest_ok {
            findings.push(LintFinding::error(
                "name-format",
                format!(
                    "name '{name}' must be lowercase letters, digits, hyphens, and underscores only."
                ),
            ));
        }
    }
    if let Some(dir) = skill_dir {
        if !name.is_empty() {
            let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name != dir_name {
                findings.push(LintFinding::error(
                    "name-dir-mismatch",
                    format!(
                        "frontmatter name '{name}' does not match directory '{dir_name}'; they must be identical."
                    ),
                ));
            }
        }
    }
    let desc = yaml_str(fm, "description")
        .unwrap_or("")
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');
    if desc.chars().count() > SKILL_PROMPT_DESC_LIMIT {
        findings.push(LintFinding::warning(
            "description-length",
            format!(
                "description is {} chars; the skill index shows {SKILL_PROMPT_DESC_LIMIT} and clips the rest, losing routing signal. Keep it to one sentence.",
                desc.chars().count()
            ),
        ));
    }
    let lower = desc.to_ascii_lowercase();
    let hits: Vec<&str> = MARKETING_WORDS
        .iter()
        .copied()
        .filter(|word| contains_word(&lower, word))
        .collect();
    if !hits.is_empty() {
        findings.push(LintFinding::warning(
            "description-marketing",
            format!(
                "description contains marketing words [{}]; state the capability, not adjectives.",
                hits.iter()
                    .map(|w| format!("'{w}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    for key in ["version", "author", "license"] {
        if !yaml_has(fm, key) {
            findings.push(LintFinding::warning(
                "missing-metadata",
                format!("frontmatter is missing '{key}'; every peer skill has it."),
            ));
        }
    }
    let hermes_meta = fm
        .get(serde_yaml::Value::String("metadata".to_string()))
        .and_then(|meta| meta.as_mapping())
        .and_then(|meta| meta.get(serde_yaml::Value::String("hermes".to_string())))
        .and_then(|hermes| hermes.as_mapping());
    match hermes_meta {
        None => findings.push(LintFinding::warning(
            "missing-metadata",
            "frontmatter is missing metadata.hermes.{tags, related_skills}.",
        )),
        Some(meta) => {
            if !meta.contains_key(serde_yaml::Value::String("tags".to_string())) {
                findings.push(LintFinding::warning(
                    "missing-metadata",
                    "metadata.hermes.tags is missing.",
                ));
            }
        }
    }
    let author = yaml_str(fm, "author").unwrap_or("");
    if !author.is_empty() {
        let lowered = author.trim().to_ascii_lowercase();
        if matches!(lowered.as_str(), "hermes" | "agent" | "hermes agent")
            && author != "Hermes Agent"
        {
            findings.push(LintFinding::warning(
                "author-caps",
                format!(
                    "author '{author}' should be 'Hermes Agent' (proper caps) or a real contributor name."
                ),
            ));
        }
    }
    if let Some(platforms) = fm
        .get(serde_yaml::Value::String("platforms".to_string()))
        .filter(|v| !v.is_null())
    {
        let valid = ["linux", "macos", "windows", "darwin"];
        let items: Vec<String> = match platforms {
            serde_yaml::Value::Sequence(seq) => seq
                .iter()
                .map(|v| match v {
                    serde_yaml::Value::String(s) => s.clone(),
                    other => format!("{other:?}"),
                })
                .collect(),
            serde_yaml::Value::String(s) => vec![s.clone()],
            other => vec![format!("{other:?}")],
        };
        let bad: Vec<String> = items
            .iter()
            .filter(|p| !valid.contains(&p.to_ascii_lowercase().as_str()))
            .cloned()
            .collect();
        let non_empty = !items.is_empty();
        if non_empty && !bad.is_empty() {
            findings.push(LintFinding::warning(
                "platforms-value",
                format!(
                    "platforms contains unrecognized value(s) [{}]; expected a subset of [darwin, linux, macos, windows].",
                    bad.iter()
                        .map(|b| format!("'{b}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }
    findings
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle = word.as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    for start in 0..=bytes.len() - needle.len() {
        if &bytes[start..start + needle.len()] != needle {
            continue;
        }
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after = start + needle.len();
        let after_ok = after == bytes.len() || !is_word_byte(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn count_incident_refs(prose: &str) -> usize {
    let bytes = prose.as_bytes();
    let mut count = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let boundary = i == 0 || (!is_word_byte(bytes[i - 1]) && bytes[i - 1] != b'/');
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digits = j - (i + 1);
            let end_ok = j == bytes.len() || !is_word_byte(bytes[j]);
            if boundary && end_ok && (3..=6).contains(&digits) {
                count += 1;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    // PR/issue <number> forms.
    let lower = prose.to_ascii_lowercase();
    let lb = lower.as_bytes();
    let mut idx = 0;
    while idx < lb.len() {
        let at_boundary = idx == 0 || !is_word_byte(lb[idx - 1]);
        if at_boundary && (lb[idx..].starts_with(b"pr") || lb[idx..].starts_with(b"issue")) {
            let prefix_len = if lb[idx..].starts_with(b"issue") {
                5
            } else {
                2
            };
            let mut j = idx + prefix_len;
            let after_word = j >= lb.len() || !is_word_byte(lb[j]);
            if after_word {
                while j < lb.len() && (lb[j] == b' ' || lb[j] == b'\t' || lb[j] == b':') {
                    j += 1;
                }
                if j < lb.len() && lb[j] == b'#' {
                    j += 1;
                }
                let digit_start = j;
                while j < lb.len() && lb[j].is_ascii_digit() {
                    j += 1;
                }
                let digits = j - digit_start;
                let end_ok = j >= lb.len() || !is_word_byte(lb[j]);
                if (3..=6).contains(&digits) && end_ok {
                    count += 1;
                    idx = j;
                    continue;
                }
            }
        }
        idx += 1;
    }
    count
}

fn check_body(body: &str, skill_dir: Option<&Path>) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    let body_len = body.chars().count();
    if body_len > BODY_SOFT_BUDGET_CHARS {
        findings.push(LintFinding::warning(
            "oversized-body",
            format!(
                "SKILL.md body is {body_len} chars (~{} tokens); skill_view loads all of it and it stays in context for every later call of the session. Keep the always-on rules here (~200 lines) and move topic depth into references/<topic>.md, linked from the body.",
                body_len / 4
            ),
        ));
    }
    let prose = strip_code_blocks(body);
    for (util, tool) in SHELL_UTIL_TO_TOOL {
        let needle = format!("`{util}`");
        if prose.contains(&needle) {
            findings.push(LintFinding::warning(
                "shell-utility-reference",
                format!("prose references `{util}`; name the native tool `{tool}` instead."),
            ));
        }
    }
    let section_ok = body.lines().any(|line| {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('#') {
            return false;
        }
        let rest = trimmed.trim_start_matches('#');
        if rest.len() == trimmed.len() {
            return false;
        }
        let rest = rest.trim_start();
        EXPECTED_SECTIONS
            .iter()
            .any(|section| rest.starts_with(section))
    });
    if !section_ok {
        findings.push(LintFinding::warning(
            "missing-section",
            "no '## When to Use' section found; skills need explicit trigger conditions near the top.",
        ));
    }
    let refs = count_incident_refs(&prose);
    let density = refs as f64 / prose.chars().count().max(1) as f64 * 1000.0;
    if refs >= INCIDENT_REF_MIN && density >= INCIDENT_REF_PER_KCHAR {
        findings.push(LintFinding::warning(
            "incident-log-shape",
            format!(
                "{refs} PR/issue references in prose; write the generalizable rule + why and drop the incident numbers — the rule must stand without the story."
            ),
        ));
    }
    let Some(dir) = skill_dir else {
        return findings;
    };
    let mut seen: Vec<String> = Vec::new();
    for prefix in ["references", "templates", "assets"] {
        let mut search = body;
        let needle = format!("{prefix}/");
        while let Some(pos) = search.find(&needle) {
            let tail = &search[pos..];
            let end = tail
                .char_indices()
                .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')))
                .map(|(i, _)| i)
                .unwrap_or(tail.len());
            let rel = &tail[..end];
            search = &tail[end.max(1)..];
            if rel.contains('*') || rel.ends_with('/') {
                continue;
            }
            if seen.iter().any(|s| s == rel) {
                continue;
            }
            seen.push(rel.to_string());
            if !dir.join(rel).exists() {
                findings.push(LintFinding::warning(
                    "dangling-reference",
                    format!(
                        "body references '{rel}' but that file does not exist in the skill directory."
                    ),
                ));
            }
        }
    }
    findings
}

fn walk_scripts(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            walk_scripts(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn check_files(fm: &serde_yaml::Mapping, skill_dir: &Path) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    let has_platforms = fm
        .get(serde_yaml::Value::String("platforms".to_string()))
        .map(|v| !v.is_null())
        .unwrap_or(false);
    let scripts_dir = skill_dir.join("scripts");
    if !has_platforms && scripts_dir.is_dir() {
        let mut scripts = Vec::new();
        walk_scripts(&scripts_dir, &mut scripts);
        scripts.sort();
        let mut offenders: Vec<(String, Vec<&'static str>)> = Vec::new();
        for script in scripts {
            let ext = script
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "py" | "sh" | "bash") {
                continue;
            }
            let Ok(bytes) = fs::read(&script) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let hits: Vec<&'static str> = POSIX_PRIMITIVES
                .iter()
                .copied()
                .filter(|p| text.contains(p))
                .collect();
            if !hits.is_empty() {
                let name = script
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                offenders.push((name, hits));
            }
        }
        if !offenders.is_empty() {
            let detail = offenders
                .iter()
                .map(|(name, hits)| format!("{name}: {hits:?}"))
                .collect::<Vec<_>>()
                .join("; ");
            findings.push(LintFinding::warning(
                "platforms-gating",
                format!(
                    "scripts use POSIX-only primitives ({detail}) but no 'platforms:' frontmatter is declared. Fix cross-platform or gate with platforms: [linux, macos]."
                ),
            ));
        }
    }
    for fname in FORBIDDEN_FILES {
        if skill_dir.join(fname).exists() {
            findings.push(LintFinding::warning(
                "forbidden-file",
                format!(
                    "skill ships '{fname}'; skills should not include scaffolding/config files."
                ),
            ));
        }
    }
    let refs_dir = skill_dir.join("references");
    if refs_dir.is_dir() {
        let mut refs = Vec::new();
        walk_scripts(&refs_dir, &mut refs);
        let n_refs = refs
            .iter()
            .filter(|p| {
                p.extension().and_then(|e| e.to_str()) == Some("md")
                    && !p.components().any(|c| {
                        c.as_os_str()
                            .to_str()
                            .map(|part| part.starts_with('_'))
                            .unwrap_or(false)
                    })
            })
            .count();
        if n_refs > MAX_REFERENCE_FILES {
            findings.push(LintFinding::warning(
                "references-sprawl",
                format!(
                    "{n_refs} files under references/; that is a per-session log, not topical depth. Merge same-topic files into one rule set and drop incident narration."
                ),
            ));
        }
    }
    findings
}

/// Lint raw SKILL.md content. `skill_dir` enables on-disk checks (name/dir match, dangling links,
/// POSIX gating, forbidden files); without it only content checks run.
pub fn lint_content(content: &str, skill_dir: Option<&Path>) -> Vec<LintFinding> {
    let Some((frontmatter, body)) = split_frontmatter(content) else {
        let mut findings = vec![LintFinding::error(
            "missing-frontmatter",
            "SKILL.md must begin with a '---' YAML frontmatter block.",
        )];
        findings.extend(check_body(content, skill_dir));
        return findings;
    };
    let fm = frontmatter.as_mapping().cloned().unwrap_or_default();
    let mut findings = check_frontmatter(&fm, skill_dir);
    findings.extend(check_body(body, skill_dir));
    if let Some(dir) = skill_dir {
        findings.extend(check_files(&fm, dir));
    }
    findings
}

/// Lint a SKILL.md file on disk with all on-disk checks enabled.
pub fn lint_skill(skill_md_path: &Path) -> Result<Vec<LintFinding>, std::io::Error> {
    let bytes = fs::read(skill_md_path)?;
    let content = String::from_utf8_lossy(&bytes);
    Ok(lint_content(&content, skill_md_path.parent()))
}
