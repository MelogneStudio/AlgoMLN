//! Cross-symbol portfolio ranking, `take` capping, and `max_exposure` gating.

use std::collections::HashSet;

use mln_ir::IrGraph;

use crate::executor::Executor;
use crate::oracle::ExecError;
use crate::scoring::ScoreRecord;
use crate::state::{Bar, BarOutput, PositionSide, PositionTracker};
use mln_std::TriBool;

/// Per-symbol input on a single bar to [`evaluate_portfolio_bar`].
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioCandidate {
    pub symbol: String,
    pub rank: f64,
    pub entry_signal: bool,
    pub exit_signal: bool,
    pub in_position: bool,
    /// Exposure consumed by holding this symbol (e.g. `0.2` for 20% or `1.0` per slot).
    pub position_weight: f64,
    pub score: Option<ScoreRecord>,
}

/// Output of portfolio ranking and exposure gating on a single bar.
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioDecision {
    pub timestamp: i64,
    /// Ranked eligible entry symbols (at most `take`), sorted descending by `rank`,
    /// ties broken ascending by `symbol`.
    pub selected: Vec<String>,
    /// Entries permitted after applying `max_exposure`.
    pub allowed_entries: Vec<String>,
    /// Eligible entries blocked by `take` or `max_exposure`.
    pub blocked_entries: Vec<String>,
    /// All symbols with active `exit_signal` (never blocked by `max_exposure`).
    pub exits: Vec<String>,
    /// Total portfolio exposure after processing exits and allowed entries.
    pub total_exposure_after: f64,
}

/// Evaluates portfolio `rank`, `take`, and `max_exposure` on a single bar across `candidates`.
///
/// - **T6-05**: Rank ties break deterministically ascending by `symbol`.
/// - **T6-06**: If fewer than `take` candidates are eligible, returns all eligible candidates.
/// - **T6-07**: `max_exposure` blocks entries when adding a position would exceed the cap,
///   and **never** blocks exits.
pub fn evaluate_portfolio_bar(
    timestamp: i64,
    candidates: &[PortfolioCandidate],
    take: Option<usize>,
    max_exposure: Option<f64>,
    default_position_weight: f64,
) -> PortfolioDecision {
    evaluate_portfolio_bar_indexed(
        timestamp,
        candidates,
        take,
        max_exposure,
        default_position_weight,
    )
    .0
}

fn evaluate_portfolio_bar_indexed(
    timestamp: i64,
    candidates: &[PortfolioCandidate],
    take: Option<usize>,
    max_exposure: Option<f64>,
    default_position_weight: f64,
) -> (PortfolioDecision, Vec<bool>, Vec<bool>) {
    let fallback_weight = if default_position_weight.is_finite() && default_position_weight > 0.0 {
        default_position_weight
    } else {
        0.0
    };
    let resolve_weight = |w: f64| -> f64 {
        if w.is_finite() && w > 0.0 {
            w
        } else {
            fallback_weight
        }
    };

    let mut exits = Vec::new();
    let mut exit_mask = vec![false; candidates.len()];
    let mut allowed_mask = vec![false; candidates.len()];
    let mut current_exposure = 0.0_f64;

    for (idx, c) in candidates.iter().enumerate() {
        if c.exit_signal {
            exit_mask[idx] = true;
            exits.push(c.symbol.clone());
        } else if c.in_position {
            current_exposure += resolve_weight(c.position_weight);
        }
    }
    exits.sort();

    let mut eligible: Vec<(usize, &PortfolioCandidate)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.entry_signal && !c.in_position && !c.exit_signal && c.rank.is_finite())
        .collect();

    eligible.sort_by(|(_, a), (_, b)| {
        b.rank
            .total_cmp(&a.rank)
            .then_with(|| a.symbol.cmp(&b.symbol))
    });

    let take_cap = take.unwrap_or(eligible.len());
    let mut selected = Vec::with_capacity(take_cap.min(eligible.len()));
    let mut allowed_entries = Vec::new();
    let mut blocked_entries = Vec::new();

    for (rank_idx, (cand_idx, c)) in eligible.into_iter().enumerate() {
        if rank_idx >= take_cap {
            blocked_entries.push(c.symbol.clone());
            continue;
        }
        selected.push(c.symbol.clone());
        let w = resolve_weight(c.position_weight);
        if let Some(cap) = max_exposure {
            let cap = if cap.is_finite() { cap.max(0.0) } else { 0.0 };
            if current_exposure + w > cap + 1e-12 {
                blocked_entries.push(c.symbol.clone());
                continue;
            }
        }
        current_exposure += w;
        allowed_mask[cand_idx] = true;
        allowed_entries.push(c.symbol.clone());
    }

    (
        PortfolioDecision {
            timestamp,
            selected,
            allowed_entries,
            blocked_entries,
            exits,
            total_exposure_after: current_exposure,
        },
        allowed_mask,
        exit_mask,
    )
}

