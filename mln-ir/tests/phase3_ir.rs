use mln_check::{CheckConfig, CheckedProgram, Tf};
use mln_ir::{dump_ir, lower, lower_default, IrClock, IrConst, IrError, IrOp};
use mln_lang::{parse, Expr, Ident, Program, Span, Stmt, TfUnit};
use mln_std::tier1_registry;

#[test]
fn t3_01_crossover_ir_dump_snapshot() {
    let src = "\
fast = ema(close, 12)
slow = ema(close, 26)
entry = crossover(fast, slow)
exit = crossunder(fast, slow)
";
    let parsed = parse(src);
    assert!(parsed.diags.is_empty());
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    insta::assert_snapshot!("t3_01_crossover", dump_ir(&graph));
}

#[test]
fn t3_02_cse_merges_identical_ema() {
    let src = "\
a = ema(close, 12)
b = ema(close, 12)
entry = a > b
exit = a < b
";
    let parsed = parse(src);
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    let ema_count = graph
        .nodes
        .iter()
        .filter(|n| n.op == IrOp::Builtin("ema"))
        .count();
    assert_eq!(
        ema_count,
        1,
        "expected 1 ema node, got:\n{}",
        dump_ir(&graph)
    );
}

#[test]
fn t3_03_different_windows_produce_two_ema_nodes() {
    let src = "\
a = ema(close, 12)
b = ema(close, 26)
entry = a > b
exit = a < b
";
    let parsed = parse(src);
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    let ema_count = graph
        .nodes
        .iter()
        .filter(|n| n.op == IrOp::Builtin("ema"))
        .count();
    assert_eq!(
        ema_count,
        2,
        "expected 2 ema nodes, got:\n{}",
        dump_ir(&graph)
    );
}

#[test]
fn eval_const_only_supports_compare_and_strict_ifelse() {
    let src = "\
def f(a, b) = ema(close, 10 if a > b else 20)
entry = f(2, 1) > close[1 if 2 > 1 else 2]
exit = ema(close, 10 if 2 > 1 else 20) > 0
";
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    let ema_node = graph
        .nodes
        .iter()
        .find(|n| n.op == IrOp::Builtin("ema"))
        .expect("ema node");
    assert_eq!(ema_node.const_args, vec![IrConst::Int(10)]);
    let lag_node = graph
        .nodes
        .iter()
        .find(|n| matches!(n.op, IrOp::Lag(_)))
        .expect("lag node");
    assert_eq!(lag_node.op, IrOp::Lag(1));

    // Unchecked non-constant IfElse branch must be rejected by eval_const_only.
    let bad_parsed = parse("entry = ema(close, 10 if true else close) > 0\nexit = true");
    let reg = tier1_registry();
    let checked = mln_check::check(&bad_parsed.program, &reg, &CheckConfig::default());
    assert!(!checked.is_ok());
    let dummy_checked: CheckedProgram = checked.program;
    assert!(lower(&bad_parsed.program, &dummy_checked, &reg).is_err());
}

#[test]
fn index_and_int_params_check_exact_scale_and_preserve_const_lag() {
    let const_lag = parse("n = 5[2]\nentry = ema(close, n) > 0\nexit = ema(close, 5[2]) > 0");
    let graph = lower_default(&const_lag.program).expect("lower succeeds");
    assert!(
        !graph.nodes.iter().any(|n| matches!(n.op, IrOp::Lag(_))),
        "constant lag should not emit Lag node:\n{}",
        dump_ir(&graph)
    );
    let ema_node = graph
        .nodes
        .iter()
        .find(|n| n.op == IrOp::Builtin("ema"))
        .expect("ema node");
    assert_eq!(ema_node.const_args, vec![IrConst::Int(5)]);

    let reg = tier1_registry();
    for bad in [
        "entry = close[1.5] > 0\nexit = true",
        "entry = ema(close, 1.5) > 0\nexit = true",
        "entry = ema(close, 0) > 0\nexit = true",
        "entry = diff(close, -1) > 0\nexit = true",
    ] {
        let p = parse(bad);
        let checked = mln_check::check(&p.program, &reg, &CheckConfig::default());
        assert!(!checked.is_ok(), "expected check failure for {bad}");
        assert!(
            lower(&p.program, &checked.program, &reg).is_err(),
            "expected lower error for {bad}"
        );
    }
}

