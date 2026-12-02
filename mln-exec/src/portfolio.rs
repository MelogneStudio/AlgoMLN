//! Cross-symbol portfolio ranking, `take` capping, and `max_exposure` gating.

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
    let mut current_exposure = 0.0_f64;

    for c in candidates {
        if c.exit_signal {
            exits.push(c.symbol.clone());
        } else if c.in_position {
            current_exposure += resolve_weight(c.position_weight);
        }
    }
    exits.sort();

    let mut eligible: Vec<&PortfolioCandidate> = candidates
        .iter()
        .filter(|c| c.entry_signal && !c.in_position && !c.exit_signal && c.rank.is_finite())
        .collect();

    eligible.sort_by(|a, b| {
        b.rank
            .total_cmp(&a.rank)
            .then_with(|| a.symbol.cmp(&b.symbol))
    });

    let take_cap = take.unwrap_or(eligible.len());
    let mut selected = Vec::with_capacity(take_cap.min(eligible.len()));
    let mut allowed_entries = Vec::new();
    let mut blocked_entries = Vec::new();

    for (idx, c) in eligible.into_iter().enumerate() {
        if idx >= take_cap {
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
        allowed_entries.push(c.symbol.clone());
    }

    PortfolioDecision {
        timestamp,
        selected,
        allowed_entries,
        blocked_entries,
        exits,
        total_exposure_after: current_exposure,
    }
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
    for (_sym, bars) in universe {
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
            if bar_take.is_none() {
                bar_take = tk;
            }
            if bar_max_exp.is_none() {
                bar_max_exp = mx;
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

        let decision = evaluate_portfolio_bar(
            ts,
            &candidates,
            bar_take,
            bar_max_exp,
            default_position_weight,
        );

        // Apply allowed entries and unconditional exits to PositionTrackers.
        for (i, (sym, bars)) in universe.iter().enumerate() {
            let allow_entry = u8::from(decision.allowed_entries.iter().any(|s| s == *sym));
            let exit_sig = u8::from(decision.exits.iter().any(|s| s == *sym));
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
