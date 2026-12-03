use mln_exec::{
    eval_source_oracle, evaluate_portfolio_bar, run_portfolio, Bar, Executor, Grade,
    PortfolioCandidate, SeriesInputs,
};
use mln_ir::lower_default;
use mln_lang::parse;

fn make_bars(closes: &[f64]) -> Vec<Bar> {
    closes
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let spread = (c * 0.015).max(0.5);
            Bar::new(
                1_700_000_000 + (i as i64) * 60,
                c - spread * 0.25,
                c + spread,
                (c - spread).max(0.1),
                c,
                1000.0 + (i as f64) * 10.0,
            )
        })
        .collect()
}

fn to_series(bars: &[Bar]) -> SeriesInputs {
    SeriesInputs {
        open: bars.iter().map(|b| b.open).collect(),
        high: bars.iter().map(|b| b.high).collect(),
        low: bars.iter().map(|b| b.low).collect(),
        close: bars.iter().map(|b| b.close).collect(),
        volume: bars.iter().map(|b| b.volume).collect(),
    }
}

#[test]
fn t6_01_weights_summing_to_0_6_are_scaled_by_inverse_sum() {
    let src = r#"
score alpha weight 0.3:
    points 80

score beta weight 0.3:
    points 60

entry = weighted_score() >= 70
exit = false
"#;
    let bars = make_bars(&[100.0, 101.0, 102.0]);
    let inputs = to_series(&bars);
    let (graph, oracle) = eval_source_oracle(src, &inputs).unwrap();
    let mut exec = Executor::new(&graph).unwrap();
    let mut out = Vec::new();
    exec.run_chunk_into(&bars, &mut out).unwrap();

    // (0.3 * 80 + 0.3 * 60) / 0.6 = 42 / 0.6 = 70.0
    for (t, out_bar) in out.iter().enumerate() {
        assert!((oracle.scores[t].total - 70.0).abs() < 1e-12);
        assert_eq!(oracle.scores[t].confidence, 1.0);
        assert_eq!(oracle.scores[t].grade, Grade::B);
        assert_eq!(oracle.entry_signals[t], 1);
        assert_eq!(out_bar.entry_signal, 1);
    }
    assert!((exec.last_score().unwrap().total - 70.0).abs() < 1e-12);
}

#[test]
fn t6_02_nan_module_is_excluded_and_lowers_confidence_instead_of_scoring_zero() {
    let src = r#"
s5 = sma(close, 5)
score short_trend weight 0.6:
    points 80 if close > sma(close, 2)

score slow_trend weight 0.4:
    points 100 if close > s5

entry = weighted_score() >= 75
exit = false
"#;
    let bars = make_bars(&[100.0, 101.0, 102.0, 103.0, 104.0, 105.0]);
    let inputs = to_series(&bars);
    let (graph, oracle) = eval_source_oracle(src, &inputs).unwrap();

    // Bar 0: both unknown (sma(2) warmup 1, sma(5) warmup 4)
    assert!(oracle.scores[0].total.is_nan());
    assert_eq!(oracle.scores[0].confidence, 0.0);

    // Bar 2: short_trend is 80 (weight 0.6), slow_trend is NaN (excluded).
    // Scaled total must be 80.0 (NOT 48.0!), confidence = 0.6.
    assert!((oracle.scores[2].total - 80.0).abs() < 1e-12);
    assert!(oracle.scores[2].module_scores["slow_trend"].is_nan());
    assert!((oracle.scores[2].confidence - 0.6).abs() < 1e-12);
    assert_eq!(oracle.scores[2].grade, Grade::A);

    // Bar 5: both modules active -> 0.6*80 + 0.4*100 = 88.0, confidence = 1.0.
    assert!((oracle.scores[5].total - 88.0).abs() < 1e-12);
    assert!((oracle.scores[5].confidence - 1.0).abs() < 1e-12);

    // Parity with incremental Executor
    let mut exec = Executor::new(&graph).unwrap();
    for (t, &bar) in bars.iter().enumerate() {
        exec.step(bar).unwrap();
        let sc = exec.last_score().unwrap();
        if oracle.scores[t].total.is_nan() {
            assert!(sc.total.is_nan());
        } else {
            assert!((sc.total - oracle.scores[t].total).abs() < 1e-12);
        }
        assert!((sc.confidence - oracle.scores[t].confidence).abs() < 1e-12);
    }
}

