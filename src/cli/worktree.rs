//! `hermes worktree` — audit, prune, emergency-reclaim and restore git worktrees.
//!
//! Mirrors upstream `hermes_cli/worktree_cmd.py`, `worktree_gc.py`, `worktree_sweep.py`,
//! `worktree_archive.py`, `worktree_retention.py`, `worktree_ops.py` and `worktree_space.py`.

use clap::Args;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;

pub const ARCHIVE_PREFIX: &str = "refs/hermes/archive/";
const KEEP_UNARCHIVABLE: &str = "keep-unarchivable";
const KEEP_WORKTREE_REFS: &str = "keep-worktree-refs";
const KEEP_LARGE_UNTRACKED: &str = "keep-large-untracked";
const KEEP_SUBMODULE_WORK: &str = "keep-submodule-work";
const KEEP_SUBMODULE: &str = "keep-submodule";
const PROTECTED_BRANCHES: &[&str] = &["main", "master", "develop", "dev", "trunk"];
const OPAQUE_DIRS: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".next",
    ".turbo",
    ".cache",
    ".gradle",
];
const MAX_CHERRY_AHEAD: i64 = 50;
const MAX_AGE_HOURS: f64 = 24.0;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Args)]
pub struct WorktreeArgs {
    /// Action: list (default), prune or restore
    #[arg(value_name = "ACTION")]
    pub worktree_action: Option<String>,
    /// Archive name or tree name (restore only)
    #[arg(value_name = "NAME")]
    pub name: Option<String>,
    /// Repo root (default: current repo)
    #[arg(long)]
    pub repo: Option<String>,
    /// Emit JSON
    #[arg(long)]
    pub json: bool,
    /// Restrict to trees/branches older than this many days
    #[arg(long, allow_hyphen_values = true, value_name = "DAYS")]
    pub older_than: Option<String>,
    /// Show what would be done without changing anything
    #[arg(long)]
    pub dry_run: bool,
    /// Only reclaim worktrees (leave local branches alone)
    #[arg(long)]
    pub trees_only: bool,
    /// Only reclaim branches (leave worktrees alone)
    #[arg(long)]
    pub branches_only: bool,
    /// Emergency reclaim: dependency folders first, then idle worktrees
    #[arg(long)]
    pub emergency: bool,
    /// Restore into this directory instead of the original path
    #[arg(long, value_name = "DIR")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeRecord {
    pub name: String,
    pub path: String,
    pub branch: String,
    pub age_days: f64,
    pub size_mb: Option<i64>,
    pub verdict: String,
    pub reason: String,
    pub untracked: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalTreeRecord {
    pub path: String,
    pub branch: String,
    pub locked: bool,
    pub missing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchRecord {
    pub name: String,
    pub verdict: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Archive {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub name: String,
    pub sha: String,
    pub created: f64,
    pub meta: Value,
    pub staged: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    pub name: String,
    pub path: String,
    pub action: String,
    pub reason: String,
    pub age_hours: f64,
    pub branch: Option<String>,
    pub mtime: f64,
    pub force: bool,
    pub verdict: String,
    pub lock_state: Option<String>,
    pub size_mb: Option<i64>,
    pub tier_hours: f64,
    pub planned_at: f64,
}

#[derive(Debug, Clone)]
pub struct SweepSettings {
    pub archive_dirty: bool,
    pub archive_max_file_mb: f64,
    pub archive_retention_days: f64,
    pub max_total_gb: f64,
}

impl Default for SweepSettings {
    fn default() -> Self {
        Self {
            archive_dirty: true,
            archive_max_file_mb: 50.0,
            archive_retention_days: 30.0,
            max_total_gb: 0.0,
        }
    }
}

impl SweepSettings {
    fn classic_mode(&self) -> bool {
        !self.archive_dirty && self.max_total_gb == 0.0
    }
}

#[derive(Debug, Clone)]
struct GitOutput {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl GitOutput {
    fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    fn stdout_trim(&self) -> String {
        self.stdout_str().trim().to_owned()
    }
    fn stderr_trim(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn to_args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn devnull_path() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

fn git_core(
    cwd: &Path,
    args: &[String],
    timeout_secs: u64,
    stdin: Option<&[u8]>,
    index: Option<&Path>,
    identity: bool,
    raw: bool,
) -> Result<GitOutput, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    for (key, value) in std::env::vars_os() {
        let key_lossy = key.to_string_lossy();
        if key_lossy.starts_with("GIT_")
            || key_lossy == "SSH_ASKPASS"
            || key_lossy == "GCM_INTERACTIVE"
        {
            continue;
        }
        cmd.env(key, value);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GCM_INTERACTIVE", "never");
    cmd.env("GIT_ASKPASS", "true");
    cmd.env("SSH_ASKPASS", "true");
    cmd.env("GH_PROMPT_DISABLED", "1");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_CONFIG_GLOBAL", devnull_path());
    cmd.env("GIT_ATTR_NOSYSTEM", "1");
    cmd.env("GIT_NO_LAZY_FETCH", "1");
    if let Some(index_path) = index {
        cmd.env("GIT_INDEX_FILE", index_path);
    }
    if identity {
        cmd.env("GIT_AUTHOR_NAME", "Hermes worktree archive");
        cmd.env("GIT_AUTHOR_EMAIL", "hermes-archive@localhost");
        cmd.env("GIT_COMMITTER_NAME", "Hermes worktree archive");
        cmd.env("GIT_COMMITTER_EMAIL", "hermes-archive@localhost");
    }
    let mut configs: Vec<(&str, &str)> = vec![
        ("core.fsmonitor", "false"),
        ("core.hooksPath", devnull_path()),
        ("advice.detachedHead", "false"),
        ("core.sshCommand", "ssh -o BatchMode=yes"),
    ];
    if raw {
        configs.extend([
            ("core.autocrlf", "false"),
            ("core.safecrlf", "false"),
            ("core.eol", "lf"),
        ]);
    }
    cmd.env("GIT_CONFIG_COUNT", configs.len().to_string());
    for (idx, (key, value)) in configs.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{idx}"), key);
        cmd.env(format!("GIT_CONFIG_VALUE_{idx}"), value);
    }
    cmd.args(args);
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let input = stdin.map(|s| s.to_vec());
    let writer = {
        let mut pipe = child.stdin.take();
        if input.is_some() {
            Some(thread::spawn(move || {
                if let (Some(mut pipe), Some(bytes)) = (pipe.take(), input) {
                    let _ = pipe.write_all(&bytes);
                }
            }))
        } else {
            None
        }
    };
    let mut out_pipe = child.stdout.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = std::io::Read::read_to_end(pipe, &mut buf);
        }
        buf
    });
    let mut err_pipe = child.stderr.take();
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = std::io::Read::read_to_end(pipe, &mut buf);
        }
        buf
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= Duration::from_secs(timeout_secs.max(1)) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = writer.map(|w| w.join());
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err("timed out".to_owned());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = writer.map(|w| w.join());
                return Err(error.to_string());
            }
        }
    };
    if let Some(handle) = writer {
        let _ = handle.join();
    }
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(GitOutput {
        code: status.code().unwrap_or(124),
        stdout,
        stderr,
    })
}

fn git(
    cwd: &Path,
    args: &[&str],
    timeout_secs: u64,
) -> Result<GitOutput, String> {
    git_core(cwd, &to_args(args), timeout_secs, None, None, false, false)
}

fn git_ok(cwd: &Path, args: &[&str], timeout_secs: u64) -> Result<String, String> {
    let out = git(cwd, args, timeout_secs)?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    Ok(out.stdout_trim())
}

/// Trimmed stdout on success, None on failure.
fn gout(cwd: &Path, args: &[&str], timeout_secs: u64) -> Option<String> {
    git(cwd, args, timeout_secs)
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout_trim())
}

fn git_quiet(cwd: &Path, args: &[&str], timeout_secs: u64) {
    let _ = git(cwd, args, timeout_secs);
}

// ---------------------------------------------------------------- size helpers

fn is_kanban(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("t_") else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn prune_tier_hours(name: &str, max_age_hours: f64) -> f64 {
    if name.starts_with("hermes-") || name.starts_with("subagent-") {
        max_age_hours
    } else {
        max_age_hours * 3.0
    }
}

fn tree_size_mb(path: &Path) -> Option<i64> {
    let output = Command::new("du")
        .arg("-sm")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace().next()?.parse().ok()
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            total += dir_size(&p);
        } else if meta.is_file() {
            total += meta.len();
        }
    }
    total
}

/// Human size for MB counts (`_fmt_size` in worktree_cmd.py).
fn fmt_size_mb(size_mb: Option<i64>) -> String {
    match size_mb {
        None => "?".to_owned(),
        Some(mb) if mb >= 1024 => format!("{:.1}G", mb as f64 / 1024.0),
        Some(mb) => format!("{mb}M"),
    }
}