#[test]
fn equivalent_timeframes_canonicalize_and_cse_with_base() {
    let reg = tier1_registry();
    let cfg_60m = CheckConfig {
        base_clock: Tf::new(60, TfUnit::Minute),
    };
    let p1 = parse("entry = (close @ 1h) > close\nexit = true");
    let c1 = mln_check::check(&p1.program, &reg, &cfg_60m);
    assert!(c1.is_ok(), "check diags: {:?}", c1.diags);
    let g1 = lower(&p1.program, &c1.program, &reg).expect("lower succeeds");
    let series_count = g1
        .nodes
        .iter()
        .filter(|n| matches!(n.op, IrOp::Series(_)))
        .count();
    assert_eq!(
        series_count,
        1,
        "close @ 1h should CSE with close @base when base=60m:\n{}",
        dump_ir(&g1)
    );
    assert_eq!(g1.nodes[0].clock, IrClock::Base);

    let p2 = parse("a = close @ 60m\nb = close @ 1h\nentry = a > b\nexit = true");
    let g2 = lower_default(&p2.program).expect("lower succeeds");
    let series_count_2 = g2
        .nodes
        .iter()
        .filter(|n| matches!(n.op, IrOp::Series(_)))
        .count();
    assert_eq!(
        series_count_2,
        1,
        "close @ 60m and close @ 1h should CSE:\n{}",
        dump_ir(&g2)
    );
}

#[test]
fn lower_returns_err_instead_of_panicking_on_unchecked_inputs() {
    let reg = tier1_registry();
    for bad in [
        "def f(x) = f(x)\nentry = f(close) > 0\nexit = true",
        "entry = ema(close, 12, 99) > 0\nexit = true",
        "def f(x) = x\nentry = f(close, 99) > 0\nexit = true",
        "entry = (5 @ 1d) > 0\nexit = true",
    ] {
        let p = parse(bad);
        let checked = mln_check::check(&p.program, &reg, &CheckConfig::default());
        assert!(!checked.is_ok(), "expected check error for {bad}");
        assert!(
            lower(&p.program, &checked.program, &reg).is_err(),
            "expected lower Err for {bad}"
        );
    }

    // Synthetic AST with empty Compare.rest must not panic.
    let s = Span::empty(0);
    let empty_cmp = Program {
        stmts: vec![
            Stmt::Assign {
                name: Ident {
                    name: "entry".to_string(),
                    span: s,
                },
                value: Expr::Compare {
                    first: Box::new(Expr::Bool(true, s)),
                    rest: Vec::new(),
                    span: s,
                },
                span: s,
            },
            Stmt::Assign {
                name: Ident {
                    name: "exit".to_string(),
                    span: s,
                },
                value: Expr::Bool(true, s),
                span: s,
            },
        ],
    };
    let checked = mln_check::check(&empty_cmp, &reg, &CheckConfig::default());
    assert!(lower(&empty_cmp, &checked.program, &reg).is_err());
}

#[test]
fn constant_compare_does_not_intern_dead_compare_nodes() {
    let p = parse("entry = 2 > 1\nexit = 1 < 2 < 3");
    let graph = lower_default(&p.program).expect("lower succeeds");
    assert!(
        !graph
            .nodes
            .iter()
            .any(|n| matches!(n.op, IrOp::Compare(_) | IrOp::And)),
        "constant comparison should not intern Compare or And nodes:\n{}",
        dump_ir(&graph)
    );
    assert_eq!(graph.entry, graph.exit);
    assert_eq!(
        graph.nodes[graph.entry.0 as usize].op,
        IrOp::Const(IrConst::Bool(true))
    );
}

#[test]
fn def_lowering_handles_multi_call_defaults_and_lexical_scoping() {
    let src = "\
g = 10
def helper(x, n = g + 4):\n    tmp = ema(x, n)\n    return tmp
entry = helper(close) > helper(open)
exit = helper(close) > helper(close, 20)
";
    let parsed = parse(src);
    assert!(parsed.diags.is_empty(), "parse diags: {:?}", parsed.diags);
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    // Two distinct calls with close/open (window 14) + one with close (window 20) = 3 ema nodes.
    // The second helper(close) CSEs with the first helper(close).
    let ema_nodes: Vec<_> = graph
        .nodes
        .iter()
        .filter(|n| n.op == IrOp::Builtin("ema"))
        .collect();
    assert_eq!(ema_nodes.len(), 3, "got:\n{}", dump_ir(&graph));
}