/// Runs an [`IrGraph`] across aligned bars for a multi-symbol universe, applying any
/// `portfolio:` block (`rank`, `take`, `max_exposure`) bar by bar.
pub fn run_portfolio(
    ir: &IrGraph,
    universe: &[(&str, &[Bar])],
    default_position_weight: f64,
) -> Result<Vec<PortfolioDecision>, ExecError> {
    if universe.is_empty() {
        return Ok(Vec::new());
    }
    let len = universe[0].1.len();
    let mut seen_symbols = HashSet::with_capacity(universe.len());
    for (sym, bars) in universe {
        if !seen_symbols.insert(*sym) {
            return Err(ExecError::InvalidBar(format!(
                "duplicate symbol `{sym}` in portfolio universe"
            )));
        }
        if bars.len() != len {
            return Err(ExecError::LengthMismatch);
        }
    }

    let mut execs: Vec<Executor> = Vec::with_capacity(universe.len());
    let mut trackers: Vec<PositionTracker> = Vec::with_capacity(universe.len());
    for _ in universe {
        execs.push(Executor::new(ir)?);
        trackers.push(PositionTracker::new());
    }

    let mut decisions = Vec::with_capacity(len);
    for t in 0..len {
        let ts = universe[0].1[t].timestamp;
        let mut candidates = Vec::with_capacity(universe.len());
        let mut bar_outputs: Vec<BarOutput> = Vec::with_capacity(universe.len());
        let mut bar_take: Option<usize> = None;
        let mut bar_max_exp: Option<f64> = None;

        for (i, (sym, bars)) in universe.iter().enumerate() {
            let bar = bars[t];
            if bar.timestamp != ts {
                return Err(ExecError::InvalidBar(format!(
                    "unaligned timestamp for symbol `{sym}` at bar {t}"
                )));
            }
            let pos = trackers[i].begin_bar(&bar);
            let out = execs[i].step_with_context(bar, pos, &[])?;
            let (rank, tk, mx) = execs[i].portfolio_bar().unwrap_or((
                execs[i].last_score().map_or(0.0, |s| s.total),
                None,
                None,
            ));
            // Aggregate take / max_exposure order-independently (strictest finite cap wins).
            if let Some(tk) = tk {
                bar_take = Some(bar_take.map_or(tk, |cur| cur.min(tk)));
            }
            if let Some(mx) = mx {
                bar_max_exp = Some(bar_max_exp.map_or(mx, |cur| cur.min(mx)));
            }
            candidates.push(PortfolioCandidate {
                symbol: (*sym).to_string(),
                rank,
                entry_signal: out.entry_signal == 1,
                exit_signal: out.exit_signal == 1,
                in_position: pos.side != PositionSide::Flat,
                position_weight: default_position_weight,
                score: execs[i].last_score().cloned(),
            });
            bar_outputs.push(out);
        }

        let (decision, allowed_mask, exit_mask) = evaluate_portfolio_bar_indexed(
            ts,
            &candidates,
            bar_take,
            bar_max_exp,
            default_position_weight,
        );

        // Apply allowed entries and unconditional exits to PositionTrackers by symbol index.
        for (i, (_sym, bars)) in universe.iter().enumerate() {
            let allow_entry = u8::from(allowed_mask[i]);
            let exit_sig = u8::from(exit_mask[i]);
            let mut filtered = bar_outputs[i];
            filtered.entry_signal = allow_entry;
            filtered.exit_signal = exit_sig;
            if allow_entry == 0 {
                filtered.entry = TriBool::False;
            }
            trackers[i].end_bar(&bars[t], &filtered);
        }

        decisions.push(decision);
    }

    Ok(decisions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mln_ir::lower_default;
    use mln_lang::parse;

    #[test]
    fn run_portfolio_rejects_duplicate_symbols() {
        let ir = lower_default(&parse("entry = close > 0\nexit = false\n").program).unwrap();
        let bars = [Bar::new(1_700_000_000, 100.0, 101.0, 99.0, 100.0, 10.0)];
        let err = run_portfolio(&ir, &[("DUP", &bars), ("DUP", &bars)], 0.5).unwrap_err();
        assert!(matches!(err, ExecError::InvalidBar(msg) if msg.contains("duplicate symbol")));
    }

    #[test]
    fn indexed_portfolio_mask_allows_only_winning_duplicate_candidate() {
        let cands = vec![
            PortfolioCandidate {
                symbol: "DUP".into(),
                rank: 90.0,
                entry_signal: true,
                exit_signal: false,
                in_position: false,
                position_weight: 0.5,
                score: None,
            },
            PortfolioCandidate {
                symbol: "DUP".into(),
                rank: 80.0,
                entry_signal: true,
                exit_signal: false,
                in_position: false,
                position_weight: 0.5,
                score: None,
            },
        ];
        let (dec, allowed_mask, exit_mask) =
            evaluate_portfolio_bar_indexed(1_700_000_000, &cands, Some(1), Some(0.5), 0.5);
        assert_eq!(allowed_mask, vec![true, false]);
        assert_eq!(exit_mask, vec![false, false]);
        assert_eq!(dec.allowed_entries, vec!["DUP"]);
        assert_eq!(dec.blocked_entries, vec!["DUP"]);
        assert!((dec.total_exposure_after - 0.5).abs() < 1e-12);
    }

    #[test]
    fn run_portfolio_dynamic_take_and_max_exposure_are_order_independent() {
        let src = r#"
entry = close > 0
exit = false
portfolio:
    rank close
    take 1 if close > 150 else 5
    max_exposure 0.5 if close > 150 else 1.0
"#;
        let ir = lower_default(&parse(src).program).unwrap();
        let low = [Bar::new(1_700_000_000, 100.0, 101.0, 99.0, 100.0, 10.0)];
        let high = [Bar::new(1_700_000_000, 200.0, 201.0, 199.0, 200.0, 10.0)];

        let dec_ab = run_portfolio(&ir, &[("LOW", &low), ("HIGH", &high)], 0.5).unwrap();
        let dec_ba = run_portfolio(&ir, &[("HIGH", &high), ("LOW", &low)], 0.5).unwrap();
        assert_eq!(dec_ab, dec_ba);
        assert_eq!(dec_ab[0].selected, vec!["HIGH"]);
        assert_eq!(dec_ab[0].allowed_entries, vec!["HIGH"]);
        assert_eq!(dec_ab[0].blocked_entries, vec!["LOW"]);
        assert!((dec_ab[0].total_exposure_after - 0.5).abs() < 1e-12);
    }
}
