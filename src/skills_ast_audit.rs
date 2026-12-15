//! AST-level deep audit for skill Python files, ported from the v1.0.4 oracle's
//! `tools/skills_ast_audit.py`. Diagnostic hints for human review, not a security gate.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

const IGNORED_DIRS: &[&str] = &["__pycache__", ".venv", "venv", "node_modules"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AstFinding {
    pub file: String,
    pub line: usize,
    pub pattern_id: String,
    pub description: String,
}

fn line_of_offset(source: &str, offset: usize) -> usize {
    source[..offset].bytes().filter(|b| *b == b'\n').count() + 1
}

fn is_non_literal(arg: &str) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return false;
    }
    let literal = trimmed.starts_with('"')
        || trimmed.starts_with('\'')
        || trimmed.parse::<i64>().is_ok()
        || trimmed.parse::<f64>().is_ok()
        || matches!(trimmed, "True" | "False" | "None");
    !literal
}

fn first_arg(text: &str, open_paren: usize) -> String {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut in_quote: Option<u8> = None;
    let mut start = open_paren + 1;
    let mut i = open_paren + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => in_quote = Some(b),
                b'(' | b'[' | b'{' => depth += 1,
                b'}' | b']' => depth -= 1,
                b')' if depth == 0 => return text[start..i].to_string(),
                b')' => depth -= 1,
                b',' if depth == 0 => {
                    let _ = start;
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    String::new()
}

fn scan_source(content: &str, rel_path: &str) -> Vec<AstFinding> {
    let mut findings = Vec::new();
    let mut add = |offset: usize, pattern_id: &str, description: &str| {
        findings.push(AstFinding {
            file: rel_path.to_string(),
            line: line_of_offset(content, offset),
            pattern_id: pattern_id.to_string(),
            description: description.to_string(),
        });
    };
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Skip comments.
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1] == b'\n') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if content[i..].starts_with(".import_module") {
            add(
                i,
                "dynamic_import",
                "importlib.import_module() — loads arbitrary modules at runtime",
            );
            i += ".import_module".len();
            continue;
        }
        for (name, pid, desc, arg_index) in [
            (
                "__import__",
                "dynamic_import_computed",
                "__import__ with non-literal module name",
                0usize,
            ),
            (
                "getattr",
                "dynamic_getattr",
                "getattr with non-literal attribute name",
                1usize,
            ),
        ] {
            if content[i..].starts_with(name) {
                let before_ok =
                    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after = i + name.len();
                if before_ok && after < bytes.len() && bytes[after] == b'(' {
                    let args = first_arg(content, after);
                    let parts: Vec<&str> = args.split(',').collect();
                    let candidate = parts
                        .get(arg_index)
                        .or_else(|| if arg_index == 1 { None } else { parts.first() })
                        .copied()
                        .unwrap_or("");
                    if is_non_literal(candidate) {
                        add(i, pid, desc);
                    }
                    i = after + 1;
                    continue;
                }
            }
        }
        if content[i..].starts_with(".__dict__[") {
            let open = i + ".__dict__".len();
            let arg = first_arg(content, open);
            if is_non_literal(&arg) {
                add(
                    i,
                    "dict_access",
                    "__dict__[<computed>] — dynamic attribute access",
                );
            }
            i = open + 1;
            continue;
        }
        if content[i..].starts_with("import ") && (i == 0 || bytes[i - 1] == b'\n') {
            let line_end = content[i..]
                .find('\n')
                .map(|off| i + off)
                .unwrap_or(content.len());
            let line = &content[i..line_end];
            if line.starts_with("import importlib") {
                let module = line
                    .trim_start_matches("import ")
                    .split_whitespace()
                    .next()
                    .unwrap_or("importlib");
                add(
                    i,
                    "importlib_import",
                    &format!("import {module} — enables dynamic module loading"),
                );
            } else if line.starts_with("from importlib") {
                let module = line
                    .trim_start_matches("from ")
                    .split_whitespace()
                    .next()
                    .unwrap_or("importlib");
                add(
                    i,
                    "importlib_import",
                    &format!("from {module} import ... — enables dynamic module loading"),
                );
            }
            i = line_end;
            continue;
        }
        i += 1;
    }
    findings
}

fn scan_file(py: &Path, rel: &str) -> Vec<AstFinding> {
    let Ok(bytes) = fs::read(py) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    scan_source(text, rel)
}

/// Scan one `.py` file or every `.py` under a directory; empty for non-Python/missing paths.
pub fn ast_scan_path(path: &Path) -> Vec<AstFinding> {
    if path.is_file() {
        if path.extension().and_then(|e| e.to_str()) == Some("py") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            return scan_file(path, name);
        }
        return Vec::new();
    }
    if !path.is_dir() {
        return Vec::new();
    }
    let mut pys = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(read) = fs::read_dir(dir) else {
            return;
        };
        for entry in read.filter_map(|e| e.ok()) {
            let p = entry.path();
            if p.is_dir() {
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| IGNORED_DIRS.contains(&n))
                    .unwrap_or(false)
                {
                    continue;
                }
                walk(root, &p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("py") {
                out.push(p);
            }
        }
    }
    walk(path, path, &mut pys);
    pys.sort();
    let mut findings = Vec::new();
    for py in pys {
        let rel = py
            .strip_prefix(path)
            .unwrap_or(&py)
            .to_string_lossy()
            .replace('\\', "/");
        findings.extend(scan_file(&py, &rel));
    }
    findings
}

/// Plain-text report grouped by file.
pub fn format_ast_report(findings: &[AstFinding], skill_name: &str) -> String {
    let header = if skill_name.is_empty() {
        "AST deep scan".to_string()
    } else {
        format!("AST deep scan: {skill_name}")
    };
    if findings.is_empty() {
        return format!("{header}\n  No dynamic import/access patterns detected.");
    }
    let mut sorted = findings.to_vec();
    sorted.sort();
    let mut lines = vec![header, format!("  {} finding(s):", sorted.len())];
    let mut current = String::new();
    for f in sorted {
        if f.file != current {
            current = f.file.clone();
            lines.push(format!("  {}", f.file));
        }
        lines.push(format!(
            "    L{}  {}  — {}",
            f.line, f.pattern_id, f.description
        ));
    }
    lines.push(String::new());
    lines.push("  Note: diagnostic hints for human review, not security verdicts.".to_string());
    lines.join("\n")
}
