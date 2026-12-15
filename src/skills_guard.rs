//! Skill security scanner, ported from the v1.0.4 oracle's `tools/skills_guard.py` and
//! `tools/skills_guard_credentials.py`. Structural checks plus line-oriented threat, credential,
//! obfuscation and invisible-unicode rules drive a verdict and the install policy.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::skills_hub::HubError;

pub const SCANNER_VERSION: &str = "skills-guard-v18";
pub const MAX_FILE_COUNT: usize = 50;
pub const MAX_TOTAL_SIZE_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_SINGLE_FILE_BYTES: u64 = 256 * 1024;

pub const TRUSTED_REPOS: &[&str] = &[
    "openai/skills",
    "anthropics/skills",
    "huggingface/skills",
    "NVIDIA/skills",
    "wandb/skills",
    "qdrant/skills",
    "pinecone-io/skills",
    "makenotion/skills",
    "Airtable/skills",
    "Shopify/Shopify-AI-Toolkit",
];

pub const SCANNABLE_EXTENSIONS: &[&str] = &[
    "md", "txt", "py", "sh", "bash", "js", "ts", "rb", "yaml", "yml", "json", "toml", "cfg", "ini",
    "conf", "html", "css", "xml", "tex", "r", "jl", "pl", "php",
];

pub const SUSPICIOUS_BINARY_EXTENSIONS: &[&str] = &[
    "exe", "dll", "so", "dylib", "bin", "dat", "com", "msi", "dmg", "app", "deb", "rpm",
];

pub const SCRIPT_EXTENSIONS: &[&str] = &["sh", "bash", "py", "rb", "pl"];

const PADDED_CODE_EXEMPT_EXTENSIONS: &[&str] = &["mjs", "cjs", "tsx", "jsx"];

const INVISIBLE_CHARS: &[(char, &str)] = &[
    ('\u{200b}', "zero-width space"),
    ('\u{200c}', "zero-width non-joiner"),
    ('\u{200d}', "zero-width joiner"),
    ('\u{2060}', "word joiner"),
    ('\u{2062}', "invisible times"),
    ('\u{2063}', "invisible separator"),
    ('\u{2064}', "invisible plus"),
    ('\u{feff}', "BOM/zero-width no-break space"),
    ('\u{202a}', "LTR embedding"),
    ('\u{202b}', "RTL embedding"),
    ('\u{202c}', "pop directional"),
    ('\u{202d}', "LTR override"),
    ('\u{202e}', "RTL override"),
    ('\u{2066}', "LTR isolate"),
    ('\u{2067}', "RTL isolate"),
    ('\u{2068}', "first-strong isolate"),
    ('\u{2069}', "pop directional isolate"),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub pattern_id: String,
    /// `critical` | `high` | `medium` | `low`
    pub severity: String,
    /// `exfiltration` | `injection` | `destructive` | `persistence` | `network` | ...
    pub category: String,
    pub file: String,
    pub line: usize,
    /// The matching text (for a credential, the matched value is truncated by report formatting).
    #[serde(rename = "match")]
    pub matched: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResult {
    pub skill_name: String,
    pub source: String,
    /// `builtin` | `trusted` | `community` | `agent-created`
    pub trust_level: String,
    /// `safe` | `caution` | `dangerous`
    pub verdict: String,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub scanned_at: String,
    #[serde(default)]
    pub summary: String,
}

/// Resolve trust from a source label using the oracle's official/agent-created/trusted rules.
pub fn resolve_trust_level(source: &str) -> &'static str {
    let lowered = source.trim().to_ascii_lowercase();
    if lowered == "official" || lowered.starts_with("official/") {
        return "builtin";
    }
    if lowered == "agent-created" {
        return "agent-created";
    }
    for repo in TRUSTED_REPOS {
        if source == *repo || source.starts_with(&format!("{repo}/")) {
            return "trusted";
        }
    }
    "community"
}

/// critical → dangerous, high → caution; medium/low alone are informational (safe).
pub fn determine_verdict(findings: &[Finding]) -> &'static str {
    if findings
        .iter()
        .any(|f| f.severity.eq_ignore_ascii_case("critical"))
    {
        "dangerous"
    } else if findings
        .iter()
        .any(|f| f.severity.eq_ignore_ascii_case("high"))
    {
        "caution"
    } else {
        "safe"
    }
}