fn f64_g(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        let s = format!("{value}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn chmod_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

// ---------------------------------------------------------------- config/space

pub fn configured_min_free_bytes(home: &ProfileHome, ignore_user: bool) -> u64 {
    let default_gb = 2.0f64;
    let value = config::load(home, ignore_user)
        .ok()
        .and_then(|cfg| config::get(&cfg, "worktree_min_free_gb").cloned());
    let gb = match value {
        Some(serde_yaml::Value::Number(n)) => n.as_f64().unwrap_or(default_gb),
        Some(serde_yaml::Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default_gb),
        _ => default_gb,
    };
    if !gb.is_finite() || gb <= 0.0 {
        return 0;
    }
    (gb * 1024.0 * 1024.0 * 1024.0).round() as u64
}

pub fn format_size(num_bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if num_bytes >= 1024 * 1024 * 1024 {
        let gb = num_bytes as f64 / GIB;
        let s = format!("{gb:.1}");
        let s = s.trim_end_matches(".0");
        format!("{s} GB")
    } else if num_bytes == 0 {
        "0 MB".to_owned()
    } else {
        let mb = ((num_bytes as f64 / MIB).round() as i64).max(1);
        format!("{mb} MB")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSpaceShortfall {
    pub path: String,
    pub free_bytes: u64,
    pub checkout_bytes: u64,
    pub floor_bytes: u64,
    pub need_bytes: u64,
}

fn nearest_existing_dir(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    loop {
        if current.is_dir() {
            return current;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return PathBuf::from("."),
        }
    }
}

fn available_bytes(path: &Path) -> u64 {
    let target = nearest_existing_dir(path);
    let output = match Command::new("df")
        .args(["-Pk"])
        .arg(&target)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return u64::MAX,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let _header = lines.next();
    let Some(row) = lines.next() else {
        return u64::MAX;
    };
    let fields: Vec<&str> = row.split_whitespace().collect();
    if fields.len() < 4 {
        return u64::MAX;
    }
    let kb: u64 = fields[3].parse().unwrap_or(u64::MAX);
    kb.saturating_mul(1024)
}

fn checkout_bytes(repo_root: &Path, reference: &str) -> u64 {
    let args = to_args(&[
        "ls-tree",
        "-r",
        "-l",
        "-z",
        "--end-of-options",
        reference,
    ]);
    let Ok(out) = git_core(repo_root, &args, 60, None, None, false, false) else {
        return 0;
    };
    if out.code != 0 {
        return 0;
    }
    let text = out.stdout_str();
    let mut known = Vec::new();
    let mut unknown = 0u64;
    for record in text.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some((meta, _path)) = record.split_once('\t') else {
            continue;
        };
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if fields.len() < 4 || fields[1] != "blob" {
            continue;
        }
        match fields[3].parse::<u64>() {
            Ok(size) => known.push(size),
            Err(_) => unknown += 1,
        }
    }
    let sum: u64 = known.iter().sum();
    if known.is_empty() {
        return unknown.saturating_mul(65536);
    }
    let mean = sum / known.len() as u64;
    sum.saturating_add(unknown.saturating_mul(mean))
}

pub fn worktree_space_shortfall(
    repo_root: &Path,
    reference: &str,
    floor_bytes: u64,
) -> Option<WorktreeSpaceShortfall> {
    if floor_bytes == 0 {
        return None;
    }
    let where_dir = nearest_existing_dir(&repo_root.join(".worktrees"));
    let free_bytes = available_bytes(&where_dir);
    if free_bytes == u64::MAX {
        return None;
    }
    let checkout = if free_bytes < floor_bytes {
        0
    } else {
        checkout_bytes(repo_root, reference)
    };
    let need_bytes = floor_bytes.saturating_add(checkout.saturating_mul(2));
    if free_bytes >= need_bytes {
        return None;
    }
    Some(WorktreeSpaceShortfall {
        path: where_dir.display().to_string(),
        free_bytes,
        checkout_bytes: checkout,
        floor_bytes,
        need_bytes,
    })
}

pub fn shortfall_summary(sf: &WorktreeSpaceShortfall) -> String {
    let checkout = if sf.checkout_bytes > 0 {
        format!(
            "A new worktree of this repo needs about {}, and Hermes keeps ",
            format_size(sf.checkout_bytes)
        )
    } else {
        "Hermes keeps ".to_owned()
    };
    format!(
        "Not creating a worktree: {} is on a disk with {} free. {}{} free so sessions and tools can still write.",
        sf.path,
        format_size(sf.free_bytes),
        checkout,
        format_size(sf.floor_bytes)
    )
}

pub fn shortfall_message(sf: &WorktreeSpaceShortfall, anyway: &str) -> String {
    format!(
        "{}\nTo get past this:\n  - free space: hermes worktree prune --emergency  (deletes dependency folders and idle worktrees Hermes made; no work is lost)\n  - lower or turn off the margin: hermes config set worktree_min_free_gb 0\n  - or {anyway}",
        shortfall_summary(sf)
    )
}

// ---------------------------------------------------------------- status/classification

fn hidden_index_edits(wt: &Path) -> Vec<String> {
    let args = to_args(&["ls-files", "-v", "-s", "-z"]);
    let Ok(out) = git_core(wt, &args, 30, None, None, false, false) else {
        return Vec::new();
    };
    if out.code != 0 {
        return Vec::new();
    }
    let text = out.stdout_str();
    let mut edits = Vec::new();
    for record in text.split('\0') {
        let Some((meta, rel)) = record.split_once('\t') else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() != 4 {
            continue;
        }
        let flag = parts[0];
        let Some(first) = flag.chars().next() else {
            continue;
        };
        if !(first == 'S' || first.is_ascii_lowercase()) {
            continue;
        }
        let path = wt.join(rel);
        let exists = path.symlink_metadata().is_ok();
        if !exists {
            if flag != "S" {
                edits.push(rel.to_owned());
            }
            continue;
        }
        let mode = parts[1];
        let sha = parts[2];
        let data: Option<Vec<u8>> = if mode == "120000" {
            if path.is_symlink() {
                fs::read_link(&path)
                    .ok()
                    .map(|target| target.to_string_lossy().as_bytes().to_vec())
            } else {
                None
            }
        } else if path.is_symlink() || !path.is_file() {
            None
        } else {
            fs::read(&path).ok()
        };
        let Some(data) = data else {
            edits.push(rel.to_owned());
            continue;
        };
        let hash_of = |raw: bool| -> String {
            let args = if raw {
                to_args(&["hash-object", "--stdin", "--no-filters"])
            } else {
                vec![
                    "hash-object".to_owned(),
                    "--stdin".to_owned(),
                    format!("--path={rel}"),
                ]
            };
            git_core(wt, &args, 30, Some(&data), None, false, false)
                .ok()
                .filter(|o| o.code == 0)
                .map(|o| o.stdout_trim())
                .unwrap_or_default()
        };
        if hash_of(true) != sha && hash_of(false) != sha {
            edits.push(rel.to_owned());
        }
    }
    edits
}

fn dirty_split(wt: &Path) -> (bool, Vec<String>) {
    let args = to_args(&[
        "status",
        "--porcelain",
        "--untracked-files=normal",
    ]);
    let Ok(out) = git_core(wt, &args, 10, None, None, false, false) else {
        return (true, Vec::new());
    };
    if out.code != 0 {
        return (true, Vec::new());
    }
    let text = out.stdout_str();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let untracked: Vec<String> = lines
        .iter()
        .filter(|l| l.starts_with("??"))
        .map(|l| l.get(3..).unwrap_or("").trim().to_owned())
        .collect();
    if untracked.len() == lines.len() && !hidden_index_edits(wt).is_empty() {
        return (true, Vec::new());
    }
    (untracked.len() != lines.len(), untracked)
}

fn worktree_is_dirty(wt: &Path, repo_root: &Path) -> bool {
    let args = to_args(&[
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=normal",
    ]);
    let Ok(out) = git_core(wt, &args, 10, None, None, false, false) else {
        return true;
    };
    if out.code != 0 {
        return true;
    }
    let text = out.stdout_str();
    let entries: Vec<&str> = text.split('\0').filter(|entry| !entry.is_empty()).collect();
    if entries.is_empty() {
        return !hidden_index_edits(wt).is_empty();
    }
    // `.worktreeinclude` directory symlinks back to the main checkout are Hermes scaffolding.
    let include_entries = worktreeinclude_entries(repo_root);
    for entry in entries {
        if !entry.starts_with("?? ") {
            return true;
        }
        let rel = entry[3..].trim_end_matches('/').to_owned();
        if include_entries.contains(&rel) {
            let dst = wt.join(&rel);
            let src = repo_root.join(&rel);
            if dst.is_symlink() {
                if let (Ok(a), Ok(b)) = (fs::canonicalize(&dst), fs::canonicalize(&src)) {
                    if a == b {
                        continue;
                    }
                }
            }
        }
        return true;
    }
    false
}

fn worktreeinclude_entries(repo_root: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(contents) = fs::read_to_string(repo_root.join(".worktreeinclude")) else {
        return out;
    };
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            continue;
        }
        out.insert(trimmed.trim_end_matches('/').to_owned());
    }
    out
}

fn local_trunk(path: &Path) -> Option<String> {
    for name in ["main", "master"] {
        if gout(
            path,
            &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")],
            5,
        )
        .is_some()
        {
            return Some(name.to_owned());
        }
    }
    let porcelain = gout(path, &["worktree", "list", "--porcelain"], 5).unwrap_or_default();
    let first_block = porcelain.split("\n\n").next().unwrap_or("");
    for line in first_block.lines() {
        if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            let branch = branch.trim();
            if !branch.is_empty() {
                return Some(branch.to_owned());
            }
        }
    }
    None
}

fn merge_base_ref(path: &Path) -> Option<String> {
    for cand in ["origin/HEAD", "origin/main", "origin/master"] {
        if gout(path, &["rev-parse", "--verify", "--quiet", cand], 5).is_some() {
            return Some(cand.to_owned());
        }
    }
    if gout(path, &["for-each-ref", "--format=%(refname)", "refs/remotes"], 5)
        .map(|s| s.is_empty())
        .unwrap_or(false)
    {
        return local_trunk(path);
    }
    None
}

fn worktree_has_unpushed_commits(wt: &Path) -> bool {
    let Some(remotes) = gout(wt, &["for-each-ref", "--format=%(refname)", "refs/remotes"], 5)
    else {
        return true;
    };
    if remotes.trim().is_empty() {
        let Some(trunk) = local_trunk(wt) else {
            return true;
        };
        return gout(
            wt,
            &[
                "log",
                "--no-show-signature",
                "--oneline",
                "HEAD",
                "--not",
                &trunk,
            ],
            5,
        )
        .map(|s| !s.trim().is_empty())
        .unwrap_or(true);
    }
    gout(
        wt,
        &[
            "log",
            "--no-show-signature",
            "--oneline",
            "HEAD",
            "--not",
            "--remotes",
        ],
        5,
    )
    .map(|s| !s.trim().is_empty())
    .unwrap_or(true)
}

fn commits_all_merged_upstream(wt: &Path) -> bool {
    let Some(base) = merge_base_ref(wt) else {
        return false;
    };
    let count: i64 = gout(wt, &["rev-list", "--count", &format!("{base}..HEAD")], 30)
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(-1);
    if count < 0 {
        return false;
    }
    if count == 0 {
        return true;
    }
    if count > MAX_CHERRY_AHEAD {
        return false;
    }
    let Ok(out) = git(wt, &["cherry", &base, "HEAD"], 30) else {
        return false;
    };
    if out.code != 0 {
        return false;
    }
    let stdout = out.stdout_str();
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    !lines.is_empty() && lines.iter().all(|l| l.starts_with('-'))
}

fn fetch_remote_branch_heads(repo_root: &Path) -> Option<HashMap<String, String>> {
    let Ok(out) = git(repo_root, &["ls-remote", "--heads", "origin"], 20) else {
        return None;
    };
    if out.code != 0 {
        return None;
    }
    let mut heads = HashMap::new();
    for line in out.stdout_str().lines() {
        let Some((sha, reference)) = line.split_once('\t') else {
            continue;
        };
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            heads.insert(branch.trim().to_owned(), sha.trim().to_owned());
        }
    }
    Some(heads)
}

fn branch_pushed_exact(wt: &Path, remote_heads: Option<&HashMap<String, String>>) -> bool {
    let Some(heads) = remote_heads else {
        return false;
    };
    if heads.is_empty() {
        return false;
    }
    let Some(branch) = current_branch(wt) else {
        return false;
    };
    let Some(remote_sha) = heads.get(&branch) else {
        return false;
    };
    gout(wt, &["rev-parse", "HEAD"], 10)
        .map(|head| head.trim() == remote_sha.trim())
        .unwrap_or(false)
}

fn current_branch(wt: &Path) -> Option<String> {
    let out = gout(wt, &["rev-parse", "--abbrev-ref", "HEAD"], 10)?;
    let branch = out.trim();
    if branch.is_empty() || branch == "HEAD" {
        None
    } else {
        Some(branch.to_owned())
    }
}

fn branch_show_current(wt: &Path) -> String {
    gout(wt, &["branch", "--show-current"], 5)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn common_dir(repo_root: &Path) -> Option<PathBuf> {
    let raw = gout(repo_root, &["rev-parse", "--git-common-dir"], 5)?;
    let raw = raw.trim();
    let path = PathBuf::from(raw);
    Some(if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    })
}

/// `_worktree_lock_is_live`: "live", "dead", or None (unlocked).
fn worktree_lock_state(repo_root: &Path, wt: &Path) -> Option<&'static str> {
    let git_file = wt.join(".git");
    if !git_file.is_file() {
        return None;
    }
    let Ok(link) = fs::read_to_string(&git_file) else {
        return Some("live");
    };
    let link = link.trim_start_matches('\u{feff}');
    let Some(rest) = link.strip_prefix("gitdir:") else {
        return Some("live");
    };
    let admin_raw = rest.trim();
    let admin = PathBuf::from(admin_raw);
    let admin = if admin.is_absolute() {
        admin
    } else {
        wt.join(admin)
    };
    let admin = fs::canonicalize(&admin).unwrap_or(admin);
    let Some(common) = common_dir(repo_root) else {
        return Some("live");
    };
    let registered = fs::canonicalize(common.join("worktrees")).unwrap_or(common.join("worktrees"));
    if admin.parent() != Some(registered.as_path()) {
        return None;
    }
    let locked_path = admin.join("locked");
    if !locked_path.exists() {
        return None;
    }
    let reason = fs::read_to_string(&locked_path)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !reason.starts_with("hermes ") {
        return Some("dead");
    }
    let tail = &reason["hermes ".len()..];
    if let Some(after) = tail.strip_prefix("pid=") {
        let pid_token = after.split_whitespace().next().unwrap_or("");
        let Ok(pid) = pid_token.parse::<u32>() else {
            return Some("live");
        };
        if pid == std::process::id() {
            return Some("live");
        }
        if pid_exists(pid) {
            return Some("live");
        }
        if after.contains("db=") {
            // Retained session store check is not modelled; fail safe toward live only when
            // a resumable session could still own the tree. A dead pid with a store is dead.
            return Some("dead");
        }
        return Some("dead");
    }
    // session= locks are unverifiable without the session store -> keep.
    Some("live")
}

fn pid_exists(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        Path::new(&format!("/proc/{pid}")).exists()
    } else {
        // Best effort: `kill -0` without a shell.
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(true)
    }
}

fn _inside(target: &str, roots: &[String]) -> Option<String> {
    for root in roots {
        let sep = std::path::MAIN_SEPARATOR;
        if target == root || target.starts_with(&format!("{root}{sep}")) {
            return Some(root.clone());
        }
    }
    None
}

fn live_process_pids(paths: &[String], exclude: &[u32]) -> HashMap<String, Vec<u32>> {
    let mut real: HashMap<String, String> = HashMap::new();
    for path in paths {
        let resolved = fs::canonicalize(path)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path.clone());
        real.insert(resolved, path.clone());
    }
    if real.is_empty() {
        return HashMap::new();
    }
    let mut roots: Vec<String> = real.keys().cloned().collect();
    roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
    let mut hits: HashMap<String, Vec<u32>> = HashMap::new();
    if cfg!(target_os = "linux") {
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(pid) = name.parse::<u32>() else {
                    continue;
                };
                if exclude.contains(&pid) {
                    continue;
                }
                let pid_dir = entry.path();
                let mut links: Vec<PathBuf> = vec![pid_dir.join("cwd")];
                if let Ok(fds) = fs::read_dir(pid_dir.join("fd")) {
                    links.extend(fds.flatten().map(|fd| fd.path()));
                }
                for link in links {
                    let Ok(target) = fs::read_link(&link) else {
                        continue;
                    };
                    let target = target.to_string_lossy();
                    let cleaned = target.strip_suffix(" (deleted)").unwrap_or(&target);
                    if let Some(root) = _inside(cleaned, &roots) {
                        hits.entry(root).or_default().push(pid);
                        break;
                    }
                }
            }
        }
    }
    let mut out = HashMap::new();
    for (root, pids) in hits {
        if let Some(original) = real.get(&root) {
            out.insert(original.clone(), pids);
        }
    }
    out
}