#[test]
fn t6_03_notes_and_warnings_emitted_only_when_changed() {
    let src = r#"
score alerts weight 1.0:
    points 50
    note "rising" if close > 100
    warn "dip" if close < 100
"#;
    // bar 0: 105 -> note "rising" emitted
    // bar 1: 106 -> note unchanged -> empty
    // bar 2: 95  -> warn "dip" emitted (note off)
    // bar 3: 94  -> warn unchanged -> empty
    // bar 4: 108 -> note "rising" turns back on -> emitted again
    let bars = make_bars(&[105.0, 106.0, 95.0, 94.0, 108.0]);
    let (_, oracle) = eval_source_oracle(src, &to_series(&bars)).unwrap();

    assert_eq!(oracle.scores[0].notes, vec!["rising"]);
    assert!(oracle.scores[0].warnings.is_empty());

    assert!(oracle.scores[1].notes.is_empty());
    assert!(oracle.scores[1].warnings.is_empty());

    assert!(oracle.scores[2].notes.is_empty());
    assert_eq!(oracle.scores[2].warnings, vec!["dip"]);

    assert!(oracle.scores[3].notes.is_empty());
    assert!(oracle.scores[3].warnings.is_empty());

    assert_eq!(oracle.scores[4].notes, vec!["rising"]);
    assert!(oracle.scores[4].warnings.is_empty());
}

#[test]
fn t6_04_grade_boundaries_end_to_end() {
    let src = r#"
score exact weight 1.0:
    points close
"#;
    let bars = make_bars(&[
        90.0, 89.99, 80.0, 79.99, 75.0, 74.99, 65.0, 64.99, 50.0, 49.99,
    ]);
    let (_, oracle) = eval_source_oracle(src, &to_series(&bars)).unwrap();
    let grades: Vec<Grade> = oracle.scores.iter().map(|s| s.grade).collect();
    assert_eq!(
        grades,
        vec![
            Grade::APlus,
            Grade::A,
            Grade::A,
            Grade::BPlus,
            Grade::BPlus,
            Grade::B,
            Grade::B,
            Grade::C,
            Grade::C,
            Grade::F,
        ]
    );
}

