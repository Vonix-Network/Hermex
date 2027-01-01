//! `/api/git/*` thin parity routes: coding-rail status, review pane, ship flow,
//! worktrees and branch switching. Mirrors the oracle `web_git.py` + router shapes
//! by shelling out to system `git` (and `gh` for GitHub operations).

use crate::home::ProfileHome;
use crate::web_fs::{fs_path, is_sensitive_local, resolve_lexical};
use crate::web_server::{method_not_allowed, Request, Response};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const GH_TIMEOUT: Duration = Duration::from_secs(30);
const STATUS_CACHE_TTL: Duration = Duration::from_secs(3);
const STATUS_CACHE_MAX: usize = 32;
const GH_ERR_TAIL_CHARS: usize = 400;
const UNTRACKED_LINE_MAX_BYTES: u64 = 1024 * 1024;
const UNTRACKED_SCAN_CAP: usize = 500;
const COMMIT_CONTEXT_DIFF_MAX_CHARS: usize = 120_000;
const COMMIT_CONTEXT_UNTRACKED_MAX: usize = 80;
const PR_QUERY_BRANCH_CHUNK: usize = 50;
const PR_QUERY_BRANCH_CAP: usize = 300;
const GH_AUTH_TTL: Duration = Duration::from_secs(300);

static GH_AUTH_CACHE: Mutex<Option<(Instant, Value)>> = Mutex::new(None);
static STATUS_CACHE: Mutex<Vec<(PathBuf, Instant, Value)>> = Mutex::new(Vec::new());

fn invalidate_status_cache() {
    if let Ok(mut cache) = STATUS_CACHE.lock() {
        cache.clear();
    }
}

fn detail_error(status: u16, detail: impl Into<Value>) -> Response {
    Response::json(status, &json!({"detail": detail.into()}))
}

fn noninteractive_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    let set = |env: &mut Vec<(String, String)>, k: &str, v: &str| {
        if let Some(entry) = env.iter_mut().find(|(key, _)| key == k) {
            entry.1 = v.to_owned();
        } else {
            env.push((k.to_owned(), v.to_owned()));
        }
    };
    set(&mut env, "GIT_TERMINAL_PROMPT", "0");
    set(&mut env, "GCM_INTERACTIVE", "never");
    set(&mut env, "GIT_ASKPASS", "true");
    set(&mut env, "SSH_ASKPASS", "true");
    set(&mut env, "SSH_ASKPASS_REQUIRE", "force");
    set(&mut env, "GIT_OPTIONAL_LOCKS", "0");
    set(&mut env, "GH_PROMPT_DISABLED", "1");
    env
}

fn drain_pipe<R: Read + Send + 'static>(mut pipe: R) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = pipe.read_to_end(&mut buffer);
        let _ = sender.send(buffer);
    });
    receiver
}

/// Wait for a child while reader threads drain stdout/stderr concurrently. Reading only after
/// `try_wait` succeeds deadlocks any program that writes more than the OS pipe buffer (git diff /
/// status on large repos) until the timeout fires.
fn wait_with_drained_pipes(mut child: Child, timeout: Duration) -> Option<(i32, String, String)> {
    let stdout = child.stdout.take().map(drain_pipe);
    let stderr = child.stderr.take().map(drain_pipe);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    };
    let remaining = timeout
        .saturating_sub(started.elapsed())
        .max(Duration::from_millis(100));
    let out = stdout
        .and_then(|rx| rx.recv_timeout(remaining).ok())
        .unwrap_or_default();
    let err = stderr
        .and_then(|rx| rx.recv_timeout(remaining).ok())
        .unwrap_or_default();
    Some((
        status.code().unwrap_or(1),
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    ))
}