fn listed_refs(wt: &Path) -> Vec<String> {
    let Ok(out) = git(
        wt,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)",
            "refs/worktree/",
            "refs/bisect/",
            "refs/rewritten/",
        ],
        10,
    ) else {
        return Vec::new();
    };
    if out.code != 0 {
        return Vec::new();
    }
    let text = out.stdout_str();
    let mut private = Vec::new();
    for line in text.lines() {
        let Some((name, sha)) = line.split_once('\0') else {
            continue;
        };
        if sha.is_empty() {
            continue;
        }
        let reachable = gout(
            wt,
            &[
                "rev-list",
                "--max-count=1",
                sha,
                "--not",
                "--branches",
                "--tags",
                "--remotes",
                "--glob=refs/hermes/archive/*",
            ],
            10,
        );
        if reachable.map(|s| !s.trim().is_empty()).unwrap_or(false) {
            private.push(name.to_owned());
        }
    }
    private
}

fn named(paths: &[String]) -> String {
    let shown_git: Vec<String> = paths.iter().take(5).cloned().collect();
    let extra = paths.len().saturating_sub(5);
    if extra > 0 {
        format!("{} (+{extra} more)", shown_git.join(", "))
    } else {
        shown_git.join(", ")
    }
}

/// `_untracked`: relative paths from `git ls-files --others --exclude-standard -z`.
fn untracked_paths(wt: &Path) -> Result<Vec<String>, String> {
    let args = to_args(&["ls-files", "--others", "--exclude-standard", "-z"]);
    let out = git_core(wt, &args, 30, None, None, false, false)?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    Ok(out
        .stdout_str()
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .collect())
}

/// Git-ignored entries relative to *wt* (`ls-files --others --ignored --exclude-standard --directory`).
fn ignored_entries(wt: &Path) -> Result<Vec<String>, String> {
    let args = to_args(&[
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "--no-empty-directory",
        "-z",
    ]);
    let out = git_core(wt, &args, 30, None, None, false, false)?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    Ok(out
        .stdout_str()
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .collect())
}

fn walk_for_embedded(dir: &Path, wt: &Path, limit: &mut usize) -> (Vec<String>, String) {
    let mut embedded = Vec::new();
    let mut blind = String::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        if *limit == 0 {
            blind = "walk entry limit reached".to_owned();
            break;
        }
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            *limit = limit.saturating_sub(1);
            if *limit == 0 {
                blind = "walk entry limit reached".to_owned();
                break;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if path.join(".git").exists() {
                    embedded.push(
                        path.strip_prefix(wt)
                            .unwrap_or(&path)
                            .display()
                            .to_string(),
                    );
                }
                stack.push(path);
            }
        }
        if !blind.is_empty() {
            break;
        }
    }
    (embedded, blind)
}

struct RetentionScan {
    embedded: Vec<String>,
    blind: String,
}

fn scan_tree(wt: &Path) -> Result<RetentionScan, String> {
    let mut scan = RetentionScan {
        embedded: Vec::new(),
        blind: String::new(),
    };
    let untracked = untracked_paths(wt)?;
    for path in &untracked {
        if path.ends_with('/') {
            scan.embedded.push(path.trim_end_matches('/').to_owned());
        }
    }
    let ignored = ignored_entries(wt)?;
    for rel in ignored {
        if !rel.ends_with('/') {
            continue;
        }
        let clean = rel.trim_end_matches('/');
        let path = wt.join(clean);
        if path.is_symlink() {
            continue;
        }
        if path.join(".git").exists() {
            scan.embedded.push(clean.to_owned());
            continue;
        }
        let mut limit = 200_000usize;
        let (embedded, blind) = walk_for_embedded(&path, wt, &mut limit);
        scan.embedded.extend(embedded);
        if !blind.is_empty() {
            scan.blind = blind;
            break;
        }
    }
    Ok(scan)
}

fn disposable_dirs(wt: &Path) -> Result<Vec<(String, String)>, String> {
    let entries = ignored_entries(wt)?;
    let mut found = Vec::new();
    for rel in entries {
        if !rel.ends_with('/') {
            continue;
        }
        let clean = rel.trim_end_matches('/');
        let name = clean.rsplit('/').next().unwrap_or(clean);
        if !OPAQUE_DIRS.contains(&name) {
            continue;
        }
        let path = wt.join(clean);
        if path.is_symlink() {
            continue;
        }
        let mut limit = 200_000usize;
        let (embedded, blind) = walk_for_embedded(&path, wt, &mut limit);
        let keep = if !embedded.is_empty() {
            format!("embedded repository {}", named(&embedded))
        } else {
            blind
        };
        found.push((clean.to_owned(), keep));
    }
    Ok(found)
}

fn submodule_work(wt: &Path, gitlinks: bool) -> Option<String> {
    // Check .gitmodules and gitlinks. A checked-out submodule with changes blocks removal.
    let output = git(wt, &["submodule", "status", "--recursive"], 10).ok()?;
    if output.code != 0 {
        return None;
    }
    let text = output.stdout_str();
    let mut modules = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.len() < 2 {
            continue;
        }
        let status = trimmed.chars().next().unwrap_or(' ');
        let path = trimmed.split_whitespace().nth(1).unwrap_or("");
        if path.is_empty() {
            continue;
        }
        if gitlinks {
            modules.push(path.to_owned());
        } else if status != ' ' {
            modules.push(path.to_owned());
        } else {
            let module_git = wt.join(path).join(".git");
            if module_git.exists() {
                let dirty = gout(&wt.join(path), &["status", "--porcelain"], 5)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if dirty {
                    modules.push(path.to_owned());
                }
            }
        }
    }
    if modules.is_empty() {
        None
    } else {
        Some(format!("submodule(s) with work: {}", named(&modules)))
    }
}

fn removal_blocker(
    wt: &Path,
    skipped: Option<&[String]>,
    gitlinks: bool,
) -> Option<(String, String)> {
    if let Some(why) = submodule_work(wt, gitlinks) {
        return Some((KEEP_SUBMODULE_WORK.to_owned(), why));
    }
    let Ok(scan) = scan_tree(wt) else {
        return Some((
            KEEP_UNARCHIVABLE.to_owned(),
            "could not verify the tree is safe to remove".to_owned(),
        ));
    };
    if let Some(first) = scan.embedded.first() {
        return Some((
            KEEP_UNARCHIVABLE.to_owned(),
            format!("embedded repository {first} cannot be archived"),
        ));
    }
    if !scan.blind.is_empty() {
        return Some((
            KEEP_UNARCHIVABLE.to_owned(),
            format!("ignored files: {}", scan.blind),
        ));
    }
    let refs = listed_refs(wt);
    if !refs.is_empty() {
        return Some((
            KEEP_WORKTREE_REFS.to_owned(),
            format!("per-worktree ref {} holds commits no branch has", named(&refs)),
        ));
    }
    if let Some(skipped) = skipped {
        if !skipped.is_empty() {
            return Some((
                KEEP_LARGE_UNTRACKED.to_owned(),
                format!("untracked file(s) over the archive size cap: {}", named(skipped)),
            ));
        }
    }
    None
}

fn classify_tree(
    repo_root: &Path,
    wt: &Path,
    name: &str,
    remote_heads: Option<&HashMap<String, String>>,
) -> (String, String, Vec<String>) {
    if is_kanban(name) {
        return (
            "keep".to_owned(),
            "kanban task tree (owned by kanban gc)".to_owned(),
            Vec::new(),
        );
    }
    if worktree_lock_state(repo_root, wt) == Some("live") {
        return (
            "keep".to_owned(),
            "in use by a running hermes session".to_owned(),
            Vec::new(),
        );
    }
    let (tracked_dirty, untracked) = dirty_split(wt);
    if tracked_dirty {
        return (
            "keep".to_owned(),
            "uncommitted tracked changes (real work)".to_owned(),
            Vec::new(),
        );
    }
    let archive_note = format!("{} untracked file(s) will be archived", untracked.len());
    if worktree_has_unpushed_commits(wt) && !commits_all_merged_upstream(wt) {
        if !branch_pushed_exact(wt, remote_heads) {
            return (
                "keep".to_owned(),
                "unpushed commits not found upstream".to_owned(),
                Vec::new(),
            );
        }
        if let Some((_, blocked)) = removal_blocker(wt, None, false) {
            return ("keep".to_owned(), blocked, Vec::new());
        }
        if !untracked.is_empty() {
            return (
                "reap-keep-branch".to_owned(),
                format!("pushed to origin (open-PR lane); branch kept; {archive_note}"),
                untracked,
            );
        }
        return (
            "reap-keep-branch".to_owned(),
            "pushed to origin (open-PR lane); branch kept".to_owned(),
            Vec::new(),
        );
    }
    if let Some((_, blocked)) = removal_blocker(wt, None, false) {
        return ("keep".to_owned(), blocked, Vec::new());
    }
    if !untracked.is_empty() {
        return (
            "reap-archive".to_owned(),
            format!("merged/pushed; {archive_note}"),
            untracked,
        );
    }
    ("reap".to_owned(), "clean and fully merged/pushed".to_owned(), Vec::new())
}

fn audit_worktrees(
    repo_root: &Path,
    with_sizes: bool,
    older_than_days: Option<f64>,
) -> Vec<TreeRecord> {
    let worktrees_dir = repo_root.join(".worktrees");
    if !worktrees_dir.exists() {
        return Vec::new();
    }
    let remote_heads = fetch_remote_branch_heads(repo_root);
    let now = now_secs();
    let Ok(read_dir) = fs::read_dir(&worktrees_dir) else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
    entries.sort();
    let mut records = Vec::new();
    for entry in entries {
        if !entry.is_dir() {
            continue;
        }
        let name = entry
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(meta) = fs::metadata(&entry) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let mtime = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(now);
        let age_days = (now - mtime) / 86400.0;
        let branch = branch_show_current(&entry);
        let (mut verdict, mut reason, mut untracked) =
            classify_tree(repo_root, &entry, &name, remote_heads.as_ref());
        if let Some(days) = older_than_days {
            if matches!(verdict.as_str(), "reap" | "reap-archive" | "reap-keep-branch")
                && age_days < days
            {
                verdict = "keep".to_owned();
                reason = format!(
                    "reapable but only {age_days:.1}d old (--older-than {})",
                    f64_g(days)
                );
                untracked = Vec::new();
            }
        }
        let size_mb = if with_sizes {
            tree_size_mb(&entry)
        } else {
            None
        };
        records.push(TreeRecord {
            name,
            path: entry.display().to_string(),
            branch,
            age_days,
            size_mb,
            verdict,
            reason,
            untracked,
        });
    }
    records
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Debug, Default, Clone)]
struct PorcelainWorktree {
    path: String,
    head: String,
    branch: String,
    locked: bool,
}

fn worktree_list_porcelain(repo_root: &Path) -> Vec<PorcelainWorktree> {
    let Ok(out) = git(repo_root, &["worktree", "list", "--porcelain"], 10) else {
        return Vec::new();
    };
    if out.code != 0 {
        return Vec::new();
    }
    let mut records = Vec::new();
    let mut current = PorcelainWorktree::default();
    let mut has_path = false;
    let flush = |current: &mut PorcelainWorktree, has_path: &mut bool, records: &mut Vec<_>| {
        if *has_path && !current.path.is_empty() {
            records.push(current.clone());
        }
        *current = PorcelainWorktree::default();
        *has_path = false;
    };
    for raw in out.stdout_str().lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            flush(&mut current, &mut has_path, &mut records);
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            current.path = path.to_owned();
            has_path = true;
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            current.branch = branch.to_owned();
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            current.head = head.to_owned();
        } else if line == "locked" || line.starts_with("locked ") {
            current.locked = true;
        }
    }
    flush(&mut current, &mut has_path, &mut records);
    records
}

fn audit_external_trees(repo_root: &Path) -> Vec<ExternalTreeRecord> {
    let main_root = canonical_or_original(repo_root);
    let managed_root = main_root.join(".worktrees");
    let mut records = Vec::new();
    for item in worktree_list_porcelain(repo_root) {
        let real = canonical_or_original(Path::new(&item.path));
        if real == main_root {
            continue;
        }
        if real == managed_root || real.starts_with(&managed_root) {
            continue;
        }
        let branch = if !item.branch.is_empty() {
            item.branch.clone()
        } else if !item.head.is_empty() {
            let short: String = item.head.chars().take(10).collect();
            format!("detached @{short}")
        } else {
            String::new()
        };
        records.push(ExternalTreeRecord {
            path: item.path.clone(),
            branch,
            locked: item.locked,
            missing: !Path::new(&item.path).exists(),
        });
    }
    records
}