#[test]
fn t6_05_t6_06_t6_07_portfolio_rank_ties_take_and_max_exposure() {
    // T6-05: ties break deterministically by symbol (ascending)
    // T6-06: take 5 with only 3 eligible returns 3
    let cands = vec![
        PortfolioCandidate {
            symbol: "TCS".into(),
            rank: 85.0,
            entry_signal: true,
            exit_signal: false,
            in_position: false,
            position_weight: 0.25,
            score: None,
        },
        PortfolioCandidate {
            symbol: "INFY".into(),
            rank: 85.0,
            entry_signal: true,
            exit_signal: false,
            in_position: false,
            position_weight: 0.25,
            score: None,
        },
        PortfolioCandidate {
            symbol: "RELIANCE".into(),
            rank: 92.0,
            entry_signal: true,
            exit_signal: false,
            in_position: false,
            position_weight: 0.25,
            score: None,
        },
    ];
    let dec = evaluate_portfolio_bar(1_700_000_000, &cands, Some(5), Some(1.0), 0.25);
    assert_eq!(dec.selected, vec!["RELIANCE", "INFY", "TCS"]);
    assert_eq!(dec.allowed_entries, vec!["RELIANCE", "INFY", "TCS"]);
    assert!(dec.blocked_entries.is_empty());

    // T6-07: max_exposure blocks entries and NEVER blocks exits.
    // Suppose HELD_A is in_position (0.4, staying), HELD_B is in_position (0.4, exiting),
    // and NEW_1 (0.4) + NEW_2 (0.4) want to enter with max_exposure = 0.8.
    // HELD_B exits unconditionally -> exposure before entries = 0.4, so NEW_1 enters (0.8) and NEW_2 is blocked!
    let cands_exp = vec![
        PortfolioCandidate {
            symbol: "HELD_A".into(),
            rank: 50.0,
            entry_signal: false,
            exit_signal: false,
            in_position: true,
            position_weight: 0.4,
            score: None,
        },
        PortfolioCandidate {
            symbol: "HELD_B".into(),
            rank: 40.0,
            entry_signal: false,
            exit_signal: true,
            in_position: true,
            position_weight: 0.4,
            score: None,
        },
        PortfolioCandidate {
            symbol: "NEW_1".into(),
            rank: 95.0,
            entry_signal: true,
            exit_signal: false,
            in_position: false,
            position_weight: 0.4,
            score: None,
        },
        PortfolioCandidate {
            symbol: "NEW_2".into(),
            rank: 90.0,
            entry_signal: true,
            exit_signal: false,
            in_position: false,
            position_weight: 0.4,
            score: None,
        },
    ];
    let dec_exp = evaluate_portfolio_bar(1_700_000_060, &cands_exp, Some(5), Some(0.8), 0.4);
    assert_eq!(dec_exp.exits, vec!["HELD_B"]);
    assert_eq!(dec_exp.allowed_entries, vec!["NEW_1"]);
    assert_eq!(dec_exp.blocked_entries, vec!["NEW_2"]);
    assert!((dec_exp.total_exposure_after - 0.8).abs() < 1e-12);
}

#[test]
fn t6_08_zigzag_causality_full_vs_truncated_in_executor_and_oracle() {
    let src = r#"
piv = zigzag(close, 5.0)
recent_piv = last(piv, 10)
entry = recent_piv > 0
exit = false
"#;
    let bars = make_bars(&[
        100.0, 103.0, 106.0, 112.0, 109.0, 104.0, 98.0, 95.0, 101.0, 108.0, 115.0,
    ]);
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let ir = lower_default(&parsed.program).unwrap();

    let full_oracle = eval_source_oracle(src, &to_series(&bars)).unwrap().1;
    let mut full_exec = Executor::new(&ir).unwrap();
    let mut full_out = Vec::new();
    full_exec.run_chunk_into(&bars, &mut full_out).unwrap();

    for k in 1..=bars.len() {
        let trunc_oracle = eval_source_oracle(src, &to_series(&bars[..k])).unwrap().1;
        let mut trunc_exec = Executor::new(&ir).unwrap();
        let mut trunc_out = Vec::new();
        trunc_exec
            .run_chunk_into(&bars[..k], &mut trunc_out)
            .unwrap();

        for i in 0..k {
            assert_eq!(trunc_oracle.entry_signals[i], full_oracle.entry_signals[i]);
            assert_eq!(trunc_out[i].entry_signal, full_out[i].entry_signal);
            assert_eq!(trunc_out[i].entry_signal, full_oracle.entry_signals[i]);
        }
    }
}

