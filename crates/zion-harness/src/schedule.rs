//! The orchestrator: run_task / run_domain / run_sweep / resume.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::{ComponentTree, Mode, Proposal, Recursion, RecursionError, RecursionResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScheduleError {
    #[error("no tasks to run")]
    NoTasks,
    #[error("budget identity failed: {0}")]
    Budget(String),
    #[error("run failed: {0}")]
    Run(String),
}

/// Status of one task's run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Merged,
    Dead,
    Skipped,
}

/// Result of one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub domain: String,
    pub status: TaskStatus,
    pub mode: String,
    pub k: usize,
    pub usd: f64,
}

/// Namespace describing a sweep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Namespace {
    pub benchmark: String,
    pub k: usize,
    pub variant: String,
    pub tag: String,
}

/// Validate a tag: lowercase alnum plus `-`/`_`, non-empty.
pub fn validate_tag(tag: &str) -> Result<(), ScheduleError> {
    let ok = !tag.is_empty()
        && tag
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(ScheduleError::Run(format!(
            "invalid tag {tag:?}: expected non-empty [a-z0-9-_]"
        )))
    }
}

/// Canonical mode token (`agg` / `seq`).
pub fn mode_token(mode: Mode) -> &'static str {
    match mode {
        Mode::Parallel => "agg",
        Mode::Sequential => "seq",
    }
}

fn map_recursion(err: RecursionError) -> ScheduleError {
    match err {
        RecursionError::Budget(message) => ScheduleError::Budget(message),
        other => ScheduleError::Run(other.to_string()),
    }
}

/// Run one task end to end: base rollouts, recursion, selection, adoption.
pub fn run_task(
    ns: &Namespace,
    task_id: &str,
    base: &ComponentTree,
    mode: Mode,
) -> Result<RecursionResult, ScheduleError> {
    let probe = |tree: &ComponentTree| {
        let score = tree.always_on_len() as f64;
        Ok((score, format!("always_on_len={score}")))
    };
    let recursion = Recursion::new(mode, ns.k, &probe).map_err(map_recursion)?;
    let proposals: &[Proposal] = &[];
    let result = recursion
        .run(task_id, base.clone(), proposals)
        .map_err(map_recursion)?;
    result
        .ledger
        .assert_identity()
        .map_err(|err| ScheduleError::Budget(err.message))?;
    Ok(result)
}

fn task_row(
    task_id: &str,
    domain: &str,
    status: TaskStatus,
    mode: Mode,
    k: usize,
    usd: f64,
) -> TaskResult {
    TaskResult {
        task_id: task_id.to_string(),
        domain: domain.to_string(),
        status,
        mode: mode_token(mode).to_string(),
        k,
        usd,
    }
}

/// Run every task in a domain, carrying the library forward.
pub fn run_domain(
    ns: &Namespace,
    domain: &str,
    task_ids: &[String],
    mode: Mode,
) -> Result<Vec<TaskResult>, ScheduleError> {
    if task_ids.is_empty() {
        return Err(ScheduleError::NoTasks);
    }
    let mut base = ComponentTree::new();
    let mut out = Vec::with_capacity(task_ids.len());
    for task_id in task_ids {
        match run_task(ns, task_id, &base, mode) {
            Ok(result) => {
                let usd = result.ledger.usd();
                base = result.composed;
                out.push(task_row(
                    task_id,
                    domain,
                    TaskStatus::Merged,
                    mode,
                    ns.k,
                    usd,
                ));
            }
            Err(_) => {
                out.push(task_row(task_id, domain, TaskStatus::Dead, mode, ns.k, 0.0));
            }
        }
    }
    Ok(out)
}

/// Run a whole sweep across domains.
pub fn run_sweep(
    ns: &Namespace,
    by_domain: &[(String, Vec<String>)],
    mode: Mode,
) -> Result<Vec<TaskResult>, ScheduleError> {
    if by_domain.is_empty() || by_domain.iter().all(|(_, ids)| ids.is_empty()) {
        return Err(ScheduleError::NoTasks);
    }
    let mut out = Vec::new();
    for (domain, task_ids) in by_domain {
        if task_ids.is_empty() {
            continue;
        }
        out.extend(run_domain(ns, domain, task_ids, mode)?);
    }
    Ok(out)
}

/// Order tasks so resumed runs continue where they stopped.
pub fn task_stream(done: &[String], all: &[String]) -> Vec<String> {
    let finished: HashSet<&str> = done.iter().map(String::as_str).collect();
    all.iter()
        .filter(|task_id| !finished.contains(task_id.as_str()))
        .cloned()
        .collect()
}