fn run_program(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Option<(i32, String, String)> {
    let child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(noninteractive_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    wait_with_drained_pipes(child, timeout)
}

fn git_in(cwd: &Path, args: &[String], write: bool, timeout: Duration) -> (i32, String, String) {
    let mut argv: Vec<String> = vec!["--no-optional-locks".to_owned()];
    if !write {
        // read calls keep --no-optional-locks; write calls omit it
        argv.clear();
    }
    argv.extend(args.iter().cloned());
    match run_program("git", &argv, cwd, timeout) {
        Some(result) => result,
        None => (1, String::new(), "git invocation failed".to_owned()),
    }
}

fn git_read(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    git_in(cwd, &owned, false, GIT_TIMEOUT)
}

fn git_write(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    git_in(cwd, &owned, true, GIT_TIMEOUT)
}

fn git_out(cwd: &Path, args: &[&str]) -> String {
    let (code, out, _) = git_read(cwd, args);
    if code == 0 {
        out
    } else {
        String::new()
    }
}

fn git_line(cwd: &Path, args: &[&str]) -> String {
    git_out(cwd, args).trim().to_owned()
}

fn git_write_line(cwd: &Path, args: &[&str]) -> String {
    let (code, out, _) = git_write(cwd, args);
    if code == 0 {
        out.trim().to_owned()
    } else {
        String::new()
    }
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let (code, _, err) = git_write(cwd, args);
    if code != 0 {
        let msg = err.trim();
        Err(if msg.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            msg.to_owned()
        })
    } else {
        Ok(())
    }
}

fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

fn status_z(cwd: &Path, extra: &[&str], write: bool) -> (i32, String) {
    let mut args: Vec<&str> = vec!["status", "--porcelain=v2"];
    args.extend_from_slice(extra);
    args.push("-z");
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let (code, raw, _) = git_in(cwd, &owned, write, GIT_TIMEOUT);
    (code, raw)
}

fn origin_head(cwd: &Path) -> String {
    git_line(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
}

fn ref_exists(cwd: &Path, reference: &str, write: bool) -> bool {
    let owned: Vec<String> = ["rev-parse", "--verify", "--quiet", reference]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    git_in(cwd, &owned, write, GIT_TIMEOUT).0 == 0
}

fn resolve_rename_path(raw: &str) -> String {
    let path = raw.trim();
    if !path.contains(" => ") {
        return path.to_owned();
    }
    if let Some((head, tail)) = path.split_once('{') {
        if let Some((inner, suffix)) = tail.split_once('}') {
            if let Some((_, to)) = inner.split_once(" => ") {
                return format!("{head}{to}{suffix}").replace("//", "/");
            }
        }
    }
    path.rsplit(" => ").next().unwrap_or(path).trim().to_owned()
}

fn parse_u(s: &str) -> i64 {
    s.trim().parse::<i64>().unwrap_or(0)
}

fn numstat(cwd: &Path, args: &[&str]) -> HashMap<String, (i64, i64)> {
    let mut full: Vec<&str> = vec!["diff", "--numstat"];
    full.extend_from_slice(args);
    let mut counts = HashMap::new();
    for line in git_out(cwd, &full).lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 {
            let added = if parts[0] == "-" {
                0
            } else {
                parse_u(parts[0])
            };
            let removed = if parts[1] == "-" {
                0
            } else {
                parse_u(parts[1])
            };
            counts.insert(resolve_rename_path(parts[2]), (added, removed));
        }
    }
    counts
}

fn untracked_insertions(cwd: &Path, rel: &str) -> i64 {
    let target = cwd.join(rel);
    let Ok(meta) = fs::metadata(&target) else {
        return 0;
    };
    if !meta.is_file() || meta.len() > UNTRACKED_LINE_MAX_BYTES {
        return 0;
    }
    let Ok(data) = fs::read(&target) else {
        return 0;
    };
    if data.contains(&0u8) {
        return 0;
    }
    let lines = data.iter().filter(|&&b| b == b'\n').count() as i64;
    if !data.is_empty() && !data.ends_with(b"\n") {
        lines + 1
    } else {
        lines
    }
}

fn revision_arg(reference: &str) -> Result<String, String> {
    if reference.starts_with('-') {
        return Err(format!("Invalid revision: {reference}"));
    }
    Ok(reference.to_owned())
}

fn branch_base(cwd: &Path) -> Option<String> {
    let head = git_line(cwd, &["rev-parse", "--abbrev-ref", "origin/HEAD"]);
    let mut candidates: Vec<String> = Vec::new();
    if !head.is_empty() {
        candidates.push(head);
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        candidates.push(candidate.to_owned());
    }
    for candidate in candidates {
        let base = git_line(cwd, &["merge-base", "HEAD", &candidate]);
        if !base.is_empty() {
            return Some(base);
        }
    }
    None
}

fn default_branch_name(cwd: &Path) -> Option<String> {
    let head = git_line(cwd, &["rev-parse", "--abbrev-ref", "origin/HEAD"]);
    if !head.is_empty() && head != "origin/HEAD" {
        return head.split('/').next_back().map(str::to_owned);
    }
    for reference in [
        "refs/heads/main",
        "refs/heads/master",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ] {
        if ref_exists(cwd, reference, false) {
            return reference.split('/').next_back().map(str::to_owned);
        }
    }
    None
}

#[derive(Debug, Clone)]
struct Entry {
    tag: String,
    xy: String,
    path: String,
}

fn walk_entries(raw: &str) -> Vec<Entry> {
    let records: Vec<&str> = raw.split('\0').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < records.len() {
        let rec = records[i];
        let tag = rec
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_default();
        if tag == "?" {
            if rec.len() >= 2 {
                out.push(Entry {
                    tag,
                    xy: "??".to_owned(),
                    path: rec[2..].to_owned(),
                });
            }
        } else if tag == "u" {
            let parts: Vec<&str> = rec.splitn(11, ' ').collect();
            if parts.len() >= 2 {
                out.push(Entry {
                    tag,
                    xy: parts[1].to_owned(),
                    path: parts.last().copied().unwrap_or("").to_owned(),
                });
            }
        } else if tag == "1" || tag == "2" {
            let parts: Vec<&str> = if tag == "1" {
                rec.splitn(9, ' ').collect()
            } else {
                rec.splitn(10, ' ').collect()
            };
            if parts.len() >= 2 {
                let path = parts.last().copied().unwrap_or("").to_owned();
                out.push(Entry {
                    tag: tag.clone(),
                    xy: parts[1].to_owned(),
                    path: resolve_rename_path(&path),
                });
            }
            if tag == "2" {
                i += 1;
            }
        }
        i += 1;
    }
    out
}

fn entry_staged(entry: &Entry) -> bool {
    (entry.tag == "1" || entry.tag == "2")
        && entry
            .xy
            .chars()
            .next()
            .map(|c| c != '.' && c != '?')
            .unwrap_or(false)
}

fn classify(entry: &Entry) -> Value {
    let y = entry.xy.chars().nth(1).unwrap_or('.');
    let unstaged =
        entry.tag == "?" || ((entry.tag == "1" || entry.tag == "2") && y != '.' && y != '?');
    json!({
        "path": entry.path,
        "staged": entry_staged(entry),
        "unstaged": unstaged,
        "untracked": entry.tag == "?",
        "conflicted": entry.tag == "u",
    })
}

fn status_letter(entry: &Entry) -> String {
    if entry.tag == "?" || entry.tag == "u" {
        return entry.tag.to_uppercase();
    }
    let mut chars = entry.xy.chars();
    let x = chars.next().unwrap_or('.');
    let y = chars.next().unwrap_or('.');
    let code = if x != '.' {
        x
    } else if y != '.' {
        y
    } else {
        'M'
    };
    code.to_ascii_uppercase().to_string()
}

fn repo_status_cached(cwd: &Path) -> Option<Value> {
    let key = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let now = Instant::now();
    if let Ok(mut cache) = STATUS_CACHE.lock() {
        cache.retain(|(_, at, _)| now.saturating_duration_since(*at) < STATUS_CACHE_TTL);
        if let Some((_, _, value)) = cache.iter().find(|(path, _, _)| *path == key) {
            return Some(value.clone());
        }
    }
    let value = repo_status(cwd)?;
    if let Ok(mut cache) = STATUS_CACHE.lock() {
        cache.retain(|(path, _, _)| *path != key);
        cache.push((key, Instant::now(), value.clone()));
        if cache.len() > STATUS_CACHE_MAX {
            let excess = cache.len() - STATUS_CACHE_MAX;
            cache.drain(0..excess);
        }
    }
    Some(value)
}

fn repo_status(cwd: &Path) -> Option<Value> {
    if !is_dir(cwd) {
        return None;
    }
    let (code, raw) = status_z(cwd, &["--branch"], false);
    if code != 0 {
        return None;
    }
    let mut branch: Option<String> = None;
    let mut detached = false;
    let mut ahead = 0i64;
    let mut behind = 0i64;
    for rec in raw.split('\0') {
        if let Some(head) = rec.strip_prefix("# branch.head ") {
            detached = head == "(detached)";
            branch = if detached {
                None
            } else {
                Some(head.to_owned())
            };
        } else if let Some(rest) = rec.strip_prefix("# branch.ab ") {
            for tok in rest.split_whitespace() {
                if let Some(v) = tok.strip_prefix('+') {
                    ahead = parse_u(v);
                }
                if let Some(v) = tok.strip_prefix('-') {
                    behind = parse_u(v);
                }
            }
        }
    }
    let entries = walk_entries(&raw);
    let mut files: Vec<Value> = entries.iter().map(classify).collect();
    let counts = numstat(cwd, &["HEAD"]);
    let mut added: i64 = counts.values().map(|(a, _)| *a).sum();
    let removed: i64 = counts.values().map(|(_, r)| *r).sum();
    for file in files.iter().take(UNTRACKED_SCAN_CAP) {
        if file["untracked"].as_bool().unwrap_or(false) {
            if let Some(path) = file["path"].as_str() {
                added += untracked_insertions(cwd, path);
            }
        }
    }
    let staged = entries
        .iter()
        .filter(|e| classify(e)["staged"].as_bool().unwrap_or(false))
        .count();
    let unstaged = entries
        .iter()
        .filter(|e| classify(e)["unstaged"].as_bool().unwrap_or(false))
        .count();
    let untracked = entries.iter().filter(|e| e.tag == "?").count();
    let conflicted = entries.iter().filter(|e| e.tag == "u").count();
    let changed = entries.len();
    files.truncate(200);
    Some(json!({
        "branch": branch,
        "defaultBranch": default_branch_name(cwd),
        "detached": detached,
        "ahead": ahead,
        "behind": behind,
        "staged": staged,
        "unstaged": unstaged,
        "untracked": untracked,
        "conflicted": conflicted,
        "changed": changed,
        "added": added,
        "removed": removed,
        "files": files,
    }))
}

fn review_result(cwd: &Path, mut files: Vec<Map<String, Value>>, base: Option<String>) -> Value {
    files.sort_by(|a, b| {
        a.get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("path").and_then(Value::as_str).unwrap_or(""))
    });
    for file in files.iter_mut() {
        let is_untracked = file.get("status").and_then(Value::as_str) == Some("?");
        let added = file.get("added").and_then(Value::as_i64).unwrap_or(0);
        let removed = file.get("removed").and_then(Value::as_i64).unwrap_or(0);
        if is_untracked && added == 0 && removed == 0 {
            if let Some(path) = file.get("path").and_then(Value::as_str).map(str::to_owned) {
                file.insert("added".to_owned(), json!(untracked_insertions(cwd, &path)));
            }
        }
    }
    json!({"files": files.into_iter().map(Value::Object).collect::<Vec<_>>(), "base": base})
}

