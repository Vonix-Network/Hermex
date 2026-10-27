//! Sweep reporting: per-task rows and an aggregate that states its own failures.
//!
//! Reporting is where a run either stays honest or quietly flatters itself. Two
//! rules are enforced here:
//!
//! - **A failed task is counted, not dropped.** `failed` is `tasks - merged`, so a
//!   sweep cannot look clean by omitting what broke.
//! - **A missing score is not a zero.** `mean_score` averages only real scores and
//!   is `None` when nothing scored, rather than reporting 0.0 as if measured.

use serde::{Deserialize, Serialize};

/// One task's outcome in a sweep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SweepRow {
    pub benchmark: String,
    pub task_id: String,
    pub domain: String,
    pub mode: String,
    pub k: usize,
    pub status: String,
    pub usd: f64,
    pub score: Option<f64>,
}

/// Aggregate over a sweep. `failed` counts rows that did not merge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SweepSummary {
    pub benchmark: String,
    pub tasks: usize,
    pub merged: usize,
    pub failed: usize,
    pub usd: f64,
    pub mean_score: Option<f64>,
}

/// Summarise rows. Mean score ignores `None` and is `None` when nothing scored.
pub fn summarise(benchmark: &str, rows: &[SweepRow]) -> SweepSummary {
    let tasks = rows.len();
    let merged = rows.iter().filter(|row| row.status == "merged").count();
    let usd = round6(rows.iter().map(|row| row.usd).sum());
    let scored: Vec<f64> = rows.iter().filter_map(|row| row.score).collect();
    let mean_score = if scored.is_empty() {
        None
    } else {
        Some(round6(scored.iter().sum::<f64>() / scored.len() as f64))
    };
    SweepSummary {
        benchmark: benchmark.to_string(),
        tasks,
        merged,
        failed: tasks.saturating_sub(merged),
        usd,
        mean_score,
    }
}

/// Render a summary as human-readable text, one field per line.
pub fn render_summary(summary: &SweepSummary) -> String {
    let mean = match summary.mean_score {
        Some(score) => format!("{score:.4}"),
        None => "none".to_string(),
    };
    format!(
        "benchmark: {}\ntasks: {}\nmerged: {}\nfailed: {}\nusd: {:.6}\nmean_score: {}\n",
        summary.benchmark, summary.tasks, summary.merged, summary.failed, summary.usd, mean
    )
}

/// Render rows as CSV with a header.
pub fn render_csv(rows: &[SweepRow]) -> String {
    let mut out = String::from("benchmark,task_id,domain,mode,k,status,usd,score\n");
    for row in rows {
        let score = match row.score {
            Some(score) => format!("{score:.6}"),
            None => String::new(),
        };
        out.push_str(&format!(
            "{},{},{},{},{},{},{:.6},{}\n",
            row.benchmark, row.task_id, row.domain, row.mode, row.k, row.status, row.usd, score
        ));
    }
    out
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn row(task: &str, status: &str, usd: f64, score: Option<f64>) -> SweepRow {
        SweepRow {
            benchmark: "jb".into(),
            task_id: task.into(),
            domain: "law".into(),
            mode: "parallel".into(),
            k: 1,
            status: status.into(),
            usd,
            score,
        }
    }

    #[test]
    fn summary_counts_merged_and_failed_honestly() {
        let rows = vec![
            row("law/task1", "merged", 0.10, Some(2.0)),
            row("law/task2", "failed", 0.20, None),
        ];
        let summary = summarise("jb", &rows);
        assert_eq!(summary.tasks, 2);
        assert_eq!(summary.merged, 1);
        assert_eq!(summary.failed, 1, "a failed task must be counted");
    }

    #[test]
    fn mean_score_ignores_unscored_rows() {
        let rows = vec![
            row("a", "merged", 0.0, Some(2.0)),
            row("b", "merged", 0.0, Some(4.0)),
            row("c", "failed", 0.0, None),
        ];
        assert_eq!(summarise("jb", &rows).mean_score, Some(3.0));
    }

    #[test]
    fn mean_score_is_none_when_nothing_scored() {
        let rows = vec![row("a", "failed", 0.0, None)];
        assert_eq!(summarise("jb", &rows).mean_score, None);
    }

    #[test]
    fn usd_sums_to_micro_dollars() {
        let rows = vec![row("a", "merged", 0.1, None), row("b", "merged", 0.2, None)];
        assert_eq!(summarise("jb", &rows).usd, 0.3);
    }

    #[test]
    fn empty_sweep_is_zero_and_none() {
        let summary = summarise("jb", &[]);
        assert_eq!(summary.tasks, 0);
        assert_eq!(summary.merged, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.mean_score, None);
    }

    #[test]
    fn render_summary_pins_every_field() {
        let summary = summarise("jb", &[row("law/task1", "merged", 0.1, Some(2.5))]);
        let text = render_summary(&summary);
        assert!(text.contains("benchmark: jb"), "{text}");
        assert!(text.contains("tasks: 1"), "{text}");
        assert!(text.contains("merged: 1"), "{text}");
        assert!(text.contains("failed: 0"), "{text}");
        assert!(text.contains("usd: 0.100000"), "{text}");
        assert!(text.contains("mean_score: 2.5000"), "{text}");
        assert!(text.ends_with('\n'), "must end with a newline");
    }

    #[test]
    fn render_summary_says_none_not_zero() {
        let summary = summarise("jb", &[row("a", "failed", 0.0, None)]);
        assert!(render_summary(&summary).contains("mean_score: none"));
    }

    #[test]
    fn csv_has_the_exact_header() {
        let csv = render_csv(&[]);
        assert_eq!(csv, "benchmark,task_id,domain,mode,k,status,usd,score\n");
    }

    #[test]
    fn csv_leaves_score_empty_when_absent() {
        let csv = render_csv(&[row("law/task1", "failed", 0.0, None)]);
        let line = csv.lines().nth(1).unwrap();
        assert_eq!(line, "jb,law/task1,law,parallel,1,failed,0.000000,");
    }

    #[test]
    fn csv_renders_a_score_to_six_places() {
        let csv = render_csv(&[row("law/task1", "merged", 0.25, Some(2.5))]);
        let line = csv.lines().nth(1).unwrap();
        assert_eq!(line, "jb,law/task1,law,parallel,1,merged,0.250000,2.500000");
    }
}
