//! JobBench: the `<profession>/task<N>` dataset and its adapter.
//!
//! The dataset is public on Hugging Face (`JobBench/job-bench`, `dataset/**`) and
//! is **not** vendored here — this module reads a checkout from disk and never
//! downloads. On disk a task is:
//!
//! ```text
//! <dataset>/<profession>/task<N>/task_folder/TASK_INSTRUCTIONS.txt
//! ```
//!
//! Two invariants this module enforces rather than assumes:
//!
//! - **A task id is untrusted input.** It arrives from a split file or a CLI, so
//!   `split_task_id` rejects traversal instead of joining it onto a root.
//! - **A missing instruction file is an error naming the path**, not an empty
//!   prompt that would silently grade an agent on nothing.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Filename every task must carry.
pub const INSTRUCTIONS: &str = "TASK_INSTRUCTIONS.txt";

/// Directory inside a task holding the work.
pub const TASK_FOLDER: &str = "task_folder";

/// Paths that must never appear in an agent-editable tree: they are the answer key.
pub const LEAK_PATHS: &[&str] = &["RUBRICS.json", "eval_result", "expected", "reference"];

/// Run-store directory holding one `<label>` directory per rollout.
pub const OUTPUT_DIR: &str = "model_output";

/// Run-store directory holding the event streams for one `<label>`.
pub const TRAJ_DIR: &str = "model_traj";

/// Run-store directory holding judge reports.
pub const EVAL_DIR: &str = "eval_result";

/// Rubric file, a sibling of `task_folder/` and never inside it.
pub const RUBRICS_FILE: &str = "RUBRICS.json";

/// Where a JobBench checkout lives.
#[derive(Debug, Clone)]
pub struct JobBenchRoots {
    /// Directory holding `<profession>/task<N>/task_folder/`.
    pub dataset: PathBuf,
    /// Run store, laid out `<store>/<profession>/<task>/model_output/<label>`.
    ///
    /// The reference keeps this outside the dataset checkout (`runs/jb/dataset`), so it
    /// is a separate root here too. `None` means this adapter cannot place a rollout and
    /// the store-dependent methods say so instead of writing into the dataset.
    pub store: Option<PathBuf>,
}

impl JobBenchRoots {
    pub fn new(dataset: impl Into<PathBuf>) -> Self {
        Self {
            dataset: dataset.into(),
            store: None,
        }
    }

    /// Attach the run store. Without one, `execute`/`trajectory` are errors.
    pub fn with_store(mut self, store: impl Into<PathBuf>) -> Self {
        self.store = Some(store.into());
        self
    }
}

/// Split a task id into `(profession, task)`. Rejects path traversal.
pub fn split_task_id(task_id: &str) -> Result<(String, String), AdapterError> {
    if task_id.trim().is_empty() {
        return Err(AdapterError::Invalid("task id is empty".into()));
    }
    if task_id.contains("..") {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?}: contains `..`"
        )));
    }
    if task_id.contains('\\') {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?}: contains a backslash"
        )));
    }
    if task_id.starts_with('/') || task_id.starts_with('~') || task_id.contains(':') {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?}: must be relative"
        )));
    }
    let (profession, task) = task_id.split_once('/').ok_or_else(|| {
        AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?} (expected '<profession>/task<N>')"
        ))
    })?;
    if profession.is_empty() || task.is_empty() || task.contains('/') {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?} (expected exactly '<profession>/task<N>')"
        )));
    }
    Ok((profession.to_string(), task.to_string()))
}

/// Discover every task id under the dataset root, in stable sorted order.
pub fn discover(root: &Path) -> Result<Vec<String>, AdapterError> {
    let mut out = Vec::new();
    let professions = std::fs::read_dir(root).map_err(|err| {
        AdapterError::Invalid(format!(
            "cannot read dataset root {}: {err}",
            root.display()
        ))
    })?;
    for entry in professions.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let profession = entry.file_name().to_string_lossy().to_string();
        let Ok(tasks) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for task in tasks.flatten() {
            if !task.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let task_name = task.file_name().to_string_lossy().to_string();
            let instructions = task.path().join(TASK_FOLDER).join(INSTRUCTIONS);
            if instructions.is_file() {
                out.push(format!("{profession}/{task_name}"));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// JobBench behind the [`BenchmarkAdapter`] protocol.
#[derive(Debug, Clone)]
pub struct JobBenchAdapter {
    pub roots: JobBenchRoots,
}

impl JobBenchAdapter {
    pub fn new(roots: JobBenchRoots) -> Self {
        Self { roots }
    }

    /// The directory holding one task's work.
    fn task_dir(&self, task_id: &str) -> Result<PathBuf, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        Ok(self
            .roots
            .dataset
            .join(profession)
            .join(task)
            .join(TASK_FOLDER))
    }

    /// The directory holding one task's answer key (`RUBRICS.json` lives here).
    fn task_root(&self, task_id: &str) -> Result<PathBuf, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        Ok(self.roots.dataset.join(profession).join(task))
    }

    /// Run store root, or an error naming what is missing.
    fn store(&self) -> Result<&Path, AdapterError> {
        self.roots.store.as_deref().ok_or_else(|| {
            AdapterError::Unimplemented(
                "this JobBench adapter has no run store; construct JobBenchRoots with \
                 .with_store(<dir>) before calling execute or trajectory"
                    .to_string(),
            )
        })
    }

    /// `<store>/<profession>/<taskN>/model_output/<label>` — one rollout's deliverables.
    fn out_dir(&self, task_id: &str, label: &str) -> Result<PathBuf, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        Ok(self
            .store()?
            .join(profession)
            .join(task)
            .join(OUTPUT_DIR)
            .join(label))
    }

    /// `<store>/<profession>/<taskN>/model_traj/<label>` — one rollout's event streams.
    fn traj_dir(&self, task_id: &str, label: &str) -> Result<PathBuf, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        Ok(self
            .store()?
            .join(profession)
            .join(task)
            .join(TRAJ_DIR)
            .join(label))
    }

    /// Recover `(task_id, label)` from a `model_output` run directory.
    ///
    /// The run directory is the only handle `delivered`/`trajectory`/`score` get, so the
    /// task identity is read back out of its path rather than passed alongside it.
    fn task_and_label(run_dir: &Path) -> Result<(String, String), AdapterError> {
        let parts: Vec<String> = run_dir
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => Some(part.to_string_lossy().to_string()),
                _ => None,
            })
            .collect();
        let index = parts
            .iter()
            .position(|part| part == OUTPUT_DIR)
            .ok_or_else(|| {
                AdapterError::Invalid(format!(
                    "{} is not a JobBench model_output run directory",
                    run_dir.display()
                ))
            })?;
        if index + 2 != parts.len() {
            return Err(AdapterError::Invalid(format!(
                "{} is not a JobBench model_output run directory (expected exactly \
                 model_output/<label> below <profession>/<taskN>)",
                run_dir.display()
            )));
        }
        Ok((
            format!("{}/{}", parts[index - 2], parts[index - 1]),
            parts[index + 1].clone(),
        ))
    }

    /// Every judge-report candidate for one label, in serving order.
    ///
    /// The reference derives one filename from `JB_JUDGE_MODEL`. Scanning the label's
    /// `eval_result/` directory finds that same file without requiring this process to
    /// agree with the judge about an environment variable, and it also finds a report
    /// written by a different judge.
    fn judge_details_candidates(
        &self,
        task_id: &str,
        label: &str,
    ) -> Result<Vec<PathBuf>, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        let eval = self.store()?.join(profession).join(task).join(EVAL_DIR);
        let mut found = Vec::new();
        let dir = eval.join(format!("eval_{label}"));
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_report = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.ends_with("_judge.json"))
                    .unwrap_or(false);
                if is_report && path.is_file() {
                    found.push(path);
                }
            }
        }
        found.sort();
        let flat = eval.join(format!("{label}.json"));
        if flat.is_file() {
            found.insert(0, flat);
        }
        Ok(found)
    }

    /// Copy the clean task inputs from the dataset into the store, once.
    ///
    /// The dataset checkout is read-only source material: a rollout that wrote into it
    /// would corrupt every later run of the same task.
    fn ensure_store_task(&self, task_id: &str) -> Result<PathBuf, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        let dst = self
            .store()?
            .join(&profession)
            .join(&task)
            .join(TASK_FOLDER);
        if dst.is_dir() {
            return Ok(dst);
        }
        let src = self.task_dir(task_id)?;
        if !src.is_dir() {
            return Err(AdapterError::Invalid(format!(
                "dataset task inputs missing: {}; the JobBench checkout must ship task_folder/",
                src.display()
            )));
        }
        copy_tree(&src, &dst)?;
        Ok(dst)
    }
}

