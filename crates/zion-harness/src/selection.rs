//! Candidate selection: rank rollouts, anonymise ids, reflect adoption.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SelectionError {
    #[error("no candidates to select from")]
    Empty,
    #[error("selection failed: {0}")]
    Failed(String),
}

/// One anonymised candidate offered to the selector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub anon_id: String,
    pub label: String,
    pub score: Option<f64>,
    pub behavior: String,
}

/// Which candidate was adopted and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub adopted: Option<String>,
    pub ranked: Vec<String>,
    pub rationale: String,
}

/// Assign stable anonymised ids, ordered graded-first.
pub fn assign_ids(labels: &[String], task_id: &str, k: usize, mode: &str) -> Vec<Candidate> {
    // Every new candidate is ungraded, so graded-first order is the input order.
    let assigned = labels
        .iter()
        .map(|label| Candidate {
            anon_id: anon_id(task_id, mode, k, label),
            label: label.clone(),
            score: None,
            behavior: String::new(),
        })
        .collect();
    selection_pool(assigned)
}

/// Build the selection pool: graded candidates first, then ungraded.
pub fn selection_pool(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut graded = Vec::new();
    let mut ungraded = Vec::new();
    for candidate in candidates {
        if candidate.score.is_some() {
            graded.push(candidate);
        } else {
            ungraded.push(candidate);
        }
    }
    graded.sort_by(|left, right| cmp_score_desc(left.score, right.score));
    graded.extend(ungraded);
    graded
}

/// Render the pool for a selector prompt.
pub fn render_pool(pool: &[Candidate]) -> String {
    let mut text = String::new();
    for (index, candidate) in pool.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(&format!(
            "id: {}\nscore: {}\nbehavior:\n{}\n",
            candidate.anon_id,
            score_text(candidate.score),
            candidate.behavior
        ));
    }
    text
}

/// Fall back to the highest-scoring candidate when selection cannot run.
pub fn trivial_selection(pool: &[Candidate]) -> Result<Selection, SelectionError> {
    if pool.is_empty() {
        return Err(SelectionError::Empty);
    }
    let ranked_candidates = selection_pool(pool.to_vec());
    let ranked = ranked_candidates
        .iter()
        .map(|candidate| candidate.anon_id.clone())
        .collect();
    let winner = ranked_candidates
        .iter()
        .find(|candidate| candidate.score.is_some());
    let (adopted, rationale) = match winner {
        Some(candidate) => {
            let anon_id = &candidate.anon_id;
            let score = score_text(candidate.score);
            (
                Some(anon_id.clone()),
                format!("adopted {anon_id} with score {score}"),
            )
        }
        None => (None, "adopted none".to_string()),
    };
    Ok(Selection {
        adopted,
        ranked,
        rationale,
    })
}

/// Record that a selection was adopted, for the improvement library.
pub fn reflect_adoption(sel: &Selection, task_id: &str) -> String {
    match sel.adopted.as_deref() {
        Some(anon_id) => format!("Adopted {anon_id} for task {task_id}."),
        None => format!("Adopted none for task {task_id}."),
    }
}

/// FNV-1a 32-bit over UTF-8 of `task_id|mode|k|label`, as `c` plus 8 lowercase hex chars.
fn anon_id(task_id: &str, mode: &str, k: usize, label: &str) -> String {
    let material = format!("{task_id}|{mode}|{k}|{label}");
    let hash = fnv1a32(material.as_bytes());
    format!("c{hash:08x}")
}

