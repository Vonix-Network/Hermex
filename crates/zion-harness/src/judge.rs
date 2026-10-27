//! Scoring. A judge failure is a typed error.
//!
//! A zero score means the run was judged and failed the rubric. It is never the
//! stand-in for a missing rubric, a CLI failure, or a verdict that did not parse.
//! Downstream contrast treats those as absent, not as a loss.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component as PathComponent, Path, PathBuf};
use std::process::Command;
use thiserror::Error;

/// What a successful judge call measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Score {
    pub total: f64,
    pub components: BTreeMap<String, f64>,
    pub rationale: String,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum JudgeError {
    #[error("rubric not found: {0}")]
    RubricMissing(String),
    #[error("rubric parse error: {0}")]
    RubricParse(String),
    #[error("cli judge failed: {0}")]
    Cli(String),
    #[error("verdict parse error: {0}")]
    VerdictParse(String),
    #[error("judge returned nothing")]
    Empty,
    #[error("no scripted score for task {0}")]
    Unscripted(String),
    #[error("{0}")]
    Scripted(String),
    #[error("io error: {0}")]
    Io(String),
}

/// Scores one finished run. Implementations must return [`JudgeError`] when they
/// cannot judge. They must not invent a zero.
#[async_trait]
pub trait Judge: Send + Sync {
    async fn score(&self, run_dir: &Path, task_id: &str) -> Result<Score, JudgeError>;
}

/// Scores `run_dir` against a rubric file (`.json` or `.toml`).
#[derive(Debug, Clone)]
pub struct RubricJudge {
    rubric_path: PathBuf,
}

/// Shells out to a model CLI and parses a JSON [`Score`] from stdout.
///
/// `{run_dir}` and `{task_id}` in the program and arguments are substituted.
/// A non-zero exit, empty stdout, or a body that is not a score is an error,
/// including when the body would have parsed as a zero.
#[derive(Debug, Clone)]
pub struct CliJudge {
    program: String,
    args: Vec<String>,
}

/// A judge whose answers are fixed in the test. An unscripted task is an error.
#[derive(Debug, Clone)]
pub struct DeterministicJudge {
    by_task: BTreeMap<String, Result<Score, String>>,
    fallback: Option<Result<Score, String>>,
}

#[derive(Debug, Clone)]
struct Criterion {
    name: String,
    weight: f64,
    file: String,
    contains: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RubricFile {
    criteria: Vec<CriterionFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CriterionFile {
    name: String,
    weight: f64,
    file: String,
    contains: String,
}

#[derive(Debug, Deserialize)]
struct VerdictFile {
    total: f64,
    components: BTreeMap<String, f64>,
    rationale: String,
}

impl RubricJudge {
    pub fn new(rubric_path: impl Into<PathBuf>) -> Self {
        Self {
            rubric_path: rubric_path.into(),
        }
    }

    fn load(&self) -> Result<Vec<Criterion>, JudgeError> {
        let text = match fs::read_to_string(&self.rubric_path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(JudgeError::RubricMissing(
                    self.rubric_path.display().to_string(),
                ));
            }
            Err(err) => {
                return Err(JudgeError::Io(format!(
                    "read {}: {err}",
                    self.rubric_path.display()
                )));
            }
        };
        if text.trim().is_empty() {
            return Err(JudgeError::RubricParse("rubric file is empty".into()));
        }
        let criteria = match rubric_format(&self.rubric_path, &text)? {
            RubricFormat::Json => parse_rubric_json(&text)?,
            RubricFormat::Toml => parse_rubric_toml(&text)?,
        };
        if criteria.is_empty() {
            return Err(JudgeError::RubricParse("rubric has no criteria".into()));
        }
        Ok(criteria)
    }
}

enum RubricFormat {
    Json,
    Toml,
}

fn rubric_format(path: &Path, text: &str) -> Result<RubricFormat, JudgeError> {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("json") => Ok(RubricFormat::Json),
        Some("toml") => Ok(RubricFormat::Toml),
        Some(ext) => Err(JudgeError::RubricParse(format!(
            "unsupported rubric extension '{ext}'"
        ))),
        None => {
            if text.trim_start().starts_with('{') {
                Ok(RubricFormat::Json)
            } else {
                Ok(RubricFormat::Toml)
            }
        }
    }
}