#[test]
fn lag_zero_elides_node_and_chained_compare_emits_and() {
    let src = "\
entry = open < close < high
exit = close[0] > close[3]
";
    let parsed = parse(src);
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    let cmp_count = graph
        .nodes
        .iter()
        .filter(|n| matches!(n.op, IrOp::Compare(_)))
        .count();
    assert_eq!(
        cmp_count,
        3,
        "expected 3 Compare nodes:\n{}",
        dump_ir(&graph)
    );
    assert!(graph.nodes.iter().any(|n| n.op == IrOp::And));
    let lags: Vec<_> = graph
        .nodes
        .iter()
        .filter(|n| matches!(n.op, IrOp::Lag(_)))
        .collect();
    assert_eq!(lags.len(), 1);
    assert_eq!(lags[0].op, IrOp::Lag(3));
}

#[test]
fn ifelse_at_clock_propagation_and_builtin_arg_folding() {
    let src = "\
a = ema(close @ 1d, 10 + 4)
b = 10 if true else 20
c = 10 if close > open else 20
entry = (a @ 1h) > c
exit = ema(close, b) > 0
";
    let parsed = parse(src);
    let graph = lower_default(&parsed.program).expect("lower succeeds");
    let ema_1d = graph
        .nodes
        .iter()
        .find(|n| n.op == IrOp::Builtin("ema") && n.const_args == vec![IrConst::Int(14)])
        .expect("ema(14)");
    assert_eq!(ema_1d.clock, IrClock::Tf(Tf::new(1, TfUnit::Day)));
    let cmp_node = graph
        .nodes
        .iter()
        .find(|n| n.op == IrOp::Compare(mln_lang::CmpOp::Gt) && n.inputs[0] == ema_1d.id)
        .expect("entry compare");
    assert_eq!(cmp_node.clock, IrClock::Base);
    let ema_10 = graph
        .nodes
        .iter()
        .find(|n| n.op == IrOp::Builtin("ema") && n.const_args == vec![IrConst::Int(10)])
        .expect("ema(10)");
    assert_eq!(ema_10.clock, IrClock::Base);
    assert_eq!(
        graph.nodes.iter().filter(|n| n.op == IrOp::IfElse).count(),
        1
    );
}

#[test]
fn min_window_2_enforced_in_lowering() {
    let parsed = parse("entry = std(close, 1) > 0\nexit = true");
    let err = lower_default(&parsed.program).expect_err("std(close, 1) should fail check");
    assert!(matches!(err, IrError::CheckFailed(_)), "got {err:?}");
    let reg = tier1_registry();
    let checked = mln_check::check(&parsed.program, &reg, &CheckConfig::default());
    let direct_err = lower(&parsed.program, &checked.program, &reg)
        .expect_err("std(close, 1) should fail direct lowering");
    assert!(
        matches!(direct_err, IrError::Unsupported(_)),
        "got {direct_err:?}"
    );
}

