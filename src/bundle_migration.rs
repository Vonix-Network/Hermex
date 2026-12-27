//! Bundle migration safety checks ported from the v1.0.5 oracle `git_safety.py`.
//!
//! Read-only: inspects a source checkout's git state, verifies generated installer
//! outputs/launchers byte-for-byte against the trusted templates, and compares the
//! source install and its profile databases against the running bundle.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const WINDOWS_BIN_LAUNCHERS: [&str; 2] = ["hermes", "hermes-acp"];
pub const BOOTSTRAP_RECEIPT: &str = ".hermes-bootstrap-complete";
const GIT_TIMEOUT_SECONDS: u64 = 10;
const OFFICIAL_ORIGIN_SLUGS: [&str; 1] = ["nousresearch/hermes-agent"];
const PROFILE_IDENTITY_MARKERS: [&str; 6] = [
    "config.yaml",
    ".env",
    "SOUL.md",
    "profile.yaml",
    "auth.json",
    "state.db",
];
const DISPOSABLE_IGNORED_NAMES: [&str; 16] = [
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".venv",
    "venv",
    "node_modules",
    "dist",
    "build",
    ".hermes-bootstrap-complete",
    ".ds_store",
    "thumbs.db",
    ".cache",
    "coverage",
    "htmlcov",
    ".tsbuildinfo",
];
const DISPOSABLE_IGNORED_SUFFIXES: [&str; 3] = [".egg-info", ".pyc", ".pyo"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceGitState {
    pub is_git_repo: bool,
    pub is_worktree: bool,
    pub is_clean: bool,
    pub has_unpushed_commits: bool,
    pub origin_url: Option<String>,
    pub is_official_origin: bool,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub commit_date: Option<i64>,
    pub version: Option<String>,
    pub is_default_managed_path: bool,
    pub safe_to_delete: bool,
    pub keep_reasons: Vec<String>,
    pub safe_to_switch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DowngradeRisk {
    pub newer_than_bundle: bool,
    pub schema_newer: bool,
    pub source_version: Option<String>,
    pub bundle_version: Option<String>,
    pub source_schema_version: Option<i64>,
    pub bundle_schema_version: Option<i64>,
    pub reasons: Vec<String>,
    pub warning: Option<String>,
}

impl DowngradeRisk {
    /// `None` when switching to the bundle is compatible; otherwise the user-facing refusal.
    pub fn refusal(&self) -> Option<String> {
        if !self.newer_than_bundle && !self.schema_newer && self.reasons.is_empty() {
            return None;
        }
        if self.schema_newer {
            return Some(self.warning.clone().unwrap_or_else(|| {
                "existing database schema is newer than this bundle".to_owned()
            }));
        }
        if self
            .reasons
            .iter()
            .any(|reason| reason == "state_db_schema_unavailable")
        {
            return Some(
                "existing database schema could not be inspected; refusing to switch".to_owned(),
            );
        }
        self.warning
            .clone()
            .or_else(|| Some("existing source checkout appears newer than this bundle".to_owned()))
    }

    pub fn compatible(&self) -> bool {
        self.refusal().is_none()
    }
}

// ---------------------------------------------------------------------------
// SemVer / origin / git helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Number(i64),
    Text(String),
    Release,
}

fn parse_semver(raw: Option<&str>) -> Option<(i64, i64, i64, Vec<PreIdent>)> {
    let raw = raw?.trim();
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    let (core_and_pre, _build) = match raw.split_once('+') {
        Some((left, build)) => {
            if build.is_empty()
                || !build
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return None;
            }
            (left, build)
        }
        None => (raw, ""),
    };
    let (core, pre_raw) = match core_and_pre.split_once('-') {
        Some((core, pre)) if !pre.is_empty() && valid_dotted_ident(pre) => (core, Some(pre)),
        Some(_) => return None,
        None => (core_and_pre, None),
    };
    let mut parts = core.split('.');
    let major = parse_version_number(parts.next()?)?;
    let minor = parse_version_number(parts.next()?)?;
    let patch = parse_version_number(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre_raw {
        None => vec![PreIdent::Release],
        Some(pre) => {
            let mut idents = Vec::new();
            for ident in pre.split('.') {
                if ident.is_empty() {
                    return None;
                }
                if ident.bytes().all(|b| b.is_ascii_digit()) {
                    idents.push(PreIdent::Number(ident.parse().ok()?));
                } else {
                    idents.push(PreIdent::Text(ident.to_owned()));
                }
            }
            idents
        }
    };
    Some((major, minor, patch, pre))
}

fn valid_dotted_ident(value: &str) -> bool {
    value.split('.').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    })
}

fn parse_version_number(part: &str) -> Option<i64> {
    if part.is_empty()
        || (part.len() > 1 && part.starts_with('0'))
        || !part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    part.parse().ok()
}

fn compare_prerelease(left: &[PreIdent], right: &[PreIdent]) -> i32 {
    for (l, r) in left.iter().zip(right) {
        match (l, r) {
            (PreIdent::Number(a), PreIdent::Number(b)) => {
                if a != b {
                    return if a < b { -1 } else { 1 };
                }
            }
            (PreIdent::Text(a), PreIdent::Text(b)) => {
                if a != b {
                    return if a < b { -1 } else { 1 };
                }
            }
            (PreIdent::Number(_), PreIdent::Text(_)) => return -1,
            (PreIdent::Text(_), PreIdent::Number(_)) => return 1,
            (PreIdent::Release, PreIdent::Release) => {}
            (PreIdent::Release, _) => return 1,
            (_, PreIdent::Release) => return -1,
        }
    }
    match left.len().cmp(&right.len()) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

pub fn compare_versions(left: Option<&str>, right: Option<&str>) -> Option<i32> {
    let a = parse_semver(left)?;
    let b = parse_semver(right)?;
    if a.0 != b.0 || a.1 != b.1 || a.2 != b.2 {
        return Some(if (a.0, a.1, a.2) < (b.0, b.1, b.2) {
            -1
        } else {
            1
        });
    }
    Some(compare_prerelease(&a.3, &b.3))
}

fn normalize_origin(url: &str) -> Option<String> {
    let raw = url.trim();
    if raw.is_empty() {
        return None;
    }
    if !raw.contains("://") {
        let lower_raw = raw.to_ascii_lowercase();
        let scp_path = match lower_raw.split_once('@') {
            Some((user, rest)) => {
                if user.is_empty() || user.chars().any(char::is_whitespace) {
                    None
                } else {
                    rest.strip_prefix("github.com:")
                }
            }
            None => lower_raw.strip_prefix("github.com:"),
        };
        if let Some(path) = scp_path {
            let path = path.strip_suffix('/').unwrap_or(path);
            let (owner, rest) = path.split_once('/')?;
            if owner.is_empty()
                || owner.chars().any(char::is_whitespace)
                || rest.is_empty()
                || rest.contains('/')
                || rest.chars().any(char::is_whitespace)
            {
                return None;
            }
            let repo = rest.strip_suffix(".git").unwrap_or(rest);
            return Some(format!("{owner}/{repo}").to_ascii_lowercase());
        }
    }
    let lower = raw.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .or_else(|| lower.strip_prefix("ssh://"))
        .or_else(|| lower.strip_prefix("git://"))?;
    let (authority, path) = rest.split_once('/')?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    if host != "github.com" {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let slug = path.trim_matches('/');
    let slug = slug.strip_suffix(".git").unwrap_or(slug);
    Some(slug.to_owned())
}

pub fn is_official_origin_url(url: Option<&str>) -> bool {
    let Some(url) = url else { return false };
    match normalize_origin(url) {
        Some(slug) => OFFICIAL_ORIGIN_SLUGS.contains(&slug.as_str()),
        None => false,
    }
}

fn run_git(source_root: &Path, args: &[&str], git_cmd: Option<&str>) -> (i32, String) {
    let exe = git_cmd.unwrap_or("git");
    let mut command = Command::new(exe);
    command
        .arg("-C")
        .arg(source_root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0");
    let child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return (-1, String::new()),
    };
    let mut child = child;
    let deadline = std::time::Instant::now() + Duration::from_secs(GIT_TIMEOUT_SECONDS);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (-1, String::new());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return (-1, String::new()),
        }
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(_) => return (-1, String::new()),
    };
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.code().unwrap_or(-1), stdout)
}