fn parse_rubric_json(text: &str) -> Result<Vec<Criterion>, JudgeError> {
    let file: RubricFile =
        serde_json::from_str(text).map_err(|err| JudgeError::RubricParse(err.to_string()))?;
    let mut criteria = Vec::with_capacity(file.criteria.len());
    let mut seen = BTreeMap::<String, ()>::new();
    for criterion in file.criteria {
        let built = finish_criterion(
            criterion.name,
            criterion.weight,
            criterion.file,
            criterion.contains,
        )?;
        if seen.insert(built.name.clone(), ()).is_some() {
            return Err(JudgeError::RubricParse(format!(
                "duplicate criterion '{}'",
                built.name
            )));
        }
        criteria.push(built);
    }
    Ok(criteria)
}

fn finish_criterion(
    name: String,
    weight: f64,
    file: String,
    contains: String,
) -> Result<Criterion, JudgeError> {
    if name.trim().is_empty() {
        return Err(JudgeError::RubricParse("criterion name is empty".into()));
    }
    if !weight.is_finite() || weight <= 0.0 {
        return Err(JudgeError::RubricParse(format!(
            "criterion '{name}' has non-positive weight"
        )));
    }
    if contains.is_empty() {
        return Err(JudgeError::RubricParse(format!(
            "criterion '{name}' has an empty contains string"
        )));
    }
    safe_criterion_file(&file).map_err(|detail| {
        JudgeError::RubricParse(format!("criterion '{name}' file is unsafe: {detail}"))
    })?;
    Ok(Criterion {
        name,
        weight,
        file,
        contains,
    })
}

fn safe_criterion_file(path: &str) -> Result<(), String> {
    if path.is_empty() || path.contains('\0') || path.contains('\\') || path.contains(':') {
        return Err(path.to_string());
    }
    let as_path = Path::new(path);
    if as_path.is_absolute() {
        return Err(path.to_string());
    }
    for component in as_path.components() {
        match component {
            PathComponent::Normal(_) => {}
            _ => return Err(path.to_string()),
        }
    }
    Ok(())
}

fn parse_rubric_toml(text: &str) -> Result<Vec<Criterion>, JudgeError> {
    let mut criteria = Vec::new();
    let mut current: Option<PartialCriterion> = None;
    for (lineno, raw) in text.lines().enumerate() {
        let line_no = lineno + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[criterion]]" {
            if let Some(partial) = current.take() {
                criteria.push(finish_partial(partial, line_no)?);
            }
            current = Some(PartialCriterion::default());
            continue;
        }
        let Some(partial) = current.as_mut() else {
            return Err(JudgeError::RubricParse(format!(
                "line {line_no}: key outside [[criterion]]"
            )));
        };
        let (key, value) = split_kv(line)
            .map_err(|detail| JudgeError::RubricParse(format!("line {line_no}: {detail}")))?;
        match key {
            "name" => {
                partial.name = Some(parse_toml_string(value).map_err(|detail| {
                    JudgeError::RubricParse(format!("line {line_no}: {detail}"))
                })?);
            }
            "file" => {
                partial.file = Some(parse_toml_string(value).map_err(|detail| {
                    JudgeError::RubricParse(format!("line {line_no}: {detail}"))
                })?);
            }
            "contains" => {
                partial.contains = Some(parse_toml_string(value).map_err(|detail| {
                    JudgeError::RubricParse(format!("line {line_no}: {detail}"))
                })?);
            }
            "weight" => {
                let weight: f64 = value.parse().map_err(|_| {
                    JudgeError::RubricParse(format!("line {line_no}: weight is not a number"))
                })?;
                partial.weight = Some(weight);
            }
            other => {
                return Err(JudgeError::RubricParse(format!(
                    "line {line_no}: unknown key '{other}'"
                )));
            }
        }
    }
    if let Some(partial) = current {
        criteria.push(finish_partial(partial, text.lines().count())?);
    }
    let mut seen = BTreeMap::<String, ()>::new();
    for criterion in &criteria {
        if seen.insert(criterion.name.clone(), ()).is_some() {
            return Err(JudgeError::RubricParse(format!(
                "duplicate criterion '{}'",
                criterion.name
            )));
        }
    }
    Ok(criteria)
}

#[derive(Default)]
struct PartialCriterion {
    name: Option<String>,
    weight: Option<f64>,
    file: Option<String>,
    contains: Option<String>,
}