#[test]
fn multi_output_bindings_are_lexically_scoped_and_preserve_pct_and_tf() {
    use rust_decimal::Decimal;
    let reg = tier1_registry();
    let cfg = CheckConfig::default();

    // 1. Captured input must not follow later reassignment of `x` (direct lower).
    let src_reassign = "\
x = close
b = bollinger(x, 20)
x = open
entry = b.upper > 0
exit = false
";
    let p = parse(src_reassign);
    let c = mln_check::check(&p.program, &reg, &cfg);
    let g = lower(&p.program, &c.program, &reg).expect("direct lower reassign");
    let upper = &g.nodes[g.nodes[g.entry.0 as usize].inputs[0].0 as usize];
    assert_eq!(upper.op, IrOp::Builtin("bollinger"));
    let inp = &g.nodes[upper.inputs[0].0 as usize];
    assert_eq!(inp.op, IrOp::Series(mln_ir::SeriesField::Close));

    // 2. Overwriting `b` clears its multi-output status (direct lower).
    let src_overwrite = "\
b = bollinger(close, 20)
b = close
entry = b.upper > 0
exit = false
";
    let p = parse(src_overwrite);
    let c = mln_check::check(&p.program, &reg, &cfg);
    assert!(
        lower(&p.program, &c.program, &reg).is_err(),
        "overwritten multi-output binding must not expose .upper"
    );

    // 3. `def` parameter shadows outer multi-output binding (direct lower).
    let src_shadow = "\
b = bollinger(close, 20)
def f(b) = b.upper
entry = f(close) > 0
exit = false
";
    let p = parse(src_shadow);
    let c = mln_check::check(&p.program, &reg, &cfg);
    assert!(
        lower(&p.program, &c.program, &reg).is_err(),
        "def param shadowing b must not resolve outer bollinger"
    );

    // 4. `def` parameter named `x` must not be captured by outer `b`.
    let src_dyn_capture = "\
x = close
b = bollinger(x, 20)
def f(x) = b.upper
entry = f(open) > 0
exit = false
";
    let p = parse(src_dyn_capture);
    let c = mln_check::check(&p.program, &reg, &cfg);
    let g = lower(&p.program, &c.program, &reg).expect("lower dyn capture");
    let upper = &g.nodes[g.nodes[g.entry.0 as usize].inputs[0].0 as usize];
    let inp = &g.nodes[upper.inputs[0].0 as usize];
    assert_eq!(
        inp.op,
        IrOp::Series(mln_ir::SeriesField::Close),
        "b.upper must capture outer close, not f's parameter open"
    );

    // 5. Percent multiplier on bollinger must be scaled by 1/100 (200% -> 2).
    let src_pct = "\
b = bollinger(close, 20, 200%)
entry = b.upper > 0
exit = b.lower > 0
";
    let g = lower_default(&parse(src_pct).program).expect("lower pct");
    let upper = &g.nodes[g.nodes[g.entry.0 as usize].inputs[0].0 as usize];
    let lower_n = &g.nodes[g.nodes[g.exit.0 as usize].inputs[0].0 as usize];
    assert_eq!(
        upper.const_args[1],
        IrConst::Dec {
            value: Decimal::from(2),
            pct: false
        }
    );
    assert_eq!(
        lower_n.const_args[1],
        IrConst::Dec {
            value: Decimal::from(-2),
            pct: false
        }
    );

    // 6. `@tf` clock validation on multi-output calls (direct lower & checked).
    let src_bad_tf = "\
b = bollinger(close @ 15m, 20) @ 1h
entry = b.upper > 0
exit = false
";
    let p = parse(src_bad_tf);
    let c = mln_check::check(&p.program, &reg, &cfg);
    assert!(
        lower(&p.program, &c.program, &reg).is_err(),
        "bollinger(close @ 15m, 20) @ 1h must fail finer-in-coarser clock check"
    );

    let src_ok_tf = "\
b = bollinger(close, 20) @ 1h
entry = b.upper > 0
exit = false
";
    let g = lower_default(&parse(src_ok_tf).program).expect("lower ok tf");
    let upper = &g.nodes[g.nodes[g.entry.0 as usize].inputs[0].0 as usize];
    assert_eq!(upper.clock, IrClock::Tf(Tf::new(1, TfUnit::Hour)));
}

#[test]
fn rejects_runtime_ifelse_and_lag_on_tf_and_str() {
    let reg = tier1_registry();
    let cfg = CheckConfig::default();

    for src in [
        "entry = (\"a\" if close > open else \"b\") == \"a\"\nexit = false\n",
        "entry = (5m if close > open else 15m) == 5m\nexit = false\n",
        "entry = position.side[1] == \"flat\"\nexit = false\n",
    ] {
        let p = parse(src);
        let c = mln_check::check(&p.program, &reg, &cfg);
        let err = lower(&p.program, &c.program, &reg)
            .expect_err(&format!("expected lower error for:\n{src}"));
        assert!(
            matches!(err, IrError::Unsupported(_)),
            "expected Unsupported for `{src}`, got {err:?}"
        );
    }

    // Constant-folded IfElse and lag[0] on Str/Tf remain allowed.
    let ok_src = "\
s = \"a\" if true else \"b\"
t = 5m if false else 15m
entry = (s == \"a\") and (t == 15m) and (position.side[0] == \"flat\")
exit = false
";
    let p = parse(ok_src);
    let c = mln_check::check(&p.program, &reg, &cfg);
    assert!(lower(&p.program, &c.program, &reg).is_ok());
}