fn review_list(cwd: &Path, scope: &str, base_ref: Option<&str>) -> Value {
    if !is_dir(cwd) {
        return json!({"files": [], "base": null});
    }
    let mut files: Vec<Map<String, Value>> = Vec::new();
    if scope == "branch" || scope == "lastTurn" {
        let base = if scope == "branch" {
            branch_base(cwd)
        } else {
            match base_ref {
                Some(reference) => match revision_arg(reference) {
                    Ok(v) => Some(v),
                    Err(_) => return json!({"files": [], "base": null}),
                },
                None => None,
            }
        };
        let Some(base) = base else {
            return json!({"files": [], "base": null});
        };
        let rng = if scope == "branch" {
            format!("{base}...HEAD")
        } else {
            base.clone()
        };
        let counts = numstat(cwd, &["--end-of-options", rng.as_str(), "--"]);
        let mut seen: HashSet<String> = HashSet::new();
        for (path, (a, r)) in counts {
            seen.insert(path.clone());
            let mut map = Map::new();
            map.insert("path".to_owned(), json!(path));
            map.insert("added".to_owned(), json!(a));
            map.insert("removed".to_owned(), json!(r));
            map.insert("status".to_owned(), json!("M"));
            map.insert("staged".to_owned(), json!(false));
            files.push(map);
        }
        if scope == "lastTurn" {
            let (_, raw) = status_z(cwd, &[], false);
            for entry in walk_entries(&raw) {
                if entry.tag == "?" && !seen.contains(&entry.path) {
                    let mut map = Map::new();
                    map.insert("path".to_owned(), json!(entry.path));
                    map.insert("added".to_owned(), json!(0));
                    map.insert("removed".to_owned(), json!(0));
                    map.insert("status".to_owned(), json!("?"));
                    map.insert("staged".to_owned(), json!(false));
                    files.push(map);
                }
            }
        }
        return review_result(cwd, files, Some(base));
    }
    let (code, raw) = status_z(cwd, &[], false);
    if code != 0 {
        return json!({"files": [], "base": null});
    }
    let staged = numstat(cwd, &["--cached"]);
    let unstaged = numstat(cwd, &[]);
    for entry in walk_entries(&raw) {
        let (sa, sr) = staged.get(&entry.path).copied().unwrap_or((0, 0));
        let (ua, ur) = unstaged.get(&entry.path).copied().unwrap_or((0, 0));
        let mut map = Map::new();
        map.insert("path".to_owned(), json!(entry.path));
        map.insert("added".to_owned(), json!(sa + ua));
        map.insert("removed".to_owned(), json!(sr + ur));
        map.insert("status".to_owned(), json!(status_letter(&entry)));
        map.insert("staged".to_owned(), json!(entry_staged(&entry)));
        files.push(map);
    }
    review_result(cwd, files, None)
}

fn all_add_diff(cwd: &Path, file_path: &str) -> String {
    if !cwd.join(file_path).is_file() {
        return String::new();
    }
    let devnull = if cfg!(windows) { "NUL" } else { "/dev/null" };
    git_read(cwd, &["diff", "--no-index", "--", devnull, file_path]).1
}

fn single_file_diff(cwd: &Path, args: &[&str], file_path: &str) -> Result<String, String> {
    let literal = format!(":(literal){file_path}");
    let mut name_args: Vec<&str> = vec!["diff", "--no-renames", "--name-only", "-z"];
    name_args.extend_from_slice(args);
    name_args.extend_from_slice(&["--", &literal]);
    let names = git_out(cwd, &name_args);
    if names.is_empty() {
        return Ok(String::new());
    }
    let root_line = git_line(cwd, &["rev-parse", "--show-toplevel"]);
    let root = resolve_lexical(Path::new(&root_line));
    let target = resolve_lexical(&cwd.join(file_path));
    for name in names.split('\0').filter(|n| !n.is_empty()) {
        if resolve_lexical(&root.join(name)) != target {
            return Err("Expected a single file, not a directory".to_owned());
        }
    }
    let mut diff_args: Vec<&str> = vec!["diff", "--no-renames"];
    diff_args.extend_from_slice(args);
    diff_args.extend_from_slice(&["--", &literal]);
    Ok(git_out(cwd, &diff_args))
}

fn review_diff(
    cwd: &Path,
    file_path: &str,
    scope: &str,
    base_ref: Option<&str>,
    staged: bool,
) -> Result<String, String> {
    if !is_dir(cwd) {
        return Ok(String::new());
    }
    if scope == "branch" {
        return match branch_base(cwd) {
            Some(base) => single_file_diff(
                cwd,
                &["--end-of-options", &format!("{base}...HEAD")],
                file_path,
            ),
            None => Ok(String::new()),
        };
    }
    if scope == "lastTurn" {
        return match base_ref {
            Some(reference) => {
                let rev = revision_arg(reference)?;
                single_file_diff(cwd, &["--end-of-options", &rev], file_path)
            }
            None => Ok(String::new()),
        };
    }
    if staged {
        return single_file_diff(cwd, &["--cached"], file_path);
    }
    let worktree = single_file_diff(cwd, &[], file_path)?;
    if !worktree.trim().is_empty() {
        Ok(worktree)
    } else {
        Ok(all_add_diff(cwd, file_path))
    }
}

fn file_diff_vs_head(cwd: &Path, file_path: &str) -> Result<String, String> {
    if !is_dir(cwd) {
        return Ok(String::new());
    }
    let head = single_file_diff(cwd, &["HEAD"], file_path)?;
    if !head.trim().is_empty() {
        return Ok(head);
    }
    let literal = format!(":(literal){file_path}");
    let status = git_out(cwd, &["status", "--porcelain", "--", &literal]);
    if status.trim_start().starts_with("??") {
        Ok(all_add_diff(cwd, file_path))
    } else {
        Ok(String::new())
    }
}

fn review_stage(cwd: &Path, file_path: Option<&str>) -> Result<Value, String> {
    if let Some(path) = file_path {
        git_ok(cwd, &["add", "--", path])?;
    } else {
        git_ok(cwd, &["add", "-A"])?;
    }
    invalidate_status_cache();
    Ok(json!({"ok": true}))
}

fn review_unstage(cwd: &Path, file_path: Option<&str>) -> Result<Value, String> {
    if let Some(path) = file_path {
        git_ok(cwd, &["reset", "-q", "HEAD", "--", path])?;
    } else {
        git_ok(cwd, &["reset", "-q", "HEAD"])?;
    }
    invalidate_status_cache();
    Ok(json!({"ok": true}))
}

fn review_revert(cwd: &Path, file_path: Option<&str>) -> Result<Value, String> {
    let target = file_path.unwrap_or(".");
    let _ = git_write(cwd, &["checkout", "HEAD", "--", target]);
    let _ = git_write(cwd, &["clean", "-fd", "--", target]);
    invalidate_status_cache();
    Ok(json!({"ok": true}))
}