fn finish_partial(partial: PartialCriterion, line_no: usize) -> Result<Criterion, JudgeError> {
    let missing = |field: &str| {
        JudgeError::RubricParse(format!(
            "criterion ending at line {line_no} is missing {field}"
        ))
    };
    finish_criterion(
        partial.name.ok_or_else(|| missing("name"))?,
        partial.weight.ok_or_else(|| missing("weight"))?,
        partial.file.ok_or_else(|| missing("file"))?,
        partial.contains.ok_or_else(|| missing("contains"))?,
    )
}

fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == '#' {
            return &line[..index];
        }
    }
    line
}

fn split_kv(line: &str) -> Result<(&str, &str), String> {
    let Some((key, value)) = line.split_once('=') else {
        return Err(format!("expected key = value, got {line:?}"));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err("empty key".into());
    }
    Ok((key, value.trim()))
}

fn parse_toml_string(value: &str) -> Result<String, String> {
    if value.len() < 2 || !value.starts_with('"') || !value.ends_with('"') {
        return Err(format!("expected a quoted string, got {value:?}"));
    }
    let inner = &value[1..value.len() - 1];
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => return Err(format!("unsupported escape \\{other}")),
                None => return Err("truncated escape".into()),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn score_criteria(criteria: &[Criterion], run_dir: &Path) -> Result<Score, JudgeError> {
    let mut components = BTreeMap::new();
    let mut earned = 0.0;
    let mut weight_sum = 0.0;
    let mut notes = Vec::new();
    for criterion in criteria {
        let path = run_dir.join(&criterion.file);
        let hit = match fs::read_to_string(&path) {
            Ok(text) => text.contains(&criterion.contains),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(JudgeError::Io(format!(
                    "read criterion '{}' file {}: {err}",
                    criterion.name,
                    path.display()
                )));
            }
        };
        let fraction = if hit { 1.0 } else { 0.0 };
        components.insert(criterion.name.clone(), fraction);
        earned += fraction * criterion.weight;
        weight_sum += criterion.weight;
        let state = if hit { "met" } else { "not met" };
        notes.push(format!(
            "{}: {state} (weight {})",
            criterion.name, criterion.weight
        ));
    }
    if !weight_sum.is_finite() || weight_sum <= 0.0 {
        return Err(JudgeError::RubricParse(
            "criterion weights do not sum to a positive number".into(),
        ));
    }
    let total = earned / weight_sum;
    if !total.is_finite() {
        return Err(JudgeError::RubricParse(
            "rubric total is not a finite number".into(),
        ));
    }
    Ok(Score {
        total,
        components,
        rationale: notes.join("; "),
    })
}

#[async_trait]
impl Judge for RubricJudge {
    async fn score(&self, run_dir: &Path, _task_id: &str) -> Result<Score, JudgeError> {
        let criteria = self.load()?;
        score_criteria(&criteria, run_dir)
    }
}

impl CliJudge {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

fn substitute(template: &str, run_dir: &Path, task_id: &str) -> String {
    template
        .replace("{run_dir}", &run_dir.display().to_string())
        .replace("{task_id}", task_id)
}

fn parse_verdict(bytes: &[u8]) -> Result<Score, JudgeError> {
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Err(JudgeError::Empty);
    }
    let verdict: VerdictFile =
        serde_json::from_slice(bytes).map_err(|err| JudgeError::VerdictParse(err.to_string()))?;
    if !verdict.total.is_finite() {
        return Err(JudgeError::VerdictParse(
            "verdict total is not finite".into(),
        ));
    }
    for (name, value) in &verdict.components {
        if !value.is_finite() {
            return Err(JudgeError::VerdictParse(format!(
                "component '{name}' is not finite"
            )));
        }
    }
    Ok(Score {
        total: verdict.total,
        components: verdict.components,
        rationale: verdict.rationale,
    })
}