fn concrete_version(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value == "0.0.0" {
        None
    } else {
        Some(value.to_owned())
    }
}

fn read_checkout_version(source_root: &Path, git_cmd: Option<&str>) -> Option<String> {
    // Oracle order: pyproject [project].version, then hermes_cli/__init__.py __version__,
    // then a release tag pointing at HEAD.
    if let Ok(text) = fs::read_to_string(source_root.join("pyproject.toml")) {
        let mut in_project = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                in_project = trimmed == "[project]";
                continue;
            }
            if !in_project {
                continue;
            }
            if let Some((key, value)) = trimmed.split_once('=') {
                if key.trim() == "version" {
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    if let Some(version) = concrete_version(value) {
                        return Some(version);
                    }
                }
            }
        }
    }
    if let Ok(text) = fs::read_to_string(source_root.join("hermes_cli").join("__init__.py")) {
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("__version__") {
                if let Some((_, value)) = rest.split_once('=') {
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    if let Some(version) = concrete_version(value) {
                        return Some(version);
                    }
                }
            }
        }
    }
    if source_root.join(".git").exists() {
        let (rc, out) = run_git(
            source_root,
            &["tag", "--points-at", "HEAD", "--list", "v[0-9]*"],
            git_cmd,
        );
        if rc == 0 {
            let version = out
                .lines()
                .filter_map(|tag| {
                    let raw = tag.trim();
                    let rest = raw.strip_prefix('v')?;
                    let core = rest.split(['-', '+']).next()?;
                    let mut parts = core.split('.');
                    let major = parse_version_number(parts.next()?)?;
                    let minor = parse_version_number(parts.next()?)?;
                    let patch = parts.next().and_then(parse_version_number).unwrap_or(0);
                    if parts.next().is_some() {
                        return None;
                    }
                    Some(((major, minor, patch), raw.to_owned()))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, tag)| tag);
            if let Some(tag) = version {
                if let Some(version) = concrete_version(&tag) {
                    return Some(version.trim_start_matches('v').to_owned());
                }
            }
        }
    }
    None
}

fn git_entry_is_link_or_junction(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(_) => false,
    }
}

fn has_linked_worktrees(source_root: &Path, git_cmd: Option<&str>) -> Option<String> {
    let (rc, out) = run_git(source_root, &["worktree", "list", "--porcelain"], git_cmd);
    if rc != 0 {
        return Some("git_inspection_failed".to_owned());
    }
    let count = out
        .lines()
        .filter(|line| line.trim_start().starts_with("worktree "))
        .count();
    if count > 1 {
        Some("has_linked_worktrees".to_owned())
    } else {
        None
    }
}

fn has_unpushed_commits(source_root: &Path, git_cmd: Option<&str>) -> (bool, Option<String>) {
    // Fail closed: a checkout whose remote refs cannot be verified is not safe to switch away from.
    let (rc_refs, refs) = run_git(
        source_root,
        &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"],
        git_cmd,
    );
    if rc_refs != 0 || refs.trim().is_empty() {
        return (true, Some("unverified_remote_refs".to_owned()));
    }
    let (rc_upstream, out) = run_git(source_root, &["rev-list", "--count", "@{u}..HEAD"], git_cmd);
    if rc_upstream == 0
        && out.trim().bytes().all(|b| b.is_ascii_digit())
        && out.trim().parse::<u64>().unwrap_or(0) > 0
    {
        return (true, Some("unpushed_commits".to_owned()));
    }
    let (rc_all, out_all) = run_git(
        source_root,
        &[
            "rev-list",
            "--count",
            "HEAD",
            "--branches",
            "--tags",
            "--not",
            "--remotes=origin",
        ],
        git_cmd,
    );
    let out_all = out_all.trim();
    if rc_all != 0 || out_all.is_empty() || !out_all.bytes().all(|b| b.is_ascii_digit()) {
        return (true, Some("git_inspection_failed".to_owned()));
    }
    if out_all.parse::<u64>().unwrap_or(0) > 0 {
        (true, Some("unpushed_commits".to_owned()))
    } else {
        (false, None)
    }
}

fn unquote_git_path(raw: &str) -> String {
    let text = raw.trim();
    let text = if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        &text[1..text.len() - 1]
    } else {
        text
    };
    text.replace('\\', "/")
}

fn is_disposable_ignored_path(rel_path: &str) -> bool {
    let cleaned = unquote_git_path(rel_path);
    let cleaned = cleaned.trim_matches('/');
    if cleaned.is_empty() {
        return true;
    }
    cleaned
        .split('/')
        .filter(|part| !part.is_empty())
        .any(|part| {
            let lower = part.to_ascii_lowercase();
            DISPOSABLE_IGNORED_NAMES.contains(&lower.as_str())
                || DISPOSABLE_IGNORED_SUFFIXES
                    .iter()
                    .any(|suffix| lower.ends_with(suffix))
        })
}

fn parse_porcelain_status(status: &str) -> (bool, bool) {
    let mut uncommitted = false;
    let mut local_ignored = false;
    for line in status.lines() {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("!! ") {
            if !is_disposable_ignored_path(rest) {
                local_ignored = true;
            }
        } else {
            uncommitted = true;
        }
    }
    (uncommitted, local_ignored)
}

// ---------------------------------------------------------------------------
// Trusted launcher template + generated output validation
// ---------------------------------------------------------------------------

const MODULE_EVICTION: &str = "    # Same atomic-snapshot eviction as plugins_loader._evict_modules: a comprehension\n    walks the live dict and can race a concurrent import (#132259).\n    for name in list(sys.modules):\n        if name.split('.')[0] in ('hermes_cli', 'hermes_bootstrap', 'hermes_constants', 'pm'):\n            sys.modules.pop(name, None)\n";

/// Comparison only: v0.23.6 predates the snapshot fix in 283116f8d1e. Never publish this loop.
const V0236_MODULE_EVICTION: &str = "    for name in [n for n in sys.modules if n.split('.')[0] in ('hermes_cli', 'hermes_bootstrap', 'hermes_constants', 'pm')]:\n        del sys.modules[name]\n";