fn prune_missing_registrations(repo_root: &Path, dry_run: bool) -> Vec<String> {
    let stale: Vec<ExternalTreeRecord> = audit_external_trees(repo_root)
        .into_iter()
        .filter(|r| r.missing && !r.locked)
        .collect();
    if stale.is_empty() {
        return Vec::new();
    }
    if dry_run {
        return stale
            .iter()
            .map(|r| format!("would prune stale registration {}", r.path))
            .collect();
    }
    let Ok(out) = git(repo_root, &["worktree", "prune"], 15) else {
        return stale
            .iter()
            .map(|_| "failed to prune stale registrations: git worktree prune failed".to_owned())
            .collect();
    };
    if out.code != 0 {
        return vec![format!(
            "failed to prune stale registrations: {}",
            out.stderr_trim()
        )];
    }
    stale
        .iter()
        .map(|r| format!("pruned stale registration {}", r.path))
        .collect()
}

fn audit_branches(repo_root: &Path) -> Vec<BranchRecord> {
    let Some(upstream) = merge_base_ref(repo_root) else {
        return Vec::new();
    };
    let Ok(out) = git(repo_root, &["branch", "--format=%(refname:short)"], 10) else {
        return Vec::new();
    };
    if out.code != 0 {
        return Vec::new();
    }
    let branches: Vec<String> = out
        .stdout_str()
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect();
    let active: HashSet<String> = worktree_list_porcelain(repo_root)
        .into_iter()
        .filter(|w| !w.branch.is_empty())
        .map(|w| w.branch)
        .collect();
    let merged: HashSet<String> = gout(
        repo_root,
        &[
            "branch",
            "--merged",
            &upstream,
            "--format=%(refname:short)",
        ],
        15,
    )
    .unwrap_or_default()
    .lines()
    .map(|l| l.trim().to_owned())
    .filter(|l| !l.is_empty())
    .collect();
    let mut records = Vec::new();
    for branch in branches {
        let record = if PROTECTED_BRANCHES.contains(&branch.as_str()) || active.contains(&branch) {
            BranchRecord {
                name: branch,
                verdict: "keep".to_owned(),
                reason: "protected or checked out".to_owned(),
            }
        } else if merged.contains(&branch) {
            BranchRecord {
                name: branch,
                verdict: "delete".to_owned(),
                reason: format!("fully merged into {upstream}"),
            }
        } else {
            let ahead_count: i64 = gout(
                repo_root,
                &["rev-list", "--count", &format!("{upstream}..{branch}")],
                10,
            )
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(MAX_CHERRY_AHEAD + 1);
            if ahead_count == 0 {
                BranchRecord {
                    name: branch,
                    verdict: "delete".to_owned(),
                    reason: format!("no commits beyond {upstream}"),
                }
            } else if ahead_count > MAX_CHERRY_AHEAD {
                BranchRecord {
                    name: branch,
                    verdict: "keep".to_owned(),
                    reason: format!("{ahead_count} commits ahead (stale-base lane)"),
                }
            } else {
                let Ok(cherry) = git(repo_root, &["cherry", &upstream, &branch], 30) else {
                    records.push(BranchRecord {
                        name: branch,
                        verdict: "keep".to_owned(),
                        reason: "could not verify (git cherry failed)".to_owned(),
                    });
                    continue;
                };
                if cherry.code != 0 {
                    BranchRecord {
                        name: branch,
                        verdict: "keep".to_owned(),
                        reason: "could not verify (git cherry failed)".to_owned(),
                    }
                } else {
                    let cherry_out = cherry.stdout_str();
                    let lines: Vec<&str> = cherry_out
                        .lines()
                        .map(|l| l.trim())
                        .filter(|l| !l.is_empty())
                        .collect();
                    if !lines.is_empty() && lines.iter().all(|l| l.starts_with('-')) {
                        BranchRecord {
                            name: branch,
                            verdict: "delete".to_owned(),
                            reason: "all commits patch-equivalent upstream".to_owned(),
                        }
                    } else {
                        let unique = lines.iter().filter(|l| l.starts_with('+')).count();
                        BranchRecord {
                            name: branch,
                            verdict: "keep".to_owned(),
                            reason: format!("{unique} unique commit(s) not upstream"),
                        }
                    }
                }
            }
        };
        records.push(record);
    }
    records
}

fn reclaim_branches(repo_root: &Path, dry_run: bool, records: &[BranchRecord]) -> Vec<String> {
    let mut actions = Vec::new();
    for record in records {
        if record.verdict != "delete" {
            continue;
        }
        if dry_run {
            actions.push(format!(
                "would delete branch {} ({})",
                record.name, record.reason
            ));
            continue;
        }
        let out = git(repo_root, &["branch", "-D", &record.name], 10);
        match out {
            Ok(o) if o.code == 0 => {
                actions.push(format!("deleted branch {}", record.name));
            }
            Ok(o) => actions.push(format!(
                "failed to delete {}: {}",
                record.name,
                o.stderr_trim()
            )),
            Err(error) => actions.push(format!("failed to delete {}: {error}", record.name)),
        }
    }
    actions
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if meta.is_file() {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn archive_untracked(home_dir: &Path, tree: &Path, untracked: &[String]) -> Option<PathBuf> {
    let secs = now_secs();
    let stamp = format_stamp("%Y%m%d-%H%M%S", secs);
    let dest = home_dir
        .join("archive")
        .join("worktree-prune")
        .join(format!("{}-{stamp}", tree.file_name().unwrap_or_default().to_string_lossy()));
    let mut copied_any = false;
    for rel in untracked {
        let src = tree.join(rel);
        let Ok(meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dest.join(rel);
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if meta.is_dir() {
            if copy_dir_recursive(&src, &target).is_err() {
                return None;
            }
            copied_any = true;
        } else if meta.is_file() {
            if fs::copy(&src, &target).is_err() {
                return None;
            }
            copied_any = true;
        }
    }
    if copied_any && dest.exists() {
        Some(dest)
    } else {
        None
    }
}

fn reclaim_worktrees(
    repo_root: &Path,
    home_dir: &Path,
    dry_run: bool,
    records: &[TreeRecord],
) -> Vec<String> {
    let mut actions = Vec::new();
    for record in records {
        if !matches!(
            record.verdict.as_str(),
            "reap" | "reap-archive" | "reap-keep-branch"
        ) {
            continue;
        }
        if dry_run {
            actions.push(format!("would remove {} ({})", record.name, record.reason));
            continue;
        }
        let entry = PathBuf::from(&record.path);
        if !record.untracked.is_empty() {
            let Some(archive) = archive_untracked(home_dir, &entry, &record.untracked) else {
                actions.push(format!(
                    "kept {} (archive of untracked files failed)",
                    record.name
                ));
                continue;
            };
            actions.push(format!(
                "archived {} untracked file(s) → {}",
                record.untracked.len(),
                archive.display()
            ));
        }
        git_quiet(repo_root, &["worktree", "unlock", &record.path], 10);
        let remove = git(
            repo_root,
            &["worktree", "remove", &record.path, "--force"],
            30,
        );
        match remove {
            Ok(out) if out.code == 0 => {}
            Ok(out) => {
                actions.push(format!(
                    "failed to remove {}: {}",
                    record.name,
                    out.stderr_trim()
                ));
                continue;
            }
            Err(error) => {
                actions.push(format!("failed to remove {}: {error}", record.name));
                continue;
            }
        }
        if record.verdict == "reap-keep-branch" {
            actions.push(format!(
                "removed {} (branch {} kept — pushed open-PR lane)",
                record.name, record.branch
            ));
            continue;
        }
        if !record.branch.is_empty() && !PROTECTED_BRANCHES.contains(&record.branch.as_str()) {
            git_quiet(repo_root, &["branch", "-D", &record.branch], 10);
        }
        actions.push(format!("removed {}", record.name));
    }
    if !dry_run && !records.is_empty() {
        git_quiet(repo_root, &["worktree", "prune"], 15);
    }
    actions
}

fn reclaim_dependencies(repo_root: &Path, dry_run: bool) -> Vec<String> {
    let mut actions = Vec::new();
    let real_root = canonical_or_original(repo_root);
    let worktrees = real_root.join(".worktrees");
    let Ok(read_dir) = fs::read_dir(&worktrees) else {
        return actions;
    };
    let mut trees: Vec<PathBuf> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    trees.sort();
    for tree in trees {
        let Some(name) = tree.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if canonical_or_original(&tree) != tree
            || is_kanban(&name)
            || worktree_lock_state(repo_root, &tree) == Some("live")
        {
            continue;
        }
        let path_text = tree.display().to_string();
        if live_process_pids(&[path_text], &[]).contains_key(&tree.display().to_string()) {
            continue;
        }
        let Ok(dirs) = disposable_dirs(&tree) else {
            continue;
        };
        for (rel, keep) in dirs {
            if !keep.is_empty() {
                actions.push(format!("kept {name}/{rel} ({keep})"));
                continue;
            }
            let target = tree.join(&rel);
            if dry_run {
                let size = tree_size_mb(&target).unwrap_or(0);
                actions.push(format!("would delete {name}/{rel} ({size} MB)"));
                continue;
            }
            let parent = target.parent().map(Path::to_path_buf);
            let stamp = parent
                .as_ref()
                .and_then(|p| fs::metadata(p).ok())
                .and_then(|m| m.modified().ok());
            let _ = fs::remove_dir_all(&target);
            if let (Some(parent), Some(stamp)) = (parent, stamp) {
                if let Ok(meta) = fs::metadata(&parent) {
                    if let Ok(mtime) = meta.modified() {
                        let _ = mtime;
                        // std has no set_mtime; touch-style preservation is skipped.
                    }
                }
                let _ = (parent, stamp);
            }
            let gone = !target.exists();
            actions.push(format!(
                "{} {name}/{rel}",
                if gone { "deleted" } else { "could not delete" }
            ));
        }
    }
    actions
}

// ---------------------------------------------------------------- archive

fn format_stamp(fmt: &str, secs: f64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(secs as i64, 0)
        .single()
        .map(|dt| dt.format(fmt).to_string())
        .unwrap_or_else(|| "00000000T000000".to_owned())
}

fn ref_safe(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let mut out = out.trim_matches(|c| c == '-' || c == '.').to_owned();
    while out.contains("..") {
        out = out.replace("..", "-");
    }
    if let Some(stripped) = out.strip_suffix(".lock") {
        out = stripped.to_owned();
    }
    if out.is_empty() {
        "tree".to_owned()
    } else {
        out
    }
}

fn git_dir(wt: &Path) -> Result<PathBuf, String> {
    git_ok(
        wt,
        &["rev-parse", "--absolute-git-dir"],
        10,
    )
    .map(PathBuf::from)
}

fn stage_digest(wt: &Path, index: Option<&Path>) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let args = to_args(&["ls-files", "--stage", "-z"]);
    let out = git_core(wt, &args, 30, None, index, true, true)?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    let mut hasher = Sha256::new();
    hasher.update(&out.stdout);
    Ok(format!("{:x}", hasher.finalize()))
}

fn raw_attrs(
    cwd: &Path,
    args: &[String],
    index: Option<&Path>,
    empty_tree: &str,
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    let mut full = vec![
        "--attr-source".to_owned(),
        empty_tree.to_owned(),
    ];
    full.extend(args.iter().cloned());
    let first = git_core(cwd, &full, 120, stdin, index, true, true)?;
    if first.code != 0 && String::from_utf8_lossy(&first.stderr).contains("attr-source") {
        let second = git_core(cwd, args, 120, stdin, index, true, true)?;
        if second.code != 0 {
            return Err(format!(
                "git {} failed: {}",
                args.first().map(String::as_str).unwrap_or(""),
                second.stderr_trim()
            ));
        }
        return Ok(second.stdout_str());
    }
    if first.code != 0 {
        return Err(format!(
            "git {} failed: {}",
            args.first().map(String::as_str).unwrap_or(""),
            first.stderr_trim()
        ));
    }
    Ok(first.stdout_str())
}

fn regular_entries(
    cwd: &Path,
    index: Option<&Path>,
) -> Result<Vec<(String, String, String)>, String> {
    let args = to_args(&["ls-files", "-s", "-z"]);
    let out = git_core(cwd, &args, 30, None, index, true, true)?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    let text = out.stdout_str();
    let mut entries = Vec::new();
    for record in text.split('\0') {
        let Some((meta, path)) = record.split_once('\t') else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() == 3 && (parts[0] == "100644" || parts[0] == "100755") {
            entries.push((parts[0].to_owned(), parts[1].to_owned(), path.to_owned()));
        }
    }
    Ok(entries)
}

fn rehash_raw(wt: &Path, index: &Path) -> Result<(), String> {
    let entries = regular_entries(wt, Some(index))?;
    let entries: Vec<(String, String, String)> = entries
        .into_iter()
        .filter(|(_, _, path)| {
            let p = wt.join(path);
            p.is_file() && !p.is_symlink()
        })
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    let mut batch = Vec::new();
    for (_, _, path) in &entries {
        if !path.contains('\n') && !path.starts_with('"') {
            batch.push(path.clone());
        }
    }
    let mut by_path: HashMap<String, String> = HashMap::new();
    if !batch.is_empty() {
        let data: String = batch.iter().map(|p| format!("{p}\n")).collect();
        let args = to_args(&["hash-object", "-w", "--no-filters", "--stdin-paths"]);
        let out = git_core(wt, &args, 120, Some(data.as_bytes()), Some(index), true, true)?;
        if out.code != 0 {
            return Err(out.stderr_trim());
        }
        let shas: Vec<String> = out
            .stdout_str()
            .split_whitespace()
            .map(|s| s.to_owned())
            .collect();
        if shas.len() == batch.len() {
            for (path, sha) in batch.iter().zip(shas) {
                by_path.insert(path.clone(), sha);
            }
        }
    }
    for (mode, _sha, path) in &entries {
        if by_path.contains_key(path) {
            continue;
        }
        let raw = fs::read(wt.join(path)).map_err(|e| e.to_string())?;
        let args = to_args(&["hash-object", "-w", "--no-filters", "--stdin"]);
        let out = git_core(wt, &args, 120, Some(&raw), Some(index), true, true)?;
        if out.code != 0 {
            return Err(out.stderr_trim());
        }
        let sha = out.stdout_trim();
        let _ = mode;
        by_path.insert(path.clone(), sha);
    }
    let mut info = String::new();
    for (mode, _sha, path) in &entries {
        let Some(new_sha) = by_path.get(path) else {
            continue;
        };
        info.push_str(&format!("{mode} {new_sha}\t{path}\0"));
    }
    let args = to_args(&["update-index", "-z", "--index-info"]);
    let out = git_core(
        wt,
        &args,
        120,
        Some(info.as_bytes()),
        Some(index),
        true,
        true,
    )?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    Ok(())
}

fn write_raw(dest: &Path) -> Result<(), String> {
    let entries = regular_entries(dest, None)?;
    if entries.is_empty() {
        return Ok(());
    }
    let input: String = entries.iter().map(|(_, sha, _)| format!("{sha}\n")).collect();
    let args = to_args(&["cat-file", "--batch"]);
    let out = git_core(dest, &args, 120, Some(input.as_bytes()), None, true, true)?;
    if out.code != 0 {
        return Err(out.stderr_trim());
    }
    let data = &out.stdout;
    let mut pos = 0usize;
    for (_mode, _sha, path) in &entries {
        let Some(header_rel) = data[pos..].iter().position(|b| *b == b'\n') else {
            return Err("bad cat-file output".to_owned());
        };
        let header_end = pos + header_rel;
        let header = String::from_utf8_lossy(&data[pos..header_end]);
        let size: usize = header
            .split_whitespace()
            .nth(2)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "bad cat-file header".to_owned())?;
        let body_start = header_end + 1;
        let body_end = body_start + size;
        if body_end > data.len() {
            return Err("short cat-file body".to_owned());
        }
        let body = &data[body_start..body_end];
        pos = (body_end + 1).min(data.len());
        let target = dest.join(path);
        if target.is_symlink() {
            let _ = fs::remove_file(&target);
        }
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        #[cfg(unix)]
        let old_mode = fs::metadata(&target).ok().map(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.permissions().mode()
        });
        fs::write(&target, body).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        if let Some(mode) = old_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
        }
    }
    Ok(())
}