fn repo_root(cwd: &Path) -> Option<String> {
    if !is_dir(cwd) {
        return None;
    }
    let value = git_line(cwd, &["rev-parse", "--show-toplevel"]);
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn review_rev_parse(cwd: &Path, reference: Option<&str>) -> Result<Option<String>, String> {
    let rev = revision_arg(reference.unwrap_or("HEAD"))?;
    let value = git_line(cwd, &["rev-parse", "--verify", "--end-of-options", &rev]);
    Ok(if value.is_empty() { None } else { Some(value) })
}

fn has_staged(entries: &[Entry]) -> bool {
    entries.iter().any(entry_staged)
}

fn review_commit_env(cwd: &Path) -> Result<Vec<(String, String)>, String> {
    let mut env = noninteractive_env();
    for role in ["AUTHOR", "COMMITTER"] {
        let key = format!("GIT_{role}_IDENT");
        let (code, out, err) =
            run_program("git", &["var".to_owned(), key], cwd, Duration::from_secs(5))
                .ok_or_else(|| "git identity lookup failed".to_owned())?;
        if code != 0 {
            let msg = err.trim();
            return Err(if msg.is_empty() {
                "git identity lookup failed".to_owned()
            } else {
                msg.to_owned()
            });
        }
        let trimmed = out.trim();
        let open = trimmed
            .rfind(" <")
            .ok_or_else(|| "git returned an invalid commit identity".to_owned())?;
        let close = trimmed[open + 2..]
            .find('>')
            .map(|i| open + 2 + i)
            .ok_or_else(|| "git returned an invalid commit identity".to_owned())?;
        let name = &trimmed[..open];
        let email = &trimmed[open + 2..close];
        let tail = &trimmed[close + 1..];
        let tail = tail.trim();
        if tail.is_empty() {
            return Err("git returned an invalid commit identity".to_owned());
        }
        for (k, v) in [
            (format!("GIT_{role}_NAME"), name.to_owned()),
            (format!("GIT_{role}_EMAIL"), email.to_owned()),
        ] {
            if let Some(entry) = env.iter_mut().find(|(key, _)| *key == k) {
                entry.1 = v;
            } else {
                env.push((k, v));
            }
        }
    }
    Ok(env)
}

fn run_program_with_env(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    env: &[(String, String)],
) -> Option<(i32, String, String)> {
    let child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    wait_with_drained_pipes(child, timeout)
}

fn review_commit(cwd: &Path, message: &str, push: bool) -> Result<Value, String> {
    let env = review_commit_env(cwd)?;
    let (_, raw) = status_z(cwd, &[], true);
    if !has_staged(&walk_entries(&raw)) {
        git_ok(cwd, &["add", "-A"])?;
    }
    let args = vec!["commit".to_owned(), "-m".to_owned(), message.to_owned()];
    let outcome = run_program_with_env("git", &args, cwd, GIT_TIMEOUT, &env);
    invalidate_status_cache();
    match outcome {
        Some((0, _, _)) => {}
        Some((_, _, err)) => {
            let msg = err.trim();
            return Err(if msg.is_empty() {
                "git commit failed".to_owned()
            } else {
                msg.to_owned()
            });
        }
        None => return Err("git commit failed".to_owned()),
    }
    if push {
        review_push_inner(cwd)?;
    }
    Ok(json!({"ok": true}))
}

fn review_push_inner(cwd: &Path) -> Result<(), String> {
    let upstream = git_write_line(
        cwd,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    );
    if !upstream.is_empty() {
        return git_ok(cwd, &["push"]);
    }
    let branch = git_write_line(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);
    if !branch.is_empty() && branch != "HEAD" {
        git_ok(cwd, &["push", "-u", "origin", &branch])?;
    }
    Ok(())
}

fn review_push(cwd: &Path) -> Result<Value, String> {
    let result = review_push_inner(cwd);
    invalidate_status_cache();
    result?;
    Ok(json!({"ok": true}))
}

fn review_commit_context(cwd: &Path, home: &ProfileHome, path_allowed: bool) -> Value {
    let (code, raw) = if is_dir(cwd) {
        status_z(cwd, &[], false)
    } else {
        (1, String::new())
    };
    if code != 0 {
        return json!({"diff": "", "recent": ""});
    }
    let entries = walk_entries(&raw);
    let args: Vec<&str> = if has_staged(&entries) {
        vec!["diff", "--cached"]
    } else {
        vec!["diff", "HEAD"]
    };
    let mut diff = if !path_allowed {
        git_out(cwd, &args)
    } else {
        match repo_root(cwd) {
            Some(repo) => {
                let repo_path = Path::new(&repo);
                let mut name_args = args.clone();
                name_args.extend_from_slice(&["--no-renames", "--name-only", "-z"]);
                let names = git_out(repo_path, &name_args);
                let allowed: Vec<String> = names
                    .split('\0')
                    .filter(|n| !n.is_empty() && (!is_sensitive_local(&repo_path.join(n), home)))
                    .map(|n| format!(":(literal){n}"))
                    .collect();
                if allowed.is_empty() {
                    String::new()
                } else {
                    let mut d_args = args.clone();
                    d_args.extend_from_slice(&["--no-renames", "--"]);
                    let allowed_refs: Vec<&str> = allowed.iter().map(String::as_str).collect();
                    d_args.extend_from_slice(&allowed_refs);
                    git_out(repo_path, &d_args)
                }
            }
            None => return json!({"diff": "", "recent": ""}),
        }
    };
    if diff.len() > COMMIT_CONTEXT_DIFF_MAX_CHARS {
        let omitted = diff.len() - COMMIT_CONTEXT_DIFF_MAX_CHARS;
        diff = format!(
            "{}\n# diff truncated: {omitted} chars omitted\n",
            &diff[..COMMIT_CONTEXT_DIFF_MAX_CHARS]
        );
    }
    let untracked: Vec<String> = entries
        .iter()
        .filter(|e| e.tag == "?")
        .map(|e| e.path.clone())
        .collect();
    if !untracked.is_empty() {
        let visible = untracked.len().min(COMMIT_CONTEXT_UNTRACKED_MAX);
        diff.push_str("\n# New (untracked) files:\n");
        for path in &untracked[..visible] {
            diff.push_str(&format!("#   {path}\n"));
        }
        if untracked.len() > visible {
            diff.push_str(&format!(
                "#   ... {} more omitted\n",
                untracked.len() - visible
            ));
        }
    }
    json!({
        "diff": diff,
        "recent": git_line(cwd, &["log", "-n", "10", "--pretty=format:%s"]),
    })
}

fn gh(cwd: &Path, args: &[&str]) -> (bool, String, String) {
    if which("gh").is_none() {
        return (false, String::new(), String::new());
    }
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    match run_program("gh", &owned, cwd, GH_TIMEOUT) {
        Some((0, out, err)) => (true, out, err),
        Some((_, out, err)) => (false, out, err),
        None => (false, String::new(), String::new()),
    }
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn gh_json(cwd: &Path, args: &[&str]) -> Option<Value> {
    let (ok, out, _) = gh(cwd, args);
    if !ok {
        return None;
    }
    serde_json::from_str(&out).ok()
}

fn review_ship_info(cwd: &Path) -> Value {
    if !is_dir(cwd) || !gh(cwd, &["auth", "status"]).0 {
        return json!({"ghReady": false, "pr": null});
    }
    if let Some(pr) = gh_json(cwd, &["pr", "view", "--json", "url,state,number"]) {
        if pr.get("url").and_then(Value::as_str).is_some() {
            return json!({
                "ghReady": true,
                "pr": {
                    "url": pr.get("url").cloned().unwrap_or(Value::Null),
                    "state": pr.get("state").cloned().unwrap_or(Value::Null),
                    "number": pr.get("number").cloned().unwrap_or(Value::Null),
                }
            });
        }
    }
    json!({"ghReady": true, "pr": null})
}

fn pr_payload(pr: &Value) -> Value {
    json!({
        "branch": pr.get("headRefName").and_then(Value::as_str).unwrap_or(""),
        "draft": pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "number": pr.get("number").and_then(Value::as_i64).unwrap_or(0),
        "state": pr.get("state").and_then(Value::as_str).unwrap_or("").to_lowercase(),
        "title": pr.get("title").and_then(Value::as_str).unwrap_or(""),
        "url": pr.get("url").and_then(Value::as_str).unwrap_or(""),
    })
}

fn pr_query(owner: &str, name: &str, branches: &[String], numbers: &[i64]) -> String {
    let fields_node = "number state isDraft isCrossRepository title url headRefName";
    let mut fields: Vec<String> = branches.iter().enumerate().map(|(i, branch)| {
        let quoted = serde_json::to_string(branch).unwrap_or_else(|_| "\"\"".to_owned());
        format!(
            "b{i}: pullRequests(headRefName: {quoted}, first: 5, orderBy: {{field: CREATED_AT, direction: DESC}}) {{ nodes {{ {fields_node} }} }}"
        )
    }).collect();
    fields.extend(
        numbers
            .iter()
            .enumerate()
            .map(|(i, n)| format!("n{i}: pullRequest(number: {n}) {{ {fields_node} }}")),
    );
    let owner_q = serde_json::to_string(owner).unwrap_or_else(|_| "\"\"".to_owned());
    let name_q = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "query {{ repository(owner: {owner_q}, name: {name_q}) {{\n{}\n}} }}",
        fields.join("\n")
    )
}

fn own_pr(key: &str, field: &Value) -> Option<Value> {
    if key.starts_with('n') {
        return Some(field.clone());
    }
    field
        .get("nodes")
        .and_then(Value::as_array)
        .and_then(|nodes| {
            nodes
                .iter()
                .find(|n| {
                    n.get("isCrossRepository")
                        .and_then(Value::as_bool)
                        .map(|v| !v)
                        .unwrap_or(false)
                })
                .cloned()
        })
}

fn review_pr_list(cwd: &Path, branches: &[String], numbers: Option<&[i64]>) -> Value {
    let not_ready = json!({"ghReady": false, "prs": []});
    if !is_dir(cwd) {
        return not_ready;
    }
    let mut wanted: Vec<String> = Vec::new();
    for branch in branches.iter().filter(|b| !b.is_empty()) {
        if !wanted.contains(branch) {
            wanted.push(branch.clone());
        }
    }
    wanted.truncate(PR_QUERY_BRANCH_CAP);
    let mut by_number: Vec<i64> = Vec::new();
    for n in numbers.unwrap_or(&[]).iter().copied().filter(|n| *n != 0) {
        if !by_number.contains(&n) {
            by_number.push(n);
        }
    }
    by_number.truncate(PR_QUERY_BRANCH_CAP);
    if wanted.is_empty() && by_number.is_empty() {
        return not_ready;
    }
    let (repo_ok, repo_out, _) = gh(
        cwd,
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner",
            "-q",
            ".nameWithOwner",
        ],
    );
    let repo_name = repo_out.trim();
    let Some((owner, name)) = repo_name.split_once('/') else {
        return not_ready;
    };
    if !repo_ok || owner.is_empty() || name.is_empty() {
        return not_ready;
    }
    let mut prs: Vec<Value> = Vec::new();
    let branch_chunks = wanted.chunks(PR_QUERY_BRANCH_CHUNK);
    let number_chunks = by_number.chunks(PR_QUERY_BRANCH_CHUNK);
    let mut chunks: Vec<(Vec<String>, Vec<i64>)> =
        branch_chunks.map(|c| (c.to_vec(), Vec::new())).collect();
    chunks.extend(number_chunks.map(|c| (Vec::new(), c.to_vec())));
    for (branch_chunk, number_chunk) in chunks {
        let query = pr_query(owner, name, &branch_chunk, &number_chunk);
        let Some(data) = gh_json(cwd, &["api", "graphql", "-f", &format!("query={query}")]) else {
            continue;
        };
        let repository = data
            .get("data")
            .and_then(|d| d.get("repository"))
            .cloned()
            .unwrap_or(Value::Null);
        let Some(map) = repository.as_object() else {
            continue;
        };
        for (key, field) in map {
            if let Some(pr) = own_pr(key, field) {
                if pr.get("headRefName").and_then(Value::as_str).is_some() {
                    prs.push(pr_payload(&pr));
                }
            }
        }
    }
    json!({"ghReady": true, "prs": prs})
}

