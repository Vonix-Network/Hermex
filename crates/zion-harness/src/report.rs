//! Run reporting. The ledger identity outcome is always stated.
//!
//! A report that omits the identity hides the audit: the counts can look
//! plausible while a duplicated label or a short rollout list means a candidate
//! was never produced.

use crate::ledger::{expected_rollouts, expected_sessions, Ledger};
use crate::recursion::Stage;
use serde_json::{Number, Value};

/// One stage's adoption counts. A stage is a single proposal, so each count is
/// 0 or 1 and the two sum to 1.
#[derive(Debug, Clone, PartialEq)]
pub struct StageCount {
    pub label: String,
    pub adopted: u32,
    pub rejected: u32,
    pub fell_back: bool,
    pub usd: f64,
}

/// Aggregated report for one recursion run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunReport {
    pub mode: String,
    pub task_id: String,
    pub k: usize,
    /// `PASSED` or `FAILED`. Always populated.
    pub identity_outcome: String,
    pub identity_ok: bool,
    /// The ledger's own identity text, success or failure.
    pub identity_detail: String,
    pub stages: Vec<StageCount>,
    pub adopted: usize,
    pub rejected: usize,
    pub total_usd: f64,
    /// `None` when there are no stages. That is not a zero adoption rate.
    pub adoption_rate: Option<f64>,
}

impl RunReport {
    /// Build a report from the ledger and the stages that produced it.
    ///
    /// The identity check is the ledger's. This function does not rewrite a
    /// failure into a pass, and it does not drop the failure text.
    pub fn from_ledger(ledger: &Ledger, stages: &[Stage]) -> Self {
        let (identity_ok, identity_outcome, identity_detail) = match ledger.assert_identity() {
            Ok(()) => (
                true,
                "PASSED".to_string(),
                format!(
                    "ledger identity holds for {} k={}: R={} (want {}), P={} (want {}), no duplicate labels",
                    ledger.mode,
                    ledger.k,
                    ledger.r(),
                    expected_rollouts(ledger.k),
                    ledger.p(),
                    expected_sessions(ledger.k),
                ),
            ),
            Err(err) => (false, "FAILED".to_string(), err.message),
        };
        let stage_rows: Vec<StageCount> = stages
            .iter()
            .map(|stage| {
                let adopted = u32::from(stage.outcome.adopted);
                StageCount {
                    label: stage.label.clone(),
                    adopted,
                    rejected: u32::from(!stage.outcome.adopted),
                    fell_back: stage.fell_back,
                    usd: stage.outcome.usd,
                }
            })
            .collect();
        let adopted = stage_rows.iter().filter(|stage| stage.adopted == 1).count();
        let rejected = stage_rows
            .iter()
            .filter(|stage| stage.rejected == 1)
            .count();
        let adoption_rate = if stage_rows.is_empty() {
            None
        } else {
            Some(adopted as f64 / stage_rows.len() as f64)
        };
        Self {
            mode: ledger.mode.clone(),
            task_id: ledger.task_id.clone(),
            k: ledger.k,
            identity_outcome,
            identity_ok,
            identity_detail,
            stages: stage_rows,
            adopted,
            rejected,
            total_usd: ledger.usd(),
            adoption_rate,
        }
    }

    pub fn render_markdown(&self) -> String {
        let mut lines = vec![
            format!("# Run report — {}", self.task_id),
            String::new(),
            format!("- mode: `{}`", self.mode),
            format!("- task_id: `{}`", self.task_id),
            format!("- k: {}", self.k),
            String::new(),
            "## Ledger identity".into(),
            String::new(),
            format!("**{}**", self.identity_outcome),
            String::new(),
            self.identity_detail.clone(),
            String::new(),
            "## Stages".into(),
            String::new(),
        ];
        if self.stages.is_empty() {
            lines.push("No stages were recorded.".into());
        } else {
            lines.push("| stage | adopted | rejected | fell back | usd |".into());
            lines.push("| --- | ---: | ---: | --- | ---: |".into());
            for stage in &self.stages {
                lines.push(format!(
                    "| {} | {} | {} | {} | {} |",
                    stage.label,
                    stage.adopted,
                    stage.rejected,
                    if stage.fell_back { "yes" } else { "no" },
                    format_usd(stage.usd),
                ));
            }
        }
        lines.push(String::new());
        lines.push(format!("- adopted: {}", self.adopted));
        lines.push(format!("- rejected: {}", self.rejected));
        lines.push(format!("- total USD: {}", format_usd(self.total_usd)));
        match self.adoption_rate {
            Some(rate) => lines.push(format!("- adoption rate: {rate}")),
            None => lines.push("- adoption rate: undefined (no stages)".into()),
        }
        lines.push(String::new());
        lines.join("\n")
    }

