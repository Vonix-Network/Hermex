//! The budget ledger: what one recursion run spent, recorded as it happens.
//!
//! The ledger exists to make a run **auditable rather than trusted**. A recursion
//! run has a fixed shape — `R = 4k` rollouts and `P = 3k` improvement sessions
//! per task — and [`Ledger::assert_identity`] refuses any run whose recorded
//! entries do not land exactly on that identity.
//!
//! Duplicate labels are checked **before** the counts, because a duplicated label
//! means two stages wrote the same run id and one silently overwrote the other: a
//! candidate the ledger counts was never actually produced, yet the totals can
//! still look correct.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Expected rollouts for a run of width `k`: `k` shared base + `2k` candidates
/// + `k` finals.
pub fn expected_rollouts(k: usize) -> usize {
    4 * k
}

/// Expected improvement sessions for a run of width `k`: `k` invariant edits +
/// `k` domain edits + `k` compositions.
pub fn expected_sessions(k: usize) -> usize {
    3 * k
}

/// The ledger did not land on the budget identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetError {
    pub message: String,
}

impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BudgetError {}

/// One recorded spend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// `rollout` or `session`.
    pub kind: String,
    /// Unique label identifying the run or stage.
    pub label: String,
    /// Cost in USD.
    pub usd: f64,
    /// Whether the entry was served from cache.
    pub cached: bool,
    /// Attempts spent on this entry.
    pub attempts: usize,
}

/// Everything one mode spent on one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub mode: String,
    pub task_id: String,
    pub k: usize,
    pub entries: Vec<Entry>,
}

impl Ledger {
    pub fn new(mode: impl Into<String>, task_id: impl Into<String>, k: usize) -> Self {
        Self {
            mode: mode.into(),
            task_id: task_id.into(),
            k,
            entries: Vec::new(),
        }
    }

    /// Record one rollout.
    pub fn rollout(&mut self, label: impl Into<String>, usd: f64, cached: bool) {
        self.entries.push(Entry {
            kind: "rollout".into(),
            label: label.into(),
            usd,
            cached,
            attempts: 1,
        });
    }

    /// Record one improvement session.
    pub fn session(&mut self, label: impl Into<String>, usd: f64, cached: bool, attempts: usize) {
        self.entries.push(Entry {
            kind: "session".into(),
            label: label.into(),
            usd,
            cached,
            attempts,
        });
    }

    /// Number of recorded rollouts.
    pub fn r(&self) -> usize {
        self.entries.iter().filter(|e| e.kind == "rollout").count()
    }

    /// Number of recorded sessions.
    pub fn p(&self) -> usize {
        self.entries.iter().filter(|e| e.kind == "session").count()
    }

    /// Total spend, rounded to micro-dollars.
    pub fn usd(&self) -> f64 {
        round6(self.entries.iter().map(|e| e.usd).sum())
    }

    /// Rollout spend only.
    pub fn rollout_usd(&self) -> f64 {
        round6(
            self.entries
                .iter()
                .filter(|e| e.kind == "rollout")
                .map(|e| e.usd)
                .sum(),
        )
    }

    /// Session spend only.
    pub fn session_usd(&self) -> f64 {
        round6(
            self.entries
                .iter()
                .filter(|e| e.kind == "session")
                .map(|e| e.usd)
                .sum(),
        )
    }