fn split_untracked_oversized(wt: &Path, untracked: &[String], max_mb: f64) -> Vec<String> {
    if max_mb <= 0.0 {
        return Vec::new();
    }
    let cap = max_mb * 1024.0 * 1024.0;
    let mut skipped = Vec::new();
    for rel in untracked {
        let Ok(meta) = fs::symlink_metadata(wt.join(rel)) else {
            continue;
        };
        if meta.len() as f64 > cap {
            skipped.push(rel.clone());
        }
    }
    skipped
}

fn archive_preflight(wt: &Path, max_file_mb: f64) -> Option<(String, String)> {
    let untracked = match untracked_paths(wt) {
        Ok(u) => u,
        Err(error) => return Some((KEEP_UNARCHIVABLE.to_owned(), error)),
    };
    let skipped = split_untracked_oversized(wt, &untracked, max_file_mb);
    removal_blocker(wt, Some(&skipped), true)
}

fn create_archive_ref(repo_root: &Path, name: &str, sha: &str) -> Result<String, String> {
    let base = format!("{ARCHIVE_PREFIX}{}", ref_safe(name));
    let stamp = format_stamp("%Y%m%dT%H%M%S", now_secs());
    let mut candidates = vec![base.clone(), format!("{base}--{stamp}")];
    for i in 2..50 {
        candidates.push(format!("{base}--{stamp}-{i}"));
    }
    for reference in candidates {
        let args = to_args(&[
            "update-ref",
            "-m",
            "hermes worktree archive",
            &reference,
            sha,
            "",
        ]);
        if let Ok(out) = git_core(repo_root, &args, 30, None, None, true, true) {
            if out.code == 0 {
                return Ok(reference);
            }
        }
    }
    Err(format!("could not create an archive ref for {name}"))
}

fn snapshot_worktree(
    repo_root: &Path,
    wt: &Path,
    reason: &str,
    max_untracked_mb: f64,
) -> Result<Archive, String> {
    if let Some(unsafe_why) = submodule_work(wt, true) {
        return Err(unsafe_why);
    }
    let head = git_ok(wt, &["rev-parse", "--verify", "HEAD^{commit}"], 30)?;
    let branch = {
        let out = git(
            wt,
            &["symbolic-ref", "--short", "-q", "HEAD"],
            10,
        )
        .map_err(|e| e)?;
        if out.code == 0 {
            let s = out.stdout_trim();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        } else {
            None
        }
    };
    let dir = git_dir(wt)?;
    let name = wt
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tree".to_owned());
    let untracked = untracked_paths(wt)?;
    if let Some(first) = untracked.iter().find(|p| p.ends_with('/')) {
        return Err(format!(
            "untracked embedded repository {} cannot be archived",
            first.trim_end_matches('/')
        ));
    }
    let skipped = split_untracked_oversized(wt, &untracked, max_untracked_mb);
    let token = format!(
        "hermes-archive-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_index = dir.join(format!("{token}.index"));
    let pathspec = dir.join(format!("{token}.pathspec"));
    let result = (|| -> Result<(String, Value, String, String, String), String> {
        if dir.join("index").is_file() {
            fs::copy(dir.join("index"), &tmp_index).map_err(|e| e.to_string())?;
        } else {
            let args = to_args(&["read-tree", &head]);
            let out = git_core(wt, &args, 60, None, Some(&tmp_index), true, true)?;
            if out.code != 0 {
                return Err(out.stderr_trim());
            }
        }
        let staged = stage_digest(wt, Some(&tmp_index))?;
        let index_tree = git_core(
            wt,
            &to_args(&["write-tree"]),
            60,
            None,
            Some(&tmp_index),
            true,
            true,
        )
        .and_then(|o| {
            if o.code == 0 {
                Ok(o.stdout_trim())
            } else {
                Err(o.stderr_trim())
            }
        })?;
        let empty_tree = git_core(
            wt,
            &to_args(&["mktree"]),
            60,
            Some(b""),
            None,
            true,
            true,
        )
        .and_then(|o| {
            if o.code == 0 {
                Ok(o.stdout_trim())
            } else {
                Err(o.stderr_trim())
            }
        })?;
        let mut specs = vec![":(top)".to_owned()];
        for path in &skipped {
            specs.push(format!(":(top,exclude,literal){path}"));
        }
        let spec_text = format!("{}\0", specs.join("\0"));
        fs::write(&pathspec, spec_text.as_bytes()).map_err(|e| e.to_string())?;
        let add_args = vec![
            "add".to_owned(),
            "-A".to_owned(),
            "--pathspec-from-file".to_owned(),
            pathspec.display().to_string(),
            "--pathspec-file-nul".to_owned(),
        ];
        raw_attrs(wt, &add_args, Some(&tmp_index), &empty_tree, None)?;
        rehash_raw(wt, &tmp_index)?;
        let work_tree = git_core(
            wt,
            &to_args(&["write-tree"]),
            60,
            None,
            Some(&tmp_index),
            true,
            true,
        )
        .and_then(|o| {
            if o.code == 0 {
                Ok(o.stdout_trim())
            } else {
                Err(o.stderr_trim())
            }
        })?;
        let index_commit = git_core(
            wt,
            &[
                "commit-tree".to_owned(),
                index_tree.clone(),
                "-p".to_owned(),
                head.clone(),
                "-m".to_owned(),
                format!("index of {name}"),
            ],
            60,
            None,
            None,
            true,
            true,
        )
        .and_then(|o| {
            if o.code == 0 {
                Ok(o.stdout_trim())
            } else {
                Err(o.stderr_trim())
            }
        })?;
        let created = now_secs() as i64;
        let skipped_values: Vec<Value> = skipped
            .iter()
            .map(|path| {
                let bytes = fs::symlink_metadata(wt.join(path))
                    .map(|m| m.len())
                    .unwrap_or(0);
                json!({"path": path, "bytes": bytes})
            })
            .collect();
        let meta = json!({
            "version": 1,
            "name": name,
            "path": wt.display().to_string(),
            "repo_root": repo_root.display().to_string(),
            "branch": branch,
            "head": head,
            "index_commit": index_commit,
            "created": created,
            "reason": reason,
            "skipped_untracked": skipped_values,
        });
        let meta_text = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?;
        let message = format!("hermes worktree archive: {name}\n\n{meta_text}\n");
        let sha = git_core(
            wt,
            &[
                "commit-tree".to_owned(),
                work_tree,
                "-p".to_owned(),
                head.clone(),
                "-p".to_owned(),
                index_commit.clone(),
            ],
            60,
            Some(message.as_bytes()),
            None,
            true,
            true,
        )
        .and_then(|o| {
            if o.code == 0 {
                Ok(o.stdout_trim())
            } else {
                Err(o.stderr_trim())
            }
        })?;
        Ok((sha, meta, staged, pathspec.display().to_string(), String::new()))
    })();
    let _ = fs::remove_file(&tmp_index);
    let _ = fs::remove_file(format!("{}.lock", tmp_index.display()));
    let _ = fs::remove_file(&pathspec);
    let (sha, meta, staged, _, _) = result?;
    let ref_name = create_archive_ref(repo_root, &name, &sha)?;
    let created = meta
        .get("created")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok(Archive {
        ref_name: ref_name.clone(),
        name: ref_name
            .strip_prefix(ARCHIVE_PREFIX)
            .unwrap_or(&ref_name)
            .to_owned(),
        sha,
        created,
        meta,
        staged,
    })
}

fn parse_meta(body: &str) -> Value {
    let Some(start) = body.find('{') else {
        return Value::Object(Map::new());
    };
    serde_json::from_str::<Value>(&body[start..]).unwrap_or(Value::Object(Map::new()))
}

fn list_archives(repo_root: &Path) -> Vec<Archive> {
    let args = to_args(&[
        "for-each-ref",
        "--sort=-creatordate",
        "--format=%(refname)%00%(objectname)%00%(creatordate:unix)%00%(contents:body)%00",
        ARCHIVE_PREFIX,
    ]);
    let Ok(out) = git_core(repo_root, &args, 60, None, None, true, true) else {
        return Vec::new();
    };
    if out.code != 0 {
        return Vec::new();
    }
    let text = out.stdout_str();
    let mut archives = Vec::new();
    for record in text.split("\0\n") {
        let parts: Vec<&str> = record.split('\0').collect();
        if parts.len() < 4 || !parts[0].starts_with(ARCHIVE_PREFIX) {
            continue;
        }
        let meta = parse_meta(parts[3]);
        let created = meta
            .get("created")
            .and_then(Value::as_f64)
            .filter(|v| *v != 0.0)
            .or_else(|| parts[2].parse::<f64>().ok())
            .unwrap_or(0.0);
        archives.push(Archive {
            ref_name: parts[0].to_owned(),
            name: parts[0]
                .strip_prefix(ARCHIVE_PREFIX)
                .unwrap_or(parts[0])
                .to_owned(),
            sha: parts[1].to_owned(),
            created,
            meta,
            staged: String::new(),
        });
    }
    archives
}

fn find_archive(repo_root: &Path, name: &str) -> Option<Archive> {
    let archives = list_archives(repo_root);
    let wanted = name.strip_prefix(ARCHIVE_PREFIX).unwrap_or(name);
    if let Some(exact) = archives.iter().find(|a| a.name == wanted) {
        return Some(exact.clone());
    }
    archives
        .iter()
        .find(|a| {
            a.meta.get("name").and_then(Value::as_str) == Some(name) || a.name == ref_safe(name)
        })
        .cloned()
}

fn prune_expired_archives(repo_root: &Path, retention_days: f64) -> Vec<String> {
    if retention_days <= 0.0 {
        return Vec::new();
    }
    let cutoff = now_secs() - retention_days * 86400.0;
    let expired: Vec<Archive> = list_archives(repo_root)
        .into_iter()
        .filter(|a| a.created > 0.0 && a.created < cutoff)
        .collect();
    let mut deleted = Vec::new();
    for arc in expired {
        let args = to_args(&["update-ref", "-d", &arc.ref_name, &arc.sha]);
        if let Ok(out) = git_core(repo_root, &args, 30, None, None, true, true) {
            if out.code == 0 {
                deleted.push(arc.ref_name);
            }
        }
    }
    deleted
}

fn branch_tip(repo_root: &Path, branch: &str) -> Option<String> {
    gout(
        repo_root,
        &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}^{{commit}}")],
        10,
    )
}

