//! Per-bar scoring engine: module evaluation, weight normalization, NaN exclusion,
//! change-only notes/warnings, and letter grades.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use mln_ir::{IrScoreClauseKind, IrScoreModule, NodeId};
use mln_std::TriBool;

/// Letter grade assigned from a normalized `[0, 100]` score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Grade {
    F,
    C,
    B,
    BPlus,
    A,
    APlus,
}

impl Grade {
    /// Classifies `score` using Phase 6 boundaries: `90, 80, 75, 65, 50`.
    pub fn from_score(score: f64) -> Self {
        if !score.is_finite() {
            return Grade::F;
        }
        if score >= 90.0 {
            Grade::APlus
        } else if score >= 80.0 {
            Grade::A
        } else if score >= 75.0 {
            Grade::BPlus
        } else if score >= 65.0 {
            Grade::B
        } else if score >= 50.0 {
            Grade::C
        } else {
            Grade::F
        }
    }

    /// Canonical string representation of the grade.
    pub fn as_str(self) -> &'static str {
        match self {
            Grade::APlus => "A+",
            Grade::A => "A",
            Grade::BPlus => "B+",
            Grade::B => "B",
            Grade::C => "C",
            Grade::F => "F",
        }
    }
}

impl fmt::Display for Grade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-bar scoring result record.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreRecord {
    pub total: f64,
    pub grade: Grade,
    pub module_scores: BTreeMap<String, f64>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    pub confidence: f64,
}

/// Stateful per-symbol scoring evaluator across bars.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScoreEvaluator {
    prev_notes: HashSet<String>,
    prev_warnings: HashSet<String>,
}

impl ScoreEvaluator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates `modules` for a single bar and returns a [`ScoreRecord`].
    ///
    /// - Weights of active (non-NaN) modules are scaled by `1 / active_weight_sum`.
    /// - Modules with any NaN numeric input or `TriBool::Unknown` condition are excluded
    ///   (`NaN` in `module_scores`) and lower `confidence = active_weight_sum / total_weight`.
    /// - `notes` and `warnings` only emit messages that were not active on the previous bar.
    pub fn eval_bar<'a>(
        &mut self,
        modules: &[IrScoreModule],
        num_at: impl Fn(NodeId) -> f64,
        bool_at: impl Fn(NodeId) -> TriBool,
        str_at: impl Fn(NodeId) -> Option<&'a str>,
    ) -> ScoreRecord {
        let mut module_scores = BTreeMap::new();
        let mut total_weight = 0.0_f64;
        let mut active_weight = 0.0_f64;
        let mut weighted_sum = 0.0_f64;

        let mut cur_notes_ordered = Vec::new();
        let mut cur_notes_set = HashSet::new();
        let mut cur_warnings_ordered = Vec::new();
        let mut cur_warnings_set = HashSet::new();

        for m in modules {
            let w_raw = num_at(m.weight);
            let w = if w_raw.is_finite() && w_raw > 0.0 {
                w_raw
            } else {
                0.0
            };
            total_weight += w;

            let mut mod_sum = 0.0_f64;
            let mut has_nan = false;

            for clause in &m.clauses {
                match clause.kind {
                    IrScoreClauseKind::Points => match clause.cond {
                        Some(cid) => match bool_at(cid) {
                            TriBool::True => {
                                let v = num_at(clause.expr);
                                if v.is_finite() {
                                    mod_sum += v;
                                } else {
                                    has_nan = true;
                                }
                            }
                            TriBool::False => {}
                            TriBool::Unknown => {
                                has_nan = true;
                            }
                        },
                        None => {
                            let v = num_at(clause.expr);
                            if v.is_finite() {
                                mod_sum += v;
                            } else {
                                has_nan = true;
                            }
                        }
                    },
                    IrScoreClauseKind::Note => {
                        let active = clause
                            .cond
                            .map_or(true, |cid| bool_at(cid) == TriBool::True);
                        if active {
                            if let Some(msg) = str_at(clause.expr) {
                                if !msg.is_empty() && cur_notes_set.insert(msg.to_string()) {
                                    cur_notes_ordered.push(msg.to_string());
                                }
                            }
                        }
                    }
                    IrScoreClauseKind::Warn => {
                        let active = clause
                            .cond
                            .map_or(true, |cid| bool_at(cid) == TriBool::True);
                        if active {
                            if let Some(msg) = str_at(clause.expr) {
                                if !msg.is_empty() && cur_warnings_set.insert(msg.to_string()) {
                                    cur_warnings_ordered.push(msg.to_string());
                                }
                            }
                        }
                    }
                }
            }

            if has_nan {
                module_scores.insert(m.name.clone(), f64::NAN);
            } else {
                module_scores.insert(m.name.clone(), mod_sum);
                active_weight += w;
                weighted_sum += w * mod_sum;
            }
        }

        let total = if active_weight > 0.0 {
            weighted_sum / active_weight
        } else {
            f64::NAN
        };
        let confidence = if total_weight > 0.0 {
            (active_weight / total_weight).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let grade = Grade::from_score(total);

        let notes = cur_notes_ordered
            .into_iter()
            .filter(|n| !self.prev_notes.contains(n))
            .collect();
        let warnings = cur_warnings_ordered
            .into_iter()
            .filter(|w| !self.prev_warnings.contains(w))
            .collect();
        self.prev_notes = cur_notes_set;
        self.prev_warnings = cur_warnings_set;

        ScoreRecord {
            total,
            grade,
            module_scores,
            notes,
            warnings,
            confidence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t6_04_grade_boundaries() {
        assert_eq!(Grade::from_score(90.0), Grade::APlus);
        assert_eq!(Grade::from_score(89.999), Grade::A);
        assert_eq!(Grade::from_score(80.0), Grade::A);
        assert_eq!(Grade::from_score(79.999), Grade::BPlus);
        assert_eq!(Grade::from_score(75.0), Grade::BPlus);
        assert_eq!(Grade::from_score(74.999), Grade::B);
        assert_eq!(Grade::from_score(65.0), Grade::B);
        assert_eq!(Grade::from_score(64.999), Grade::C);
        assert_eq!(Grade::from_score(50.0), Grade::C);
        assert_eq!(Grade::from_score(49.999), Grade::F);
        assert_eq!(Grade::from_score(f64::NAN), Grade::F);
    }
}