impl BenchmarkAdapter for JobBenchAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let all = discover(&self.roots.dataset)?;
        if split == "all" || split.is_empty() {
            return Ok(all);
        }
        let filtered: Vec<String> = all
            .into_iter()
            .filter(|id| id.split('/').next() == Some(split))
            .collect();
        if filtered.is_empty() {
            let available: Vec<String> = discover(&self.roots.dataset)?
                .into_iter()
                .filter_map(|id| id.split('/').next().map(str::to_string))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            return Err(AdapterError::Invalid(format!(
                "unknown split {split:?}; available professions: {available:?}"
            )));
        }
        Ok(filtered)
    }

    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        Ok(split_task_id(task_id)?.0)
    }

    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let path = self.task_dir(task_id)?.join(INSTRUCTIONS);
        std::fs::read_to_string(&path).map_err(|err| {
            AdapterError::Invalid(format!(
                "task instructions missing: {}: {err}",
                path.display()
            ))
        })
    }

    fn task_files(&self, task_id: &str) -> Result<Option<PathBuf>, AdapterError> {
        let dir = self.task_dir(task_id)?;
        Ok(dir.is_dir().then_some(dir))
    }

    /// Prepare one rollout's run directory.
    ///
    /// The reference's `execute` seeds the run store, materialises the harness, then
    /// hands the launch to its substrate. This port splits those halves the same way the
    /// crate already does: [`crate::substrate::Substrate::launch`] owns the process, and
    /// this method owns the store. It is synchronous and holds no substrate, so it cannot
    /// start an agent — and it does not pretend to. What it does do, exactly once, is copy
    /// the clean `task_folder/` out of the read-only dataset checkout into
    /// `<store>/<profession>/<task>/task_folder` and create the label's output directory.
    ///
    /// `harness_dir` and `timeout` are accepted for protocol compatibility and ignored:
    /// a harness is materialised by `hermes_harness::treeio`, and a wall clock only means
    /// something to the process that is being killed.
    fn execute(
        &self,
        task_id: &str,
        harness_dir: Option<&Path>,
        run_id: &str,
        timeout: Option<Duration>,
    ) -> Result<PathBuf, AdapterError> {
        let _ = (harness_dir, timeout);
        if run_id.trim().is_empty() {
            return Err(AdapterError::Invalid(
                "run_id is empty; a rollout needs a label".to_string(),
            ));
        }
        // The label carries the whole namespace: a run id may contain `/`, a directory
        // name may not, so it is rewritten exactly as the reference does.
        let label = run_id.replace('/', "__");
        let out = self.out_dir(task_id, &label)?;
        self.ensure_store_task(task_id)?;
        std::fs::create_dir_all(&out).map_err(|err| {
            AdapterError::Invalid(format!(
                "cannot create run directory {}: {err}",
                out.display()
            ))
        })?;
        Ok(out)
    }

    fn delivered(&self, run_dir: &Path) -> Result<bool, AdapterError> {
        if !run_dir.is_dir() {
            return Ok(false);
        }
        Ok(any_file(run_dir))
    }

    fn trajectory(&self, run_dir: &Path, obs_trunc: usize) -> Result<String, AdapterError> {
        let (task_id, label) = Self::task_and_label(run_dir)?;
        let traj = self.traj_dir(&task_id, &label)?;
        let Some(newest) = newest_jsonl(&traj) else {
            return Ok(format!("(no trajectory for {task_id} @ {label})"));
        };
        let raw = std::fs::read(&newest).map_err(|err| {
            AdapterError::Invalid(format!("cannot read {}: {err}", newest.display()))
        })?;
        Ok(render_events(&String::from_utf8_lossy(&raw), obs_trunc))
    }

    fn deliverable_files(&self, run_dir: &Path) -> Result<BTreeMap<String, String>, AdapterError> {
        if !run_dir.is_dir() {
            return Ok(BTreeMap::new());
        }
        let mut files = BTreeMap::new();
        for (rel, path) in walk_files(run_dir)? {
            files.insert(rel, read_lossy(&path));
        }
        Ok(files)
    }

    fn deliverable_text(&self, run_dir: &Path) -> Result<String, AdapterError> {
        if !run_dir.is_dir() {
            return Ok(String::new());
        }
        let mut parts = Vec::new();
        for (rel, path) in walk_files(run_dir)? {
            let name = Path::new(&rel)
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.clone());
            parts.push(format!(
                "=== FILE: {name} ===\n{}\n",
                clip(&read_lossy(&path), MAX_CHARS_PER_FILE)
            ));
        }
        Ok(parts.join("\n"))
    }

    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        let candidate = self.roots.dataset.join("base_harness");
        if candidate.is_dir() {
            return Ok(candidate);
        }
        Err(AdapterError::Invalid(format!(
            "this JobBench checkout has no base harness at {}; the dataset must ship one",
            candidate.display()
        )))
    }

    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let mut problems = Vec::new();
        for path in tree.keys() {
            let normalized = path.replace('\\', "/");
            for leak in LEAK_PATHS {
                if normalized == *leak
                    || normalized.starts_with(&format!("{leak}/"))
                    || normalized.contains(&format!("/{leak}/"))
                {
                    problems.push(format!("answer key leaked into the tree: {path}"));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(AdapterError::Invalid(problems.join("; ")))
        }
    }

    /// Judge one run from reports already on disk.
    ///
    /// This adapter does not invoke the upstream judge: that is a subprocess against a
    /// paid endpoint, and the reference treats any failure there as `None`, never 0.
    /// What it does do is the part that is decidable offline: read a details report,
    /// quarantine a judge failure, and turn a weighted report into a score.
    ///
    /// A run that delivered nothing is a real zero built from the rubric weights, which
    /// is the one case the reference scores without a judge. Without rubrics on disk
    /// there is no defensible zero, so that is `Ok(None)`.
    fn score(
        &self,
        run_dir: &Path,
        task_id: &str,
    ) -> Result<Option<BTreeMap<String, Value>>, AdapterError> {
        let label = run_dir
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                AdapterError::Invalid(format!(
                    "{} has no label directory to score",
                    run_dir.display()
                ))
            })?;
        for details in self.judge_details_candidates(task_id, &label)? {
            if let Some(got) = read_details(&details) {
                return Ok(parse_details(&got));
            }
        }
        if self.delivered(run_dir)? {
            return Ok(None);
        }
        Ok(no_output_score(
            &self.task_root(task_id)?.join(RUBRICS_FILE),
        ))
    }
}