#[test]
fn t6_09_vcp_strategy_on_20_fixture_symbols_with_portfolio() {
    let vcp_src = r#"
sma20 = sma(close, 20)
sma50 = sma(close, 50)
slope20 = linreg_slope(close, 20)
pr = percentile_rank(close, 20)
piv = last(zigzag(close, 4.0), 30)
in_base = base_detect(high, low, close, 10, 18.0)
tight = nr(high, low, 4)

score trend weight 0.4:
    points 50 if close > sma50
    points 50 if sma20 > sma50 and slope20 > 0
    note "stage2" if close > sma50 and sma20 > sma50

score contraction weight 0.35:
    points 60 if in_base
    points 40 if tight
    note "tight_contraction" if in_base and tight

score momentum weight 0.25:
    points pr
    warn "extended" if pr > 98 and not tight

entry = weighted_score() >= 70 and close > sma20 and piv > 0
exit = close < sma20

portfolio:
    rank weighted_score()
    take 5
    max_exposure 0.6
"#;
    let parsed = parse(vcp_src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let ir = lower_default(&parsed.program).expect("lower vcp");

    // Build 20 deterministic synthetic symbol histories (65 bars each: 50 warmup + 15 base/breakout)
    let mut symbol_names = Vec::new();
    let mut symbol_bars = Vec::new();
    for idx in 0..20usize {
        symbol_names.push(format!("SYM{idx:02}"));
        let mut closes = Vec::with_capacity(65);
        for t in 0..65usize {
            let trend = 0.35 + (idx as f64) * 0.04;
            let wave = if t < 50 {
                ((t as f64) * 0.45 + (idx as f64) * 0.2).sin() * 3.5
            } else if t < 60 {
                // Contraction base
                ((t as f64) * 0.6).sin() * (0.4 + (idx % 4) as f64 * 0.2)
            } else {
                // Breakout
                ((t - 59) as f64) * (0.8 + (idx % 5) as f64 * 0.3)
            };
            closes.push(100.0 + (t as f64) * trend + wave);
        }
        symbol_bars.push(make_bars(&closes));
    }

    // Verify oracle vs Executor parity on every fixture symbol
    for i in 0..20 {
        let (_, oracle) = eval_source_oracle(vcp_src, &to_series(&symbol_bars[i])).unwrap();
        let mut exec = Executor::new(&ir).unwrap();
        for (t, &bar) in symbol_bars[i].iter().enumerate() {
            let out = exec.step(bar).unwrap();
            assert_eq!(
                out.entry_signal, oracle.entry_signals[t],
                "entry parity mismatch for {} bar {}",
                symbol_names[i], t
            );
            let sc = exec.last_score().unwrap();
            if oracle.scores[t].total.is_nan() {
                assert!(sc.total.is_nan());
            } else {
                assert!(
                    (sc.total - oracle.scores[t].total).abs() < 1e-9,
                    "score mismatch for {} bar {}",
                    symbol_names[i],
                    t
                );
            }
        }
    }

    // Run portfolio across all 20 symbols (position_weight = 0.2, max_exposure = 0.6 -> at most 3 concurrent positions)
    let refs: Vec<(&str, &[Bar])> = symbol_names
        .iter()
        .zip(symbol_bars.iter())
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let decisions = run_portfolio(&ir, &refs, 0.2).unwrap();
    assert_eq!(decisions.len(), 65);
    for d in &decisions {
        assert!(d.total_exposure_after <= 0.6 + 1e-12);
        assert!(d.selected.len() <= 5);
    }
    assert!(
        decisions.iter().any(|d| !d.allowed_entries.is_empty()),
        "expected VCP portfolio to generate at least one entry across 20 fixtures"
    );
}

#[test]
fn portfolio_max_exposure_zero_blocks_entries_and_nan_or_nonpos_held_weights_use_fallback() {
    // 1. max_exposure 0.0 (and negative clamped to 0.0) must block all new entries in run_portfolio.
    let src_zero = r#"
entry = close > 0
exit = false
portfolio:
    rank close
    take 5
    max_exposure 0.0
"#;
    let ir_zero = lower_default(&parse(src_zero).program).unwrap();
    let b1 = make_bars(&[100.0, 101.0]);
    let b2 = make_bars(&[105.0, 106.0]);
    let dec_zero = run_portfolio(&ir_zero, &[("A", &b1), ("B", &b2)], 0.2).unwrap();
    for d in &dec_zero {
        assert!(d.allowed_entries.is_empty(), "expected no entries: {d:?}");
        assert_eq!(d.blocked_entries.len(), 2);
        assert_eq!(d.total_exposure_after, 0.0);
    }

    let mut exec = Executor::new(&ir_zero).unwrap();
    exec.step(b1[0]).unwrap();
    assert_eq!(exec.portfolio_bar(), Some((100.0, Some(5), Some(0.0))));

    // 2. Held positions with NaN or <= 0.0 weights fall back to default_position_weight (0.5),
    // preventing NaN poisoning of current_exposure.
    let cands = vec![
        PortfolioCandidate {
            symbol: "HELD_NAN".into(),
            rank: 50.0,
            entry_signal: false,
            exit_signal: false,
            in_position: true,
            position_weight: f64::NAN,
            score: None,
        },
        PortfolioCandidate {
            symbol: "HELD_ZERO".into(),
            rank: 40.0,
            entry_signal: false,
            exit_signal: false,
            in_position: true,
            position_weight: 0.0,
            score: None,
        },
        PortfolioCandidate {
            symbol: "CAND_NEW".into(),
            rank: 95.0,
            entry_signal: true,
            exit_signal: false,
            in_position: false,
            position_weight: -0.1,
            score: None,
        },
    ];
    // Held exposure = 0.5 + 0.5 = 1.0, so CAND_NEW (fallback 0.5) must be blocked under cap 1.0.
    let dec = evaluate_portfolio_bar(1_700_000_000, &cands, Some(5), Some(1.0), 0.5);
    assert!(dec.allowed_entries.is_empty(), "got {dec:?}");
    assert_eq!(dec.blocked_entries, vec!["CAND_NEW"]);
    assert!((dec.total_exposure_after - 1.0).abs() < 1e-12);
}

#[test]
fn executor_rejects_invalid_score_and_portfolio_node_ids() {
    use mln_exec::ExecError;
    use mln_ir::{IrPortfolio, IrScoreClause, IrScoreClauseKind, IrScoreModule, NodeId};

    let base_src = "entry = close > 0\nexit = false\n";
    let base_ir = lower_default(&parse(base_src).program).unwrap();
    let bad_id = NodeId(99_999);
    // entry is Bool, close is Num — handy for type mismatch checks.
    let bool_id = base_ir.entry;
    let num_id = base_ir
        .nodes
        .iter()
        .find(|n| n.ty == mln_ir::IrTy::Num)
        .unwrap()
        .id;

    let mut bad_weight = base_ir.clone();
    bad_weight.scores.push(IrScoreModule {
        name: "m".into(),
        weight: bad_id,
        clauses: vec![],
    });
    assert!(matches!(
        Executor::new(&bad_weight),
        Err(ExecError::InvalidNode(_))
    ));

    let mut bad_weight_ty = base_ir.clone();
    bad_weight_ty.scores.push(IrScoreModule {
        name: "m".into(),
        weight: bool_id,
        clauses: vec![],
    });
    assert!(matches!(
        Executor::new(&bad_weight_ty),
        Err(ExecError::InvalidNode(_))
    ));

    let mut bad_clause_expr = base_ir.clone();
    bad_clause_expr.scores.push(IrScoreModule {
        name: "m".into(),
        weight: num_id,
        clauses: vec![IrScoreClause {
            kind: IrScoreClauseKind::Points,
            expr: bad_id,
            cond: None,
        }],
    });
    assert!(matches!(
        Executor::new(&bad_clause_expr),
        Err(ExecError::InvalidNode(_))
    ));

    let mut bad_note_ty = base_ir.clone();
    bad_note_ty.scores.push(IrScoreModule {
        name: "m".into(),
        weight: num_id,
        clauses: vec![IrScoreClause {
            kind: IrScoreClauseKind::Note,
            expr: num_id,
            cond: None,
        }],
    });
    assert!(matches!(
        Executor::new(&bad_note_ty),
        Err(ExecError::InvalidNode(_))
    ));

    let mut bad_clause_cond = base_ir.clone();
    bad_clause_cond.scores.push(IrScoreModule {
        name: "m".into(),
        weight: num_id,
        clauses: vec![IrScoreClause {
            kind: IrScoreClauseKind::Points,
            expr: num_id,
            cond: Some(bad_id),
        }],
    });
    assert!(matches!(
        Executor::new(&bad_clause_cond),
        Err(ExecError::InvalidNode(_))
    ));

    for bad_port in [
        IrPortfolio {
            rank: Some(bad_id),
            take: None,
            max_exposure: None,
        },
        IrPortfolio {
            rank: Some(bool_id),
            take: None,
            max_exposure: None,
        },
        IrPortfolio {
            rank: None,
            take: Some(bad_id),
            max_exposure: None,
        },
        IrPortfolio {
            rank: None,
            take: None,
            max_exposure: Some(bad_id),
        },
    ] {
        let mut ir = base_ir.clone();
        ir.portfolio = Some(bad_port);
        assert!(matches!(Executor::new(&ir), Err(ExecError::InvalidNode(_))));
    }
}

#[test]
fn snapshot_restore_preserves_scoring_state_and_ir_fingerprint_covers_scores_and_portfolio() {
    use mln_exec::ExecError;

    let src = r#"
score s weight 1.0:
    points close
    note "high" if close >= 100
    warn "low" if close < 100

entry = weighted_score() >= 100
exit = false
"#;
    let ir = lower_default(&parse(src).program).unwrap();
    let mut exec = Executor::new(&ir).unwrap();

    let b0 = Bar::new(1_700_000_000, 95.0, 96.0, 94.0, 95.0, 1000.0);
    let b1 = Bar::new(1_700_000_060, 96.0, 97.0, 95.0, 96.0, 1000.0);
    // Pre-restore bar 2 triggers note "high" and score 120.0.
    let b2_pre = Bar::new(1_700_000_120, 120.0, 121.0, 119.0, 120.0, 1000.0);
    // Post-restore bar 2 has score 105.0 (still triggers note "high" since bar 1 was 96.0 -> "low").
    let b2_post = Bar::new(1_700_000_120, 105.0, 106.0, 104.0, 105.0, 1000.0);

    exec.step(b0).unwrap();
    assert_eq!(exec.last_score().unwrap().warnings, vec!["low"]);
    exec.step(b1).unwrap();
    assert!(exec.last_score().unwrap().warnings.is_empty());

    let snap = exec.snapshot();

    // Advance one bar past snapshot.
    let out_pre = exec.step(b2_pre).unwrap();
    assert_eq!(out_pre.entry_signal, 1);
    assert!((exec.last_score().unwrap().total - 120.0).abs() < 1e-12);
    assert_eq!(exec.last_score().unwrap().notes, vec!["high"]);

    // Restore back to bar 1: last_score must reflect bar 1 (96.0), not bar 2 (120.0).
    exec.restore(&snap).unwrap();
    assert!((exec.last_score().unwrap().total - 96.0).abs() < 1e-12);

    // Step bar 2 with different value; must recompute score (105.0) and emit note "high" again.
    let out_post = exec.step(b2_post).unwrap();
    assert_eq!(out_post.entry_signal, 1);
    let sc_post = exec.last_score().unwrap();
    assert!((sc_post.total - 105.0).abs() < 1e-12);
    assert_eq!(sc_post.notes, vec!["high"]);
    assert!(sc_post.warnings.is_empty());

    // Different score module or portfolio block must produce a distinct IR fingerprint.
    let src_diff_score = r#"
score other weight 1.0:
    points close
    note "high" if close >= 100
    warn "low" if close < 100

entry = weighted_score() >= 100
exit = false
"#;
    let ir_diff_score = lower_default(&parse(src_diff_score).program).unwrap();
    let mut exec_diff_score = Executor::new(&ir_diff_score).unwrap();
    assert!(matches!(
        exec_diff_score.restore(&snap),
        Err(ExecError::SnapshotMismatch)
    ));

    let src_with_port = r#"
score s weight 1.0:
    points close
    note "high" if close >= 100
    warn "low" if close < 100

entry = weighted_score() >= 100
exit = false

portfolio:
    take 3
"#;
    let ir_with_port = lower_default(&parse(src_with_port).program).unwrap();
    let mut exec_with_port = Executor::new(&ir_with_port).unwrap();
    assert!(matches!(
        exec_with_port.restore(&snap),
        Err(ExecError::SnapshotMismatch)
    ));
}

#[test]
fn weighted_score_works_inside_on_and_while_blocks_and_rejects_bad_ir() {
    use mln_exec::{eval_oracle, ExecError};
    use mln_ir::{IrClock, IrExecStep, IrOp, IrTy};

    let src = r#"
state captured:
    init = 0.0

score s weight 1.0:
    points close

on close > 100:
    captured = weighted_score()

while flat:
    captured = weighted_score() + 1

entry = captured >= 111
exit = false
"#;
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let ir = lower_default(&parsed.program).unwrap();

    let bars = make_bars(&[90.0, 105.0, 110.0]);
    let mut exec = Executor::new(&ir).unwrap();

    // Bar 0 (close 90, flat): `while flat` runs -> captured = 90 + 1 = 91 (< 111)
    let o0 = exec.step(bars[0]).unwrap();
    assert_eq!(o0.entry_signal, 0);
    assert!((exec.last_score().unwrap().total - 90.0).abs() < 1e-12);

    // Bar 1 (close 105, flat): `on close > 100` sets 105, then `while flat` sets 105 + 1 = 106
    let o1 = exec.step(bars[1]).unwrap();
    assert_eq!(o1.entry_signal, 0);
    assert!((exec.last_score().unwrap().total - 105.0).abs() < 1e-12);

    // Bar 2 (close 110, flat): `while flat` sets 110 + 1 = 111 (>= 111 -> entry_signal = 1)
    let o2 = exec.step(bars[2]).unwrap();
    assert_eq!(o2.entry_signal, 1);
    assert!((exec.last_score().unwrap().total - 110.0).abs() < 1e-12);

    // Non-base clock WeightedScore node must be rejected by Executor::new.
    let ok_ir = lower_default(
        &parse(
            "score s weight 1:\n    points close\nentry = weighted_score() >= 50\nexit = false\n",
        )
        .program,
    )
    .unwrap();
    let mut bad_tf_ir = ok_ir.clone();
    let ws_node = bad_tf_ir
        .nodes
        .iter_mut()
        .find(|n| matches!(n.op, IrOp::Builtin("weighted_score")))
        .unwrap();
    ws_node.clock = IrClock::Tf(mln_check::Tf::new(1, mln_lang::TfUnit::Day));
    assert!(matches!(
        Executor::new(&bad_tf_ir),
        Err(ExecError::InvalidNode(_))
    ));

    // Malformed IR where weighted_score() is placed before score nodes must error in eval_oracle.
    let mut malformed = mln_ir::IrGraph::new(mln_check::Tf::new(1, mln_lang::TfUnit::Minute));
    let n0 = malformed.intern(
        IrOp::Builtin("weighted_score"),
        vec![],
        vec![],
        IrClock::Base,
        IrTy::Num,
    );
    let n1 = malformed.intern(
        IrOp::Const(mln_ir::IrConst::Dec {
            value: 80.into(),
            pct: false,
        }),
        vec![],
        vec![],
        IrClock::Constant,
        IrTy::Dec,
    );
    let n2 = malformed.intern(
        IrOp::Const(mln_ir::IrConst::Bool(false)),
        vec![],
        vec![],
        IrClock::Constant,
        IrTy::Bool,
    );
    malformed.scores.push(mln_ir::IrScoreModule {
        name: "s".into(),
        weight: n1,
        clauses: vec![mln_ir::IrScoreClause {
            kind: mln_ir::IrScoreClauseKind::Points,
            expr: n1,
            cond: None,
        }],
    });
    malformed.entry = n2;
    malformed.exit = n2;
    malformed.schedule = vec![
        IrExecStep::EvalNode(n0),
        IrExecStep::EvalNode(n1),
        IrExecStep::EvalNode(n2),
    ];
    let err = eval_oracle(&malformed, &to_series(&bars)).unwrap_err();
    assert!(matches!(err, ExecError::InvalidNode(_)), "got {err:?}");
}