/// Merge a finished ledger into a prior summary without double-counting.
pub fn merged_status(prior: &[TaskResult], fresh: &[TaskResult]) -> Vec<TaskResult> {
    let mut latest_fresh: HashMap<&str, usize> = HashMap::new();
    for (index, item) in fresh.iter().enumerate() {
        latest_fresh.insert(item.task_id.as_str(), index);
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for item in prior {
        if !seen.insert(item.task_id.as_str()) {
            continue;
        }
        if let Some(&index) = latest_fresh.get(item.task_id.as_str()) {
            out.push(fresh[index].clone());
        } else {
            out.push(item.clone());
        }
    }
    for item in fresh {
        if seen.insert(item.task_id.as_str()) {
            if let Some(&index) = latest_fresh.get(item.task_id.as_str()) {
                out.push(fresh[index].clone());
            }
        }
    }
    out
}

/// Total spend across results.
pub fn total_usd(results: &[TaskResult]) -> f64 {
    let sum = results.iter().map(|result| result.usd).sum::<f64>();
    (sum * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(k: usize) -> Namespace {
        Namespace {
            benchmark: "bench".into(),
            k,
            variant: "v1".into(),
            tag: "nightly".into(),
        }
    }

    fn row(task_id: &str, status: TaskStatus, usd: f64) -> TaskResult {
        TaskResult {
            task_id: task_id.into(),
            domain: "dom".into(),
            status,
            mode: "agg".into(),
            k: 1,
            usd,
        }
    }

    #[test]
    fn v3_schedule_validate_tag_accepts_charset() {
        assert!(validate_tag("a").is_ok());
        assert!(validate_tag("abc-12_x").is_ok());
        assert!(validate_tag("-").is_ok());
        assert!(validate_tag("_").is_ok());
        assert!(validate_tag("s1").is_ok());
    }

    #[test]
    fn v3_schedule_validate_tag_rejects_empty_and_other_chars() {
        assert!(matches!(validate_tag(""), Err(ScheduleError::Run(_))));
        for bad in ["A", "a.b", "a/b", "a b", "ä", "Tag", "has.dot"] {
            assert!(
                matches!(validate_tag(bad), Err(ScheduleError::Run(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn v3_schedule_mode_token() {
        assert_eq!(mode_token(Mode::Parallel), "agg");
        assert_eq!(mode_token(Mode::Sequential), "seq");
        assert_ne!(mode_token(Mode::Parallel), Mode::Parallel.as_str());
    }

    #[test]
    fn v3_schedule_run_task_returns_asserted_ledger() {
        let base = ComponentTree::new();
        let result = run_task(&ns(2), "task-a", &base, Mode::Parallel).unwrap();
        assert_eq!(result.task_id, "task-a");
        assert_eq!(result.k, 2);
        assert_eq!(result.mode, Mode::Parallel);
        assert_eq!(result.base, base);
        assert_eq!(result.ledger.r(), 8);
        assert_eq!(result.ledger.p(), 6);
        assert!(result.ledger.assert_identity().is_ok());
        assert_eq!(result.ledger.usd(), 0.0);
    }

    #[test]
    fn v3_schedule_run_task_sequential_and_zero_width() {
        let base = ComponentTree::new();
        let result = run_task(&ns(1), "task-b", &base, Mode::Sequential).unwrap();
        assert_eq!(result.mode, Mode::Sequential);
        assert_eq!(result.ledger.r(), 4);
        assert_eq!(result.ledger.p(), 3);

        let err = run_task(&ns(0), "task-b", &base, Mode::Sequential).unwrap_err();
        assert!(matches!(err, ScheduleError::Run(_)));
    }

    #[test]
    fn v3_schedule_run_domain_merges_and_keeps_dead_siblings() {
        let ids = vec!["a".to_string(), "b".to_string()];
        let merged = run_domain(&ns(1), "alpha", &ids, Mode::Parallel).unwrap();
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().all(|row| row.status == TaskStatus::Merged));
        assert_eq!(merged[0].task_id, "a");
        assert_eq!(merged[1].task_id, "b");
        assert_eq!(merged[0].domain, "alpha");
        assert_eq!(merged[0].mode, "agg");
        assert_eq!(merged[0].k, 1);
        assert_eq!(merged[0].usd, 0.0);

        let dead = run_domain(&ns(0), "alpha", &ids, Mode::Sequential).unwrap();
        assert_eq!(dead.len(), 2);
        assert!(dead.iter().all(|row| row.status == TaskStatus::Dead));
        assert!(dead.iter().all(|row| row.usd == 0.0));
        assert_eq!(dead[0].mode, "seq");
        assert_eq!(dead[1].task_id, "b");
    }

    #[test]
    fn v3_schedule_run_domain_empty_is_no_tasks() {
        let err = run_domain(&ns(1), "alpha", &[], Mode::Parallel).unwrap_err();
        assert!(matches!(err, ScheduleError::NoTasks));
    }

    #[test]
    fn v3_schedule_run_sweep_concatenates_in_domain_order() {
        let by_domain = vec![
            (
                "alpha".to_string(),
                vec!["a1".to_string(), "a2".to_string()],
            ),
            ("empty".to_string(), vec![]),
            ("beta".to_string(), vec!["b1".to_string()]),
        ];
        let results = run_sweep(&ns(1), &by_domain, Mode::Sequential).unwrap();
        let ids: Vec<&str> = results.iter().map(|row| row.task_id.as_str()).collect();
        assert_eq!(ids, ["a1", "a2", "b1"]);
        assert!(results.iter().all(|row| row.status == TaskStatus::Merged));
        assert_eq!(results[0].domain, "alpha");
        assert_eq!(results[2].domain, "beta");
        assert_eq!(results[2].mode, "seq");
        assert_eq!(total_usd(&results), 0.0);
    }

    #[test]
    fn v3_schedule_run_sweep_empty_is_no_tasks() {
        let err = run_sweep(&ns(1), &[], Mode::Parallel).unwrap_err();
        assert!(matches!(err, ScheduleError::NoTasks));
        let only_empty = vec![("alpha".to_string(), vec![])];
        let err = run_sweep(&ns(1), &only_empty, Mode::Parallel).unwrap_err();
        assert!(matches!(err, ScheduleError::NoTasks));
    }

    #[test]
    fn v3_schedule_task_stream_preserves_order() {
        let all = vec!["b", "a", "c", "b", "d", "e"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let done = vec!["c".to_string(), "missing".to_string(), "e".to_string()];
        assert_eq!(
            task_stream(&done, &all),
            vec![
                "b".to_string(),
                "a".to_string(),
                "b".to_string(),
                "d".to_string()
            ]
        );
        assert_eq!(task_stream(&[], &all), all);
        assert!(task_stream(&done, &[]).is_empty());
        let all_done = vec!["a".to_string()];
        assert!(task_stream(&all_done, &all_done).is_empty());
    }

    #[test]
    fn v3_schedule_merged_status_fresh_wins_without_duplicates() {
        let prior = vec![
            row("t1", TaskStatus::Pending, 1.0),
            row("t2", TaskStatus::Merged, 2.0),
            row("t1", TaskStatus::Running, 9.0),
        ];
        let fresh = vec![
            row("t2", TaskStatus::Dead, 4.0),
            row("t3", TaskStatus::Merged, 5.0),
            row("t2", TaskStatus::Skipped, 7.5),
            row("t3", TaskStatus::Pending, 8.0),
        ];
        let merged = merged_status(&prior, &fresh);
        let ids: Vec<&str> = merged.iter().map(|row| row.task_id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2", "t3"]);
        assert_eq!(merged[0].status, TaskStatus::Pending);
        assert_eq!(merged[0].usd, 1.0);
        assert_eq!(merged[1].status, TaskStatus::Skipped);
        assert_eq!(merged[1].usd, 7.5);
        assert_eq!(merged[2].status, TaskStatus::Pending);
        assert_eq!(merged[2].usd, 8.0);
    }

    #[test]
    fn v3_schedule_merged_status_fresh_only_and_prior_only() {
        let prior = vec![row("keep", TaskStatus::Merged, 1.25)];
        assert_eq!(merged_status(&prior, &[]), prior);
        let fresh = vec![
            row("n1", TaskStatus::Merged, 0.5),
            row("n1", TaskStatus::Dead, 0.75),
        ];
        let merged = merged_status(&[], &fresh);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].task_id, "n1");
        assert_eq!(merged[0].status, TaskStatus::Dead);
        assert_eq!(merged[0].usd, 0.75);
    }

    #[test]
    fn v3_schedule_total_usd_rounds_sum_to_six_decimals() {
        assert_eq!(total_usd(&[]), 0.0);
        assert_eq!(
            total_usd(&[
                row("a", TaskStatus::Merged, 0.1),
                row("b", TaskStatus::Merged, 0.2)
            ]),
            0.3
        );
        let results = vec![
            row("a", TaskStatus::Merged, 1.0000004),
            row("b", TaskStatus::Merged, 1.0000004),
        ];
        assert_eq!(total_usd(&results), 2.000001);
        assert_ne!(results.iter().map(|row| row.usd).sum::<f64>(), 2.000001);
    }
}