    /// Labels of one kind, in insertion order.
    pub fn labels(&self, kind: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.label.as_str())
            .collect()
    }

    /// Total attempts across sessions.
    pub fn session_attempts(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.kind == "session")
            .map(|e| e.attempts)
            .sum()
    }

    /// Refuse unless the entries land exactly on `R = 4k`, `P = 3k`, with no
    /// duplicate labels.
    pub fn assert_identity(&self) -> Result<(), BudgetError> {
        let want_r = expected_rollouts(self.k);
        let want_p = expected_sessions(self.k);
        let rollouts = self.labels("rollout");
        let sessions = self.labels("session");

        let mut dupes: Vec<&str> = Vec::new();
        for (idx, label) in rollouts.iter().enumerate() {
            if rollouts[idx + 1..].contains(label) && !dupes.contains(label) {
                dupes.push(label);
            }
        }
        for (idx, label) in sessions.iter().enumerate() {
            if sessions[idx + 1..].contains(label) && !dupes.contains(label) {
                dupes.push(label);
            }
        }

        if dupes.is_empty() && self.r() == want_r && self.p() == want_p {
            return Ok(());
        }

        let mut detail = vec![format!(
            "{}-{} {}: R={} (want {}), P={} (want {})",
            self.mode,
            self.k,
            self.task_id,
            self.r(),
            want_r,
            self.p(),
            want_p
        )];
        detail.push(format!(
            "  rollouts: {}",
            if rollouts.is_empty() {
                "(none)".to_string()
            } else {
                rollouts.join(", ")
            }
        ));
        detail.push(format!(
            "  sessions: {}",
            if sessions.is_empty() {
                "(none)".to_string()
            } else {
                sessions.join(", ")
            }
        ));
        if !dupes.is_empty() {
            detail.push(format!(
                "  DUPLICATE labels: {dupes:?} -- a repeated label means two stages wrote \
                 the same run id and one silently overwrote the other, so a candidate the \
                 ledger counts was never actually produced"
            ));
        }
        Err(BudgetError {
            message: detail.join("\n"),
        })
    }
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_ledger(k: usize) -> Ledger {
        let mut ledger = Ledger::new("parallel", "task-1", k);
        for i in 0..expected_rollouts(k) {
            ledger.rollout(format!("r{i}"), 0.01, false);
        }
        for i in 0..expected_sessions(k) {
            ledger.session(format!("s{i}"), 0.02, false, 1);
        }
        ledger
    }

    #[test]
    fn expected_counts_scale_with_k() {
        assert_eq!(expected_rollouts(1), 4);
        assert_eq!(expected_rollouts(2), 8);
        assert_eq!(expected_sessions(1), 3);
        assert_eq!(expected_sessions(2), 6);
    }

    #[test]
    fn complete_ledger_passes_identity() {
        for k in 1..=3 {
            complete_ledger(k).assert_identity().unwrap();
        }
    }

    #[test]
    fn missing_rollout_fails_identity() {
        let mut ledger = complete_ledger(2);
        ledger.entries.retain(|e| e.label != "r0");
        let err = ledger.assert_identity().unwrap_err();
        assert!(err.message.contains("R=7"));
        assert!(err.message.contains("want 8"));
    }

    #[test]
    fn duplicate_label_fails_even_when_counts_match() {
        let mut ledger = complete_ledger(2);
        // Rename one rollout so a duplicate appears but the count is unchanged.
        if let Some(entry) = ledger.entries.iter_mut().find(|e| e.label == "r1") {
            entry.label = "r0".to_string();
        }
        let err = ledger.assert_identity().unwrap_err();
        assert!(err.message.contains("DUPLICATE"));
    }

    #[test]
    fn usd_sums_are_correct() {
        let ledger = complete_ledger(2);
        // 8 rollouts * 0.01 + 6 sessions * 0.02 = 0.08 + 0.12
        assert!((ledger.usd() - 0.20).abs() < 1e-9, "got {}", ledger.usd());
        assert!((ledger.rollout_usd() - 0.08).abs() < 1e-9);
        assert!((ledger.session_usd() - 0.12).abs() < 1e-9);
    }

    #[test]
    fn session_attempts_sum() {
        let mut ledger = Ledger::new("parallel", "t", 1);
        ledger.session("a", 0.0, false, 2);
        ledger.session("b", 0.0, false, 1);
        assert_eq!(ledger.session_attempts(), 3);
    }

    #[test]
    fn empty_ledger_fails_identity() {
        let ledger = Ledger::new("parallel", "t", 1);
        let err = ledger.assert_identity().unwrap_err();
        assert!(err.message.contains("R=0"));
        assert!(err.message.contains("(none)"));
    }
}