fn checked_out_branches(repo_root: &Path) -> HashSet<String> {
    worktree_list_porcelain(repo_root)
        .into_iter()
        .filter(|w| !w.branch.is_empty())
        .map(|w| w.branch)
        .collect()
}

fn restore_add_args(
    repo_root: &Path,
    dest: &Path,
    branch: Option<&str>,
    head: &str,
) -> (Vec<String>, bool) {
    let base = || {
        vec![
            "worktree".to_owned(),
            "add".to_owned(),
            "--no-checkout".to_owned(),
        ]
    };
    if let Some(branch) = branch.filter(|b| !b.is_empty()) {
        match branch_tip(repo_root, branch) {
            None => {
                let mut args = base();
                args.extend([
                    "-b".to_owned(),
                    branch.to_owned(),
                    dest.display().to_string(),
                    head.to_owned(),
                ]);
                return (args, false);
            }
            Some(tip) if tip == head && !checked_out_branches(repo_root).contains(branch) => {
                let mut args = base();
                args.extend([dest.display().to_string(), branch.to_owned()]);
                return (args, false);
            }
            _ => {}
        }
    }
    let mut args = base();
    args.extend([
        "--detach".to_owned(),
        dest.display().to_string(),
        head.to_owned(),
    ]);
    (args, true)
}

#[derive(Debug, Clone)]
pub struct RestoreResult {
    pub path: String,
    pub branch: Option<String>,
    pub detached: bool,
    pub head: String,
    pub ref_name: String,
    pub skipped_untracked: Vec<Value>,
}

fn restore_archive(
    repo_root: &Path,
    name: &str,
    target: Option<&str>,
) -> Result<RestoreResult, String> {
    let arc = find_archive(repo_root, name)
        .ok_or_else(|| format!("no archive named {name}"))?;
    let meta = &arc.meta;
    let head = meta
        .get("head")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}^1", arc.sha));
    let index_commit = meta
        .get("index_commit")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}^2", arc.sha));
    let branch = meta
        .get("branch")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let dest_raw = if let Some(target) = target {
        PathBuf::from(target)
    } else if let Some(original) = meta.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        PathBuf::from(original)
    } else {
        repo_root.join(".worktrees").join(&arc.name)
    };
    let dest = if dest_raw.is_absolute() {
        dest_raw
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| repo_root.to_path_buf())
            .join(dest_raw)
    };
    if dest.exists() {
        let non_empty = if dest.is_dir() {
            fs::read_dir(&dest)
                .map(|mut it| it.next().is_some())
                .unwrap_or(true)
        } else {
            true
        };
        if non_empty || !dest.is_dir() {
            return Err(format!(
                "{} already exists; pass a different path",
                dest.display()
            ));
        }
    }
    let (add_args, detached) = restore_add_args(repo_root, &dest, branch.as_deref(), &head);
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let add_refs: Vec<&str> = add_args.iter().map(String::as_str).collect();
    git_ok(repo_root, &add_refs, 120)?;
    let empty_tree = git_core(
        &dest,
        &to_args(&["mktree"]),
        60,
        Some(b""),
        None,
        true,
        true,
    )
    .and_then(|o| {
        if o.code == 0 {
            Ok(o.stdout_trim())
        } else {
            Err(o.stderr_trim())
        }
    })?;
    git_ok(&dest, &["read-tree", &format!("{}^{{tree}}", arc.sha)], 60)?;
    raw_attrs(
        &dest,
        &to_args(&["checkout-index", "-a", "-f"]),
        None,
        &empty_tree,
        None,
    )?;
    write_raw(&dest)?;
    git_ok(
        &dest,
        &["read-tree", &format!("{index_commit}^{{tree}}")],
        60,
    )?;
    let _ = git(&dest, &["update-index", "-q", "--refresh"], 30);
    let skipped_untracked = meta
        .get("skipped_untracked")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(RestoreResult {
        path: dest.display().to_string(),
        branch,
        detached,
        head,
        ref_name: arc.ref_name,
        skipped_untracked,
    })
}

// ---------------------------------------------------------------- sweep

fn load_sweep_settings(home: &ProfileHome) -> SweepSettings {
    let mut settings = SweepSettings::default();
    let Ok(cfg) = config::load(home, false) else {
        return settings;
    };
    let Ok(cfg) = serde_json::to_value(&cfg) else {
        return settings;
    };
    let Some(section) = cfg.get("worktrees") else {
        return settings;
    };
    let parse_num = |key: &str, default: f64| -> f64 {
        match section.get(key) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(default).max(0.0),
            Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default).max(0.0),
            _ => default,
        }
    };
    match section.get("archive_dirty") {
        Some(Value::Bool(b)) => settings.archive_dirty = *b,
        Some(Value::String(s)) => settings.archive_dirty = !s.trim().is_empty(),
        Some(Value::Number(n)) => settings.archive_dirty = n.as_f64().unwrap_or(0.0) != 0.0,
        _ => {}
    }
    settings.archive_max_file_mb = parse_num("archive_max_file_mb", 50.0);
    settings.archive_retention_days = parse_num("archive_retention_days", 30.0);
    settings.max_total_gb = parse_num("max_total_gb", 0.0);
    settings
}

fn file_mtime_secs(path: &Path) -> Option<f64> {
    let meta = fs::symlink_metadata(path).ok()?;
    let time = meta.modified().ok()?;
    Some(
        time.duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    )
}

fn last_activity(wt: &Path, now: f64) -> f64 {
    let Some(dir) = git_dir(wt).ok() else {
        return now;
    };
    let mut candidates = vec![dir.join("HEAD"), dir.join("logs").join("HEAD")];
    if let Ok(out) = git_core(
        wt,
        &to_args(&[
            "status",
            "--porcelain",
            "-z",
            "-uall",
            "--no-renames",
        ]),
        30,
        None,
        None,
        false,
        false,
    ) {
        if out.code == 0 {
            let text = out.stdout_str();
            for record in text.split('\0') {
                if record.is_empty() {
                    continue;
                }
                let path = if record.len() > 3 && record.as_bytes()[2] == b' ' {
                    &record[3..]
                } else {
                    record
                };
                let mut direct = wt.join(path);
                if direct.is_dir() {
                    continue;
                }
                let mut parent = direct.parent().map(Path::to_path_buf);
                while let Some(current) = parent {
                    if !current.exists() || current == wt {
                        if current == wt {
                            break;
                        }
                        parent = current.parent().map(Path::to_path_buf);
                        continue;
                    }
                    direct = current;
                    break;
                }
                candidates.push(direct);
            }
        }
    }
    let mut newest = 0.0f64;
    for cand in candidates {
        if let Some(m) = file_mtime_secs(&cand) {
            if m > newest {
                newest = m;
            }
        }
    }
    if newest <= 0.0 {
        now
    } else {
        newest
    }
}

fn classify_candidate(
    repo_root: &Path,
    wt: &Path,
    remote_heads: Option<&HashMap<String, String>>,
) -> (String, Option<String>, bool) {
    let (tracked_dirty, _) = dirty_split(wt);
    if tracked_dirty {
        return ("dirty".to_owned(), None, false);
    }
    if worktree_has_unpushed_commits(wt) && !commits_all_merged_upstream(wt) {
        if !branch_pushed_exact(wt, remote_heads) {
            return ("unpushed".to_owned(), None, false);
        }
        let keep_branch = true;
        let lock = worktree_lock_state(repo_root, wt).map(str::to_owned);
        return (
            "pushed".to_owned(),
            lock,
            keep_branch,
        );
    }
    let lock = worktree_lock_state(repo_root, wt).map(str::to_owned);
    let keep_branch = worktree_has_unpushed_commits(wt) || branch_pushed_exact(wt, remote_heads);
    let verdict = if keep_branch { "merged-pushed" } else { "merged" };
    (verdict.to_owned(), lock, keep_branch)
}

fn plan_survivor_action(
    repo_root: &Path,
    wt: &Path,
    verdict: &str,
    what: &str,
    tier_hours: f64,
    now: f64,
    settings: &SweepSettings,
) -> (String, String, Option<f64>) {
    if worktree_lock_state(repo_root, wt) == Some("live") {
        return ("skip-live-lock".to_owned(), "lock owner still running".to_owned(), None);
    }
    let active = last_activity(wt, now);
    let cutoff = now - tier_hours * 3600.0;
    if active > cutoff {
        let h = (now - active) / 3600.0;
        return (
            "skip-young".to_owned(),
            format!("{what}; last activity {h:.1}h ago"),
            Some(((now - active) / 3600.0 * 10.0).round() / 10.0),
        );
    }
    if !settings.archive_dirty {
        return (
            format!("keep-{verdict}"),
            what.to_owned(),
            None,
        );
    }
    if let Some((action, reason)) = archive_preflight(wt, settings.archive_max_file_mb) {
        return (action, reason, None);
    }
    ("archive-remove".to_owned(), what.to_owned(), None)
}