// ---------------------------------------------------------------------------
// Ported helpers: deliverable extraction, trajectory rendering, judge scoring.
//
// These follow `benchmarks/jobbench.py` and the substrate renderers it delegates to
// (`substrate/opencode.py:render_events`, `substrate/codex.py:render_events`). The
// numbers that the reference keeps in `config` are constants here so a rollout and
// its renderer cannot disagree about them.
// ---------------------------------------------------------------------------

/// Per-file character cap in a flat deliverable rendering.
const MAX_CHARS_PER_FILE: usize = 200_000;

/// Cap on a rendered trajectory, matching `max_chars=8_000_000` at the call site.
const MAX_TRAJECTORY_CHARS: usize = 8_000_000;

/// Tool-argument clip for the opencode grammar.
const ARGS_TRUNC_OC: usize = 400;

/// Tool-argument clip for the codex grammar.
const ARGS_TRUNC_CX: usize = 2_000;

/// How the reference marks a clipped string.
fn trunc_note(dropped: usize) -> String {
    format!("…(+{dropped} chars — render truncation)")
}

/// Clip `text` to `limit` characters, dropping NUL bytes the way the reference does.
fn clip(text: &str, limit: usize) -> String {
    let cleaned = text.replace('\0', "");
    let total = cleaned.chars().count();
    if limit == 0 || total <= limit {
        return cleaned;
    }
    let kept: String = cleaned.chars().take(limit).collect();
    format!("{kept}{}", trunc_note(total - limit))
}

/// Read a file as text with replacement characters, as `errors="replace"` does.
fn read_lossy(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => format!("(unreadable: {err})"),
    }
}

/// True when any regular file exists at or below `dir`.
fn any_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if any_file(&path) {
                return true;
            }
        } else if path.is_file() {
            return true;
        }
    }
    false
}