#[async_trait]
impl Judge for CliJudge {
    async fn score(&self, run_dir: &Path, task_id: &str) -> Result<Score, JudgeError> {
        if self.program.trim().is_empty() {
            return Err(JudgeError::Cli("judge program is empty".into()));
        }
        let program = substitute(&self.program, run_dir, task_id);
        let args: Vec<String> = self
            .args
            .iter()
            .map(|arg| substitute(arg, run_dir, task_id))
            .collect();
        let output = Command::new(&program)
            .args(&args)
            .output()
            .map_err(|err| JudgeError::Cli(format!("failed to spawn {program}: {err}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            return Err(JudgeError::Cli(format!("exit {}: {stderr}", output.status)));
        }
        parse_verdict(&output.stdout)
    }
}

impl DeterministicJudge {
    pub fn fixed(score: Score) -> Self {
        Self {
            by_task: BTreeMap::new(),
            fallback: Some(Ok(score)),
        }
    }

    pub fn failing(message: impl Into<String>) -> Self {
        Self {
            by_task: BTreeMap::new(),
            fallback: Some(Err(message.into())),
        }
    }

    pub fn for_tasks(by_task: BTreeMap<String, Result<Score, String>>) -> Self {
        Self {
            by_task,
            fallback: None,
        }
    }
}

#[async_trait]
impl Judge for DeterministicJudge {
    async fn score(&self, _run_dir: &Path, task_id: &str) -> Result<Score, JudgeError> {
        let outcome = if let Some(outcome) = self.by_task.get(task_id) {
            outcome
        } else if let Some(outcome) = &self.fallback {
            outcome
        } else {
            return Err(JudgeError::Unscripted(task_id.to_string()));
        };
        match outcome {
            Ok(score) => Ok(score.clone()),
            Err(message) => Err(JudgeError::Scripted(message.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Temp {
        path: PathBuf,
    }

    impl Temp {
        fn new(label: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "zion-harness-w3-judge-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// A command that prints `text` to stdout, on any host.
    ///
    /// The CLI judge and proposer are exercised through a real child process, so
    /// the test has to name a real shell. Hardcoding `cmd.exe` made three tests
    /// fail on Linux with "No such file or directory" — the code was fine and the
    /// test was host-bound.
    fn echo_command(text: &str) -> (String, Vec<String>) {
        if cfg!(windows) {
            ("cmd.exe".into(), vec!["/C".into(), format!("echo {text}")])
        } else {
            (
                "sh".into(),
                vec!["-c".into(), format!("printf '%s\\n' '{text}'")],
            )
        }
    }

    /// Body of a script that writes `file` to stdout, in the host shell's syntax.
    fn cat_script_body(file: &Path) -> String {
        if cfg!(windows) {
            format!("@echo off\r\ntype \"{}\"\r\n", file.display())
        } else {
            format!("#!/bin/sh\ncat '{}'\n", file.display())
        }
    }

    /// Write an executable helper script and return its path.
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let (path, contents) = if cfg!(windows) {
            (dir.join(format!("{name}.cmd")), body.to_string())
        } else {
            (dir.join(format!("{name}.sh")), body.to_string())
        };
        fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    /// argv that runs a helper script written by [`write_script`].
    fn script_command(script: &Path) -> (String, Vec<String>) {
        if cfg!(windows) {
            (
                "cmd.exe".into(),
                vec!["/C".into(), script.display().to_string()],
            )
        } else {
            ("sh".into(), vec![script.display().to_string()])
        }
    }

    #[tokio::test]
    async fn rubric_json_scores_weighted_fraction() {
        let tmp = Temp::new("json");
        let rubric = tmp.path.join("rubric.json");
        fs::write(
            &rubric,
            r#"{
                "criteria": [
                    {"name": "build", "weight": 1.0, "file": "build.txt", "contains": "ok"},
                    {"name": "tests", "weight": 1.0, "file": "tests.txt", "contains": "passed"}
                ]
            }"#,
        )
        .unwrap();
        fs::write(tmp.path.join("build.txt"), "build ok\n").unwrap();
        let judge = RubricJudge::new(&rubric);
        let score = judge.score(&tmp.path, "task-1").await.unwrap();
        assert!((score.total - 0.5).abs() < 1e-9, "{}", score.total);
        assert_eq!(score.components.get("build"), Some(&1.0));
        assert_eq!(score.components.get("tests"), Some(&0.0));
        assert!(score.rationale.contains("build"));
        assert!(score.rationale.contains("not met"));
    }

    #[tokio::test]
    async fn rubric_toml_scores_full_credit() {
        let tmp = Temp::new("toml");
        let rubric = tmp.path.join("rubric.toml");
        fs::write(
            &rubric,
            r#"
            [[criterion]]
            name = "build"
            weight = 2.0
            file = "build.txt"
            contains = "ok"
            "#,
        )
        .unwrap();
        fs::write(tmp.path.join("build.txt"), "ok").unwrap();
        let score = RubricJudge::new(&rubric)
            .score(&tmp.path, "task-1")
            .await
            .unwrap();
        assert!((score.total - 1.0).abs() < 1e-9, "{}", score.total);
        assert_eq!(score.components.get("build"), Some(&1.0));
    }

    #[tokio::test]
    async fn missing_rubric_is_an_error() {
        let tmp = Temp::new("missing");
        let missing = tmp.path.join("no-such-rubric.json");
        let err = RubricJudge::new(&missing)
            .score(&tmp.path, "task-1")
            .await
            .unwrap_err();
        assert!(matches!(err, JudgeError::RubricMissing(_)), "{err}");
    }

    #[tokio::test]
    async fn rubric_parse_failure_is_an_error() {
        let tmp = Temp::new("bad-rubric");
        let rubric = tmp.path.join("rubric.json");
        fs::write(&rubric, "{\"criteria\":").unwrap();
        let err = RubricJudge::new(&rubric)
            .score(&tmp.path, "task-1")
            .await
            .unwrap_err();
        assert!(matches!(err, JudgeError::RubricParse(_)), "{err}");
    }

    #[tokio::test]
    async fn cli_parse_failure_is_an_error() {
        let tmp = Temp::new("cli-bad");
        // Portable: `echo` is a shell builtin on both cmd.exe and sh, so the
        // judge is exercised on every host rather than only on Windows.
        let (program, args) = echo_command("this-is-not-json");
        let judge = CliJudge::new(program, args);
        let err = judge.score(&tmp.path, "task-1").await.unwrap_err();
        assert!(matches!(err, JudgeError::VerdictParse(_)), "{err}");
    }

    #[tokio::test]
    async fn cli_nonzero_exit_is_not_a_zero_score() {
        let tmp = Temp::new("cli-exit");
        let verdict = tmp.path.join("verdict.json");
        fs::write(
            &verdict,
            r#"{"total":0,"components":{},"rationale":"zero"}"#,
        )
        .unwrap();
        // The script prints a perfectly valid verdict and then exits non-zero.
        // A CLI failure must surface as a typed error, never as a zero score.
        let mut body = cat_script_body(&verdict);
        body.push_str(if cfg!(windows) {
            "exit /b 1\r\n"
        } else {
            "exit 1\n"
        });
        let script = write_script(&tmp.path, "fail", &body);
        let (program, args) = script_command(&script);
        let judge = CliJudge::new(program, args);
        let err = judge.score(&tmp.path, "task-1").await.unwrap_err();
        assert!(matches!(err, JudgeError::Cli(_)), "{err}");
    }

    #[tokio::test]
    async fn cli_success_parses_verdict() {
        let tmp = Temp::new("cli-ok");
        let verdict = tmp.path.join("verdict.json");
        fs::write(
            &verdict,
            r#"{"total":0.75,"components":{"a":1.0,"b":0.5},"rationale":"cli-ok"}"#,
        )
        .unwrap();
        let script = write_script(&tmp.path, "ok", &cat_script_body(&verdict));
        let (program, args) = script_command(&script);
        let judge = CliJudge::new(program, args);
        let score = judge.score(&tmp.path, "task-9").await.unwrap();
        assert!((score.total - 0.75).abs() < 1e-9, "{}", score.total);
        assert_eq!(score.rationale, "cli-ok");
        assert_eq!(score.components.get("a"), Some(&1.0));
        assert_eq!(score.components.get("b"), Some(&0.5));
    }

    #[tokio::test]
    async fn deterministic_missing_task_is_not_a_zero() {
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "known".into(),
            Ok(Score {
                total: 1.0,
                components: BTreeMap::new(),
                rationale: "scripted".into(),
            }),
        );
        let judge = DeterministicJudge::for_tasks(tasks);
        let score = judge.score(Path::new("."), "known").await.unwrap();
        assert!((score.total - 1.0).abs() < 1e-9);
        let err = judge.score(Path::new("."), "other").await.unwrap_err();
        assert!(matches!(err, JudgeError::Unscripted(_)), "{err}");

        let failing = DeterministicJudge::failing("judge exploded");
        let err = failing.score(Path::new("."), "task").await.unwrap_err();
        assert!(matches!(err, JudgeError::Scripted(_)), "{err}");
    }
}