fn plan_sweep(
    repo_root: &Path,
    settings: &SweepSettings,
    older_than_days: Option<f64>,
    now: f64,
) -> Vec<Decision> {
    let worktrees = repo_root.join(".worktrees");
    let Ok(read_dir) = fs::read_dir(&worktrees) else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    entries.sort();
    let remote_heads = fetch_remote_branch_heads(repo_root);
    let mut candidates: Vec<(String, PathBuf, f64, f64, bool)> = Vec::new();
    let mut decisions: Vec<Decision> = Vec::new();
    for path in entries {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(mtime) = file_mtime_secs(&path) else {
            continue;
        };
        let age_hours = ((now - mtime) / 3600.0 * 10.0).round() / 10.0;
        let tier = prune_tier_hours(&name, MAX_AGE_HOURS);
        if is_kanban(&name) {
            decisions.push(Decision {
                name,
                path: path.display().to_string(),
                action: "skip-kanban".to_owned(),
                reason: "owned by kanban gc".to_owned(),
                age_hours,
                branch: None,
                mtime: 0.0,
                force: false,
                verdict: String::new(),
                lock_state: None,
                size_mb: None,
                tier_hours: 0.0,
                planned_at: 0.0,
            });
            continue;
        }
        if mtime > now - tier * 3600.0 {
            decisions.push(Decision {
                name,
                path: path.display().to_string(),
                action: "skip-young".to_owned(),
                reason: "younger than its age tier".to_owned(),
                age_hours,
                branch: None,
                mtime: 0.0,
                force: false,
                verdict: String::new(),
                lock_state: None,
                size_mb: None,
                tier_hours: 0.0,
                planned_at: 0.0,
            });
            continue;
        }
        let force = mtime <= now - tier * 3.0 * 3600.0;
        candidates.push((name, path, mtime, age_hours, force));
    }
    let cand_paths: Vec<String> = candidates
        .iter()
        .map(|(_, p, ..)| p.display().to_string())
        .collect();
    let live = live_process_pids(&cand_paths, &[std::process::id()]);
    let mut planned: Vec<Decision> = Vec::new();
    let classic = settings.classic_mode();
    for (name, path, mtime, age_hours, force) in candidates {
        let path_text = path.display().to_string();
        let branch = current_branch(&path);
        let (verdict, lock_state, keep_branch) =
            classify_candidate(repo_root, &path, remote_heads.as_ref());
        let action: String;
        let reason: String;
        let mut adjusted_age = None;
        let pids = live.get(&path_text);
        if let Some(pids) = pids {
            action = "skip-live-process".to_owned();
            let shown: Vec<String> = pids.iter().take(5).map(|p| p.to_string()).collect();
            reason = format!("in use by pid {}", shown.join(", "));
        } else if lock_state.as_deref() == Some("live") {
            action = "skip-live-lock".to_owned();
            reason = "lock owner still running".to_owned();
        } else if (verdict.as_str() == "dirty" || verdict.as_str() == "unpushed") && classic {
            action = format!("keep-{verdict}");
            reason = if verdict == "dirty" {
                "uncommitted changes".to_owned()
            } else {
                "unpushed commits".to_owned()
            };
        } else if verdict == "dirty" || verdict == "unpushed" {
            let what = if verdict == "dirty" {
                "uncommitted changes"
            } else {
                "unpushed commits"
            };
            let (a, r, adj) = plan_survivor_action(
                repo_root,
                &path,
                &verdict,
                what,
                prune_tier_hours(&name, MAX_AGE_HOURS),
                now,
                settings,
            );
            action = a;
            reason = r;
            adjusted_age = adj;
        } else if let Some((blocked_action, blocked_reason)) =
            removal_blocker(&path, None, false)
        {
            action = blocked_action;
            reason = blocked_reason;
        } else if keep_branch {
            action = "remove-keep-branch".to_owned();
            reason = "pushed to origin; branch kept".to_owned();
        } else {
            action = "remove".to_owned();
            reason = "clean and merged/pushed".to_owned();
        }
        let final_age = adjusted_age.unwrap_or(age_hours);
        planned.push(Decision {
            name,
            path: path_text,
            action,
            reason,
            age_hours: final_age,
            branch,
            mtime,
            force,
            verdict,
            lock_state,
            size_mb: None,
            tier_hours: prune_tier_hours(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), MAX_AGE_HOURS),
            planned_at: now,
        });
    }
    // Worktrees that are already candidates but too young for --older-than are skipped above
    // only if not yet listed; check older-than on all planned destructive actions.
    if let Some(days) = older_than_days {
        for d in planned.iter_mut() {
            if matches!(
                d.action.as_str(),
                "remove" | "remove-keep-branch" | "archive-remove"
            ) && (d.age_hours as f64) < days * 24.0
            {
                d.action = "skip-young".to_owned();
                d.reason = format!("idle {:.1}h (--older-than {})", d.age_hours, f64_g(days));
            }
        }
    }
    // max_total_gb budget.
    if settings.max_total_gb > 0.0 {
        let budget_mb = settings.max_total_gb * 1024.0;
        let mut eligible: Vec<usize> = planned
            .iter()
            .enumerate()
            .filter(|(_, d)| matches!(d.action.as_str(), "keep-dirty" | "keep-unpushed"))
            .map(|(i, _)| i)
            .collect();
        let mut total: f64 = 0.0;
        for (_, d) in planned.iter().enumerate().filter(|(_, d)| {
            matches!(d.action.as_str(), "keep-dirty" | "keep-unpushed")
        }) {
            let _ = d;
        }
        let mut sizes: HashMap<usize, f64> = HashMap::new();
        for &idx in &eligible {
            let path = PathBuf::from(&planned[idx].path);
            let mb = tree_size_mb(&path).unwrap_or(0).max(0) as f64;
            sizes.insert(idx, mb);
            total += mb;
        }
        eligible.sort_by(|a, b| {
            planned[*a]
                .mtime
                .partial_cmp(&planned[*b].mtime)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for idx in eligible {
            if total <= budget_mb {
                break;
            }
            let path = PathBuf::from(&planned[idx].path);
            let mb = sizes.get(&idx).copied().unwrap_or(0.0);
            let verdict = planned[idx].verdict.clone();
            let what = if verdict == "dirty" {
                "uncommitted changes"
            } else {
                "unpushed commits"
            };
            if let Some((a, r)) = archive_preflight(&path, settings.archive_max_file_mb) {
                planned[idx].action = a;
                planned[idx].reason = r;
            } else {
                planned[idx].action = "archive-remove".to_owned();
                planned[idx].reason = format!(
                    "{what}; over worktrees.max_total_gb={}",
                    f64_g(settings.max_total_gb)
                );
            }
            planned[idx].size_mb = Some(mb as i64);
            total -= mb;
        }
    }
    decisions.extend(planned);
    decisions
}

#[derive(Debug, Clone)]
struct ArchiveOutcome {
    ref_name: String,
    kept_branch: Option<String>,
    removed: bool,
    why_kept: Option<String>,
}

fn branch_published(repo_root: &Path, branch: &str) -> bool {
    if gout(repo_root, &["remote"], 5).map(|s| s.is_empty()).unwrap_or(true) {
        return false;
    }
    match fetch_remote_branch_heads(repo_root) {
        Some(heads) => {
            if heads.is_empty() {
                return true;
            }
            if heads.contains_key(branch) {
                return true;
            }
        }
        None => return true,
    }
    !gout(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("refs/remotes/*/{branch}"),
        ],
        10,
    )
    .map(|s| s.trim().is_empty())
    .unwrap_or(false)
}

fn archive_then_remove(
    repo_root: &Path,
    path: &Path,
    reason: &str,
    max_file_mb: f64,
    keep_branch: bool,
) -> ArchiveOutcome {
    let arc = match snapshot_worktree(repo_root, path, reason, max_file_mb) {
        Ok(a) => a,
        Err(error) => {
            return ArchiveOutcome {
                ref_name: String::new(),
                kept_branch: None,
                removed: false,
                why_kept: Some(error),
            }
        }
    };
    let skipped: Vec<String> = arc
        .meta
        .get("skipped_untracked")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.get("path").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if let Some((_, blocked)) = removal_blocker(path, Some(&skipped), true) {
        return ArchiveOutcome {
            ref_name: arc.ref_name,
            kept_branch: None,
            removed: false,
            why_kept: Some(blocked),
        };
    }
    if worktree_lock_state(repo_root, path).is_some() {
        git_quiet(repo_root, &["worktree", "unlock", &path.display().to_string()], 10);
    }
    let remove = git(
        repo_root,
        &["worktree", "remove", &path.display().to_string(), "--force"],
        60,
    );
    match remove {
        Ok(out) if out.code == 0 => {}
        Ok(out) => {
            return ArchiveOutcome {
                ref_name: arc.ref_name,
                kept_branch: None,
                removed: false,
                why_kept: Some(format!("git worktree remove failed: {}", out.stderr_trim())),
            }
        }
        Err(error) => {
            return ArchiveOutcome {
                ref_name: arc.ref_name,
                kept_branch: None,
                removed: false,
                why_kept: Some(error),
            }
        }
    }
    let branch = arc
        .meta
        .get("branch")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty())
        .map(str::to_owned);
    if let Some(branch) = branch {
        if keep_branch || PROTECTED_BRANCHES.contains(&branch.as_str()) {
            return ArchiveOutcome {
                ref_name: arc.ref_name,
                kept_branch: Some(branch),
                removed: true,
                why_kept: None,
            };
        }
        if branch_published(repo_root, &branch) {
            return ArchiveOutcome {
                ref_name: arc.ref_name,
                kept_branch: Some(branch),
                removed: true,
                why_kept: None,
            };
        }
        git_quiet(repo_root, &["branch", "-D", &branch], 15);
    }
    ArchiveOutcome {
        ref_name: arc.ref_name,
        kept_branch: None,
        removed: true,
        why_kept: None,
    }
}

fn remove_clean_worktree(repo_root: &Path, path: &Path, keep_branch: bool) -> Result<Option<String>, String> {
    if let Some((_, blocked)) = removal_blocker(path, None, false) {
        return Err(blocked);
    }
    if worktree_lock_state(repo_root, path) == Some("dead") {
        git_quiet(repo_root, &["worktree", "unlock", &path.display().to_string()], 10);
    }
    let branch = branch_show_current(path);
    let out = git(
        repo_root,
        &["worktree", "remove", &path.display().to_string(), "--force"],
        30,
    )?;
    if out.code != 0 {
        return Err(format!("git worktree remove failed: {}", out.stderr_trim()));
    }
    if !branch.is_empty() {
        if keep_branch {
            return Ok(Some(branch));
        }
        git_quiet(repo_root, &["branch", "-D", &branch], 15);
    }
    Ok(None)
}

fn execute_plan(
    repo_root: &Path,
    plan: &[Decision],
    settings: &SweepSettings,
) -> (Vec<String>, Vec<ArchiveOutcome>) {
    let mut lines = Vec::new();
    let mut outcomes = Vec::new();
    let now = now_secs();
    for d in plan {
        let path = PathBuf::from(&d.path);
        if !path.exists() {
            continue;
        }
        if is_kanban(&d.name) {
            continue;
        }
        if let Some(pids) = live_process_pids(std::slice::from_ref(&d.path), &[std::process::id()]).get(&d.path) {
            let shown: Vec<String> = pids.iter().take(5).map(|p| p.to_string()).collect();
            lines.push(format!(
                "skipped {} (in use by pid {})",
                d.name,
                shown.join(", ")
            ));
            continue;
        }
        if worktree_lock_state(repo_root, &path) == Some("live") {
            lines.push(format!("skipped {} (lock owner still running)", d.name));
            continue;
        }
        match d.action.as_str() {
            "archive-remove" => {
                let tier = prune_tier_hours(&d.name, MAX_AGE_HOURS);
                let since = d.planned_at.min(now - tier * 3600.0);
                let active = last_activity(&path, now);
                if active >= since {
                    lines.push(format!(
                        "kept {} (activity since planning)",
                        d.name
                    ));
                    continue;
                }
                let outcome = archive_then_remove(
                    repo_root,
                    &path,
                    &d.reason,
                    settings.archive_max_file_mb,
                    false,
                );
                if outcome.removed {
                    let msg = if let Some(kept_branch) = &outcome.kept_branch {
                        format!(
                            "archived + kept ({}, branch {} kept) → {}",
                            d.reason, kept_branch, outcome.ref_name
                        )
                    } else {
                        format!("archived + removed → {}", outcome.ref_name)
                    };
                    lines.push(msg);
                } else if let Some(why) = &outcome.why_kept {
                    if outcome.ref_name.is_empty() {
                        lines.push(format!("kept {} ({why})", d.name));
                    } else {
                        lines.push(format!("archived → {}, kept ({why})", outcome.ref_name));
                    }
                }
                outcomes.push(outcome);
            }
            "remove" | "remove-keep-branch" => {
                let keep_branch = d.action == "remove-keep-branch";
                match remove_clean_worktree(repo_root, &path, keep_branch) {
                    Ok(kept) => {
                        if keep_branch {
                            lines.push(format!(
                                "removed {} (branch {} kept — pushed open-PR lane)",
                                d.name,
                                kept.as_deref().unwrap_or("")
                            ));
                        } else {
                            lines.push(format!("removed {}", d.name));
                        }
                    }
                    Err(why) => {
                        lines.push(format!("kept {} ({why})", d.name));
                    }
                }
            }
            _ => {}
        }
    }
    if !plan.is_empty() {
        git_quiet(repo_root, &["worktree", "prune"], 15);
    }
    (lines, outcomes)
}

fn sweep_table(plan: &[Decision]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<40} {:>7}  {:<20} {}\n",
        "TREE", "IDLE", "DECISION", "REASON"
    ));
    let mut rows: Vec<&Decision> = plan.iter().collect();
    rows.sort_by(|a, b| (&a.action, &a.name).cmp(&(&b.action, &b.name)));
    for d in rows {
        out.push_str(&format!(
            "{:<40} {:>6.1}h  {:<20} {}\n",
            d.name.chars().take(40).collect::<String>(),
            d.age_hours,
            d.action,
            d.reason
        ));
    }
    let mut totals: HashMap<String, usize> = HashMap::new();
    for d in plan {
        *totals.entry(d.action.clone()).or_default() += 1;
    }
    let mut keys: Vec<&String> = totals.keys().collect();
    keys.sort();
    if keys.is_empty() {
        out.push_str("Sweep totals: nothing to do\n");
    } else {
        let joined = keys
            .iter()
            .map(|k| format!("{k}={}", totals[*k]))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("Sweep totals: {joined}\n"));
    }
    out
}

// ---------------------------------------------------------------- registry

fn registry_path(home: &ProfileHome) -> PathBuf {
    home.home.join("worktree_repos.json")
}