const CLOSURE_REPAIR_TEMPLATE: &str = r###"def _hermes_closure_repair():
    import contextlib, hashlib, io, shutil, subprocess
    from pathlib import Path
    root = Path(__ROOT__)
    git = root / '.git'
    try:
        if git.is_file():
            text = git.read_text(encoding='utf-8-sig').strip()
            git = root / text[7:].strip() if text.startswith('gitdir:') else git
        fields = dict(line.partition('=')[::2] for line in (git / __MARKER__).read_text(encoding='utf-8-sig').splitlines())
    except OSError:
        return
    pre = fields.get('pre', '').strip()
    if not re.fullmatch('[0-9a-f]{40}|[0-9a-f]{64}', pre):
        return
    closure = git / __CLOSURE_DIR__ / pre
    files = (*__CLOSURE__, __INIT__)

    def blob_id(data):
        return hashlib.new('sha1' if len(pre) == 40 else 'sha256', b'blob %d\0' % len(data) + data).hexdigest()

    def verified():
        try:
            listed = dict(line.split(' ', 1)[::-1] for line in (closure / __MANIFEST__).read_text(encoding='utf-8-sig').splitlines())
            return (set(listed) == set(files) and listed[__INIT__] == blob_id(b'')
                    and all(blob_id((closure / rel).read_bytes()) == oid for rel, oid in listed.items()))
        except (OSError, ValueError):
            return False

    if not verified():
        exe = fields.get('git', '').strip()
        if not (os.path.isabs(exe) and os.path.isfile(exe)):
            names = ('git.exe',) if os.name == 'nt' else ('git',)
            exe = next((os.path.join(d, n) for d in os.environ.get('PATH', '').split(os.pathsep) if os.path.isabs(d)
                        for n in names if os.path.isfile(os.path.join(d, n))), '')
        if not exe:
            return

        def git_out(*args):
            done = subprocess.run([exe, '--no-replace-objects', '-C', str(root), *args], capture_output=True, timeout=60,
                                  stdin=subprocess.DEVNULL, creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
            if done.returncode != 0:
                raise OSError(done.stderr)
            return done.stdout

        staging = closure.with_name('.%s.%d.launch' % (pre, os.getpid()))
        try:
            ids = {}
            for entry in git_out('ls-tree', '-z', '--full-tree', pre, '--', *__CLOSURE__).split(b'\0'):
                meta, _, rel = entry.decode('utf-8', 'replace').partition('\t')
                if meta.split()[1:2] == ['blob']:
                    ids[rel] = meta.split()[2]
            blobs = {__INIT__: b''}
            for rel in __CLOSURE__:
                blobs[rel] = git_out('cat-file', 'blob', ids[rel])
                if blob_id(blobs[rel]) != ids[rel]:  # an object that inflates to bytes pre never had
                    raise OSError('%s does not hash to %s' % (rel, ids[rel]))
            blobs[__MANIFEST__] = ''.join('%s %s\n' % (blob_id(data), rel) for rel, data in blobs.items()).encode('utf-8')
            for rel, data in blobs.items():
                (staging / rel).parent.mkdir(parents=True, exist_ok=True)
                (staging / rel).write_bytes(data)
            shutil.rmtree(closure, ignore_errors=True)
            os.replace(staging, closure)
        except (OSError, KeyError, subprocess.SubprocessError):
            pass
        finally:
            shutil.rmtree(staging, ignore_errors=True)
        if not verified():
            return
"###;

const CLOSURE_REPAIR_TAIL: &str = r###"    tree = os.path.normcase(os.path.realpath(root))
    sys.path[:] = [str(closure)] + [p for p in sys.path if p and os.path.normcase(os.path.realpath(p)) != tree
                                    and not os.path.normcase(os.path.realpath(p)).startswith(tree + os.sep)]
    sys.dont_write_bytecode = True
    said = io.StringIO()
    restored = False
    try:
        with contextlib.redirect_stderr(said):
            from hermes_cli import _early_recovery
            restored = _early_recovery.restore_interrupted_pull(root)
    except Exception as exc:
        said.write('hermes: the checkout cannot start after an interrupted `hermes update`, and it was not '
                   'repaired: %s\n' % (exc,))
    if restored:
        sys.stderr.write('hermes: the checkout could not start after an interrupted `hermes update`; '
                         'repaired it with the recovery code saved before the update.\n' + said.getvalue())
        _early_recovery.relaunch_after_restore()
    sys.stderr.write(said.getvalue() or 'hermes: the checkout cannot start after an interrupted `hermes update`; '
                     'launch again once the update that owns it finishes.\n')
    raise SystemExit(1)
"###;

fn py_repr(value: &str) -> String {
    let mut out = String::from("'");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

fn absolute_root(root: &Path) -> String {
    fs::canonicalize(root)
        .unwrap_or_else(|_| {
            if root.is_absolute() {
                root.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(root))
                    .unwrap_or_else(|_| root.to_path_buf())
            }
        })
        .to_string_lossy()
        .into_owned()
}

fn closure_repair(root: &str) -> String {
    let root_repr = py_repr(root);
    CLOSURE_REPAIR_TEMPLATE
        .replace("__MARKER__", &py_repr("hermes-update-pull"))
        .replace("__CLOSURE_DIR__", &py_repr("hermes-update-recovery"))
        .replace("__MANIFEST__", &py_repr("MANIFEST"))
        .replace("__INIT__", &py_repr("hermes_cli/__init__.py"))
        .replace(
            "__CLOSURE__",
            "('hermes_cli/_early_recovery.py', 'hermes_cli/update_lock.py', 'hermes_cli/update_custody.py')",
        )
        .replace("__ROOT__", &root_repr)
}

fn launcher_script(name: &str, root: &Path) -> Option<String> {
    let (module, func) = match name {
        "hermes" => ("hermes_cli.main", "main"),
        "hermes-acp" => ("acp_adapter.entry", "main"),
        _ => return None,
    };
    let root = absolute_root(root);
    let root_repr = py_repr(&root);
    let repair = format!(
        "{}{}{}",
        closure_repair(&root),
        MODULE_EVICTION,
        CLOSURE_REPAIR_TAIL
    );
    let script = format!(
        "import os, re, sys\n\
         import contextlib, hashlib, io, pathlib, shutil, subprocess\n\
         os.environ.pop('PYTHONHOME', None)\n\
         os.environ.pop('PYTHONPATH', None)\n\
         sys.path.insert(0, ROOT_REPR)\n\
         REPAIR\
         if sys.argv[1:2] == ['--print-runtime-command']:\n\
         \x20\x20\x20\x20sys.dont_write_bytecode = True\n\
         \x20\x20\x20\x20from pathlib import Path\n\
         \x20\x20\x20\x20try:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20from hermes_cli import _early_recovery\n\
         \x20\x20\x20\x20except Exception as exc:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20if _hermes_closure_repair() or not isinstance(exc, ImportError):\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20raise\n\
         \x20\x20\x20\x20\x20\x20\x20\x20_early_recovery = None  # a tree without the repair: the imports below report real damage\n\
         \x20\x20\x20\x20if _early_recovery is not None and _early_recovery.restore_interrupted_pull(Path(ROOT_REPR)):\n\
         \x20\x20\x20\x20\x20\x20\x20\x20_early_recovery.relaunch_after_restore()\n\
         \x20\x20\x20\x20from hermes_constants import get_default_hermes_root\n\
         \x20\x20\x20\x20os.environ['HERMES_HOME'] = os.environ.get('HERMES_HOME') or str(get_default_hermes_root())\n\
         \x20\x20\x20\x20from hermes_cli._launchers import print_runtime_command\n\
         \x20\x20\x20\x20print_runtime_command(Path(ROOT_REPR), sys.argv[2:])\n\
         \x20\x20\x20\x20sys.exit(0)\n\
         sys._hermes_pin_default_home = True\n\
         try:\n\
         \x20\x20\x20\x20import hermes_bootstrap\n\
         except Exception:\n\
         \x20\x20\x20\x20_hermes_closure_repair()\n\
         \x20\x20\x20\x20raise\n\
         if not os.environ.get('HERMES_HOME'):\n\
         \x20\x20\x20\x20from hermes_constants import get_default_hermes_root\n\
         \x20\x20\x20\x20os.environ['HERMES_HOME'] = str(get_default_hermes_root())\n\
         if sys.argv[1:2] == ['--run-module']:\n\
         \x20\x20\x20\x20import runpy\n\
         \x20\x20\x20\x20if len(sys.argv) < 3: sys.exit('hermes: --run-module needs a module')\n\
         \x20\x20\x20\x20module = sys.argv.pop(2)\n\
         \x20\x20\x20\x20del sys.argv[1]\n\
         \x20\x20\x20\x20runpy.run_module(module, run_name='__main__', alter_sys=True)\n\
         \x20\x20\x20\x20sys.exit(0)\n\
         from MODULE import FUNC\n\
         sys.argv[0] = re.sub(r'(-script\\.pyw|\\.exe)?$', '', sys.argv[0])\n\
         sys.exit(FUNC())\n"
    );
    Some(
        script
            .replace("MODULE", module)
            .replace("FUNC", func)
            .replace("REPAIR", &repair)
            .replace("ROOT_REPR", &root_repr),
    )
}

fn store_python(root: &Path) -> Option<PathBuf> {
    let runtime = root.join(".hermes").join("runtime");
    let facts = fs::read_to_string(runtime.join("facts.json")).ok()?;
    let facts = facts.strip_prefix('\u{feff}').unwrap_or(&facts);
    let value: serde_json::Value = serde_json::from_str(facts).ok()?;
    let entry = value
        .get("packages")?
        .get("python")?
        .get("entry")?
        .as_str()?;
    if entry.is_empty() {
        return None;
    }
    let rel = if cfg!(windows) {
        "python.exe"
    } else {
        "bin/python3"
    };
    let candidate = runtime.join(entry).join(rel);
    candidate.is_file().then_some(candidate)
}

fn zip_main_py(path: &Path) -> Option<(Vec<u8>, Vec<u8>)> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 22 {
        return None;
    }
    let read_u16 = |buffer: &[u8], offset: usize| -> Option<usize> {
        Some(u16::from_le_bytes(buffer.get(offset..offset + 2)?.try_into().ok()?) as usize)
    };
    let read_u32 = |buffer: &[u8], offset: usize| -> Option<usize> {
        Some(u32::from_le_bytes(buffer.get(offset..offset + 4)?.try_into().ok()?) as usize)
    };
    let mut eocd_pos = None;
    let lowest = bytes.len().saturating_sub(65_557);
    for position in (lowest..=bytes.len() - 22).rev() {
        if bytes.get(position..position + 4) == Some(b"PK\x05\x06".as_slice()) {
            let comment = read_u16(&bytes, position + 20)?;
            if position + 22 + comment == bytes.len() {
                eocd_pos = Some(position);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos?;
    let entry_count = read_u16(&bytes, eocd_pos + 10)?;
    let central_size = read_u32(&bytes, eocd_pos + 12)?;
    let central_offset_stored = read_u32(&bytes, eocd_pos + 16)?;
    if eocd_pos < central_size {
        return None;
    }
    let central_actual = eocd_pos - central_size;
    let concat = central_actual.checked_sub(central_offset_stored)?;
    let mut cursor = central_actual;
    let mut found: Option<(usize, usize, usize)> = None;
    let mut names = Vec::new();
    for _ in 0..entry_count {
        if bytes.get(cursor..cursor + 4)? != b"PK\x01\x02" {
            return None;
        }
        let method = read_u16(&bytes, cursor + 10)?;
        let compressed = read_u32(&bytes, cursor + 20)?;
        let name_len = read_u16(&bytes, cursor + 28)?;
        let extra_len = read_u16(&bytes, cursor + 30)?;
        let comment_len = read_u16(&bytes, cursor + 32)?;
        let local_stored = read_u32(&bytes, cursor + 42)?;
        let name = bytes.get(cursor + 46..cursor + 46 + name_len)?;
        names.push(String::from_utf8_lossy(name).into_owned());
        if name == b"__main__.py" {
            found = Some((method, compressed, local_stored));
        }
        cursor += 46 + name_len + extra_len + comment_len;
    }
    if names != ["__main__.py"] {
        return None;
    }
    let (method, compressed, local_stored) = found?;
    if method != 0 {
        return None;
    }
    let local_offset = concat.checked_add(local_stored)?;
    if bytes.get(local_offset..local_offset + 4)? != b"PK\x03\x04" {
        return None;
    }
    let name_len = read_u16(&bytes, local_offset + 26)?;
    let extra_len = read_u16(&bytes, local_offset + 28)?;
    if name_len < 2 || bytes.get(local_offset + 30..local_offset + 30 + name_len)? != b"__main__.py"
    {
        return None;
    }
    let data_start = local_offset + 30 + name_len + extra_len;
    let data = bytes.get(data_start..data_start + compressed)?.to_vec();
    Some((bytes[..local_offset].to_vec(), data))
}

fn exe_launcher_python(path: &Path) -> Option<PathBuf> {
    let (prefix, _) = zip_main_py(path)?;
    let search_from = prefix
        .iter()
        .rposition(|byte| *byte == 0)
        .map(|index| index + 1)
        .unwrap_or(0);
    let relative = prefix
        .get(search_from..)?
        .windows(2)
        .position(|window| window == b"#!")?;
    let start = search_from + relative;
    let mut shebang = prefix.get(start + 2..)?;
    while shebang
        .last()
        .is_some_and(|byte| *byte == b'\r' || *byte == b'\n')
    {
        shebang = &shebang[..shebang.len() - 1];
    }
    if !shebang.ends_with(b" -I") || shebang.contains(&b'\n') {
        return None;
    }
    let decoded = std::str::from_utf8(&shebang[..shebang.len() - 3]).ok()?;
    Some(PathBuf::from(decoded.trim_matches('"')))
}

fn regular_output(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return false;
        };
        current.push(part);
        if git_entry_is_link_or_junction(&current) {
            return false;
        }
    }
    path.is_file()
}

pub fn generated_launcher(path: &Path, root: &Path, python: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if !WINDOWS_BIN_LAUNCHERS.contains(&stem) {
        return false;
    }
    if git_entry_is_link_or_junction(path) || !path.is_file() {
        return false;
    }
    let Some(script) = launcher_script(stem, root) else {
        return false;
    };
    let variant = script.replace(MODULE_EVICTION, V0236_MODULE_EVICTION);
    let scripts = [script, variant];
    let suffix = match path.extension().and_then(|extension| extension.to_str()) {
        None => "",
        Some("exe") => ".exe",
        Some("cmd") => ".cmd",
        Some(_) => return false,
    };
    if suffix == ".exe" {
        let Some((_, main)) = zip_main_py(path) else {
            return false;
        };
        return exe_launcher_python(path).as_deref() == Some(python)
            && scripts
                .iter()
                .any(|candidate| main.as_slice() == candidate.as_bytes());
    }
    if suffix == ".cmd" {
        let Ok(bytes) = fs::read(path) else {
            return false;
        };
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let Ok(text) = std::str::from_utf8(bytes) else {
            return false;
        };
        let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        return scripts.iter().any(|candidate| {
            let encoded = base64_encode(candidate.as_bytes());
            let expected_body = format!(
                "@echo off\r\n\"{}\" -I -c \"import base64; exec(base64.b64decode('{}'))\" %*\r\n",
                python.to_string_lossy(),
                encoded
            );
            let expected: Vec<&str> = expected_body
                .lines()
                .filter(|line| !line.is_empty())
                .collect();
            lines == expected
        });
    }
    if !suffix.is_empty() {
        return false;
    }
    let Ok(body) = fs::read(path) else {
        return false;
    };
    let python_str = python.to_string_lossy();
    scripts.iter().any(|candidate| {
        let command = shell_join(&[&python_str, "-I", "-c", candidate]);
        let expected = format!("#!/bin/sh\nexec {command} \"$@\"\n");
        body == expected.as_bytes()
    })
}

fn base64_encode(input: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(input)
}

fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%_+=:,./-".contains(&b))
    {
        return arg.to_owned();
    }
    let mut out = String::from("'");
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn shell_join(args: &[&str]) -> String {
    args.iter()
        .map(|arg| shell_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn are_generated_launchers(root: &Path, files: &[PathBuf]) -> bool {
    let Some(python) = store_python(root) else {
        return false;
    };
    !files.is_empty()
        && files
            .iter()
            .all(|path| generated_launcher(path, root, &python))
}

fn read_utf8_bom_strip(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec()).ok()
}

pub fn read_install_stamp(directory: &Path) -> Option<serde_json::Value> {
    let text = read_utf8_bom_strip(&directory.join("install-stamp.json"))?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.is_object().then_some(value)
}

pub fn bootstrap_stamp_matches(root: &Path, directory: &Path, commit: &str) -> bool {
    if !regular_output(root, &directory.join("install-stamp.json")) {
        return false;
    }
    let Some(stamp) = read_install_stamp(directory) else {
        return false;
    };
    let expected_source = if directory == root { "git" } else { "local" };
    stamp.get("commit").and_then(|v| v.as_str()) == Some(commit)
        && stamp.get("dirty").and_then(|v| v.as_bool()) == Some(false)
        && stamp.get("source").and_then(|v| v.as_str()) == Some(expected_source)
        && if directory == root {
            stamp.get("distribution").is_none_or(|v| v.is_null())
        } else {
            stamp.get("distribution").and_then(|v| v.as_str()) == Some("desktop-app")
        }
        && stamp.get("payload").and_then(|v| v.as_str()) == Some("bootstrap")
        && stamp.get("updateMechanism").and_then(|v| v.as_str()) == Some("self")
}

pub fn installer_desktop_output(root: &Path, release: &Path, commit: &str) -> bool {
    if git_entry_is_link_or_junction(release) || !release.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(release) else {
        return false;
    };
    let entries: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
    if entries.len() != 1 {
        return false;
    }
    let app = entries[0].path();
    let app_name = entries[0].file_name();
    let app_name = app_name.to_string_lossy();
    let (binaries, resources): (Vec<PathBuf>, PathBuf) = match app_name.as_ref() {
        "mac" | "mac-arm64" => {
            let contents = app.join("Hermes.app").join("Contents");
            (
                vec![contents.join("MacOS").join("Hermes")],
                contents.join("Resources"),
            )
        }
        "win-unpacked" | "win-ia32-unpacked" | "win-arm64-unpacked" => {
            (vec![app.join("Hermes.exe")], app.join("resources"))
        }
        "linux-unpacked" | "linux-arm64-unpacked" => (
            vec![app.join("hermes"), app.join("Hermes")],
            app.join("resources"),
        ),
        _ => return false,
    };
    binaries.iter().any(|path| regular_output(root, path))
        && bootstrap_stamp_matches(root, &resources, commit)
}

fn utf16_key(name: &std::ffi::OsStr) -> Vec<u16> {
    name.to_string_lossy().encode_utf16().collect()
}

fn frontend_children(directory: &Path) -> Option<Vec<PathBuf>> {
    let mut children: Vec<PathBuf> = fs::read_dir(directory)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    children.sort_by(|left, right| {
        right
            .file_name()
            .map(utf16_key)
            .unwrap_or_default()
            .cmp(&left.file_name().map(utf16_key).unwrap_or_default())
    });
    Some(children)
}

fn intact_frontend(root: &Path, output: &Path, product: &str) -> bool {
    let marker = output.join(".hermes-product");
    let receipt = output.join("hermes-build.json");
    if !regular_output(root, &marker)
        || !regular_output(root, &receipt)
        || !regular_output(root, &output.join("index.html"))
    {
        return false;
    }
    if fs::read(&marker).ok().as_deref() != Some(b"hermes-frontend-product-v1\n".as_slice()) {
        return false;
    }
    let Some(text) = read_utf8_bom_strip(&receipt) else {
        return false;
    };
    let Ok(saved) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    if saved.get("schema").and_then(|v| v.as_i64()) != Some(1)
        || saved.get("product").and_then(|v| v.as_str()) != Some(product)
    {
        return false;
    }
    let Some(expected_hash) = saved.get("outputHash").and_then(|v| v.as_str()) else {
        return false;
    };
    let mut digest = Sha256::new();
    fn walk(
        root: &Path,
        output: &Path,
        directory: &Path,
        digest: &mut Sha256,
        marker: &Path,
        receipt: &Path,
    ) -> bool {
        let Some(mut pending) = frontend_children(directory) else {
            return false;
        };
        while let Some(path) = pending.pop() {
            if path == marker || path == receipt {
                continue;
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.starts_with("._")
                || matches!(
                    name.as_str(),
                    ".DS_Store" | ".localized" | "Thumbs.db" | "Desktop.ini"
                )
            {
                continue;
            }
            if git_entry_is_link_or_junction(&path) {
                return false;
            }
            let Ok(relative) = path.strip_prefix(output) else {
                return false;
            };
            let rel = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            digest.update(rel.as_bytes());
            digest.update([0]);
            if path.is_dir() {
                digest.update(b"directory\0");
                if !walk(root, output, &path, digest, marker, receipt) {
                    return false;
                }
            } else if path.is_file() {
                let Ok(bytes) = fs::read(&path) else {
                    return false;
                };
                digest.update(bytes);
                digest.update([0]);
            } else {
                return false;
            }
        }
        true
    }
    if !walk(root, output, output, &mut digest, &marker, &receipt) {
        return false;
    }
    let actual: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    actual == expected_hash
}

fn idle_web_build_lock(root: &Path) -> bool {
    let path = root.join(".web_ui_build.lock");
    if !regular_output(root, &path) {
        return false;
    }
    fs::metadata(&path)
        .map(|meta| meta.len() == 0)
        .unwrap_or(false)
}

fn only_installer_outputs(
    root: &Path,
    status: &str,
    commit: Option<&str>,
    branch: Option<&str>,
) -> bool {
    let ignored: BTreeSet<String> = status
        .lines()
        .filter_map(|line| line.strip_prefix("!! "))
        .filter(|rest| !is_disposable_ignored_path(rest))
        .map(|rest| unquote_git_path(rest).trim_end_matches('/').to_owned())
        .collect();
    let release = "apps/desktop/release";
    let known = BTreeSet::from([
        ".hermes".to_owned(),
        release.to_owned(),
        "install-stamp.json".to_owned(),
        ".bytecode-fingerprint".to_owned(),
        ".web_ui_build.lock".to_owned(),
        "hermes_cli/web_dist".to_owned(),
        "apps/desktop/dist-webapp".to_owned(),
    ]);
    if !ignored.contains(".hermes") || ignored.difference(&known).next().is_some() {
        return false;
    }
    let local = root.join(".hermes");
    let commands = local.join("bin");
    if git_entry_is_link_or_junction(&local)
        || git_entry_is_link_or_junction(&commands)
        || !local.is_dir()
        || !commands.is_dir()
    {
        return false;
    }
    let Ok(local_entries) = fs::read_dir(&local) else {
        return false;
    };
    let local_entries: Vec<PathBuf> = local_entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    if local_entries != [commands.clone()] {
        return false;
    }
    let Ok(command_entries) = fs::read_dir(&commands) else {
        return false;
    };
    let files: Vec<PathBuf> = command_entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    if !are_generated_launchers(root, &files) {
        return false;
    }
    if ignored.len() == 1 && ignored.contains(".hermes") {
        return true;
    }
    let Some(commit) = commit else {
        return false;
    };
    let receipt = root.join(BOOTSTRAP_RECEIPT);
    if !regular_output(root, &receipt) {
        return false;
    }
    let Some(text) = read_utf8_bom_strip(&receipt) else {
        return false;
    };
    let Ok(marker) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    if marker.get("schemaVersion").and_then(|v| v.as_i64()) != Some(1)
        || marker.get("pinnedCommit").and_then(|v| v.as_str()) != Some(commit)
    {
        return false;
    }
    if ignored.contains("install-stamp.json") && !bootstrap_stamp_matches(root, root, commit) {
        return false;
    }
    if ignored.contains(".bytecode-fingerprint") {
        let fingerprint = root.join(".bytecode-fingerprint");
        let reference = match branch {
            Some(branch) => format!("refs/heads/{branch}"),
            None => "HEAD".to_owned(),
        };
        if !regular_output(root, &fingerprint) {
            return false;
        }
        if read_utf8_bom_strip(&fingerprint).as_deref()
            != Some(format!("git:{reference}:{commit}").as_str())
        {
            return false;
        }
    }
    if ignored.contains(release) && !installer_desktop_output(root, &root.join(release), commit) {
        return false;
    }
    if ignored.contains(".web_ui_build.lock") && !idle_web_build_lock(root) {
        return false;
    }
    for (path, product) in [
        ("hermes_cli/web_dist", "web"),
        ("apps/desktop/dist-webapp", "webapp"),
    ] {
        if ignored.contains(path) && !intact_frontend(root, &root.join(path), product) {
            return false;
        }
    }
    true
}

fn default_managed_path(source_root: &Path, hermes_home: &Path) -> (bool, bool) {
    let default_candidate = hermes_home.join("hermes-agent");
    let matches = normalize_path_key(source_root) == normalize_path_key(&default_candidate);
    let expected = fs::canonicalize(hermes_home)
        .unwrap_or_else(|_| hermes_home.to_path_buf())
        .join("hermes-agent");
    let redirected = git_entry_is_link_or_junction(&default_candidate)
        || (default_candidate.exists()
            && normalize_path_key(&default_candidate) != normalize_path_key(&expected));
    let symlinked = git_entry_is_link_or_junction(source_root) || (redirected && matches);
    (!symlinked && matches, symlinked)
}

fn normalize_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy().replace('\\', "/");
    let text = text.trim_end_matches('/');
    text.to_ascii_lowercase()
}

pub fn inspect_git_state(
    source_root: &Path,
    hermes_home: &Path,
    git_cmd: Option<&str>,
) -> SourceGitState {
    let git_entry = source_root.join(".git");
    let is_git_repo = git_entry.exists();
    let is_worktree = git_entry.is_file();
    let (default_managed, symlinked) = default_managed_path(source_root, hermes_home);
    let version = read_checkout_version(source_root, git_cmd);
    if !is_git_repo {
        return SourceGitState {
            is_git_repo: false,
            is_worktree: false,
            is_clean: false,
            has_unpushed_commits: true,
            origin_url: None,
            is_official_origin: false,
            branch: None,
            commit: None,
            commit_date: None,
            version,
            is_default_managed_path: default_managed,
            safe_to_delete: false,
            keep_reasons: vec!["not_a_git_repo".to_owned()],
            safe_to_switch: false,
        };
    }
    let mut keep_reasons: Vec<String> = Vec::new();
    if symlinked {
        keep_reasons.push("symlinked_checkout".to_owned());
    } else if !default_managed {
        keep_reasons.push("custom_checkout_path".to_owned());
    }
    if is_worktree {
        keep_reasons.push("worktree_checkout".to_owned());
    } else if let Some(reason) = has_linked_worktrees(source_root, git_cmd) {
        keep_reasons.push(reason);
    }
    let (rc_status, status_out) = run_git(
        source_root,
        &[
            "status",
            "--porcelain",
            "--ignored=matching",
            "--untracked-files=normal",
        ],
        git_cmd,
    );
    let mut is_clean;
    if rc_status != 0 {
        is_clean = false;
        keep_reasons.push("git_inspection_failed".to_owned());
    } else {
        let (uncommitted, local_ignored) = parse_porcelain_status(&status_out);
        is_clean = !uncommitted && !local_ignored;
        if uncommitted {
            keep_reasons.push("uncommitted_changes".to_owned());
        }
        if local_ignored {
            keep_reasons.push("ignored_local_files".to_owned());
        }
    }
    let (rc_stash, stash_out) = run_git(source_root, &["stash", "list"], git_cmd);
    if rc_stash == 0 && !stash_out.is_empty() {
        is_clean = false;
        keep_reasons.push("stashed_changes".to_owned());
    }
    let (rc_origin, origin_out) = run_git(source_root, &["remote", "get-url", "origin"], git_cmd);
    let origin_url = (rc_origin == 0 && !origin_out.is_empty()).then_some(origin_out);
    let official_origin = is_official_origin_url(origin_url.as_deref());
    if rc_origin == -1 {
        keep_reasons.push("git_inspection_failed".to_owned());
    } else if !official_origin {
        keep_reasons.push("non_official_remote".to_owned());
    }
    let (has_unpushed, unpushed_reason) = has_unpushed_commits(source_root, git_cmd);
    if let Some(reason) = unpushed_reason {
        keep_reasons.push(reason);
    }
    let (rc_branch, branch_out) =
        run_git(source_root, &["rev-parse", "--abbrev-ref", "HEAD"], git_cmd);
    let branch =
        (rc_branch == 0 && !branch_out.is_empty() && branch_out != "HEAD").then_some(branch_out);
    let (rc_head, head_out) = run_git(source_root, &["rev-parse", "HEAD"], git_cmd);
    let commit = (rc_head == 0
        && head_out.len() == 40
        && head_out
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(head_out);
    let (rc_ct, ct_out) = run_git(source_root, &["log", "-1", "--format=%ct", "HEAD"], git_cmd);
    let commit_date = (rc_ct == 0).then(|| ct_out.parse::<i64>().ok()).flatten();
    let deduped: Vec<String> = {
        let mut seen = BTreeSet::new();
        keep_reasons
            .into_iter()
            .filter(|reason| seen.insert(reason.clone()))
            .collect()
    };
    let safe_to_delete = is_git_repo
        && !is_worktree
        && is_clean
        && !has_unpushed
        && official_origin
        && default_managed
        && deduped.is_empty();
    let safe_to_switch = safe_to_delete
        || (deduped == ["ignored_local_files".to_owned()]
            && only_installer_outputs(
                source_root,
                &status_out,
                commit.as_deref(),
                branch.as_deref(),
            ));
    SourceGitState {
        is_git_repo,
        is_worktree,
        is_clean,
        has_unpushed_commits: has_unpushed,
        origin_url,
        is_official_origin: official_origin,
        branch,
        commit,
        commit_date,
        version,
        is_default_managed_path: default_managed,
        safe_to_delete,
        keep_reasons: deduped,
        safe_to_switch,
    }
}

// ---------------------------------------------------------------------------
// Profile stores + downgrade risk
// ---------------------------------------------------------------------------

pub fn read_state_db_schema_version(db_path: &Path) -> Result<Option<i64>, String> {
    match fs::symlink_metadata(db_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    let connection = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let busy = Duration::from_secs(1);
    let _ = connection.busy_timeout(busy);
    let row: Option<(rusqlite::types::Value, String)> = connection
        .query_row(
            "SELECT version, typeof(version) FROM schema_version LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })
        .map_err(|error| error.to_string())?;
    let Some((value, kind)) = row else {
        return Err("Missing or invalid schema version".to_owned());
    };
    match value {
        rusqlite::types::Value::Integer(version) if kind == "integer" => Ok(Some(version)),
        _ => Err("Missing or invalid schema version".to_owned()),
    }
}

fn profile_has_identity(home: &Path) -> bool {
    PROFILE_IDENTITY_MARKERS.iter().any(|marker| {
        let path = home.join(marker);
        path.is_file()
            || fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

pub fn profile_homes(hermes_home: &Path) -> Vec<(String, PathBuf)> {
    let mut homes = vec![("default".to_owned(), hermes_home.to_path_buf())];
    let profiles_dir = hermes_home.join("profiles");
    let Ok(entries) = fs::read_dir(&profiles_dir) else {
        return homes;
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if name == "default" || !valid_profile_id(&name) {
            continue;
        }
        let home = profiles_dir.join(&name);
        let tombstone = profiles_dir.join(".deleted").join(&name);
        if home.is_dir() && profile_has_identity(&home) && !tombstone.exists() {
            homes.push((name, home));
        }
    }
    homes
}

fn valid_profile_id(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

pub fn assess_downgrade_risk(
    source_root: Option<&Path>,
    hermes_home: &Path,
    source_git: Option<&SourceGitState>,
    bundle_version: Option<&str>,
    bundle_commit: Option<&str>,
    bundle_commit_date: Option<i64>,
    bundle_schema_version: Option<i64>,
    git_cmd: Option<&str>,
) -> DowngradeRisk {
    let mut reasons: Vec<String> = Vec::new();
    let source_version = source_git.and_then(|state| state.version.clone());
    let mut newer_than_bundle = false;
    if let Some(comparison) = compare_versions(source_version.as_deref(), bundle_version) {
        if comparison > 0 {
            newer_than_bundle = true;
            reasons.push("source_version_newer".to_owned());
        }
    }
    if let (Some(source_root), Some(source_git), Some(bundle_commit)) =
        (source_root, source_git, bundle_commit)
    {
        let bundle_valid =
            bundle_commit.len() == 40 && bundle_commit.bytes().all(|b| b.is_ascii_hexdigit());
        if source_git.is_git_repo
            && source_git.commit.is_some()
            && bundle_valid
            && source_git
                .commit
                .as_deref()
                .is_some_and(|commit| !commit.eq_ignore_ascii_case(bundle_commit))
        {
            let (rc_ahead, _) = run_git(
                source_root,
                &["merge-base", "--is-ancestor", bundle_commit, "HEAD"],
                git_cmd,
            );
            if rc_ahead == 0 {
                newer_than_bundle = true;
                reasons.push("source_commit_ahead".to_owned());
            } else if let (Some(source_date), Some(bundle_date)) =
                (source_git.commit_date, bundle_commit_date)
            {
                if source_date > bundle_date {
                    let (rc_behind, _) = run_git(
                        source_root,
                        &["merge-base", "--is-ancestor", "HEAD", bundle_commit],
                        git_cmd,
                    );
                    if rc_behind != 0 {
                        newer_than_bundle = true;
                        reasons.push("source_commit_newer".to_owned());
                    }
                }
            }
        }
    }
    let bundle_schema =
        bundle_schema_version.or_else(|| Some(crate::persistence::store_schema_version()));
    let mut max_db_schema: Option<i64> = None;
    for (_, home) in profile_homes(hermes_home) {
        match read_state_db_schema_version(&home.join("state.db")) {
            Ok(Some(version)) => {
                if max_db_schema.is_none_or(|current| version > current) {
                    max_db_schema = Some(version);
                }
            }
            Ok(None) => {}
            Err(_) => reasons.push("state_db_schema_unavailable".to_owned()),
        }
    }
    if max_db_schema.is_some() && bundle_schema.is_none() {
        reasons.push("state_db_schema_unavailable".to_owned());
    }
    let schema_newer =
        matches!((bundle_schema, max_db_schema), (Some(bundle), Some(max)) if max > bundle);
    if schema_newer {
        reasons.push("state_db_schema_newer".to_owned());
    }
    let warning = if schema_newer {
        Some(format!(
            "Your existing Hermes data uses database schema v{}, which is newer than this bundled release (schema v{}). Switching may cause data or session incompatibility.",
            max_db_schema.unwrap_or_default(),
            bundle_schema.unwrap_or_default()
        ))
    } else if newer_than_bundle {
        let src_label = source_version
            .clone()
            .or_else(|| {
                source_git
                    .and_then(|state| state.commit.as_ref())
                    .map(|commit| commit.chars().take(8).collect())
            })
            .unwrap_or_else(|| "source".to_owned());
        let bnd_label = bundle_version
            .map(str::to_owned)
            .or_else(|| bundle_commit.map(|commit| commit.chars().take(8).collect()))
            .unwrap_or_else(|| "this bundle".to_owned());
        Some(format!(
            "Your existing source checkout ({src_label}) appears newer than this bundled release ({bnd_label}). Switching may cause data or schema incompatibility."
        ))
    } else {
        None
    };
    let mut seen = BTreeSet::new();
    let deduped = reasons
        .into_iter()
        .filter(|reason| seen.insert(reason.clone()))
        .collect();
    DowngradeRisk {
        newer_than_bundle,
        schema_newer,
        source_version,
        bundle_version: bundle_version.map(str::to_owned),
        source_schema_version: max_db_schema,
        bundle_schema_version: bundle_schema,
        reasons: deduped,
        warning,
    }
}

// ---------------------------------------------------------------------------
// D7b saved-state compatibility (v1.1.1 HACORE-893)
// ---------------------------------------------------------------------------

pub const FEATURE_MARKER_PREFIX: &str = "state_compat.feature.v1.";
pub const WRITER_KEY: &str = "state_compat.writer.v1";
pub const REFUSAL_REASON: &str = "incompatible_saved_state";
pub const STATE_COMPAT_BLOCKED_EXIT: i32 = 4;
pub const STATE_COMPAT_UNVERIFIED_STOP: &str = "state_compat_unverified";
pub const STATE_FEATURES: [&str; 10] = [
    "worker_execution",
    "worker_receipt",
    "admission_pending",
    "admission_unknown",
    "async_delegation",
    "resumable_subagent",
    "terminal_worker",
    "deferred_pick",
    "queued_replacement",
    "viewer_close",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRelease {
    pub version: String,
    pub schema_version: i64,
    pub features: Vec<String>,
}

impl StateRelease {
    pub fn new(schema_version: i64, features: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let mut features: Vec<String> = features.into_iter().map(Into::into).collect();
        features.sort();
        features.dedup();
        let mut hasher = Sha256::new();
        hasher.update(features.join(",").as_bytes());
        let digest = hasher.finalize();
        let suffix: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
        Self {
            version: format!("state-{schema_version}+{suffix}"),
            schema_version,
            features,
        }
    }

    pub fn running_build() -> Self {
        Self::new(
            crate::persistence::store_schema_version(),
            STATE_FEATURES.iter().copied(),
        )
    }

    pub fn to_record(&self) -> serde_json::Value {
        serde_json::json!({
            "version": self.version,
            "schema_version": self.schema_version,
            "features": self.features,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatStatus {
    Compatible,
    IncompatibleDowngrade,
    IncompatibleUpgrade,
    Unverified,
}

impl CompatStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compatible => "compatible",
            Self::IncompatibleDowngrade => "incompatible_downgrade",
            Self::IncompatibleUpgrade => "incompatible_upgrade",
            Self::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatVerdict {
    pub source_version: String,
    pub target_version: String,
    pub status: CompatStatus,
    pub blocking_features: Vec<String>,
    pub reason: String,
}

impl CompatVerdict {
    pub fn compatible(&self) -> bool {
        self.status == CompatStatus::Compatible
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCompatReport {
    pub profile: String,
    pub home: String,
    pub db_path: Option<String>,
    pub status: CompatStatus,
    pub compatible: bool,
    pub source_version: String,
    pub target_version: String,
    pub blocking_features: Vec<String>,
    pub declared_features: Vec<String>,
    pub schema_version: Option<i64>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateCompatReport {
    pub schema: u32,
    pub compatible: bool,
    pub status: CompatStatus,
    pub stop_class: Option<String>,
    pub target: serde_json::Value,
    pub profiles: Vec<ProfileCompatReport>,
    pub reason: String,
}

impl StateCompatReport {
    pub fn to_dict(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateCompatRefusal {
    pub stop_class: String,
    pub error: String,
    pub exit_code: i32,
}

/// Keys in `state_meta` yield the feature names they declare.
pub fn declared_features_from_keys<'a>(
    keys: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    keys.into_iter()
        .filter_map(|key| key.strip_prefix(FEATURE_MARKER_PREFIX))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Parse the writer stamp stored under `WRITER_KEY`. Without a stamp the stored schema with
/// no recorded features is assumed; an unreadable stamp yields None.
pub fn parse_writer_record(
    raw: Option<&[u8]>,
    schema_version: Option<i64>,
) -> Option<StateRelease> {
    let Some(raw) = raw else {
        return Some(StateRelease {
            version: "unrecorded".into(),
            schema_version: schema_version.unwrap_or(0),
            features: Vec::new(),
        });
    };
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let object = value.as_object()?;
    let version = object.get("version")?.as_str()?.to_owned();
    let schema = object.get("schema_version")?.as_i64()?;
    let features = object.get("features")?.as_array()?;
    let mut names = Vec::with_capacity(features.len());
    for feature in features {
        names.push(feature.as_str()?.to_owned());
    }
    names.sort();
    names.dedup();
    Some(StateRelease {
        version,
        schema_version: schema,
        features: names,
    })
}

fn compat_direction(source: &StateRelease, target: &StateRelease) -> CompatStatus {
    if target.schema_version < source.schema_version {
        CompatStatus::IncompatibleDowngrade
    } else if target.schema_version > source.schema_version {
        CompatStatus::IncompatibleUpgrade
    } else {
        CompatStatus::Unverified
    }
}

/// Whether `target` may own a store whose markers declare `declared` and whose `source` last
/// took it over. Every declared feature `target` does not read blocks.
pub fn assess_state_compatibility(
    declared: &BTreeSet<String>,
    source: Option<&StateRelease>,
    target: &StateRelease,
) -> CompatVerdict {
    let Some(source) = source else {
        return CompatVerdict {
            source_version: "unreadable".into(),
            target_version: target.version.clone(),
            status: CompatStatus::Unverified,
            blocking_features: Vec::new(),
            reason: format!("saved state could not be read: {WRITER_KEY}"),
        };
    };
    let target_features: BTreeSet<&str> = target.features.iter().map(String::as_str).collect();
    let blocking: Vec<String> = declared
        .iter()
        .filter(|feature| !target_features.contains(feature.as_str()))
        .cloned()
        .collect();
    if blocking.is_empty() {
        return CompatVerdict {
            source_version: source.version.clone(),
            target_version: target.version.clone(),
            status: CompatStatus::Compatible,
            blocking_features: Vec::new(),
            reason: format!("{} reads every saved-state feature in use", target.version),
        };
    }
    CompatVerdict {
        source_version: source.version.clone(),
        target_version: target.version.clone(),
        status: compat_direction(source, target),
        blocking_features: blocking.clone(),
        reason: format!(
            "{} cannot read saved state in use: {}",
            target.version,
            blocking.join(", ")
        ),
    }
}

fn read_state_meta(db_path: &Path) -> Result<Option<BTreeMap<String, Vec<u8>>>, String> {
    match fs::symlink_metadata(db_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    let connection = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let _ = connection.busy_timeout(Duration::from_secs(1));
    let has_meta: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state_meta')",
            [],
            |row| row.get::<_, i64>(0).map(|value| value != 0),
        )
        .map_err(|error| error.to_string())?;
    if !has_meta {
        return Ok(Some(BTreeMap::new()));
    }
    let mut statement = connection
        .prepare("SELECT key, value FROM state_meta")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            let key: String = row.get(0)?;
            let value: rusqlite::types::Value = row.get(1)?;
            let bytes = match value {
                rusqlite::types::Value::Text(text) => text.into_bytes(),
                rusqlite::types::Value::Blob(blob) => blob,
                rusqlite::types::Value::Integer(number) => number.to_string().into_bytes(),
                rusqlite::types::Value::Real(number) => number.to_string().into_bytes(),
                rusqlite::types::Value::Null => Vec::new(),
            };
            Ok((key, bytes))
        })
        .map_err(|error| error.to_string())?;
    let mut meta = BTreeMap::new();
    for row in rows {
        let (key, value) = row.map_err(|error| error.to_string())?;
        meta.insert(key, value);
    }
    Ok(Some(meta))
}

/// Assess one profile store against a target build.
pub fn check_profile_state_compat(
    profile: &str,
    home: &Path,
    target: &StateRelease,
) -> ProfileCompatReport {
    let db_path = home.join("state.db");
    let db_display = Some(db_path.display().to_string());
    let meta = match read_state_meta(&db_path) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            return ProfileCompatReport {
                profile: profile.to_owned(),
                home: home.display().to_string(),
                db_path: db_display,
                status: CompatStatus::Compatible,
                compatible: true,
                source_version: target.version.clone(),
                target_version: target.version.clone(),
                blocking_features: Vec::new(),
                declared_features: Vec::new(),
                schema_version: None,
                reason: "no saved state store".into(),
            };
        }
        Err(error) => {
            return ProfileCompatReport {
                profile: profile.to_owned(),
                home: home.display().to_string(),
                db_path: db_display,
                status: CompatStatus::Unverified,
                compatible: false,
                source_version: "unreadable".into(),
                target_version: target.version.clone(),
                blocking_features: Vec::new(),
                declared_features: Vec::new(),
                schema_version: None,
                reason: format!("saved state could not be inspected: {error}"),
            };
        }
    };
    let declared = declared_features_from_keys(meta.keys().map(String::as_str));
    let schema = read_state_db_schema_version(&db_path).ok().flatten();
    let source = parse_writer_record(meta.get(WRITER_KEY).map(Vec::as_slice), schema);
    let verdict = assess_state_compatibility(&declared, source.as_ref(), target);
    ProfileCompatReport {
        profile: profile.to_owned(),
        home: home.display().to_string(),
        db_path: db_display,
        status: verdict.status,
        compatible: verdict.compatible(),
        source_version: verdict.source_version,
        target_version: verdict.target_version,
        blocking_features: verdict.blocking_features,
        declared_features: declared.into_iter().collect(),
        schema_version: schema,
        reason: verdict.reason,
    }
}

/// Check every profile's saved state against the running build (D7b).
pub fn check_state_compat_for_running_build(hermes_home: &Path) -> StateCompatReport {
    let target = StateRelease::running_build();
    let profiles: Vec<ProfileCompatReport> = profile_homes(hermes_home)
        .into_iter()
        .map(|(name, home)| check_profile_state_compat(&name, &home, &target))
        .collect();
    let worst = profiles
        .iter()
        .map(|profile| profile.status)
        .max_by_key(|status| match status {
            CompatStatus::Compatible => 0,
            CompatStatus::Unverified => 1,
            CompatStatus::IncompatibleUpgrade => 2,
            CompatStatus::IncompatibleDowngrade => 3,
        })
        .unwrap_or(CompatStatus::Compatible);
    let compatible = profiles.iter().all(|profile| profile.compatible);
    let stop_class = if compatible {
        None
    } else if worst == CompatStatus::Unverified {
        Some(STATE_COMPAT_UNVERIFIED_STOP.to_owned())
    } else {
        Some(REFUSAL_REASON.to_owned())
    };
    let reason = if compatible {
        format!("{} reads every saved-state feature in use", target.version)
    } else {
        profiles
            .iter()
            .find(|profile| !profile.compatible)
            .map(|profile| profile.reason.clone())
            .unwrap_or_else(|| "saved state is incompatible".into())
    };
    StateCompatReport {
        schema: 1,
        compatible,
        status: worst,
        stop_class,
        target: serde_json::json!({
            "state": "ok",
            "version": target.version,
            "schema_version": target.schema_version,
            "features": target.features,
            "error": serde_json::Value::Null,
        }),
        profiles,
        reason,
    }
}

/// Return the refusal when the report blocks the move, else None.
pub fn state_compat_refusal(
    report: &StateCompatReport,
    target_label: &str,
) -> Option<StateCompatRefusal> {
    if report.compatible {
        return None;
    }
    let stop_class = report.stop_class.clone()?;
    let mut lines = vec![format!(
        "✗ Refusing to move this install to {target_label}: {}.",
        report.reason
    )];
    for profile in &report.profiles {
        if profile.compatible {
            continue;
        }
        let features = if profile.blocking_features.is_empty() {
            String::new()
        } else {
            format!(
                " (blocking features: {})",
                profile.blocking_features.join(", ")
            )
        };
        let location = profile
            .db_path
            .clone()
            .unwrap_or_else(|| profile.home.clone());
        lines.push(format!(
            "  profile {} ({location}): {} — {}{features}",
            profile.profile,
            profile.status.as_str(),
            profile.reason
        ));
    }
    lines.push("  No change was made; the install is untouched.".into());
    Some(StateCompatRefusal {
        stop_class,
        error: lines.join("\n"),
        exit_code: STATE_COMPAT_BLOCKED_EXIT,
    })
}

/// `bundle_migration.state_compat_migration_refusal`: refused result for a migration blocked by
/// saved state. The caller maps `exit_code` 4 on the refusal.
pub fn state_compat_migration_refusal(
    hermes_home: &Path,
    source_root: Option<&str>,
    target_label: &str,
    warnings: &[String],
) -> Option<serde_json::Value> {
    let report = check_state_compat_for_running_build(hermes_home);
    let refusal = state_compat_refusal(&report, target_label)?;
    Some(serde_json::json!({
        "ok": false,
        "status": "refused",
        "source_root": source_root,
        "deleted_checkout": false,
        "warnings": warnings,
        "error": refusal.error,
        "stop_class": refusal.stop_class,
        "exit_code": refusal.exit_code,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_orders_prereleases_before_releases() {
        assert_eq!(compare_versions(Some("1.0.5"), Some("1.0.4")), Some(1));
        assert_eq!(
            compare_versions(Some("1.0.5-rc.1"), Some("1.0.5")),
            Some(-1)
        );
        assert_eq!(compare_versions(Some("v1.0.5"), Some("1.0.5")), Some(0));
        assert_eq!(compare_versions(Some("nope"), Some("1.0.5")), None);
    }

    #[test]
    fn official_origin_requires_nousresearch_slug() {
        assert!(is_official_origin_url(Some(
            "https://github.com/NousResearch/hermes-agent.git"
        )));
        assert!(is_official_origin_url(Some(
            "git@github.com:NousResearch/hermes-agent.git"
        )));
        assert!(!is_official_origin_url(Some(
            "https://github.com/someone/hermes-agent.git"
        )));
        assert!(!is_official_origin_url(None));
    }
}