    pub fn to_json(&self) -> String {
        let stages: Vec<Value> = self
            .stages
            .iter()
            .map(|stage| {
                serde_json::json!({
                    "label": stage.label,
                    "adopted": stage.adopted,
                    "rejected": stage.rejected,
                    "fell_back": stage.fell_back,
                    "usd": json_number(stage.usd),
                })
            })
            .collect();
        let value = serde_json::json!({
            "mode": self.mode,
            "task_id": self.task_id,
            "k": self.k,
            "ledger_identity": {
                "outcome": self.identity_outcome,
                "ok": self.identity_ok,
                "detail": self.identity_detail,
            },
            "adopted": self.adopted,
            "rejected": self.rejected,
            "total_usd": json_number(self.total_usd),
            "adoption_rate": self.adoption_rate.map(json_number).unwrap_or(Value::Null),
            "stages": stages,
        });
        match serde_json::to_string_pretty(&value) {
            Ok(text) => text,
            Err(err) => {
                let fallback = serde_json::json!({
                    "ledger_identity": {
                        "outcome": self.identity_outcome,
                        "ok": self.identity_ok,
                        "detail": self.identity_detail,
                    },
                    "serialization_error": err.to_string(),
                });
                serde_json::to_string_pretty(&fallback).unwrap_or_else(|_| {
                    format!(
                        "{{\"ledger_identity\":{{\"outcome\":\"{}\",\"ok\":{}}}}}",
                        self.identity_outcome, self.identity_ok
                    )
                })
            }
        }
    }
}

fn format_usd(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.6}")
    } else {
        format!("non-finite ({value})")
    }
}

fn json_number(value: f64) -> Value {
    Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or_else(|| Value::String(format!("non-finite ({value})")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{expected_rollouts, expected_sessions, Ledger};
    use crate::recursion::{ProposalOutcome, Stage};

    fn stage(label: &str, adopted: bool, fell_back: bool, usd: f64) -> Stage {
        Stage {
            label: label.into(),
            dimension: "invariant".into(),
            outcome: ProposalOutcome {
                label: label.into(),
                score: Some(if adopted { 1.0 } else { 0.0 }),
                behavior: "observed".into(),
                adopted,
                usd,
                error: None,
            },
            fell_back,
        }
    }

    fn complete_ledger() -> Ledger {
        let mut ledger = Ledger::new("parallel", "task-ok", 1);
        for index in 0..expected_rollouts(1) {
            ledger.rollout(format!("r{index}"), 0.01, false);
        }
        for index in 0..expected_sessions(1) {
            ledger.session(format!("s{index}"), 0.02, false, 1);
        }
        ledger
    }

    #[test]
    fn identity_failure_is_stated_in_markdown_and_json() {
        let ledger = Ledger::new("parallel", "task-9", 1);
        let stages = vec![
            stage("inv-0", true, false, 0.5),
            stage("dom-0", false, true, 0.25),
        ];
        let report = RunReport::from_ledger(&ledger, &stages);
        assert!(!report.identity_ok);
        assert_eq!(report.adopted, 1);
        assert_eq!(report.rejected, 1);
        assert!(report.adoption_rate.unwrap() > 0.0);

        let markdown = report.render_markdown();
        assert!(markdown.contains("## Ledger identity"), "{markdown}");
        assert!(markdown.contains("**FAILED**"), "{markdown}");
        assert!(markdown.contains("R=0"), "{markdown}");
        assert!(markdown.contains("want 4"), "{markdown}");
        assert!(markdown.contains("| inv-0 | 1 | 0 |"), "{markdown}");
        assert!(markdown.contains("| dom-0 | 0 | 1 |"), "{markdown}");
        assert!(
            markdown.contains("fell back") || markdown.contains("yes"),
            "{markdown}"
        );

        let json = report.to_json();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["ledger_identity"]["outcome"], "FAILED");
        assert_eq!(value["ledger_identity"]["ok"], false);
        let detail = value["ledger_identity"]["detail"].as_str().unwrap();
        assert!(detail.contains("R=0"), "{detail}");
        assert!(detail.contains("task-9"), "{detail}");
        assert_eq!(value["mode"], "parallel");
        assert_eq!(value["task_id"], "task-9");
        assert_eq!(value["k"], 1);
        assert_eq!(value["adopted"], 1);
        assert_eq!(value["rejected"], 1);
        assert_eq!(value["stages"][0]["adopted"], 1);
        assert_eq!(value["stages"][1]["rejected"], 1);
        assert_eq!(value["stages"][1]["fell_back"], true);
    }

    #[test]
    fn identity_pass_is_stated_in_markdown_and_json() {
        let ledger = complete_ledger();
        let report = RunReport::from_ledger(&ledger, &[stage("inv-0", true, false, 0.0)]);
        assert!(report.identity_ok);
        let markdown = report.render_markdown();
        assert!(markdown.contains("## Ledger identity"), "{markdown}");
        assert!(markdown.contains("**PASSED**"), "{markdown}");
        assert!(markdown.contains("ledger identity holds"), "{markdown}");
        assert!(markdown.contains("no duplicate labels"), "{markdown}");

        let json = report.to_json();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["ledger_identity"]["outcome"], "PASSED");
        assert_eq!(value["ledger_identity"]["ok"], true);
        assert!(value["ledger_identity"]["detail"]
            .as_str()
            .unwrap()
            .contains("R=4"));
        assert!(json.contains("ledger_identity"));
    }

    #[test]
    fn empty_stages_do_not_invent_a_zero_adoption_rate() {
        let ledger = Ledger::new("sequential", "task-empty", 2);
        let report = RunReport::from_ledger(&ledger, &[]);
        assert!(report.adoption_rate.is_none());
        let markdown = report.render_markdown();
        assert!(markdown.contains("**FAILED**"), "{markdown}");
        assert!(markdown.contains("undefined (no stages)"), "{markdown}");
        let value: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
        assert!(value["adoption_rate"].is_null());
        assert_eq!(value["ledger_identity"]["outcome"], "FAILED");
    }
}