fn registered_repos(home: &ProfileHome) -> Vec<String> {
    let Ok(text) = fs::read_to_string(registry_path(home)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(repos) = value.get("repos").and_then(Value::as_array) {
        for repo in repos {
            if let Some(path) = repo.as_str() {
                if !path.is_empty() && Path::new(path).join(".git").exists() {
                    out.push(path.to_owned());
                }
            }
        }
    }
    out
}

fn record_worktree_repo(home: &ProfileHome, repo_root: &Path) {
    let repo = canonical_or_original(repo_root).display().to_string();
    let path = registry_path(home);
    let mut current = registered_repos(home);
    let mut kept: Vec<String> = Vec::new();
    for existing in current.drain(..) {
        if !kept.contains(&existing) {
            kept.push(existing);
        }
    }
    let changed = !kept.contains(&repo);
    if changed {
        kept.push(repo);
    } else {
        let raw_len = fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("repos").and_then(Value::as_array).map(Vec::len))
            .unwrap_or(kept.len());
        if raw_len == kept.len() {
            return;
        }
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body = serde_json::to_string_pretty(&json!({"version": 1, "repos": kept}))
        .unwrap_or_default();
    let _ = fs::write(path, format!("{body}\n"));
}

// ---------------------------------------------------------------- command

fn format_list_lines(
    repo_root: &Path,
    records: &[TreeRecord],
    external: &[ExternalTreeRecord],
    archives: &[Archive],
) -> String {
    let mut out = String::new();
    if !archives.is_empty() {
        out.push_str(&format!(
            "{} archived worktree(s) (restore with `hermes worktree restore <name>`):\n",
            archives.len()
        ));
        let now = now_secs();
        for arc in archives {
            let age_days = if arc.created > 0.0 {
                (now - arc.created) / 86400.0
            } else {
                0.0
            };
            let branch = arc
                .meta
                .get("branch")
                .and_then(Value::as_str)
                .unwrap_or("detached");
            let reason = arc
                .meta
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let skipped = arc
                .meta
                .get("skipped_untracked")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let extra = if skipped > 0 {
                format!(", {skipped} large untracked file(s) not captured")
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {:<40} {:>5.1}d  {}  ({reason}{extra})\n",
                arc.name, age_days, branch
            ));
        }
        out.push('\n');
    }
    if records.is_empty() && external.is_empty() {
        out.push_str("No worktrees under .worktrees/ — nothing to reclaim.\n");
        return out;
    }
    if !records.is_empty() {
        out.push_str(&format!(
            "{:<32} {:>6} {:>6} {:<13} {}\n",
            "TREE", "AGE", "SIZE", "VERDICT", "REASON"
        ));
        let mut rows: Vec<&TreeRecord> = records.iter().collect();
        rows.sort_by(|a, b| {
            (b.size_mb.unwrap_or(0))
                .cmp(&a.size_mb.unwrap_or(0))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut total_mb: i64 = 0;
        let mut reapable_mb: i64 = 0;
        for r in &rows {
            let size_mb = r.size_mb.unwrap_or(0);
            total_mb += size_mb;
            if r.verdict.starts_with("reap") {
                reapable_mb += size_mb;
            }
            out.push_str(&format!(
                "{:<32} {:>5.1}d {:>6} {:<13} {}\n",
                r.name.chars().take(32).collect::<String>(),
                r.age_days,
                fmt_size_mb(r.size_mb),
                r.verdict,
                r.reason
            ));
        }
        out.push_str(&format!(
            "\n{} tree(s), {} total — {} reclaimable now via `hermes worktree prune`.\n",
            rows.len(),
            fmt_size_mb(Some(total_mb)),
            fmt_size_mb(Some(reapable_mb))
        ));
    }
    if !external.is_empty() {
        out.push_str(&format!(
            "\n{} externally-registered worktree(s) (never touched by prune):\n",
            external.len()
        ));
        for ext in external {
            let state = if ext.missing {
                "MISSING"
            } else if ext.locked {
                "locked"
            } else {
                "ok"
            };
            let branch = if ext.branch.is_empty() {
                "?"
            } else {
                ext.branch.as_str()
            };
            out.push_str(&format!("  {}  [{branch}]  {state}\n", ext.path));
        }
        if external.iter().any(|e| e.missing && !e.locked) {
            out.push_str("  Stale registrations (MISSING) are cleaned by `hermes worktree prune` (metadata only).\n");
        }
    }
    let deletable = audit_branches(repo_root)
        .into_iter()
        .filter(|b| b.verdict == "delete")
        .count();
    if deletable > 0 {
        out.push_str(&format!(
            "{deletable} local branch(es) fully merged/patch-equivalent upstream would also be deleted.\n"
        ));
    }
    out
}

pub fn worktree_command(
    home: &ProfileHome,
    args: WorktreeArgs,
) -> Result<String, AppError> {
    let action = args.worktree_action.clone().unwrap_or_else(|| "list".to_owned());
    let valid_actions = ["list", "ls", "audit", "prune", "restore"];
    if !valid_actions.contains(&action.as_str()) {
        return Err(AppError::OracleFailure(format!(
            "Unknown worktree action: {action}"
        )));
    }
    let repo_arg = args.repo.clone();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let discover = || -> Option<PathBuf> {
        if let Some(repo) = &repo_arg {
            let p = PathBuf::from(repo);
            let abs = if p.is_absolute() {
                p
            } else {
                cwd.join(p)
            };
            if abs.exists() {
                Some(canonical_or_original(&abs))
            } else {
                None
            }
        } else {
            let out = git(&cwd, &["rev-parse", "--show-toplevel"], 5).ok()?;
            if out.code != 0 {
                return None;
            }
            let s = out.stdout_trim();
            if s.is_empty() {
                None
            } else {
                Some(canonical_or_original(Path::new(&s)))
            }
        }
    };
    if args.emergency && args.branches_only {
        return Err(AppError::OracleFailure(
            "--branches-only leaves worktrees alone and --emergency removes them; nothing was done. Run `hermes worktree prune --emergency` or `hermes worktree prune --branches-only`.".to_owned(),
        ));
    }
    if args.emergency {
        let discovered = discover();
        let mut real_repos: Vec<PathBuf> = Vec::new();
        if let Some(root) = discovered {
            real_repos.push(root);
        }
        for repo in registered_repos(home) {
            let real = canonical_or_original(Path::new(&repo));
            if !real_repos.contains(&real) {
                real_repos.push(real);
            }
        }
        if real_repos.is_empty() {
            return Err(AppError::OracleFailure(
                "No git repository here and none with Hermes worktrees on record (or pass --repo <path>)."
                    .to_owned(),
            ));
        }
        let mut out = String::new();
        for repo in &real_repos {
            let lines = reclaim_dependencies(repo, args.dry_run);
            out.push_str(&format!(
                "{}: reinstallable dependency folders of idle worktrees\n",
                repo.display()
            ));
            if lines.is_empty() {
                out.push_str("  nothing to delete\n");
            } else {
                for line in lines {
                    out.push_str(&format!("  {line}\n"));
                }
            }
        }
        for repo in &real_repos {
            let mut prune_args = args.clone();
            prune_args.emergency = false;
            prune_args.trees_only = true;
            prune_args.branches_only = false;
            prune_args.json = false;
            prune_args.worktree_action = Some("prune".to_owned());
            prune_args.repo = Some(repo.display().to_string());
            let text = worktree_command(home, prune_args)?;
            out.push('\n');
            out.push_str(&format!("{}: idle worktrees\n", repo.display()));
            out.push_str(&text);
        }
        return Ok(out);
    }
    let repo_root = match discover() {
        Some(p) => p,
        None => {
            if action == "list" || action == "prune" || action == "restore" {
                return Err(AppError::OracleFailure(
                    "Not inside a git repository (or pass --repo <path>).".to_owned(),
                ));
            }
            return Err(AppError::OracleFailure(
                "Not inside a git repository (or pass --repo <path>).".to_owned(),
            ));
        }
    };
    let older_than_days: Option<f64> = match &args.older_than {
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(v) if v >= 0.0 && v.is_finite() => Some(v),
            _ if raw.trim().parse::<f64>().map(|v| v < 0.0).unwrap_or(false) => {
                return Err(AppError::OracleFailure(
                    "--older-than must be a non-negative number of days.".to_owned(),
                ));
            }
            _ => {
                return Err(AppError::OracleFailure(
                    "--older-than must be a non-negative number of days.".to_owned(),
                ));
            }
        },
        None => None,
    };
    if action == "restore" {
        let Some(name) = args.name.clone() else {
            return Err(AppError::OracleFailure(
                "Usage: hermes worktree restore <name> [--path DIR]".to_owned(),
            ));
        };
        match restore_archive(&repo_root, &name, args.path.as_deref()) {
            Ok(result) => {
                record_worktree_repo(home, &repo_root);
                let mut out = format!("✓ Restored {} → {}\n", result.ref_name, result.path);
                if result.detached {
                    out.push_str(&format!(
                        "  Detached at {} (branch {} moved or is checked out elsewhere); create a branch with `git switch -c <name>`.\n",
                        result.head.chars().take(12).collect::<String>(),
                        result.branch.as_deref().unwrap_or("-")
                    ));
                } else {
                    out.push_str(&format!(
                        "  Branch: {}\n",
                        result.branch.as_deref().unwrap_or("-")
                    ));
                }
                for skipped in result.skipped_untracked {
                    let path = skipped
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let bytes = skipped
                        .get("bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    out.push_str(&format!(
                        "  Not captured (over the size cap): {path} ({} MB)\n",
                        bytes / 1_048_576
                    ));
                }
                return Ok(out);
            }
            Err(error) => {
                return Err(AppError::OracleFailure(format!("✗ {error}")));
            }
        }
    }
    let settings = load_sweep_settings(home);
    if action == "list" || action == "ls" || action == "audit" {
        let with_sizes = true;
        let records = audit_worktrees(&repo_root, with_sizes, older_than_days);
        let external = audit_external_trees(&repo_root);
        let archives = list_archives(&repo_root);
        if args.json {
            let body = json!({
                "repo": repo_root.display().to_string(),
                "trees": records,
                "external_trees": external,
                "branches": audit_branches(&repo_root),
                "archives": archives,
            });
            let text = serde_json::to_string_pretty(&body)
                .map_err(|e| AppError::OracleFailure(e.to_string()))?;
            return Ok(format!("{text}\n"));
        }
        return Ok(format_list_lines(&repo_root, &records, &external, &archives));
    }
    // prune
    let dry_run = args.dry_run;
    if args.trees_only && args.branches_only {
        // both is the default full prune; leave alone
    }
    let mut out = String::new();
    let mut actions: Vec<String> = Vec::new();
    let mut sweep_decisions: Vec<Decision> = Vec::new();
    let mut preserved: Vec<Value> = Vec::new();
    if !args.branches_only {
        let plan = if dry_run {
            plan_sweep(&repo_root, &settings, older_than_days, now_secs())
        } else {
            plan_sweep(&repo_root, &settings, older_than_days, now_secs())
        };
        sweep_decisions = plan.clone();
        let archived_outcomes;
        if dry_run || settings.classic_mode() {
            archived_outcomes = Vec::new();
        } else {
            let (saved_lines, outcomes) = execute_plan(&repo_root, &plan, &settings);
            archived_outcomes = outcomes;
            for line in saved_lines {
                actions.push(line);
            }
            if settings.archive_retention_days > 0.0 {
                for expired in prune_expired_archives(&repo_root, settings.archive_retention_days) {
                    actions.push(format!("deleted expired archive {expired}"));
                }
            }
        }
        let _ = archived_outcomes;
        if !args.json {
            out.push_str(&sweep_table(&plan));
            out.push('\n');
        }
        actions.extend(prune_missing_registrations(&repo_root, dry_run));
        let plan_paths: HashSet<String> = plan
            .iter()
            .filter(|d| d.action != "skip-young")
            .map(|d| d.path.clone())
            .collect();
        let live = live_process_pids(
            &audit_worktrees(&repo_root, false, older_than_days)
                .iter()
                .map(|t| t.path.clone())
                .collect::<Vec<_>>(),
            &[std::process::id()],
        );
        let records: Vec<TreeRecord> = audit_worktrees(&repo_root, false, older_than_days)
            .into_iter()
            .filter(|r| !plan_paths.contains(&r.path) && !live.contains_key(&r.path))
            .collect();
        for r in &records {
            if r.verdict == "keep"
                && !r.reason.contains("kanban")
                && !r.reason.contains("in use")
            {
                preserved.push(json!({"name": r.name, "reason": r.reason}));
            }
        }
        actions.extend(reclaim_worktrees(
            &repo_root,
            &home.home,
            dry_run,
            &records,
        ));
        if !preserved.is_empty() && !args.json {
            out.push_str(&format!(
                "Preserved {} tree(s) with real work:\n",
                preserved.len()
            ));
            for r in &records {
                if r.verdict == "keep"
                    && !r.reason.contains("kanban")
                    && !r.reason.contains("in use")
                {
                    out.push_str(&format!("  {}: {}\n", r.name, r.reason));
                }
            }
        }
    }
    if !args.trees_only {
        let branch_records = audit_branches(&repo_root);
        actions.extend(reclaim_branches(&repo_root, dry_run, &branch_records));
    }
    if args.json {
        let sweep_value: Vec<Value> = sweep_decisions
            .iter()
            .map(|d| {
                let mut v = serde_json::to_value(d).unwrap_or(Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("branch");
                    obj.remove("lock_state");
                    obj.remove("size_mb");
                    obj.remove("mtime");
                    obj.remove("force");
                    obj.remove("verdict");
                    obj.remove("tier_hours");
                    obj.remove("planned_at");
                }
                v
            })
            .collect();
        let body = json!({
            "repo": repo_root.display().to_string(),
            "dry_run": dry_run,
            "actions": actions,
            "preserved": preserved,
            "sweep": sweep_value,
        });
        let text = serde_json::to_string_pretty(&body)
            .map_err(|e| AppError::OracleFailure(e.to_string()))?;
        return Ok(format!("{text}\n"));
    }
    if !actions.is_empty() {
        out.push_str(
            "Attended reclaim (`hermes worktree prune` only; the automatic sweep is the table above):\n",
        );
        for line in &actions {
            out.push_str(&format!("  {line}\n"));
        }
        out.push_str(&format!(
            "{} action(s) {}.\n",
            actions.len(),
            if dry_run { "planned" } else { "done" }
        ));
    } else {
        out.push_str("Nothing to reclaim — all trees/branches carry real work or are in use.\n");
    }
    Ok(out)
}