/// Every regular file below `root` as `(relative forward-slash path, absolute path)`, sorted.
fn walk_files(root: &Path) -> Result<Vec<(String, PathBuf)>, AdapterError> {
    fn walk(
        dir: &Path,
        prefix: &str,
        out: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), AdapterError> {
        let entries = std::fs::read_dir(dir).map_err(|err| {
            AdapterError::Invalid(format!("cannot read {}: {err}", dir.display()))
        })?;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if path.is_dir() {
                walk(&path, &rel, out)?;
            } else if path.is_file() {
                out.push((rel, path));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, "", &mut out)?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// The most recently modified `*.jsonl` in `dir`, or `None`.
fn newest_jsonl(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_jsonl = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext == "jsonl")
            .unwrap_or(false);
        if !is_jsonl || !path.is_file() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best
            .as_ref()
            .map(|(when, _)| modified >= *when)
            .unwrap_or(true)
        {
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
}

/// Copy a directory tree, creating parents.
fn copy_tree(src: &Path, dst: &Path) -> Result<(), AdapterError> {
    std::fs::create_dir_all(dst)
        .map_err(|err| AdapterError::Invalid(format!("cannot create {}: {err}", dst.display())))?;
    let entries = std::fs::read_dir(src)
        .map_err(|err| AdapterError::Invalid(format!("cannot read {}: {err}", src.display())))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to).map_err(|err| {
                AdapterError::Invalid(format!(
                    "cannot copy {} to {}: {err}",
                    from.display(),
                    to.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// Parse the JSONL event stream, keeping only `{`-prefixed lines.
fn jsonl_events(raw: &str) -> Vec<Value> {
    let mut events = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            if value.is_object() {
                events.push(value);
            }
        }
    }
    events
}

/// `_text_of`: best-effort text from a message-ish payload.
fn text_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(map)) => {
            for key in ["text", "message", "content", "summary"] {
                let Some(inner) = map.get(key) else {
                    continue;
                };
                match inner {
                    Value::String(text) if !text.trim().is_empty() => return text.clone(),
                    Value::Array(_) | Value::Object(_) => {
                        let nested = text_of(Some(inner));
                        if !nested.trim().is_empty() {
                            return nested;
                        }
                    }
                    _ => {}
                }
            }
            String::new()
        }
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| text_of(Some(item)))
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

/// Render an event stream into the shared action/observation grammar.
///
/// Handles both capture formats that can land in the same label store: OpenCode's
/// `--format json` `part` events (the JobBench default substrate) and Codex's
/// `exec --json` `item` events.
fn render_events(raw: &str, obs_trunc: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for event in jsonl_events(raw) {
        if let Some(item) = event.get("item").filter(|item| item.is_object()) {
            render_codex_item(item, &mut lines, obs_trunc);
            continue;
        }
        if let Some(payload) = event.get("payload").filter(|p| p.is_object()) {
            render_codex_payload(payload, &mut lines, obs_trunc);
            continue;
        }
        if event.get("type").and_then(Value::as_str) == Some("turn.completed") {
            if let Some(usage) = event.get("usage") {
                lines.push(format!(
                    "[HARNESS] turn completed | tokens in={} cached={} out={} reasoning={}",
                    field(usage, "input_tokens"),
                    field(usage, "cached_input_tokens"),
                    field(usage, "output_tokens"),
                    field(usage, "reasoning_output_tokens"),
                ));
            }
            continue;
        }
        if event.get("type").and_then(Value::as_str) == Some("turn.failed") {
            lines.push(format!("[ERROR] {}", clip(&text_of(Some(&event)), 1_000)));
            continue;
        }
        render_opencode_event(&event, &mut lines, obs_trunc);
    }
    let rendered = lines.join("\n").trim().to_string();
    if rendered.is_empty() {
        return "(no parseable events in trajectory)".to_string();
    }
    clip(&rendered, MAX_TRAJECTORY_CHARS)
}

/// Render one OpenCode `part` event. Defensive: the schema varies by version.
fn render_opencode_event(event: &Value, lines: &mut Vec<String>, obs_trunc: usize) {
    if let Some(err) = event.get("error").filter(|err| err.is_object()) {
        let message = err
            .get("data")
            .and_then(|data| data.get("message"))
            .or_else(|| err.get("message"))
            .map(|value| text_of(Some(value)))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| clip(&err.to_string(), 300));
        lines.push(format!("[ERROR] {}", clip(&message, 300)));
        return;
    }
    let part = event.get("part").filter(|part| part.is_object());
    let body = part.unwrap_or(event);
    let kind = body
        .get("type")
        .or_else(|| event.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "text" | "reasoning" => {
            let tag = if kind == "text" {
                "ASSISTANT"
            } else {
                "THINKING"
            };
            let text = body
                .get("text")
                .or_else(|| body.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !text.trim().is_empty() {
                lines.push(format!("[{tag}] {}", clip(text, obs_trunc)));
            }
        }
        "tool" | "tool_use" | "tool_call" | "tool-invocation" => {
            let name = body
                .get("tool")
                .or_else(|| event.get("tool"))
                .or_else(|| body.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let state = body.get("state").filter(|state| state.is_object());
            let scope = state.unwrap_or(body);
            let status = scope.get("status").and_then(Value::as_str).unwrap_or("");
            let input = scope
                .get("input")
                .or_else(|| body.get("input"))
                .or_else(|| body.get("args"));
            let args = input.map(|value| value.to_string()).unwrap_or_default();
            lines.push(format!("[ACTION] {name}({})", clip(&args, ARGS_TRUNC_OC)));
            if status == "error" {
                let text = scope
                    .get("error")
                    .map(|value| text_of(Some(value)))
                    .unwrap_or_default();
                lines.push(format!("[OBSERVATION ERROR] {}", clip(&text, obs_trunc)));
            } else if let Some(output) = scope
                .get("output")
                .or_else(|| scope.get("result"))
                .or_else(|| body.get("output"))
            {
                lines.push(format!(
                    "[OBSERVATION] {}",
                    clip(&text_of(Some(output)), obs_trunc)
                ));
            }
        }
        _ => {}
    }
}

/// Render one Codex `item`. Port of `substrate/codex.py:_render_item`.
fn render_codex_item(item: &Value, lines: &mut Vec<String>, obs_trunc: usize) {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "command_execution" => {
            let command = item
                .get("command")
                .map(|value| text_of(Some(value)))
                .unwrap_or_default();
            lines.push(format!("[ACTION] shell: {}", clip(&command, ARGS_TRUNC_CX)));
            let status = item.get("status").and_then(Value::as_str).unwrap_or("");
            let exit_code = item.get("exit_code").and_then(Value::as_i64);
            let failed = status == "failed" || exit_code.map(|code| code != 0).unwrap_or(false);
            let mut obs = clip(
                &item
                    .get("aggregated_output")
                    .map(|value| text_of(Some(value)))
                    .unwrap_or_default(),
                obs_trunc,
            );
            if status == "in_progress" && obs.is_empty() {
                obs =
                    "(no output captured — command still in_progress at end of stream)".to_string();
            }
            let suffix = match exit_code {
                Some(code) if code != 0 => format!(" | exit_code={code}"),
                _ => String::new(),
            };
            let tag = if failed {
                "OBSERVATION ERROR"
            } else {
                "OBSERVATION"
            };
            lines.push(format!("[{tag}] {obs}{suffix}"));
        }
        "agent_message" => {
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !text.trim().is_empty() {
                lines.push(format!("[ASSISTANT] {}", clip(&text, obs_trunc)));
            }
        }
        "reasoning" => {
            let text = text_of(Some(item));
            if !text.trim().is_empty() {
                lines.push(format!("[REASONING] {}", clip(&text, obs_trunc)));
            }
        }
        "todo_list" => {
            if let Some(rows) = item.get("items").and_then(Value::as_array) {
                if !rows.is_empty() {
                    let plan = rows
                        .iter()
                        .filter(|row| row.is_object())
                        .map(|row| {
                            let done = row
                                .get("completed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let text = text_of(row.get("text"));
                            format!("[{}] {}", if done { 'x' } else { ' ' }, clip(&text, 200))
                        })
                        .collect::<Vec<_>>()
                        .join(" | ");
                    lines.push(format!("[ASSISTANT] plan: {plan}"));
                }
            }
        }
        "error" => {
            let message = item
                .get("message")
                .map(|value| text_of(Some(value)))
                .unwrap_or_default();
            lines.push(format!("[HARNESS] {}", clip(&message, 1_000)));
        }
        "user_message" | "message" => {
            let text = text_of(Some(item));
            if text.trim_start().starts_with(AGENTS_MD_TITLE) {
                lines.push(format!("[HARNESS AGENTS.md] {}", clip(&text, obs_trunc)));
            } else if !text.trim().is_empty() {
                lines.push(format!("[USER] {}", clip(&text, obs_trunc)));
            }
        }
        other => {
            let text = text_of(Some(item));
            if !text.trim().is_empty() {
                let label = if other.is_empty() { "item" } else { other };
                lines.push(format!("[HARNESS] {label}: {}", clip(&text, obs_trunc)));
            }
        }
    }
}

/// Codex sessions-rollout payloads (`response_item` / `event_msg`).
fn render_codex_payload(payload: &Value, lines: &mut Vec<String>, obs_trunc: usize) {
    match payload.get("type").and_then(Value::as_str).unwrap_or("") {
        "function_call" => {
            let args = payload.get("arguments");
            let parsed = args
                .and_then(Value::as_str)
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            let command = parsed
                .as_ref()
                .and_then(|value| value.get("cmd"))
                .or(parsed.as_ref())
                .or(args)
                .map(|value| text_of(Some(value)))
                .unwrap_or_default();
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("shell");
            lines.push(format!(
                "[ACTION] {name}: {}",
                clip(&command, ARGS_TRUNC_CX)
            ));
        }
        "function_call_output" => {
            let output = payload.get("output");
            let text = text_of(output);
            let text = if text.is_empty() {
                output.map(|value| value.to_string()).unwrap_or_default()
            } else {
                text
            };
            lines.push(format!("[OBSERVATION] {}", clip(&text, obs_trunc)));
        }
        "message" | "user_message" => {
            let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
            let text = text_of(Some(payload));
            if text.trim_start().starts_with(AGENTS_MD_TITLE) {
                lines.push(format!("[HARNESS AGENTS.md] {}", clip(&text, obs_trunc)));
            } else if !text.trim().is_empty() {
                let tag = match role {
                    "assistant" => "ASSISTANT".to_string(),
                    "user" | "" => "USER".to_string(),
                    other => format!("HARNESS {other}"),
                };
                lines.push(format!("[{tag}] {}", clip(&text, obs_trunc)));
            }
        }
        "agent_message" => {
            let text = text_of(Some(payload));
            if !text.trim().is_empty() {
                lines.push(format!("[ASSISTANT] {}", clip(&text, obs_trunc)));
            }
        }
        "reasoning" => {
            let text = text_of(Some(payload));
            if !text.trim().is_empty() {
                lines.push(format!("[REASONING] {}", clip(&text, obs_trunc)));
            }
        }
        _ => {}
    }
}

/// Title that marks an AGENTS.md block arriving in a user-role payload.
const AGENTS_MD_TITLE: &str = "# AGENTS.md instructions";

/// Read a JSON field for display, `None` rendering as the literal `None`.
fn field(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::Null) | None => "None".to_string(),
        Some(other) => other.to_string(),
    }
}

/// Judge-failure prefixes: a report starting with one is a transport failure, not a score.
const JUDGE_FAILURE_PREFIXES: &[&str] = &[
    "opus judge failed",
    "failed after",
    "failed to get judge response",
];

/// True when the JUDGE failed, as opposed to the run merely scoring badly.
fn judge_failed(got: &Value) -> bool {
    let has_rubrics = got
        .get("rubrics")
        .or_else(|| got.get("details"))
        .map(|value| match value {
            Value::Array(items) => !items.is_empty(),
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false);
    if let Some(Value::String(err)) = got.get("error") {
        if !err.trim().is_empty() && !has_rubrics {
            return true;
        }
    }
    for key in ["overall_reasoning", "reasoning", "error"] {
        if let Some(Value::String(text)) = got.get(key) {
            if text.to_lowercase().contains("judge failed") {
                return true;
            }
        }
    }
    let rows = got
        .get("rubrics")
        .or_else(|| got.get("details"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rows.iter().filter(|row| row.is_object()).any(|row| {
        let reason = row
            .get("result")
            .and_then(|result| result.get("overall_reasoning"))
            .or_else(|| row.get("overall_reasoning"))
            .map(|value| text_of(Some(value)))
            .unwrap_or_default()
            .to_lowercase();
        JUDGE_FAILURE_PREFIXES
            .iter()
            .any(|prefix| reason.starts_with(prefix))
    })
}

/// Read one judge details file, quarantining a judge failure.
///
/// A quarantined file is renamed `<name>.judge_failed` so a later call does not re-read
/// it, exactly as the reference does. Partial reports are skipped, not served.
fn read_details(details: &Path) -> Option<Value> {
    if !details.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(details).ok()?;
    let got: Value = serde_json::from_str(&text).ok()?;
    if !got.is_object() {
        return None;
    }
    if judge_failed(&got) {
        let mut quarantine = details.as_os_str().to_os_string();
        quarantine.push(".judge_failed");
        let _ = std::fs::rename(details, PathBuf::from(quarantine));
        return None;
    }
    let total = got.get("total_count").and_then(Value::as_i64);
    let count = got
        .get("rubrics")
        .and_then(Value::as_array)
        .map(|rows| rows.len())
        .unwrap_or(0);
    if let Some(total) = total {
        if total > 0 && (count as i64) < total {
            return None;
        }
    }
    Some(got)
}

/// Weighted `total_score` / `max_score`, with a labelled unweighted fallback.
fn parse_details(got: &Value) -> Option<BTreeMap<String, Value>> {
    let rows = got
        .get("rubrics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let results: Vec<&Value> = rows
        .iter()
        .map(|row| row.get("result").unwrap_or(&Value::Null))
        .collect();
    let mut criteria_count: i64 = 0;
    let mut criteria_passed: i64 = 0;
    for result in &results {
        criteria_count += as_i64(result.get("criteria_count"));
        criteria_passed += as_i64(result.get("criteria_passed"));
    }
    let total = as_f64(got.get("total_score"))?;
    let max = as_f64(got.get("max_score"))?;

    let mut out = BTreeMap::new();
    if max == 0.0 {
        if criteria_count <= 0 {
            return None;
        }
        out.insert("n_passed".to_string(), Value::from(criteria_passed));
        out.insert("n_criteria".to_string(), Value::from(criteria_count));
        out.insert(
            "all_pass".to_string(),
            Value::from(criteria_passed == criteria_count),
        );
        out.insert("metric".to_string(), Value::from("unweighted-fallback"));
        return Some(out);
    }
    out.insert("n_passed".to_string(), Value::from(total));
    out.insert("n_criteria".to_string(), Value::from(max));
    out.insert(
        "all_pass".to_string(),
        Value::from(criteria_count > 0 && criteria_passed == criteria_count),
    );
    out.insert("metric".to_string(), Value::from("weighted"));
    out.insert("criteria_passed".to_string(), Value::from(criteria_passed));
    out.insert("criteria_count".to_string(), Value::from(criteria_count));
    out.insert(
        "judge_model".to_string(),
        Value::from(text_of(got.get("judge_model"))),
    );
    Some(out)
}

/// A run that delivered nothing is a real zero, built from the rubric weights.
///
/// Without rubrics on disk there is no defensible zero, so this is `None`.
fn no_output_score(rubrics_path: &Path) -> Option<BTreeMap<String, Value>> {
    let text = std::fs::read_to_string(rubrics_path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let rows = data.get("rubrics").and_then(Value::as_array)?;
    let mut max = 0.0_f64;
    let mut criteria_count: i64 = 0;
    for row in rows.iter().filter(|row| row.is_object()) {
        max += as_f64(row.get("weight")).unwrap_or(0.0);
        let criteria = row.get("criterion");
        criteria_count += match criteria {
            Some(Value::String(_)) => 1,
            Some(Value::Array(items)) => items.len() as i64,
            Some(Value::Null) | None => 0,
            Some(_) => 0,
        };
    }
    if max == 0.0 {
        return None;
    }
    let mut out = BTreeMap::new();
    out.insert("n_passed".to_string(), Value::from(0.0));
    out.insert("n_criteria".to_string(), Value::from(max));
    out.insert("all_pass".to_string(), Value::from(false));
    out.insert("metric".to_string(), Value::from("weighted"));
    out.insert("criteria_passed".to_string(), Value::from(0_i64));
    out.insert("criteria_count".to_string(), Value::from(criteria_count));
    out.insert("no_output".to_string(), Value::from(true));
    Some(out)
}

/// `int(x or 0)` with a `0` fallback for a missing or unparseable field.
fn as_i64(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|float| float.is_finite())
                    .map(|float| float as i64)
            })
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(flag)) => i64::from(*flag),
        _ => 0,
    }
}

/// `float(x or 0)`, `None` when the field is present but not a number.
fn as_f64(value: Option<&Value>) -> Option<f64> {
    match value {
        None | Some(Value::Null) => Some(0.0),
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                Some(0.0)
            } else {
                text.parse::<f64>().ok()
            }
        }
        Some(_) => None,
    }
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Build a fixture dataset: two professions, three tasks, one stray dir.
    fn fixture(name: &str) -> PathBuf {
        let root = unique_root(name);
        for (profession, task, body) in [
            ("law", "task1", "draft a contract"),
            ("law", "task2", "review a filing"),
            ("med", "task1", "summarise a chart"),
        ] {
            let dir = root.join(profession).join(task).join(TASK_FOLDER);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(INSTRUCTIONS), body).unwrap();
        }
        // A directory with no instructions must be ignored by discover.
        std::fs::create_dir_all(root.join("law").join("empty")).unwrap();
        root
    }

    /// A fixture root no other process or thread shares.
    ///
    /// A fixed name would collide with a second `cargo test` on the same host: one process
    /// deletes the directory another is mid-way through reading, which looks like a logic
    /// failure (`NotFound`, or Windows' `os error 32` file-in-use) rather than contention.
    fn unique_root(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|span| span.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "hermes-jb-{name}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn split_task_id_accepts_the_documented_shape() {
        assert_eq!(
            split_task_id("law/task1").unwrap(),
            ("law".to_string(), "task1".to_string())
        );
    }

    #[test]
    fn split_task_id_rejects_traversal() {
        for bad in ["../etc/passwd", "law/../task1", "a/..", "..", "law\\task1"] {
            assert!(split_task_id(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn split_task_id_rejects_absolute_and_empty() {
        for bad in ["/law/task1", "", "law", "law/", "/task1"] {
            assert!(split_task_id(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn discover_finds_tasks_in_stable_order() {
        let root = fixture("discover");
        let found = discover(&root).unwrap();
        assert_eq!(found, vec!["law/task1", "law/task2", "med/task1"]);
    }

    #[test]
    fn discover_ignores_dirs_without_instructions() {
        let root = fixture("ignore");
        let found = discover(&root).unwrap();
        assert!(!found.iter().any(|id| id.contains("empty")));
    }

    #[test]
    fn tasks_all_returns_everything() {
        let root = fixture("all");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        assert_eq!(adapter.tasks("all").unwrap().len(), 3);
    }

    #[test]
    fn tasks_filters_by_profession() {
        let root = fixture("filter");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        assert_eq!(adapter.tasks("med").unwrap(), vec!["med/task1"]);
    }

    #[test]
    fn unknown_split_lists_what_is_available() {
        let root = fixture("unknown");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        let err = adapter.tasks("nope").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("law"), "should name law: {msg}");
        assert!(msg.contains("med"), "should name med: {msg}");
    }

    #[test]
    fn domain_of_is_the_profession() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        assert_eq!(adapter.domain_of("law/task1").unwrap(), "law");
    }

    #[test]
    fn task_prompt_reads_the_instructions() {
        let root = fixture("prompt");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        assert_eq!(
            adapter.task_prompt("law/task1").unwrap(),
            "draft a contract"
        );
    }

    #[test]
    fn missing_instructions_names_the_path() {
        let root = fixture("missing");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        let err = adapter.task_prompt("law/task9").unwrap_err();
        assert!(err.to_string().contains("task9"), "got {err}");
    }

    #[test]
    fn base_harness_absent_is_an_error_not_an_invented_path() {
        let root = fixture("base");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        let err = adapter.base_harness().unwrap_err();
        assert!(err.to_string().contains("base_harness"), "got {err}");
    }

    #[test]
    fn validate_tree_rejects_a_leaked_answer_key() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        let mut tree = BTreeMap::new();
        tree.insert("RUBRICS.json".to_string(), "{}".to_string());
        let err = adapter.validate_tree(&tree).unwrap_err();
        assert!(err.to_string().contains("RUBRICS.json"), "got {err}");
    }

    #[test]
    fn validate_tree_rejects_nested_expected_dirs() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        let mut tree = BTreeMap::new();
        tree.insert("sub/expected/answer.txt".to_string(), "x".to_string());
        assert!(adapter.validate_tree(&tree).is_err());
    }

    #[test]
    fn validate_tree_accepts_a_clean_tree() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        let mut tree = BTreeMap::new();
        tree.insert("systemprompt.md".to_string(), "hi".to_string());
        adapter.validate_tree(&tree).unwrap();
    }

    // -- the seven rollout methods -------------------------------------------
    //
    // Every test below builds its own dataset + store pair under the temp dir and does
    // no network and no process work, so the suite stays offline.

    /// A dataset with one task plus its rubric file, and a separate run store.
    fn rollout_fixture(name: &str) -> (PathBuf, JobBenchAdapter) {
        let root = unique_root(name);
        let dataset = root.join("dataset");
        let task = dataset.join("law").join("task1");
        let folder = task.join(TASK_FOLDER);
        std::fs::create_dir_all(folder.join("data")).unwrap();
        std::fs::write(folder.join(INSTRUCTIONS), "reconcile the ledger").unwrap();
        std::fs::write(folder.join("data").join("ledger.csv"), "id,amount\n1,10\n").unwrap();
        std::fs::write(
            task.join(RUBRICS_FILE),
            r#"{"rubrics":[
                {"weight":2.0,"criterion":["a","b"]},
                {"weight":1.0,"criterion":"c"}
            ]}"#,
        )
        .unwrap();
        let adapter =
            JobBenchAdapter::new(JobBenchRoots::new(&dataset).with_store(root.join("store")));
        (root, adapter)
    }

    #[test]
    fn task_files_returns_the_task_folder_and_none_when_absent() {
        let (root, adapter) = rollout_fixture("files");
        let dir = adapter.task_files("law/task1").unwrap().unwrap();
        assert!(dir.ends_with(TASK_FOLDER), "{}", dir.display());
        assert!(dir.join(INSTRUCTIONS).is_file());
        assert_eq!(adapter.task_files("law/task9").unwrap(), None);
        // Traversal is rejected by the shared id parser, not joined onto the root.
        assert!(adapter.task_files("../law/task1").is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn execute_seeds_the_store_once_and_labels_slashes() {
        let (root, adapter) = rollout_fixture("execute");
        let out = adapter.execute("law/task1", None, "run/1", None).unwrap();
        assert!(out.is_dir(), "{}", out.display());
        assert_eq!(out.file_name().unwrap().to_string_lossy(), "run__1");
        // The clean inputs were copied into the store, not written into the dataset.
        let seeded = out.parent().unwrap().parent().unwrap().join(TASK_FOLDER);
        assert!(seeded.join(INSTRUCTIONS).is_file(), "{}", seeded.display());
        assert!(seeded.join("data").join("ledger.csv").is_file());
        // A second call is idempotent and does not duplicate the tree.
        let again = adapter.execute("law/task1", None, "run/1", None).unwrap();
        assert_eq!(out, again);
        assert!(adapter.execute("law/task1", None, "  ", None).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn execute_without_a_store_is_an_error_not_a_dataset_write() {
        let (root, adapter) = rollout_fixture("nostore");
        let bare = JobBenchAdapter::new(JobBenchRoots::new(root.join("dataset")));
        let err = bare.execute("law/task1", None, "run-1", None).unwrap_err();
        assert!(err.to_string().contains("run store"), "got {err}");
        let _ = std::fs::remove_dir_all(root);
        let _ = adapter;
    }

    #[test]
    fn delivered_requires_a_real_file() {
        let (root, adapter) = rollout_fixture("delivered");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        assert!(
            !adapter.delivered(&out).unwrap(),
            "an empty dir is not delivery"
        );
        std::fs::create_dir_all(out.join("nested")).unwrap();
        assert!(
            !adapter.delivered(&out).unwrap(),
            "dirs are not deliverables"
        );
        std::fs::write(out.join("nested").join("report.md"), "done").unwrap();
        assert!(adapter.delivered(&out).unwrap());
        assert!(!adapter.delivered(&root.join("nope")).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn deliverable_files_and_text_read_what_the_agent_wrote() {
        let (root, adapter) = rollout_fixture("deliverables");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        std::fs::write(out.join("report.md"), "net 42").unwrap();
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::write(out.join("sub").join("sheet.csv"), "a,b\n1,2\n").unwrap();

        let files = adapter.deliverable_files(&out).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files.get("report.md").map(String::as_str), Some("net 42"));
        assert_eq!(
            files.get("sub/sheet.csv").map(String::as_str),
            Some("a,b\n1,2\n")
        );

        let text = adapter.deliverable_text(&out).unwrap();
        assert!(text.contains("=== FILE: report.md ==="), "{text}");
        assert!(text.contains("net 42"), "{text}");
        assert!(text.contains("=== FILE: sheet.csv ==="), "{text}");

        // A missing run directory is empty, not an error and not a fake zero.
        let missing = root.join("missing");
        assert!(adapter.deliverable_files(&missing).unwrap().is_empty());
        assert_eq!(adapter.deliverable_text(&missing).unwrap(), "");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn trajectory_renders_the_newest_stream_in_the_shared_grammar() {
        let (root, adapter) = rollout_fixture("traj");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        let traj = root
            .join("store")
            .join("law")
            .join("task1")
            .join(TRAJ_DIR)
            .join("r1");
        std::fs::create_dir_all(&traj).unwrap();
        std::fs::write(traj.join("attempt.jsonl"), "not json\n{\"broken\"\n").unwrap();
        std::fs::write(
            traj.join("newer.jsonl"),
            concat!(
                r#"{"part":{"type":"text","text":"reading the ledger"}}"#,
                "\n",
                r#"{"part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"cmd":"ls"},"output":"ledger.csv"}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let rendered = adapter.trajectory(&out, 200).unwrap();
        assert!(
            rendered.contains("[ASSISTANT] reading the ledger"),
            "{rendered}"
        );
        assert!(rendered.contains("[ACTION] bash("), "{rendered}");
        assert!(rendered.contains("[OBSERVATION] ledger.csv"), "{rendered}");

        // A label with no stream says so instead of inventing an empty trajectory.
        let bare = adapter.execute("law/task1", None, "r2", None).unwrap();
        let none = adapter.trajectory(&bare, 200).unwrap();
        assert!(none.contains("no trajectory"), "{none}");
        // A run dir outside model_output/ cannot be mapped back to a task.
        assert!(adapter.trajectory(&root, 200).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn trajectory_clips_observations_at_the_requested_width() {
        let (root, adapter) = rollout_fixture("clip");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        let traj = root
            .join("store")
            .join("law")
            .join("task1")
            .join(TRAJ_DIR)
            .join("r1");
        std::fs::create_dir_all(&traj).unwrap();
        let long = "x".repeat(400);
        std::fs::write(
            traj.join("a.jsonl"),
            format!(
                "{{\"part\":{{\"type\":\"tool\",\"tool\":\"bash\",\"state\":{{\"status\":\"completed\",\"output\":\"{long}\"}}}}}}"
            ),
        )
        .unwrap();
        let rendered = adapter.trajectory(&out, 20).unwrap();
        assert!(rendered.contains("render truncation"), "{rendered}");
        assert!(!rendered.contains(&long), "observation was not clipped");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn score_reads_a_weighted_judge_report() {
        let (root, adapter) = rollout_fixture("score-weighted");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        std::fs::write(out.join("report.md"), "net 42").unwrap();
        let details = root
            .join("store")
            .join("law")
            .join("task1")
            .join(EVAL_DIR)
            .join("eval_r1")
            .join("judge-x_judge.json");
        std::fs::create_dir_all(details.parent().unwrap()).unwrap();
        std::fs::write(
            &details,
            r#"{"total_score":2.0,"max_score":3.0,"judge_model":"vendor/judge-x",
                "rubrics":[{"result":{"criteria_count":3,"criteria_passed":2}}]}"#,
        )
        .unwrap();

        let score = adapter.score(&out, "law/task1").unwrap().unwrap();
        assert_eq!(
            score.get("metric").and_then(Value::as_str),
            Some("weighted")
        );
        assert_eq!(score.get("n_passed").and_then(Value::as_f64), Some(2.0));
        assert_eq!(score.get("n_criteria").and_then(Value::as_f64), Some(3.0));
        assert_eq!(score.get("all_pass").and_then(Value::as_bool), Some(false));
        assert_eq!(
            score.get("judge_model").and_then(Value::as_str),
            Some("vendor/judge-x")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn score_without_a_judge_report_is_none_not_zero() {
        let (root, adapter) = rollout_fixture("score-none");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        std::fs::write(out.join("report.md"), "partial work").unwrap();
        assert_eq!(
            adapter.score(&out, "law/task1").unwrap(),
            None,
            "delivered work with no judge report must not be scored as 0"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn score_of_an_empty_run_uses_the_rubric_weights() {
        let (root, adapter) = rollout_fixture("score-empty");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        let score = adapter.score(&out, "law/task1").unwrap().unwrap();
        assert_eq!(score.get("no_output").and_then(Value::as_bool), Some(true));
        assert_eq!(score.get("n_passed").and_then(Value::as_f64), Some(0.0));
        // Two rubrics: weights 2.0 + 1.0, criteria ["a","b"] + "c" = 3.
        assert_eq!(score.get("n_criteria").and_then(Value::as_f64), Some(3.0));
        assert_eq!(score.get("criteria_count").and_then(Value::as_i64), Some(3));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn score_of_an_empty_run_without_rubrics_is_none() {
        let (root, adapter) = rollout_fixture("score-norubric");
        std::fs::remove_file(
            root.join("dataset")
                .join("law")
                .join("task1")
                .join(RUBRICS_FILE),
        )
        .unwrap();
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        assert_eq!(
            adapter.score(&out, "law/task1").unwrap(),
            None,
            "no rubrics means no defensible zero"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_judge_failure_is_quarantined_and_never_served_as_a_score() {
        let (root, adapter) = rollout_fixture("score-failed");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        std::fs::write(out.join("report.md"), "net 42").unwrap();
        let details = root
            .join("store")
            .join("law")
            .join("task1")
            .join(EVAL_DIR)
            .join("eval_r1")
            .join("judge-x_judge.json");
        std::fs::create_dir_all(details.parent().unwrap()).unwrap();
        std::fs::write(&details, r#"{"error":"transport died"}"#).unwrap();

        assert_eq!(adapter.score(&out, "law/task1").unwrap(), None);
        assert!(
            !details.exists(),
            "a judge-failed report must be moved aside"
        );
        assert!(
            details.with_extension("json.judge_failed").exists()
                || root
                    .join("store")
                    .join("law")
                    .join("task1")
                    .join(EVAL_DIR)
                    .join("eval_r1")
                    .join("judge-x_judge.json.judge_failed")
                    .exists(),
            "quarantined file should carry the .judge_failed suffix"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_partial_judge_report_is_skipped() {
        let (root, adapter) = rollout_fixture("score-partial");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        std::fs::write(out.join("report.md"), "net 42").unwrap();
        let details = root
            .join("store")
            .join("law")
            .join("task1")
            .join(EVAL_DIR)
            .join("eval_r1")
            .join("judge-x_judge.json");
        std::fs::create_dir_all(details.parent().unwrap()).unwrap();
        std::fs::write(
            &details,
            r#"{"total_score":1.0,"max_score":3.0,"total_count":3,
                "rubrics":[{"result":{"criteria_count":1,"criteria_passed":1}}]}"#,
        )
        .unwrap();
        assert_eq!(
            adapter.score(&out, "law/task1").unwrap(),
            None,
            "1 of 3 rubrics is a resumable partial, not a score"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unweighted_judge_report_is_labelled_as_a_fallback() {
        let (root, adapter) = rollout_fixture("score-unweighted");
        let out = adapter.execute("law/task1", None, "r1", None).unwrap();
        std::fs::write(out.join("report.md"), "net 42").unwrap();
        let details = root
            .join("store")
            .join("law")
            .join("task1")
            .join(EVAL_DIR)
            .join("eval_r1")
            .join("judge-x_judge.json");
        std::fs::create_dir_all(details.parent().unwrap()).unwrap();
        std::fs::write(
            &details,
            r#"{"rubrics":[{"result":{"criteria_count":2,"criteria_passed":2}}]}"#,
        )
        .unwrap();
        let score = adapter.score(&out, "law/task1").unwrap().unwrap();
        assert_eq!(
            score.get("metric").and_then(Value::as_str),
            Some("unweighted-fallback")
        );
        assert_eq!(score.get("all_pass").and_then(Value::as_bool), Some(true));
        assert_eq!(score.get("n_criteria").and_then(Value::as_i64), Some(2));
        let _ = std::fs::remove_dir_all(root);
    }
}