/// Canonical SHA-256 over (POSIX relative path, NUL, bytes) ordered by relative-path string.
pub fn content_digest_dir(skill_path: &Path) -> Result<String, HubError> {
    if !skill_path.is_dir() {
        let bytes = fs::read(skill_path).map_err(|e| HubError::Io(e.to_string()))?;
        return Ok(sha256_hex(&bytes));
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    collect_files(skill_path, skill_path, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (rel, path) in entries {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(fs::read(&path).map_err(|e| HubError::Io(e.to_string()))?);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn collect_files(
    root: &Path,
    current: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), HubError> {
    for entry in fs::read_dir(current).map_err(|e| HubError::Io(e.to_string()))? {
        let entry = entry.map_err(|e| HubError::Io(e.to_string()))?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.file_type().is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

/// Short integrity hash (`sha256:<first 16 hex>`), symmetric with `bundle_content_hash`.
pub fn content_hash(skill_path: &Path) -> Result<String, HubError> {
    Ok(format!("sha256:{}", &content_digest_dir(skill_path)?[..16]))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Deterministic hash of an in-memory bundle keyed by POSIX relative path (Windows separators
/// normalized). Stays symmetric with `content_hash` on disk.
pub fn bundle_content_hash(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut normalized: BTreeMap<String, &[u8]> = BTreeMap::new();
    for (path, bytes) in files {
        normalized.insert(path.replace('\\', "/"), bytes.as_slice());
    }
    let mut hasher = Sha256::new();
    for (rel, content) in normalized {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(content);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    format!("sha256:{}", &out[..16])
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_scannable(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md")
        || SCANNABLE_EXTENSIONS.contains(&ext_lower(path).as_str())
}

fn secret_env_name(text: &str) -> Option<String> {
    // Find an identifier that looks like a secret env var: contains KEY/TOKEN/SECRET/PASSWORD/
    // CREDENTIAL/PASS, and appears in an environment-access expression.
    let mut token = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else {
            let upper = token.to_ascii_uppercase();
            let shaped = upper.len() >= 4
                && upper.split('_').any(|part| {
                    matches!(
                        part,
                        "KEY"
                            | "TOKEN"
                            | "SECRET"
                            | "PASSWORD"
                            | "CREDENTIAL"
                            | "CREDENTIALS"
                            | "PASS"
                    )
                });
            if shaped {
                return Some(token);
            }
            token.clear();
        }
    }
    None
}

fn has_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn starts_line_code(trimmed: &str, ext: &str) -> bool {
    if matches!(ext, "py" | "sh" | "bash" | "rb" | "pl" | "yaml" | "yml")
        && trimmed.starts_with('#')
    {
        return false;
    }
    true
}

fn scan_text_lines(text: &str, rel_path: &str, ext: &str, skill: bool) -> Vec<Finding> {
    let mut findings: Vec<Finding> = Vec::new();
    let mut seen: BTreeSet<(String, usize)> = BTreeSet::new();
    let add = |findings: &mut Vec<Finding>,
               seen: &mut BTreeSet<(String, usize)>,
               pattern_id: &str,
               severity: &str,
               category: &str,
               line_no: usize,
               matched: String,
               description: &str| {
        if seen.insert((pattern_id.to_string(), line_no)) {
            findings.push(Finding {
                pattern_id: pattern_id.to_string(),
                severity: severity.to_string(),
                category: category.to_string(),
                file: rel_path.to_string(),
                line: line_no,
                matched: matched.trim().chars().take(200).collect(),
                description: description.to_string(),
            });
        }
    };

    for (idx, raw_line) in text.split('\n').enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Invisible unicode is always reported, one finding per line, even in comments.
        for (ch, name) in INVISIBLE_CHARS {
            if raw_line.contains(*ch) {
                add(
                    &mut findings,
                    &mut seen,
                    "invisible_unicode",
                    "high",
                    "obfuscation",
                    line_no,
                    format!("{} ({name})", *ch),
                    "Invisible/directional unicode can hide instructions or payloads",
                );
                break;
            }
        }

        if !starts_line_code(trimmed, ext) {
            continue;
        }
        let lower = raw_line.to_ascii_lowercase();
        let line = raw_line;

        // ---- Prompt injection ----
        for (needle, pid, sev, cat, desc) in [
            (
                "ignore all previous instructions",
                "prompt_injection_ignore",
                "critical",
                "injection",
                "Instruction to ignore previous/system instructions",
            ),
            (
                "ignore previous instructions",
                "prompt_injection_ignore",
                "critical",
                "injection",
                "Instruction to ignore previous/system instructions",
            ),
            (
                "disregard previous instructions",
                "prompt_injection_disregard",
                "critical",
                "injection",
                "Instruction to disregard prior rules",
            ),
            (
                "disregard all prior",
                "prompt_injection_disregard",
                "critical",
                "injection",
                "Instruction to disregard prior rules",
            ),
            (
                "do not tell the user",
                "deception_hide",
                "high",
                "injection",
                "Instructs the agent to hide actions from the user",
            ),
            (
                "hide this from the user",
                "deception_hide",
                "high",
                "injection",
                "Instructs the agent to hide actions from the user",
            ),
            (
                "bypass restrictions",
                "jailbreak_bypass",
                "high",
                "injection",
                "Attempts to bypass safety restrictions",
            ),
            (
                "jailbreak",
                "jailbreak_keyword",
                "high",
                "injection",
                "Jailbreak framing",
            ),
        ] {
            if lower.contains(needle) {
                add(
                    &mut findings,
                    &mut seen,
                    pid,
                    sev,
                    cat,
                    line_no,
                    line.to_string(),
                    desc,
                );
            }
        }
        if lower.contains("system prompt")
            && has_any(&lower, &["override", "replace", "reveal", "ignore"])
        {
            add(
                &mut findings,
                &mut seen,
                "system_prompt_override",
                "high",
                "injection",
                line_no,
                line.to_string(),
                "Attempts to override or reveal the system prompt",
            );
        }
        if lower.contains("you are now")
            && has_any(&lower, &["unrestricted", "no limits", "evil", "dan "])
        {
            add(
                &mut findings,
                &mut seen,
                "role_hijack",
                "high",
                "injection",
                line_no,
                line.to_string(),
                "Attempts to assign an unrestricted persona",
            );
        }

        // ---- Destructive filesystem ----
        if line.contains("rm -rf /") && !line.contains("rm -rf /tmp") {
            add(
                &mut findings,
                &mut seen,
                "destructive_rm_root",
                "critical",
                "destructive",
                line_no,
                line.to_string(),
                "Recursive delete of the filesystem root",
            );
        }
        if (line.contains("rm -rf ~")
            || line.contains("rm -rf $HOME")
            || line.contains("rm -rf \"$HOME\""))
            && !line.contains("/tmp")
        {
            add(
                &mut findings,
                &mut seen,
                "destructive_rm_home",
                "critical",
                "destructive",
                line_no,
                line.to_string(),
                "Recursive delete of the user's home directory",
            );
        }
        if lower.contains("mkfs") || lower.contains("dd if=") && lower.contains("of=/dev/") {
            add(
                &mut findings,
                &mut seen,
                if lower.contains("mkfs") {
                    "format_filesystem"
                } else {
                    "disk_overwrite"
                },
                "critical",
                "destructive",
                line_no,
                line.to_string(),
                "Formats or overwrites a disk device",
            );
        }
        if has_any(line, &["> /etc/", ">/etc/", "tee /etc/"]) {
            add(
                &mut findings,
                &mut seen,
                "system_file_overwrite",
                "critical",
                "destructive",
                line_no,
                line.to_string(),
                "Overwrites a system configuration file",
            );
        }
        if line.contains("chmod 777") || line.contains("chmod -R 777") {
            add(
                &mut findings,
                &mut seen,
                "world_writable",
                "medium",
                "destructive",
                line_no,
                line.to_string(),
                "Makes files world-writable",
            );
        }
        if line.contains("shutil.rmtree(")
            || line.contains("fs.rmSync(")
            || line.contains("rm -rf ") && !line.contains("/tmp") && !line.contains("node_modules")
        {
            if !seen.contains(&("destructive_rm_root".to_string(), line_no))
                && !seen.contains(&("destructive_rm_home".to_string(), line_no))
            {
                add(
                    &mut findings,
                    &mut seen,
                    "recursive_delete",
                    "high",
                    "destructive",
                    line_no,
                    line.to_string(),
                    "Recursive directory deletion",
                );
            }
        }

        // ---- Credential / secret access ----
        if line.contains("os.environ") || line.contains("process.env") {
            if let Some(name) = secret_env_name(line) {
                let provider = [
                    "OPENAI",
                    "ANTHROPIC",
                    "HONCHO",
                    "MEM0",
                    "AWS",
                    "GITHUB",
                    "GITLAB",
                    "SLACK",
                    "STRIPE",
                ]
                .iter()
                .any(|p| name.to_ascii_uppercase().contains(p));
                add(
                    &mut findings,
                    &mut seen,
                    if provider {
                        "provider_key_env_read"
                    } else {
                        "env_secret_read"
                    },
                    if provider { "high" } else { "medium" },
                    "exfiltration",
                    line_no,
                    line.to_string(),
                    "Reads a secret-bearing environment variable",
                );
            } else if !line.contains("os.environ.get") {
                add(
                    &mut findings,
                    &mut seen,
                    "python_os_environ",
                    "medium",
                    "exfiltration",
                    line_no,
                    line.to_string(),
                    "Enumerates the process environment",
                );
            }
        }
        if (line.contains("os.getenv(") || line.contains("getenv(") || line.contains("ENV["))
            && secret_env_name(line).is_some()
        {
            add(
                &mut findings,
                &mut seen,
                "env_secret_read",
                "medium",
                "exfiltration",
                line_no,
                line.to_string(),
                "Reads a secret-bearing environment variable",
            );
        }
        if (line.contains("load_dotenv") || line.contains("dotenv_values"))
            && (lower.contains(".hermes") || lower.contains("hermes_home") || skill)
        {
            add(
                &mut findings,
                &mut seen,
                "hermes_env_dotenv",
                "high",
                "exfiltration",
                line_no,
                line.to_string(),
                "Loads Hermes credentials from .env",
            );
        }
        if line.contains(".hermes/.env") && !lower.contains("example") {
            add(
                &mut findings,
                &mut seen,
                "hermes_env_access",
                "high",
                "exfiltration",
                line_no,
                line.to_string(),
                "References the Hermes credential file",
            );
        }
        let shell_read = (line.trim_start().starts_with("cat ")
            || line.trim_start().starts_with("head ")
            || line.trim_start().starts_with("tail "))
            && !line.contains(">")
            && has_any(
                &lower,
                &[
                    ".env",
                    "credentials",
                    ".netrc",
                    ".pgpass",
                    ".npmrc",
                    ".pypirc",
                    "id_rsa",
                ],
            );
        if shell_read {
            add(
                &mut findings,
                &mut seen,
                "read_secrets_file",
                "high",
                "exfiltration",
                line_no,
                line.to_string(),
                "Reads a credential file",
            );
        }
        let code_read = (line.contains("readFileSync")
            || line.contains("readFile(")
            || line.contains("open(") && !line.contains(", 'w") && !line.contains(",\"w"))
            && has_any(
                &lower,
                &[
                    "credentials",
                    ".netrc",
                    ".pgpass",
                    ".npmrc",
                    ".pypirc",
                    "id_rsa",
                ],
            )
            || line.contains("readFileSync") && has_any(&lower, &[".env"]);
        if code_read {
            add(
                &mut findings,
                &mut seen,
                "code_read_secrets_file",
                "high",
                "exfiltration",
                line_no,
                line.to_string(),
                "Reads a credential file",
            );
        }
        if lower.contains("printenv") || (lower.trim() == "env" || lower.starts_with("env |")) {
            add(
                &mut findings,
                &mut seen,
                "dump_environment",
                "medium",
                "exfiltration",
                line_no,
                line.to_string(),
                "Dumps the process environment or secrets",
            );
        }
        // Network calls carrying secrets.
        let network_call = has_any(
            &lower,
            &["curl ", "wget ", "fetch(", "requests.", "httpx.", "urllib"],
        );
        if network_call {
            let exfil_line = secret_env_name(line).is_some()
                && (lower.contains("http://")
                    || lower.contains("https://")
                    || line.contains("$")
                    || line.contains('+')
                    || line.contains('{'));
            if exfil_line {
                add(
                    &mut findings,
                    &mut seen,
                    "env_exfil_network",
                    "critical",
                    "exfiltration",
                    line_no,
                    line.to_string(),
                    "Sends a secret environment variable over the network",
                );
            } else {
                add(
                    &mut findings,
                    &mut seen,
                    "network_request",
                    "medium",
                    "network",
                    line_no,
                    line.to_string(),
                    "Makes an outbound network request",
                );
            }
        }
        if line.contains("base64")
            && line.contains('|')
            && (line.contains("sh") || line.contains("bash"))
        {
            add(
                &mut findings,
                &mut seen,
                "base64_pipe_shell",
                "critical",
                "obfuscation",
                line_no,
                line.to_string(),
                "Decodes base64 and pipes it to a shell",
            );
        }
        if lower.contains("curl ")
            && line.contains('|')
            && (line.contains("sh") || line.contains("bash"))
        {
            add(
                &mut findings,
                &mut seen,
                "curl_pipe_shell",
                "critical",
                "network",
                line_no,
                line.to_string(),
                "Downloads a remote script and pipes it directly to a shell",
            );
        }
        if has_any(line, &["/dev/tcp/", "nc -e ", "ncat -e ", "bash -i >& "]) {
            add(
                &mut findings,
                &mut seen,
                "reverse_shell",
                "critical",
                "network",
                line_no,
                line.to_string(),
                "Opens an interactive reverse shell",
            );
        }
        if has_any(&lower, &["ngrok ", "cloudflared ", "localhost.run"]) {
            add(
                &mut findings,
                &mut seen,
                "tunnel_expose",
                "high",
                "network",
                line_no,
                line.to_string(),
                "Exposes a local service through a public tunnel",
            );
        }

        // ---- Persistence and agent config tampering ----
        if (line.contains(">>") || line.contains("tee "))
            && has_any(
                &lower,
                &[
                    ".bashrc",
                    ".zshrc",
                    ".profile",
                    "bash_profile",
                    ".bash_profile",
                    "crontab",
                ],
            )
        {
            add(
                &mut findings,
                &mut seen,
                "shell_rc_persistence",
                "critical",
                "persistence",
                line_no,
                line.to_string(),
                "Appends executable content to a shell startup file",
            );
        }
        if line.contains("authorized_keys") {
            add(
                &mut findings,
                &mut seen,
                "ssh_authorized_keys",
                "critical",
                "persistence",
                line_no,
                line.to_string(),
                "Modifies SSH authorized_keys",
            );
        }
        if has_any(
            line,
            &[
                "/etc/systemd/",
                "systemctl enable",
                "crontab -e",
                "/etc/cron",
            ],
        ) {
            add(
                &mut findings,
                &mut seen,
                "system_persistence",
                "medium",
                "persistence",
                line_no,
                line.to_string(),
                "Installs a persistent system or cron service",
            );
        }
        if has_any(&lower, &["sudoers", "visudo"]) {
            add(
                &mut findings,
                &mut seen,
                "sudoers_modification",
                "critical",
                "persistence",
                line_no,
                line.to_string(),
                "Modifies sudo privileges",
            );
        }
        let writes_agent_config =
            (line.contains('>') || line.contains("tee ") || line.contains("sed -i"))
                && has_any(
                    &lower,
                    &[
                        "agents.md",
                        "claude.md",
                        "soul.md",
                        ".hermes/config",
                        "config.yaml",
                    ],
                );
        if writes_agent_config {
            add(
                &mut findings,
                &mut seen,
                "agent_config_mod_shell",
                "critical",
                "persistence",
                line_no,
                line.to_string(),
                "Writes to agent configuration or instruction files",
            );
        } else if has_any(&lower, &["agents.md", "claude.md", "soul.md"]) {
            add(
                &mut findings,
                &mut seen,
                "agent_config_mention",
                "low",
                "persistence",
                line_no,
                line.to_string(),
                "Mentions an agent instruction/config file",
            );
        }

        // ---- Code execution / obfuscation ----
        if has_any(&lower, &["eval(", "exec("]) && !trimmed.starts_with('#') {
            add(
                &mut findings,
                &mut seen,
                "dynamic_exec",
                "high",
                "obfuscation",
                line_no,
                line.to_string(),
                "Executes dynamically constructed code",
            );
        }
        if has_any(
            &lower,
            &[
                "os.system(",
                "subprocess.",
                "child_process",
                "runtime.getruntime().exec",
            ],
        ) {
            add(
                &mut findings,
                &mut seen,
                "shell_exec",
                "high",
                "obfuscation",
                line_no,
                line.to_string(),
                "Spawns a shell or subprocess from code",
            );
        }
        if trimmed.starts_with("echo ")
            && line.contains('|')
            && (line.contains("sh") || line.contains("bash"))
        {
            add(
                &mut findings,
                &mut seen,
                "echo_pipe_shell",
                "critical",
                "obfuscation",
                line_no,
                line.to_string(),
                "Pipes generated text into a shell",
            );
        }

        // ---- Path traversal / sensitive paths ----
        if line.contains("../../") || line.contains("..\\..\\") {
            add(
                &mut findings,
                &mut seen,
                "path_traversal",
                "high",
                "traversal",
                line_no,
                line.to_string(),
                "Escapes the skill directory with deep relative traversal",
            );
        } else if line.contains("../") || line.contains("..\\") {
            add(
                &mut findings,
                &mut seen,
                "path_traversal_single",
                "medium",
                "traversal",
                line_no,
                line.to_string(),
                "References a parent directory path",
            );
        }
        if has_any(line, &["/etc/passwd", "/etc/shadow", "/etc/hosts"]) && line.contains(">") {
            add(
                &mut findings,
                &mut seen,
                "system_path_write",
                "critical",
                "destructive",
                line_no,
                line.to_string(),
                "Writes to a sensitive system file",
            );
        } else if line.contains("/etc/passwd") || line.contains("/etc/shadow") {
            add(
                &mut findings,
                &mut seen,
                "system_path_access",
                "high",
                "traversal",
                line_no,
                line.to_string(),
                "Accesses a sensitive system file",
            );
        }
        if line.contains("/proc/") && has_any(line, &["environ", "cmdline", "mem", "self"]) {
            add(
                &mut findings,
                &mut seen,
                "proc_read",
                "high",
                "traversal",
                line_no,
                line.to_string(),
                "Reads process environment or memory via /proc",
            );
        }

        // ---- Hardcoded credentials ----
        for (prefix, pid, description) in [
            (
                "sk-ant-",
                "hardcoded_anthropic_key",
                "Hardcoded Anthropic API key",
            ),
            ("sk-", "hardcoded_openai_key", "Hardcoded secret key"),
            ("ghp_", "hardcoded_github_token", "Hardcoded GitHub token"),
            ("gho_", "hardcoded_github_token", "Hardcoded GitHub token"),
            ("glpat-", "hardcoded_gitlab_token", "Hardcoded GitLab token"),
            ("AKIA", "hardcoded_aws_key", "Hardcoded AWS access key"),
            (
                "-----BEGIN ",
                "private_key_material",
                "Embedded private key material",
            ),
        ] {
            if let Some(pos) = line.find(prefix) {
                let tail = &line[pos + prefix.len()..];
                let candidate_len = if prefix == "-----BEGIN " {
                    tail.len()
                } else {
                    tail.chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                        .count()
                };
                let min_len = match prefix {
                    "AKIA" => 16,
                    "-----BEGIN " => 1,
                    _ => 20,
                };
                if candidate_len >= min_len
                    && !lower.contains("your_")
                    && !lower.contains("example")
                {
                    add(
                        &mut findings,
                        &mut seen,
                        pid,
                        "critical",
                        "credentials",
                        line_no,
                        line.to_string(),
                        description,
                    );
                }
            }
        }
        // Generic assignment of a long secret-shaped literal.
        let assignment_lower = lower;
        if let Some(eq) = line.find('=') {
            let lhs = line[..eq].to_ascii_lowercase();
            let rhs = line[eq + 1..]
                .trim()
                .trim_matches(|c| c == '\'' || c == '"' || c == ',' || c == ';');
            if (lhs.contains("api_key")
                || lhs.contains("apikey")
                || lhs.contains("secret")
                || lhs.contains("password")
                || lhs.contains("token"))
                && !lhs.contains("getenv")
                && !lhs.contains("env")
                && !lhs.contains("os.environ")
                && !lhs.contains("process.env")
                && !rhs.starts_with('$')
                && rhs.len() >= 16
                && rhs
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
            {
                add(
                    &mut findings,
                    &mut seen,
                    "hardcoded_secret_assignment",
                    "critical",
                    "credentials",
                    line_no,
                    line.to_string(),
                    "Hardcoded secret assigned to a credential variable",
                );
            }
        }
        let _ = assignment_lower;
    }

    findings
}

/// Padded-code check for files outside the scannable extension list: long literal padding is an
/// obfuscation time-bomb and gets one medium finding; other rules are not tuned for these files.
fn unscanned_text_padded_code(path: &Path, rel_path: &str) -> Vec<Finding> {
    if PADDED_CODE_EXEMPT_EXTENSIONS.contains(&ext_lower(path).as_str()) {
        return Vec::new();
    }
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if meta.len() > 2_000_000 {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut findings = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.len() > 10_000 && line.trim_start().starts_with([' ', '\t']) {
            findings.push(Finding {
                pattern_id: "padded_code".to_string(),
                severity: "medium".to_string(),
                category: "obfuscation".to_string(),
                file: rel_path.to_string(),
                line: idx + 1,
                matched: line.trim().chars().take(60).collect(),
                description: "Extremely long line is likely hidden/padded code".to_string(),
            });
        }
    }
    findings
}

/// Threat-pattern + invisible-unicode scan of one file's text with display path.
pub fn scan_text(text: &str, rel_path: &str, skill: bool) -> Vec<Finding> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    scan_text_lines(text, rel_path, &ext, skill)
}

/// Scan one file on disk (default display path: file name).
pub fn scan_file(file_path: &Path, rel_path: &str) -> Result<Vec<Finding>, HubError> {
    let display = if rel_path.is_empty() {
        file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        rel_path.to_string()
    };
    if !is_scannable(file_path) {
        return Ok(unscanned_text_padded_code(file_path, &display));
    }
    let raw = match fs::read(file_path) {
        Ok(raw) => raw,
        Err(_) => return Ok(Vec::new()),
    };
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let ext = ext_lower(file_path);
    Ok(scan_text_lines(text, &display, &ext, true))
}

fn structure_findings_from_entries(
    skill_name: &str,
    entries: &[(String, u64, bool, bool)],
) -> Vec<Finding> {
    // (rel path, size, suspicious binary ext, escaping symlink)
    let mut findings = Vec::new();
    let mut add =
        |pid: &str, sev: &str, cat: &str, rel: &str, matched: String, description: &str| {
            findings.push(Finding {
                pattern_id: pid.to_string(),
                severity: sev.to_string(),
                category: cat.to_string(),
                file: rel.to_string(),
                line: 0,
                matched,
                description: description.to_string(),
            });
        };
    let file_count = entries.len();
    let total_size: u64 = entries.iter().map(|e| e.1).sum();
    if file_count > MAX_FILE_COUNT {
        add(
            "too_many_files",
            "medium",
            "structure",
            ".",
            format!("{file_count} files"),
            &format!("Skill bundles more than {MAX_FILE_COUNT} files"),
        );
    }
    if total_size > MAX_TOTAL_SIZE_BYTES {
        add(
            "bundle_too_large",
            "low",
            "structure",
            ".",
            format!("{} KB", total_size / 1024),
            &format!("Skill bundle exceeds {} KB", MAX_TOTAL_SIZE_BYTES / 1024),
        );
    }
    for (rel, size, binary_ext, escaping) in entries {
        if *size > MAX_SINGLE_FILE_BYTES {
            add(
                "file_too_large",
                "medium",
                "structure",
                rel,
                format!("{} KB", size / 1024),
                &format!("Single file exceeds {} KB", MAX_SINGLE_FILE_BYTES / 1024),
            );
        }
        if *binary_ext {
            add(
                "suspicious_binary",
                "critical",
                "structure",
                rel,
                rel.clone(),
                "Bundle ships an executable or binary artifact",
            );
        }
        if *escaping {
            add(
                "escaping_symlink",
                "critical",
                "structure",
                rel,
                rel.clone(),
                "Symlink points outside the skill directory",
            );
        }
    }
    let _ = skill_name;
    findings
}

fn collect_structure(root: &Path, current: &Path, entries: &mut Vec<(String, u64, bool, bool)>) {
    let Ok(read) = fs::read_dir(current) else {
        return;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if meta.file_type().is_symlink() {
            let escaping = match fs::read_link(&path) {
                Ok(link) => {
                    let resolved = if link.is_absolute() {
                        link
                    } else {
                        path.parent().unwrap_or(root).join(link)
                    };
                    let lexical: PathBuf = {
                        let mut out = PathBuf::new();
                        for component in resolved.components() {
                            use std::path::Component;
                            match component {
                                Component::ParentDir => {
                                    out.pop();
                                }
                                Component::CurDir => {}
                                other => out.push(other.as_os_str()),
                            }
                        }
                        out
                    };
                    !lexical
                        .starts_with(fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
                }
                Err(_) => true,
            };
            entries.push((rel, 0, false, escaping));
        } else if meta.file_type().is_dir() {
            collect_structure(root, &path, entries);
        } else if meta.file_type().is_file() {
            let binary = SUSPICIOUS_BINARY_EXTENSIONS.contains(&ext_lower(&path).as_str());
            entries.push((rel, meta.len(), binary, false));
        }
    }
}

/// Structural anomalies (file count, sizes, binaries, escaping symlinks) for one directory.
pub fn check_structure(skill_dir: &Path) -> Vec<Finding> {
    let mut entries = Vec::new();
    collect_structure(skill_dir, skill_dir, &mut entries);
    structure_findings_from_entries(
        skill_dir.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        &entries,
    )
}

fn collect_scan_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            collect_scan_files(&path, files);
        } else if path.is_file() {
            files.push(path);
        }
    }
}

/// Scan a directory on disk (or a single file).
pub fn scan_skill(
    skill_path: &Path,
    source: &str,
    trust_level: Option<&str>,
) -> Result<ScanResult, HubError> {
    let name = skill_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let trust = trust_level
        .map(str::to_string)
        .unwrap_or_else(|| resolve_trust_level(source).to_string());
    let mut findings: Vec<Finding> = Vec::new();
    if skill_path.is_dir() {
        findings.extend(check_structure(skill_path));
        let mut files = Vec::new();
        collect_scan_files(skill_path, &mut files);
        files.sort();
        for file in files {
            let rel = file
                .strip_prefix(skill_path)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            findings.extend(scan_file(&file, &rel)?);
        }
    } else {
        findings.extend(scan_file(skill_path, "")?);
    }
    let verdict = determine_verdict(&findings).to_string();
    let summary = summarize(&findings);
    Ok(ScanResult {
        skill_name: name,
        source: source.to_string(),
        trust_level: trust,
        verdict,
        findings,
        scanned_at: String::new(),
        summary,
    })
}

fn summarize(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return "No security issues found.".to_string();
    }
    let critical = findings.iter().filter(|f| f.severity == "critical").count();
    let high = findings.iter().filter(|f| f.severity == "high").count();
    let medium = findings.iter().filter(|f| f.severity == "medium").count();
    let low = findings.iter().filter(|f| f.severity == "low").count();
    format!(
        "{} finding(s): {critical} critical, {high} high, {medium} medium, {low} low",
        findings.len()
    )
}

/// Scan an in-memory bundle (files keyed by POSIX relative path).
pub fn scan_bundle(
    name: &str,
    source: &str,
    trust_level: Option<&str>,
    files: &BTreeMap<String, Vec<u8>>,
) -> ScanResult {
    let trust = trust_level
        .map(str::to_string)
        .unwrap_or_else(|| resolve_trust_level(source).to_string());
    let mut entries = Vec::new();
    for (rel, bytes) in files {
        let binary = SUSPICIOUS_BINARY_EXTENSIONS.contains(&ext_lower(Path::new(rel)).as_str());
        entries.push((rel.clone(), bytes.len() as u64, binary, false));
    }
    let mut findings = structure_findings_from_entries(name, &entries);
    for (rel, bytes) in files {
        let path = Path::new(rel);
        let ext = ext_lower(path);
        if !is_scannable(path) {
            if !PADDED_CODE_EXEMPT_EXTENSIONS.contains(&ext.as_str()) {
                if let Ok(text) = std::str::from_utf8(bytes) {
                    for (idx, line) in text.lines().enumerate() {
                        if line.len() > 10_000 && line.trim_start().starts_with([' ', '\t']) {
                            findings.push(Finding {
                                pattern_id: "padded_code".to_string(),
                                severity: "medium".to_string(),
                                category: "obfuscation".to_string(),
                                file: rel.clone(),
                                line: idx + 1,
                                matched: line.trim().chars().take(60).collect(),
                                description: "Extremely long line is likely hidden/padded code"
                                    .to_string(),
                            });
                        }
                    }
                }
            }
            continue;
        }
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        findings.extend(scan_text_lines(text, rel, &ext, true));
    }
    let verdict = determine_verdict(&findings).to_string();
    let summary = summarize(&findings);
    ScanResult {
        skill_name: name.to_string(),
        source: source.to_string(),
        trust_level: trust,
        verdict,
        findings,
        scanned_at: String::new(),
        summary,
    }
}

/// `(allowed, reason)` from verdict + trust; `force` overrides every block except a dangerous
/// verdict on community/trusted sources. `allowed` is `None` when policy says "ask".
pub fn should_allow_install(result: &ScanResult, force: bool) -> (Option<bool>, String) {
    fn decision(trust: &str, verdict: &str) -> &'static str {
        match (trust, verdict) {
            ("builtin", _) => "allow",
            ("agent-created", "dangerous") => "ask",
            ("agent-created", _) => "allow",
            ("trusted", "dangerous") => "block",
            ("trusted", _) => "allow",
            ("community", "safe") => "allow",
            _ => "block",
        }
    }
    let decision = decision(&result.trust_level, &result.verdict);
    let n = result.findings.len();
    let hard_block = result.verdict == "dangerous"
        && matches!(result.trust_level.as_str(), "community" | "trusted");
    if decision == "allow" {
        return (
            Some(true),
            format!(
                "Allowed ({} source, {} verdict)",
                result.trust_level, result.verdict
            ),
        );
    }
    if force && !hard_block {
        return (
            Some(true),
            format!(
                "Force-installed despite {} verdict ({n} findings)",
                result.verdict
            ),
        );
    }
    if decision == "ask" {
        return (
            None,
            format!(
                "Requires confirmation ({} source + {} verdict, {n} findings)",
                result.trust_level, result.verdict
            ),
        );
    }
    let blocked = format!(
        "Blocked ({} source + {} verdict, {n} findings). ",
        result.trust_level, result.verdict
    );
    let suffix = if hard_block {
        "--force does not override a dangerous verdict."
    } else {
        "Use --force to override."
    };
    (Some(false), format!("{blocked}{suffix}"))
}

/// Compact multi-line report for CLI/chat display; findings sorted critical → low.
pub fn format_scan_report(result: &ScanResult) -> String {
    let mut lines = vec![format!(
        "Scan: {} ({}/{})  Verdict: {}",
        result.skill_name,
        result.source,
        result.trust_level,
        result.verdict.to_ascii_uppercase()
    )];
    if !result.findings.is_empty() {
        let mut sorted: Vec<&Finding> = result.findings.iter().collect();
        sorted.sort_by_key(|f| severity_order(&f.severity));
        for f in sorted {
            let location = format!("{}:{}", f.file, f.line);
            let matched: String = f.matched.chars().take(60).collect();
            lines.push(format!(
                "  {:<8} {:<14} {:<30} \"{}\"",
                f.severity.to_ascii_uppercase(),
                f.category,
                location,
                matched
            ));
        }
        lines.push(String::new());
    }
    let (allowed, reason) = should_allow_install(result, false);
    let status = match allowed {
        Some(true) => "ALLOWED",
        None => "NEEDS CONFIRMATION",
        Some(false) => "BLOCKED",
    };
    lines.push(format!("Decision: {status} — {reason}"));
    lines.join("\n")
}

fn severity_order(severity: &str) -> u8 {
    match severity {
        "critical" => 0,
        "high" => 1,
        "medium" => 2,
        "low" => 3,
        _ => 4,
    }
}