fn review_create_pr(cwd: &Path) -> Result<Value, String> {
    if which("git").is_none() {
        return Err("git is not available".to_owned());
    }
    let _ = review_push_inner(cwd);
    let (created, out, err) = gh(cwd, &["pr", "create", "--fill"]);
    if !created {
        let trimmed = err.trim();
        let tail = if trimmed.chars().count() > GH_ERR_TAIL_CHARS {
            let skip = trimmed.chars().count() - GH_ERR_TAIL_CHARS;
            trimmed.chars().skip(skip).collect::<String>()
        } else {
            trimmed.to_owned()
        };
        let detail = if tail.is_empty() {
            "is gh installed and authenticated?".to_owned()
        } else {
            tail
        };
        return Err(format!("gh pr create failed: {detail}"));
    }
    let url = out
        .trim()
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    Ok(json!({"url": url}))
}

fn worktree_list(cwd: &Path, write: bool) -> Vec<Value> {
    let owned: Vec<String> = ["worktree", "list", "--porcelain"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let (code, out, _) = git_in(cwd, &owned, write, GIT_TIMEOUT);
    if code != 0 {
        return Vec::new();
    }
    let mut trees: Vec<Value> = Vec::new();
    for line in out.split('\n') {
        if let Some(path) = line.strip_prefix("worktree ") {
            trees.push(json!({
                "path": path.trim(),
                "branch": null,
                "isMain": trees.is_empty(),
                "detached": false,
                "locked": false,
            }));
        } else if trees.is_empty() {
            continue;
        } else if let Some(branch) = line.strip_prefix("branch ") {
            let name = branch.trim().replacen("refs/heads/", "", 1);
            if let Some(last) = trees.last_mut() {
                last["branch"] = json!(name);
            }
        } else if line == "detached" {
            if let Some(last) = trees.last_mut() {
                last["detached"] = json!(true);
            }
        } else if line.starts_with("locked") {
            if let Some(last) = trees.last_mut() {
                last["locked"] = json!(true);
            }
        }
    }
    trees
}

fn main_root(cwd: &Path) -> PathBuf {
    worktree_list(cwd, true)
        .first()
        .and_then(|tree| tree.get("path").and_then(Value::as_str))
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn sanitize_branch(name: &str) -> String {
    let mut value = name.to_owned();
    // whitespace runs -> "-"
    let mut out = String::new();
    let mut last_space = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push('-');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    value = out;
    value = value
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '/' || *c == '-')
        .collect();
    while value.contains("--") {
        value = value.replace("--", "-");
    }
    while value.contains("//") {
        value = value.replace("//", "/");
    }
    while value.contains("..") {
        value = value.replace("..", ".");
    }
    value
        .trim_matches(|c| c == '-' || c == '.' || c == '/')
        .to_owned()
}

fn slugify(name: &str) -> String {
    let lower = name.trim().to_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_end_matches('-').to_owned();
    if slug.is_empty() {
        "work".to_owned()
    } else {
        slug
    }
}

fn ensure_repo(cwd: &Path) -> Result<(), String> {
    let inside = git_write_line(cwd, &["rev-parse", "--is-inside-work-tree"]);
    let needs_root = if inside != "true" {
        git_ok(cwd, &["init"])?;
        true
    } else {
        !ref_exists(cwd, "HEAD", true)
    };
    if needs_root {
        git_ok(
            cwd,
            &[
                "-c",
                "user.email=hermes@localhost",
                "-c",
                "user.name=Hermes",
                "commit",
                "--allow-empty",
                "-m",
                "Initial commit",
            ],
        )?;
    }
    Ok(())
}

fn unique_dir(base: &Path) -> PathBuf {
    if !base.exists() {
        return base.to_path_buf();
    }
    let fname = base.file_name().and_then(|s| s.to_str()).unwrap_or("work");
    let parent = base.parent().unwrap_or_else(|| Path::new("."));
    for n in 2u64.. {
        let candidate = parent.join(format!("{fname}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base.to_path_buf()
}

fn remote_of_ref(cwd: &Path, name: &str) -> String {
    let Some((remote, _)) = name.split_once('/') else {
        return String::new();
    };
    let refname = format!("refs/remotes/{name}");
    if git_write(cwd, &["show-ref", "--verify", "--quiet", &refname]).0 != 0 {
        return String::new();
    }
    remote.to_owned()
}

fn default_branch(cwd: &Path) -> String {
    let head = origin_head(cwd).replacen("origin/", "", 1);
    if !head.is_empty() {
        return head;
    }
    let configured = git_line(cwd, &["config", "--get", "init.defaultBranch"]);
    if !configured.is_empty() {
        return configured;
    }
    for branch in ["main", "master"] {
        let refname = format!("refs/heads/{branch}");
        if !git_line(cwd, &["show-ref", "--verify", &refname]).is_empty() {
            return branch.to_owned();
        }
    }
    String::new()
}

fn fetch_tracking_ref(root: &Path, remote: &str, branch: &str) -> bool {
    let args = [
        "fetch",
        "--no-recurse-submodules",
        remote,
        &format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}"),
    ];
    git_write(root, &args).0 == 0
}

fn ref_names(cwd: &Path, patterns: &[&str], fmt: &str) -> Vec<String> {
    let format_arg = format!("--format={fmt}");
    let mut args: Vec<&str> = vec!["for-each-ref", &format_arg, "--sort=-committerdate"];
    args.extend_from_slice(patterns);
    git_out(cwd, &args)
        .split('\n')
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

fn worktree_for_existing(root: &Path, raw_name: &str) -> Result<Value, String> {
    let requested = sanitize_branch(raw_name);
    if requested.is_empty() {
        return Err("Branch name is required.".to_owned());
    }
    let mut remote = remote_of_ref(root, &requested);
    let mut fetched = false;
    if remote.is_empty()
        && requested.contains('/')
        && !ref_exists(root, &format!("refs/heads/{requested}"), true)
    {
        if let Some((maybe_remote, maybe_branch)) = requested.split_once('/') {
            if !git_write_line(root, &["remote", "get-url", maybe_remote]).is_empty()
                && fetch_tracking_ref(root, maybe_remote, maybe_branch)
            {
                remote = maybe_remote.to_owned();
                fetched = true;
            }
        }
    }
    let existing = if !remote.is_empty() {
        requested
            .split_once('/')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_else(|| requested.clone())
    } else {
        requested.clone()
    };
    if remote.is_empty() && existing == default_branch(root) {
        git_ok(root, &["switch", &existing])?;
        return Ok(json!({"path": root, "branch": existing, "repoRoot": root}));
    }
    let slug = slugify(&existing);
    let target = unique_dir(&root.join(".worktrees").join(slug));
    let target_str = target.to_string_lossy().into_owned();
    let root_str = root.to_string_lossy().into_owned();
    if !remote.is_empty() {
        fetched = fetched || fetch_tracking_ref(root, &remote, &existing);
        let add = git_write(
            root,
            &[
                "worktree",
                "add",
                "--track",
                "-b",
                &existing,
                &target_str,
                &requested,
            ],
        );
        if add.0 != 0 {
            git_ok(
                root,
                &["worktree", "add", "-b", &existing, &target_str, &requested],
            )?;
            if fetched {
                let _ = git_write(
                    root,
                    &["remote", "set-branches", "--add", &remote, &existing],
                );
                let upstream = format!("--set-upstream-to={requested}");
                let _ = git_write(root, &["branch", &upstream, &existing]);
            }
        }
    } else {
        git_ok(root, &["worktree", "add", &target_str, &existing])?;
    }
    Ok(json!({"path": target_str, "branch": existing, "repoRoot": root_str}))
}

fn worktree_add(cwd: &Path, options: &Value) -> Result<Value, String> {
    let result = worktree_add_inner(cwd, options);
    invalidate_status_cache();
    result
}

fn worktree_add_inner(cwd: &Path, options: &Value) -> Result<Value, String> {
    let existing_branch = options
        .get("existingBranch")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base = options.get("base").and_then(Value::as_str).unwrap_or("");
    if existing_branch.is_empty() && !base.is_empty() {
        revision_arg(base)?;
    }
    ensure_repo(cwd)?;
    let root = main_root(cwd);
    if !existing_branch.is_empty() {
        return worktree_for_existing(&root, existing_branch);
    }
    let name = options.get("name").and_then(Value::as_str).unwrap_or("");
    let slug = if name.is_empty() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        slugify(&format!("work-{:08x}", (nanos & 0xffff_ffff) as u32))
    } else {
        slugify(name)
    };
    let branch_opt = options.get("branch").and_then(Value::as_str).unwrap_or("");
    let mut branch = sanitize_branch(branch_opt);
    if branch.is_empty() {
        branch = format!("hermes/{slug}");
    }
    let target = unique_dir(&root.join(".worktrees").join(&slug));
    let target_str = target.to_string_lossy().into_owned();
    let mut args: Vec<String> = vec![
        "worktree".to_owned(),
        "add".to_owned(),
        "-b".to_owned(),
        branch.clone(),
        target_str.clone(),
    ];
    if !base.is_empty() {
        if let Some(remote_branch) = base.strip_prefix("origin/") {
            if git_write(&root, &["check-ref-format", "--branch", remote_branch]).0 == 0 {
                fetch_tracking_ref(&root, "origin", remote_branch);
            }
            args.push("--no-track".to_owned());
        }
        args.push("--end-of-options".to_owned());
        args.push(base.to_owned());
    }
    let (code, _, err) = git_in(&root, &args, true, GIT_TIMEOUT);
    if code != 0 {
        if !err.to_lowercase().contains("already exists") {
            let msg = err.trim();
            return Err(if msg.is_empty() {
                "git worktree add failed".to_owned()
            } else {
                msg.to_owned()
            });
        }
        git_ok(&root, &["worktree", "add", &target_str, &branch])?;
    }
    Ok(json!({
        "path": target_str,
        "branch": branch,
        "repoRoot": root.to_string_lossy(),
    }))
}

fn worktree_remove(cwd: &Path, worktree_path: &str, force: bool) -> Result<Value, String> {
    let result = worktree_remove_inner(cwd, worktree_path, force);
    invalidate_status_cache();
    result
}

fn worktree_remove_inner(cwd: &Path, worktree_path: &str, force: bool) -> Result<Value, String> {
    let root = main_root(cwd);
    let root_str = root.to_string_lossy().into_owned();
    if force {
        git_ok(&root, &["worktree", "remove", "--force", worktree_path])?;
    } else {
        git_ok(&root, &["worktree", "remove", worktree_path])?;
    }
    let _ = root_str;
    Ok(json!({"removed": worktree_path}))
}

fn branch_list(cwd: &Path) -> Value {
    let locals = ref_names(cwd, &["refs/heads"], "%(refname:short)");
    if locals.is_empty() {
        return json!({"branches": []});
    }
    let mut path_by_branch: HashMap<String, String> = HashMap::new();
    for tree in worktree_list(cwd, false) {
        if let (Some(branch), Some(path)) = (
            tree.get("branch").and_then(Value::as_str),
            tree.get("path").and_then(Value::as_str),
        ) {
            path_by_branch.insert(branch.to_owned(), path.to_owned());
        }
    }
    let trunk = default_branch(cwd);
    let local_set: HashSet<&String> = locals.iter().collect();
    let remotes: Vec<String> = ref_names(cwd, &["refs/remotes"], "%(refname:short)")
        .into_iter()
        .filter(|name| {
            if name.ends_with("/HEAD") {
                return false;
            }
            let short = name
                .split_once('/')
                .map(|(_, rest)| rest)
                .unwrap_or(name.as_str());
            !local_set.contains(&short.to_owned())
        })
        .collect();
    let mut rows: Vec<Value> = Vec::new();
    for name in &locals {
        rows.push(json!({
            "name": name,
            "checkedOut": path_by_branch.contains_key(name),
            "isDefault": !trunk.is_empty() && *name == trunk,
            "isRemote": false,
            "worktreePath": path_by_branch.get(name),
        }));
    }
    for name in &remotes {
        rows.push(json!({
            "name": name,
            "checkedOut": false,
            "isDefault": false,
            "isRemote": true,
            "worktreePath": null,
        }));
    }
    json!({"branches": rows})
}

fn branch_switch(cwd: &Path, branch: &str) -> Result<Value, String> {
    let target = sanitize_branch(branch);
    if target.is_empty() {
        return Err("Branch name is required.".to_owned());
    }
    git_ok(cwd, &["switch", &target])?;
    invalidate_status_cache();
    Ok(json!({"branch": target}))
}

fn base_branch_list(cwd: &Path) -> Value {
    let lines = ref_names(
        cwd,
        &["refs/heads", "refs/remotes"],
        "%(refname:short)\t%(committerdate:iso)",
    );
    if lines.is_empty() {
        return json!({"branches": []});
    }
    let origin = origin_head(cwd);
    let default = if !origin.is_empty() {
        origin
    } else {
        default_branch(cwd)
    };
    let rows: Vec<Value> = lines
        .iter()
        .map(|line| {
            let name = line.split('\t').next().unwrap_or("");
            json!({
                "name": name,
                "isRemote": name.starts_with("origin/"),
                "isDefault": !default.is_empty() && name == default,
            })
        })
        .collect();
    json!({"branches": rows})
}

fn resolve_git_path(raw: &str) -> Result<PathBuf, Response> {
    fs_path(raw, true).map_err(|(status, detail)| detail_error(status, detail))
}

fn body_json(body: &[u8]) -> Result<Value, Response> {
    serde_json::from_slice(body).map_err(|_| detail_error(422, "Invalid JSON body"))
}

fn query_bool(request: &Request, key: &str) -> bool {
    request
        .query_param(key)
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
        .unwrap_or(false)
}

fn diff_target(file: &str, cwd: &Path, home: &ProfileHome) -> Result<String, Response> {
    let raw = if Path::new(file).is_absolute() {
        file.to_owned()
    } else {
        cwd.join(file).to_string_lossy().into_owned()
    };
    let target = match fs_path(&raw, true) {
        Ok(path) => path,
        Err((status, detail)) => return Err(detail_error(status, detail)),
    };
    let resolved = crate::web_fs::resolve_lexical(&target);
    if is_sensitive_local(&resolved, home) {
        return Err(detail_error(
            403,
            "Access to sensitive files is not allowed",
        ));
    }
    let root = match repo_root(cwd) {
        Some(root) => crate::web_fs::resolve_lexical(Path::new(&root)),
        None => crate::web_fs::resolve_lexical(cwd),
    };
    if !resolved.starts_with(&root) {
        return Err(detail_error(403, "Path is outside the repository"));
    }
    Ok(target.to_string_lossy().into_owned())
}

fn probe_gh_auth() -> Value {
    let Some(path) = which("gh") else {
        return json!({"available": false, "authenticated": false});
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let args = vec!["auth".to_owned(), "status".to_owned()];
    match run_program(
        &path.to_string_lossy(),
        &args,
        &cwd,
        Duration::from_secs(10),
    ) {
        Some((code, _, _)) => json!({"available": true, "authenticated": code == 0}),
        None => json!({"available": true, "authenticated": false}),
    }
}

fn gh_auth_response(refresh: bool) -> Value {
    if !refresh {
        if let Ok(guard) = GH_AUTH_CACHE.lock() {
            if let Some((stamp, payload)) = guard.as_ref() {
                if stamp.elapsed() < GH_AUTH_TTL {
                    return payload.clone();
                }
            }
        }
    }
    let payload = probe_gh_auth();
    if let Ok(mut guard) = GH_AUTH_CACHE.lock() {
        *guard = Some((Instant::now(), payload.clone()));
    }
    payload
}

fn validate_pr_ref(owner: &str, repo: &str, number: &str) -> Result<(String, String, i64), String> {
    let owner_ok = !owner.is_empty()
        && owner.len() <= 39
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && !owner.contains("--");
    let repo_ok = !repo.is_empty()
        && repo.len() <= 100
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && repo != "."
        && repo != "..";
    let num_ok = !number.is_empty()
        && number.len() <= 10
        && number
            .chars()
            .next()
            .map(|c| ('1'..='9').contains(&c))
            .unwrap_or(false)
        && number.chars().all(|c| c.is_ascii_digit());
    let num = number.parse::<i64>().unwrap_or(0);
    if !owner_ok || !repo_ok || !num_ok || num < 1 || num > 2_147_483_647 {
        return Err("invalid pull request reference".to_owned());
    }
    Ok((owner.to_owned(), repo.to_owned(), num))
}

fn body_excerpt(body: &str) -> String {
    let stripped: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let _ = stripped;
    let mut text = body.replace('\r', "");
    // strip HTML comments
    while let Some(start) = text.find("<!--") {
        if let Some(end_rel) = text[start + 4..].find("-->") {
            text.replace_range(start..start + 4 + end_rel + 3, "");
        } else {
            break;
        }
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 280 {
        let mut out: String = collapsed.chars().take(280).collect();
        out = out.trim_end().to_owned();
        out.push('…');
        out
    } else {
        collapsed
    }
}

fn github_pr_preview(owner: &str, repo: &str, number: &str) -> Response {
    let (owner, repo, num) = match validate_pr_ref(owner, repo, number) {
        Ok(v) => v,
        Err(detail) => return detail_error(400, detail),
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let endpoint_args = format!("repos/{owner}/{repo}/pulls/{num}");
    let (ok, out, _) = gh(&cwd, &["api", &endpoint_args]);
    if !ok {
        return detail_error(502, "GitHub is unavailable");
    }
    let Ok(raw) = serde_json::from_str::<Value>(&out) else {
        return detail_error(502, "GitHub is unavailable");
    };
    let Some(title) = raw.get("title").and_then(Value::as_str) else {
        return detail_error(404, "pull request not found or not accessible");
    };
    let state = if raw.get("merged").and_then(Value::as_bool).unwrap_or(false) {
        "merged"
    } else if raw.get("state").and_then(Value::as_str) == Some("closed") {
        "closed"
    } else if raw.get("draft").and_then(Value::as_bool).unwrap_or(false) {
        "draft"
    } else {
        "open"
    };
    let head_ref = raw
        .get("head")
        .and_then(|h| h.get("ref"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_ref = raw
        .get("base")
        .and_then(|b| b.get("ref"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_repo = raw.get("base").and_then(|b| b.get("repo"));
    let full_name = base_repo
        .and_then(|r| r.get("full_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let (canonical_owner, canonical_repo) = match full_name.split_once('/') {
        Some((o, r)) => (o.to_owned(), r.to_owned()),
        None => (owner.clone(), repo.clone()),
    };
    let author = raw
        .get("user")
        .and_then(|u| u.get("login"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let url = raw
        .get("html_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("https://github.com/{owner}/{repo}/pull/{num}"));
    let is_private = base_repo
        .and_then(|r| r.get("private"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let body = raw.get("body").and_then(Value::as_str).unwrap_or("");
    Response::json(
        200,
        &json!({
            "owner": if canonical_owner.is_empty() { owner } else { canonical_owner },
            "repo": if canonical_repo.is_empty() { repo } else { canonical_repo },
            "number": num,
            "title": title.trim(),
            "state": state,
            "draft": raw.get("draft").and_then(Value::as_bool).unwrap_or(false),
            "merged": state == "merged",
            "headRef": head_ref,
            "baseRef": base_ref,
            "author": author,
            "bodyExcerpt": body_excerpt(body),
            "url": url,
            "isPrivate": is_private,
            "additions": raw.get("additions").cloned().unwrap_or(Value::Null),
            "deletions": raw.get("deletions").cloned().unwrap_or(Value::Null),
            "changedFiles": raw.get("changed_files").cloned().unwrap_or(Value::Null),
            "updatedAt": raw.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        }),
    )
}

/// Dispatch `/api/git/*`. Unknown routes return `None`.
pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let route = request.path.as_str().strip_prefix("/api/git/")?;
    let method = request.method.as_str();
    let allow = |allowed: &str| Some(method_not_allowed(method, allowed));
    let response = match route {
        "status" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            Response::json(200, &repo_status_cached(&cwd).unwrap_or(Value::Null))
        }
        "gh-auth" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            Response::json(200, &gh_auth_response(query_bool(request, "refresh")))
        }
        "github-pr" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let owner = request.query_param("owner").unwrap_or("");
            let repo = request.query_param("repo").unwrap_or("");
            let number = request.query_param("number").unwrap_or("");
            github_pr_preview(owner, repo, number)
        }
        "worktrees" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            Response::json(200, &json!({"worktrees": worktree_list(&cwd, false)}))
        }
        "branches" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            Response::json(200, &branch_list(&cwd))
        }
        "base-branches" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            Response::json(200, &base_branch_list(&cwd))
        }
        "review/list" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let scope = request.query_param("scope").unwrap_or("uncommitted");
            let base = request.query_param("base");
            Response::json(200, &review_list(&cwd, scope, base))
        }
        "review/diff" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw_path) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let Some(file) = request.query_param("file") else {
                return Some(detail_error(400, "File is required"));
            };
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let target = match diff_target(file, &cwd, home) {
                Ok(t) => t,
                Err(r) => return Some(r),
            };
            let scope = request.query_param("scope").unwrap_or("uncommitted");
            let base = request.query_param("base");
            let staged = query_bool(request, "staged");
            match review_diff(&cwd, &target, scope, base, staged) {
                Ok(diff) => Response::json(200, &json!({"diff": diff})),
                Err(err) => detail_error(400, err),
            }
        }
        "file-diff" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw_path) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let Some(file) = request.query_param("file") else {
                return Some(detail_error(400, "File is required"));
            };
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let target = match diff_target(file, &cwd, home) {
                Ok(t) => t,
                Err(r) => return Some(r),
            };
            match file_diff_vs_head(&cwd, &target) {
                Ok(diff) => Response::json(200, &json!({"diff": diff})),
                Err(err) => detail_error(400, err),
            }
        }
        "review/commit-context" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            Response::json(200, &review_commit_context(&cwd, home, true))
        }
        "review/rev-parse" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let reference = request.query_param("ref");
            match review_rev_parse(&cwd, reference) {
                Ok(sha) => Response::json(200, &json!({"sha": sha})),
                Err(err) => detail_error(400, err),
            }
        }
        "review/ship-info" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let Some(raw) = request.query_param("path") else {
                return Some(detail_error(400, "Path is required"));
            };
            let cwd = match resolve_git_path(raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            Response::json(200, &review_ship_info(&cwd))
        }
        "review/pr-list" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let branches: Vec<String> = body
                .get("branches")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let numbers_vec: Option<Vec<i64>> = body
                .get("numbers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect());
            Response::json(
                200,
                &review_pr_list(&cwd, &branches, numbers_vec.as_deref()),
            )
        }
        "review/stage" | "review/unstage" | "review/revert" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let file = body
                .get("file")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let result = match route {
                "review/stage" => review_stage(&cwd, file),
                "review/unstage" => review_unstage(&cwd, file),
                _ => review_revert(&cwd, file),
            };
            match result {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        "review/commit" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let message = body.get("message").and_then(Value::as_str).unwrap_or("");
            let push = body.get("push").and_then(Value::as_bool).unwrap_or(false);
            match review_commit(&cwd, message, push) {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        "review/push" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            match review_push(&cwd) {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        "review/create-pr" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            match review_create_pr(&cwd) {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        "worktree/add" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            match worktree_add(&cwd, &body) {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        "worktree/remove" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let wt_raw = body
                .get("worktreePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let wt = match resolve_git_path(wt_raw) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
            match worktree_remove(&cwd, &wt.to_string_lossy(), force) {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        "branch/switch" => {
            if method != "POST" {
                return allow("POST");
            }
            let body = match body_json(&request.body) {
                Ok(v) => v,
                Err(r) => return Some(r),
            };
            let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
            let cwd = match resolve_git_path(raw_path) {
                Ok(p) => p,
                Err(r) => return Some(r),
            };
            let branch = body.get("branch").and_then(Value::as_str).unwrap_or("");
            match branch_switch(&cwd, branch) {
                Ok(v) => Response::json(200, &v),
                Err(err) => detail_error(400, err),
            }
        }
        _ => return None,
    };
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::{
        invalidate_status_cache, repo_status, repo_status_cached, review_commit, review_stage,
        review_unstage,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    fn git(cwd: &PathBuf, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn temp_repo(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "hermex-web-git-cache-{}-{label}-{}",
            std::process::id(),
            crate::web_common::random_hex(4)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("repo root");
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "T"]);
        git(&root, &["config", "user.email", "t@example.com"]);
        fs::write(root.join("tracked.txt"), "one\n").expect("seed file");
        git(&root, &["add", "tracked.txt"]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        root
    }

    #[test]
    fn status_cache_is_invalidated_by_stage_unstage_and_commit() {
        let repo = temp_repo("invalidate");
        invalidate_status_cache();
        fs::write(repo.join("tracked.txt"), "one\ntwo\n").expect("modify");
        let first = repo_status_cached(&repo).expect("status");
        assert_eq!(first["staged"].as_i64(), Some(0));
        assert_eq!(first["unstaged"].as_i64(), Some(1));
        assert_eq!(first["changed"].as_i64(), Some(1));

        // A repeat read inside the TTL reuses the cache even after the worktree changes; the
        // cache is keyed by repo and invalidated explicitly by git mutations.
        fs::write(repo.join("second.txt"), "new\n").expect("untracked");
        let cached = repo_status_cached(&repo).expect("cached status");
        assert_eq!(cached["changed"].as_i64(), Some(1), "TTL cache reused");
        let fresh = repo_status(&repo).expect("fresh status");
        assert_eq!(fresh["changed"].as_i64(), Some(2));

        review_stage(&repo, None).expect("stage");
        let staged = repo_status_cached(&repo).expect("status after stage");
        assert_eq!(staged["staged"].as_i64(), Some(2), "{staged}");
        assert_eq!(staged["unstaged"].as_i64(), Some(0), "{staged}");

        review_unstage(&repo, None).expect("unstage");
        let unstaged = repo_status_cached(&repo).expect("status after unstage");
        assert_eq!(unstaged["staged"].as_i64(), Some(0), "{unstaged}");
        assert_eq!(unstaged["unstaged"].as_i64(), Some(2), "{unstaged}");
        assert_eq!(unstaged["changed"].as_i64(), Some(2), "{unstaged}");

        review_stage(&repo, None).expect("restage");
        review_commit(&repo, "second commit", false).expect("commit");
        let committed = repo_status_cached(&repo).expect("status after commit");
        assert_eq!(committed["changed"].as_i64(), Some(0), "{committed}");
        assert_eq!(committed["staged"].as_i64(), Some(0), "{committed}");
        assert_eq!(committed["unstaged"].as_i64(), Some(0), "{committed}");
        invalidate_status_cache();
        let _ = fs::remove_dir_all(&repo);
    }
}