fn fnv1a32(bytes: &[u8]) -> u32 {
    const OFFSET: u32 = 0x811c_9dc5;
    const PRIME: u32 = 0x0100_0193;
    let mut hash = OFFSET;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn score_text(score: Option<f64>) -> String {
    match score {
        Some(value) => format!("{value}"),
        None => "ungraded".to_string(),
    }
}

/// Descending `f64::total_cmp`. `None` sorts after `Some`. Equal scores stay in input order.
fn cmp_score_desc(left: Option<f64>, right: Option<f64>) -> Ordering {
    match (left, right) {
        (Some(left_score), Some(right_score)) => right_score.total_cmp(&left_score),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(anon_id: &str, label: &str, score: Option<f64>, behavior: &str) -> Candidate {
        Candidate {
            anon_id: anon_id.to_string(),
            label: label.to_string(),
            score,
            behavior: behavior.to_string(),
        }
    }

    fn ids(candidates: &[Candidate]) -> Vec<&str> {
        candidates
            .iter()
            .map(|candidate| candidate.anon_id.as_str())
            .collect()
    }

    #[test]
    fn v2_selection_fnv1a32_matches_reference_vectors() {
        assert_eq!(fnv1a32(b""), 0x811c_9dc5);
        assert_eq!(fnv1a32(b"a"), 0xe40c_292c);
        assert_eq!(fnv1a32(b"foobar"), 0xbf9c_f968);
    }

    #[test]
    fn v2_selection_assign_ids_pins_ids_order_and_blank_grades() {
        let labels = vec!["beta".to_string(), "alpha".to_string(), "beta".to_string()];
        let assigned = assign_ids(&labels, "task-7", 2, "agg");
        assert_eq!(ids(&assigned), vec!["ced4e254b", "ca14b614f", "ced4e254b"]);
        assert_eq!(assigned[0].label, "beta");
        assert_eq!(assigned[1].label, "alpha");
        assert_eq!(assigned[2].label, "beta");
        for candidate in &assigned {
            assert_eq!(candidate.score, None);
            assert_eq!(candidate.behavior, "");
            assert_eq!(candidate.anon_id.len(), 9);
            assert!(candidate.anon_id.starts_with('c'));
            assert!(candidate.anon_id.as_bytes()[1..]
                .iter()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
        }
        assert_eq!(assigned, assign_ids(&labels, "task-7", 2, "agg"));
        assert!(assign_ids(&[], "task-7", 2, "agg").is_empty());
    }

    #[test]
    fn v2_selection_assign_ids_depends_on_task_mode_and_k() {
        let beta = vec!["beta".to_string()];
        assert_eq!(
            assign_ids(&beta, "task-7", 2, "agg")[0].anon_id,
            "ced4e254b"
        );
        assert_eq!(
            assign_ids(&beta, "task-7", 2, "seq")[0].anon_id,
            "cfaa597cd"
        );
        assert_eq!(
            assign_ids(&beta, "task-7", 3, "agg")[0].anon_id,
            "cee843852"
        );
        assert_eq!(
            assign_ids(&beta, "task-9", 2, "agg")[0].anon_id,
            "cb4d7dc09"
        );
        let empty = vec![String::new()];
        assert_eq!(
            assign_ids(&empty, "task-7", 2, "agg")[0].anon_id,
            "c0a7ff739"
        );
    }

    #[test]
    fn v2_selection_selection_pool_orders_graded_desc_then_ungraded() {
        let pool = selection_pool(vec![
            candidate("u1", "early-ungraded", None, "keep-early"),
            candidate("g-low", "low", Some(-1.0), "low-behavior"),
            candidate("u2", "late-ungraded", None, "keep-late"),
            candidate("g-high", "high", Some(2.5), "high-behavior"),
            candidate("g-mid", "mid", Some(0.5), "mid-behavior"),
        ]);
        assert_eq!(ids(&pool), vec!["g-high", "g-mid", "g-low", "u1", "u2"]);
        assert_eq!(pool[0].score, Some(2.5));
        assert_eq!(pool[0].behavior, "high-behavior");
        assert_eq!(pool[3].label, "early-ungraded");
        assert_eq!(pool[3].behavior, "keep-early");
        assert_eq!(pool[4].behavior, "keep-late");
        assert_eq!(pool[4].score, None);
    }

    #[test]
    fn v2_selection_selection_pool_keeps_ties_and_does_not_drop() {
        let input = vec![
            candidate("a", "a", Some(1.0), "a"),
            candidate("b", "b", Some(5.0), "b"),
            candidate("c", "c", Some(5.0), "c"),
            candidate("d", "d", None, "d"),
            candidate("e", "e", Some(1.0), "e"),
            candidate("f", "f", None, "f"),
        ];
        let pool = selection_pool(input.clone());
        assert_eq!(pool.len(), input.len());
        assert_eq!(ids(&pool), vec!["b", "c", "a", "e", "d", "f"]);
        assert_eq!(pool[0].behavior, "b");
        assert_eq!(pool[1].behavior, "c");
        assert_eq!(selection_pool(vec![]), Vec::<Candidate>::new());
    }

    #[test]
    fn v2_selection_render_pool_pins_exact_text() {
        let pool = [
            candidate("c00000001", "SECRET-LABEL", Some(1.5), "kept\nthe receipt"),
            candidate("c00000002", "OTHER-LABEL", None, "ungraded-looking note"),
        ];
        let text = render_pool(&pool);
        assert_eq!(
            text,
            "\
id: c00000001
score: 1.5
behavior:
kept
the receipt

id: c00000002
score: ungraded
behavior:
ungraded-looking note
"
        );
        assert!(!text.contains("SECRET-LABEL"));
        assert!(!text.contains("OTHER-LABEL"));
        assert_eq!(render_pool(&[]), "");
        assert_eq!(text, render_pool(&pool));
    }

    #[test]
    fn v2_selection_trivial_selection_adopts_highest_score() {
        let pool = vec![
            candidate("c-ungraded", "u", None, ""),
            candidate("c-low", "low", Some(-5.0), "worse"),
            candidate("c-high", "high", Some(-1.0), "better"),
            candidate("c-mid", "mid", Some(-3.0), "mid"),
        ];
        let selection = trivial_selection(&pool).expect("non-empty pool");
        assert_eq!(
            selection,
            Selection {
                adopted: Some("c-high".to_string()),
                ranked: vec![
                    "c-high".to_string(),
                    "c-mid".to_string(),
                    "c-low".to_string(),
                    "c-ungraded".to_string(),
                ],
                rationale: "adopted c-high with score -1".to_string(),
            }
        );
    }

    #[test]
    fn v2_selection_trivial_selection_empty_pool_is_empty_error() {
        let error = match trivial_selection(&[]) {
            Err(error) => error,
            Ok(selection) => panic!("expected Empty, got {selection:?}"),
        };
        assert!(matches!(error, SelectionError::Empty));
        assert_eq!(error.to_string(), "no candidates to select from");
    }

    #[test]
    fn v2_selection_trivial_selection_adopts_none_when_ungraded() {
        let pool = vec![
            candidate("c-z", "z-label", None, "z"),
            candidate("c-a", "a-label", None, "a"),
        ];
        let selection = trivial_selection(&pool).expect("non-empty pool");
        assert_eq!(
            selection,
            Selection {
                adopted: None,
                ranked: vec!["c-z".to_string(), "c-a".to_string()],
                rationale: "adopted none".to_string(),
            }
        );
    }

    #[test]
    fn v2_selection_trivial_selection_tie_keeps_earlier_candidate() {
        let pool = vec![
            candidate("c-m", "m", Some(5.0), ""),
            candidate("c-a", "a", Some(5.0), ""),
            candidate("c-z", "z", Some(1.0), ""),
        ];
        let selection = trivial_selection(&pool).expect("non-empty pool");
        assert_eq!(selection.adopted.as_deref(), Some("c-m"));
        assert_eq!(
            selection.ranked,
            vec!["c-m".to_string(), "c-a".to_string(), "c-z".to_string()]
        );
        assert_eq!(selection.rationale, "adopted c-m with score 5");
        assert_eq!(
            trivial_selection(&pool).expect("pure").ranked,
            selection.ranked
        );
    }

    #[test]
    fn v2_selection_reflect_adoption_names_adopted_id_and_task() {
        let selection = Selection {
            adopted: Some("ced4e254b".to_string()),
            ranked: vec!["ced4e254b".to_string(), "ca14b614f".to_string()],
            rationale: "highest score".to_string(),
        };
        let other = Selection {
            adopted: Some("ced4e254b".to_string()),
            ranked: Vec::new(),
            rationale: "a different\nrationale".to_string(),
        };
        assert_eq!(
            reflect_adoption(&selection, "task-7"),
            "Adopted ced4e254b for task task-7."
        );
        assert_eq!(
            reflect_adoption(&selection, "task-7"),
            reflect_adoption(&other, "task-7")
        );
        assert!(!reflect_adoption(&selection, "task-7").contains('\n'));
    }

    #[test]
    fn v2_selection_reflect_adoption_says_none_without_listing_ranked_ids() {
        let selection = Selection {
            adopted: None,
            ranked: vec!["ced4e254b".to_string(), "ca14b614f".to_string()],
            rationale: String::new(),
        };
        assert_eq!(
            reflect_adoption(&selection, "task-7"),
            "Adopted none for task task-7."
        );
        assert_eq!(
            reflect_adoption(&selection, "other-task"),
            "Adopted none for task other-task."
        );
        let line = reflect_adoption(&selection, "task-7");
        assert!(!line.contains("ced4e254b"));
        assert!(!line.contains('\n'));
    }
}
