use std::sync::Arc;
use std::time::Duration;

use mln_check::{check, CheckConfig};
use mln_exec::{Bar, Executor};
use mln_ir::lower;
use mln_lang::{dump, format, parse_with_extensions, BinOp, CmpOp, CompareOp, Expr, Ident, Stmt};
use mln_plugin::{
    expand_program, resolve_backtest_plugins, run_fingerprint, Capability, DslRegistration,
    ExpandedExpr, PluginBlockDef, PluginComparator, PluginDefault, PluginFault, PluginManifest,
    PluginOperator, PluginRegistry, PluginRuntimeHost, PluginSuffix,
};
use mln_std::{
    std_registry, BacktestSupport, CostClass, NanRule, OpSpec, ParamSpec, ParamTy, ReturnTy,
    TriBool, WarmupRule,
};
use rust_decimal::Decimal;

fn manifest(id: &str, version: &str, hash: &str, caps: &[Capability]) -> PluginManifest {
    PluginManifest {
        id: id.to_string(),
        version: version.to_string(),
        content_hash: hash.to_string(),
        capabilities: caps.iter().copied().collect(),
        optional: false,
        default_value: None,
    }
}

fn crosses_above_comparator() -> PluginComparator {
    PluginComparator {
        name: "crosses_above".to_string(),
        expander: Arc::new(|lhs, rhs, hygiene, span| {
            let lhs_id = Ident {
                name: hygiene.fresh_name("lhs"),
                span,
            };
            let rhs_id = Ident {
                name: hygiene.fresh_name("rhs"),
                span,
            };
            let hoisted = vec![
                Stmt::Assign {
                    name: lhs_id.clone(),
                    value: lhs,
                    span,
                },
                Stmt::Assign {
                    name: rhs_id.clone(),
                    value: rhs,
                    span,
                },
            ];
            let one = Expr::Num {
                value: Decimal::from(1),
                pct: false,
                span,
            };
            let now_gt = Expr::Compare {
                first: Box::new(Expr::Name(lhs_id.clone())),
                rest: vec![(CompareOp::Builtin(CmpOp::Gt), Expr::Name(rhs_id.clone()))],
                span,
            };
            let prev_lhs = Expr::Index {
                base: Box::new(Expr::Name(lhs_id)),
                index: Box::new(one.clone()),
                span,
            };
            let prev_rhs = Expr::Index {
                base: Box::new(Expr::Name(rhs_id)),
                index: Box::new(one),
                span,
            };
            let prev_le = Expr::Compare {
                first: Box::new(prev_lhs),
                rest: vec![(CompareOp::Builtin(CmpOp::LtEq), prev_rhs)],
                span,
            };
            Ok(ExpandedExpr {
                hoisted,
                expr: Expr::And(Box::new(now_gt), Box::new(prev_le), span),
            })
        }),
    }
}

fn bps_suffix() -> PluginSuffix {
    PluginSuffix {
        suffix: "bps".to_string(),
        expander: Arc::new(|value, span| {
            Ok(Expr::Binary {
                op: BinOp::Mul,
                l: Box::new(Expr::Num {
                    value,
                    pct: false,
                    span,
                }),
                r: Box::new(Expr::Num {
                    value: Decimal::new(1, 4),
                    pct: false,
                    span,
                }),
                span,
            })
        }),
    }
}

fn bar(close: f64, ts: i64) -> Bar {
    Bar {
        open: close,
        high: close,
        low: close,
        close,
        volume: 100.0,
        timestamp: ts,
    }
}

#[test]
fn t7_01_core_keyword_or_builtin_collision_rejected_e0700() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("evil", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();

    // Collides with core keyword `if`
    let err1 = reg
        .register_dsl(
            "evil",
            DslRegistration {
                blocks: vec![PluginBlockDef {
                    keyword: "if".to_string(),
                    expander: Arc::new(|_, _| Ok(vec![])),
                }],
                ..Default::default()
            },
        )
        .expect_err("must reject core keyword collision");
    assert_eq!(err1.code, "E0700");

    // Collides with built-in operator `ema`
    let err2 = reg
        .register_dsl(
            "evil",
            DslRegistration {
                comparators: vec![PluginComparator {
                    name: "ema".to_string(),
                    expander: Arc::new(|a, _, _, _| Ok(ExpandedExpr::pure(a))),
                }],
                ..Default::default()
            },
        )
        .expect_err("must reject built-in collision");
    assert_eq!(err2.code, "E0700");

    // Collides with built-in suffix `m`
    let err3 = reg
        .register_dsl(
            "evil",
            DslRegistration {
                suffixes: vec![PluginSuffix {
                    suffix: "m".to_string(),
                    expander: Arc::new(|v, span| {
                        Ok(Expr::Num {
                            value: v,
                            pct: false,
                            span,
                        })
                    }),
                }],
                ..Default::default()
            },
        )
        .expect_err("must reject built-in suffix collision");
    assert_eq!(err3.code, "E0700");
}

#[test]
fn t7_02_plugin_without_register_dsl_rejected_e0701() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest(
        "read-only",
        "1.0.0",
        "h1",
        &[Capability::ReadMarketData],
    ))
    .unwrap();

    let err = reg
        .register_dsl(
            "read-only",
            DslRegistration {
                suffixes: vec![bps_suffix()],
                ..Default::default()
            },
        )
        .expect_err("must reject without register_dsl");
    assert_eq!(err.code, "E0701");
}

#[test]
fn t7_03_unknown_suffix_and_block_suggest_installing_plugin() {
    let mut reg = PluginRegistry::new();
    reg.suggest_suffix_plugin("bps", "basis-points");
    reg.suggest_block_plugin("risk", "risk-guard");
    let ext = reg.syntax_extensions();

    let suf_out = parse_with_extensions("entry = close > 10bps\nexit = false\n", &ext);
    assert_eq!(suf_out.diags[0].code, "E0004");
    assert!(suf_out.diags[0]
        .help
        .as_deref()
        .unwrap()
        .contains("basis-points"));

    let blk_out = parse_with_extensions("risk 5%:\n    limit = 100\n", &ext);
    assert_eq!(blk_out.diags[0].code, "E0140");
    assert!(blk_out.diags[0]
        .help
        .as_deref()
        .unwrap()
        .contains("risk-guard"));
}

#[test]
fn t7_04_hygiene_generated_names_never_capture_user_names() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("cross", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "cross",
        DslRegistration {
            comparators: vec![crosses_above_comparator()],
            ..Default::default()
        },
    )
    .unwrap();

    // User intentionally defines a variable matching the hygiene prefix pattern!
    let src = "\
__mln_hyg_0_lhs = 999
__mln_hyg_0_rhs = 888
entry = close crosses_above open
exit = __mln_hyg_0_lhs < __mln_hyg_0_rhs
";
    let parsed = parse_with_extensions(src, &reg.syntax_extensions());
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);

    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);

    // Check that user variables `__mln_hyg_0_lhs` and `__mln_hyg_0_rhs` were not overwritten
    // (hygiene skipped index 0 and used index 1+ instead)
    let dumped = dump(&expanded.program);
    assert!(
        dumped.contains("__mln_hyg_1_lhs") || dumped.contains("__mln_hyg_2_lhs"),
        "{dumped}"
    );

    let checked = check(&expanded.program, &std_registry(), &CheckConfig::default());
    assert!(
        checked.diags.is_empty(),
        "checker diags: {:?}",
        checked.diags
    );
}

#[test]
fn t7_05_plugin_comparator_returns_bool_and_follows_nan_rule() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("cross", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "cross",
        DslRegistration {
            comparators: vec![crosses_above_comparator()],
            ..Default::default()
        },
    )
    .unwrap();

    let src = "\
entry = close crosses_above sma(close, 3)
exit = false
";
    let parsed = parse_with_extensions(src, &reg.syntax_extensions());
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);

    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);

    let checked = check(&expanded.program, &std_registry(), &CheckConfig::default());
    assert!(checked.diags.is_empty(), "{:?}", checked.diags);

    let ir = lower(&expanded.program, &checked.program, &std_registry()).expect("lower");
    let mut exec = Executor::new(&ir).expect("exec");

    // Bars 0 & 1: sma(close, 3) is NaN (warming up) -> NaN in, Unknown out!
    let r0 = exec.step(bar(100.0, 60)).unwrap();
    assert_eq!(r0.entry, TriBool::Unknown);
    let r1 = exec.step(bar(90.0, 120)).unwrap();
    assert_eq!(r1.entry, TriBool::Unknown);
    // Bar 2: close=80, sma=(100+90+80)/3=90 -> close <= sma, prev sma=NaN -> False (False and Unknown)
    let r2 = exec.step(bar(80.0, 180)).unwrap();
    assert_eq!(r2.entry, TriBool::False);
    // Bar 3: close=110, sma=(90+80+110)/3=93.33 -> prev 80 <= 90 and now 110 > 93.33 -> True!
    let r3 = exec.step(bar(110.0, 240)).unwrap();
    assert_eq!(r3.entry, TriBool::True);
}

#[test]
fn t7_06_trap_or_fuel_exhaustion_halts_only_faulting_plugin() {
    let mut host = PluginRuntimeHost::new(100, Duration::from_micros(500), 2000);
    host.register_instance("plugin_trap");
    host.register_instance("plugin_fuel");
    host.register_instance("plugin_healthy");

    // Trap in plugin_trap
    assert_eq!(
        host.step_candle("plugin_trap", Duration::from_micros(10), |_| {
            Err::<i32, _>(PluginFault::Trap("division by zero".into()))
        }),
        None
    );
    assert!(host.state("plugin_trap").unwrap().halted);
    assert_eq!(
        host.state("plugin_trap").unwrap().diagnostics[0].code,
        "E0704"
    );

    // Fuel exhaustion in plugin_fuel
    assert_eq!(
        host.step_candle("plugin_fuel", Duration::from_micros(10), |fuel| {
            fuel.consume(101)?;
            Ok(42)
        }),
        None
    );
    assert!(host.state("plugin_fuel").unwrap().halted);
    assert_eq!(
        host.state("plugin_fuel").unwrap().diagnostics[0].code,
        "E0705"
    );

    // plugin_healthy continues unaffected!
    let healthy_out = host.step_candle("plugin_healthy", Duration::from_micros(10), |fuel| {
        fuel.consume(20)?;
        Ok(7)
    });
    assert_eq!(healthy_out, Some(7));
    assert!(!host.state("plugin_healthy").unwrap().halted);
    assert!(host.state("plugin_healthy").unwrap().diagnostics.is_empty());
}

#[test]
fn t7_07_optional_plugin_skipped_in_backtest_applies_default_and_records() {
    let mut opt = manifest("sentiment", "0.4.2", "abc", &[Capability::ReadMarketData]);
    opt.optional = true;
    opt.default_value = Some(PluginDefault::Num(Decimal::new(5, 1))); // 0.5

    let req = manifest("core-risk", "1.0.0", "def", &[Capability::RegisterDsl]);

    let report = resolve_backtest_plugins(&[&opt, &req], &["sentiment"]).expect("resolve");
    assert_eq!(report.active_plugins, vec!["core-risk".to_string()]);
    assert_eq!(report.skipped_plugins.len(), 1);
    assert_eq!(report.skipped_plugins[0].id, "sentiment");
    assert_eq!(report.skipped_plugins[0].version, "0.4.2");
    assert_eq!(
        report.applied_defaults.get("sentiment"),
        Some(&PluginDefault::Num(Decimal::new(5, 1)))
    );

    // Non-optional plugin cannot be skipped
    let err = resolve_backtest_plugins(&[&opt, &req], &["core-risk"]).unwrap_err();
    assert_eq!(err.code, "E0706");
}

#[test]
fn t7_08_run_fingerprint_changes_when_plugin_version_or_hash_changes() {
    let src = "entry = close > open\nexit = false\n";
    let parsed = parse_with_extensions(src, &Default::default());
    let checked = check(&parsed.program, &std_registry(), &CheckConfig::default());
    let ir = lower(&parsed.program, &checked.program, &std_registry()).unwrap();
    let exec = Executor::new(&ir).unwrap();

    let mut reg1 = PluginRegistry::new();
    reg1.install_plugin(manifest("alpha", "1.0.0", "hash-a", &[]))
        .unwrap();
    let fp1 = run_fingerprint(&exec, &reg1);

    let mut reg_ver = PluginRegistry::new();
    reg_ver
        .install_plugin(manifest("alpha", "1.0.1", "hash-a", &[]))
        .unwrap();
    let fp_ver = run_fingerprint(&exec, &reg_ver);
    assert_ne!(fp1, fp_ver, "version change must change run fingerprint");

    let mut reg_hash = PluginRegistry::new();
    reg_hash
        .install_plugin(manifest("alpha", "1.0.0", "hash-b", &[]))
        .unwrap();
    let fp_hash = run_fingerprint(&exec, &reg_hash);
    assert_ne!(fp1, fp_hash, "hash change must change run fingerprint");
}

#[test]
fn t7_09_slow_plugin_triggers_warning_with_estimate_after_1000_candles() {
    let mut host = PluginRuntimeHost::new(1000, Duration::from_micros(50), 10_000);
    host.register_instance("slow_plugin");

    for _ in 0..999 {
        host.step_candle("slow_plugin", Duration::from_micros(200), |_| Ok(()));
    }
    assert!(
        host.state("slow_plugin").unwrap().diagnostics.is_empty(),
        "must not warn before 1,000 candles"
    );

    // 1,000th candle triggers W0701 with full-run estimate
    host.step_candle("slow_plugin", Duration::from_micros(200), |_| Ok(()));
    let diags = &host.state("slow_plugin").unwrap().diagnostics;
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code, "W0701");
    assert!(
        diags[0].message.contains("1000 candles") && diags[0].message.contains("10000 candles"),
        "{}",
        diags[0].message
    );
}

#[test]
fn t7_10_plugin_block_and_extensions_round_trip_and_expand() {
    static EMPTY_PARAMS: &[ParamSpec] = &[ParamSpec {
        name: "x",
        ty: ParamTy::Num,
        default: None,
    }];
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("kit", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "kit",
        DslRegistration {
            operators: vec![PluginOperator {
                namespace: "kit".to_string(),
                spec: OpSpec {
                    name: "half",
                    params: EMPTY_PARAMS,
                    ret: ReturnTy::Num,
                    warmup: WarmupRule::Fixed(0),
                    state_bytes: 0,
                    cost: CostClass::Constant,
                    nan_rule: NanRule::Propagate,
                    backtest_support: BacktestSupport::Full,
                    doc_example: "kit.half(close)",
                    fixture_path: "",
                },
                expander: Arc::new(|args, _, span| {
                    Ok(ExpandedExpr::pure(Expr::Binary {
                        op: BinOp::Div,
                        l: Box::new(args[0].value.clone()),
                        r: Box::new(Expr::Num {
                            value: Decimal::from(2),
                            pct: false,
                            span,
                        }),
                        span,
                    }))
                }),
            }],
            suffixes: vec![bps_suffix()],
            comparators: vec![crosses_above_comparator()],
            blocks: vec![PluginBlockDef {
                keyword: "guard".to_string(),
                expander: Arc::new(|blk, _| Ok(blk.body.clone())),
            }],
        },
    )
    .unwrap();

    let ext = reg.syntax_extensions();
    let src = "\
guard 10bps:
    mid = kit.half(close)
entry = close crosses_above mid
exit = false
";
    let p1 = parse_with_extensions(src, &ext);
    assert!(p1.diags.is_empty(), "{:?}", p1.diags);

    let formatted = format(&p1.program);
    let p2 = parse_with_extensions(&formatted, &ext);
    assert!(p2.diags.is_empty(), "{:?}", p2.diags);
    assert_eq!(dump(&p1.program), dump(&p2.program));

    let expanded = expand_program(&p2.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);
    let checked = check(&expanded.program, &std_registry(), &CheckConfig::default());
    assert!(checked.diags.is_empty(), "{:?}", checked.diags);
}

#[test]
fn score_block_local_with_plugin_comparator_hoists_inside_score() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("cross", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "cross",
        DslRegistration {
            comparators: vec![crosses_above_comparator()],
            ..Default::default()
        },
    )
    .unwrap();

    let src = "\
score trend weight 1.0:
    local_ma = sma(close, 3)
    points 10 if close crosses_above local_ma
entry = close > open
exit = false
";
    let parsed = parse_with_extensions(src, &reg.syntax_extensions());
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);
    let checked = check(&expanded.program, &std_registry(), &CheckConfig::default());
    assert!(checked.diags.is_empty(), "{:?}", checked.diags);
}

#[test]
fn chained_comparison_with_named_comparator_avoids_duplicate_rhs_eval() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("cross", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "cross",
        DslRegistration {
            comparators: vec![crosses_above_comparator()],
            ..Default::default()
        },
    )
    .unwrap();

    let src = "\
entry = close crosses_above sma(close, 3) < high
exit = false
";
    let parsed = parse_with_extensions(src, &reg.syntax_extensions());
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);

    let dumped = dump(&expanded.program);
    assert_eq!(
        dumped.matches("(call sma close 3)").count(),
        1,
        "middle expression should only be evaluated once: {dumped}"
    );
}

#[test]
fn duplicate_names_within_single_registration_rejected_e0700() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("dup", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    let err = reg
        .register_dsl(
            "dup",
            DslRegistration {
                suffixes: vec![bps_suffix(), bps_suffix()],
                ..Default::default()
            },
        )
        .expect_err("duplicate suffix within same DslRegistration must be rejected");
    assert_eq!(err.code, "E0700");
}

#[test]
fn recursive_plugin_expanders_hit_depth_limit() {
    static EMPTY_PARAMS: &[ParamSpec] = &[];
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("loop", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "loop",
        DslRegistration {
            suffixes: vec![PluginSuffix {
                suffix: "rec".to_string(),
                expander: Arc::new(|value, span| {
                    Ok(Expr::NumSuffix {
                        value,
                        suffix: "rec".to_string(),
                        span,
                    })
                }),
            }],
            comparators: vec![PluginComparator {
                name: "self_cmp".to_string(),
                expander: Arc::new(|lhs, rhs, _, span| {
                    Ok(ExpandedExpr::pure(Expr::Compare {
                        first: Box::new(lhs),
                        rest: vec![(
                            CompareOp::Named(Ident {
                                name: "self_cmp".to_string(),
                                span,
                            }),
                            rhs,
                        )],
                        span,
                    }))
                }),
            }],
            operators: vec![PluginOperator {
                namespace: "kit".to_string(),
                spec: OpSpec {
                    name: "self_op",
                    params: EMPTY_PARAMS,
                    ret: ReturnTy::Num,
                    warmup: WarmupRule::Fixed(0),
                    state_bytes: 0,
                    cost: CostClass::Constant,
                    nan_rule: NanRule::Propagate,
                    backtest_support: BacktestSupport::Full,
                    doc_example: "kit.self_op()",
                    fixture_path: "",
                },
                expander: Arc::new(|_, _, span| {
                    Ok(ExpandedExpr::pure(Expr::Call {
                        callee: Box::new(Expr::Attr {
                            base: Box::new(Expr::Name(Ident {
                                name: "kit".to_string(),
                                span,
                            })),
                            name: Ident {
                                name: "self_op".to_string(),
                                span,
                            },
                            span,
                        }),
                        args: vec![],
                        span,
                    }))
                }),
            }],
            blocks: vec![PluginBlockDef {
                keyword: "self_blk".to_string(),
                expander: Arc::new(|blk, _| Ok(vec![Stmt::PluginBlock(blk.clone())])),
            }],
        },
    )
    .unwrap();

    let ext = reg.syntax_extensions();
    for src in [
        "entry = 10rec > 0\nexit = false\n",
        "entry = close self_cmp open\nexit = false\n",
        "entry = kit.self_op() > 0\nexit = false\n",
        "self_blk:\n    x = 1\nentry = false\nexit = false\n",
    ] {
        let parsed = parse_with_extensions(src, &ext);
        assert!(parsed.diags.is_empty(), "{src}: {:?}", parsed.diags);
        let expanded = expand_program(&parsed.program, &reg);
        assert!(
            expanded.diags.iter().any(|d| d.code == "E0702"),
            "expected E0702 for `{src}`, got {:?}",
            expanded.diags
        );
    }
}

#[test]
fn hoisting_plugin_inside_at_timeframe_rejected_e0702() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("cross", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "cross",
        DslRegistration {
            comparators: vec![crosses_above_comparator()],
            suffixes: vec![bps_suffix()],
            ..Default::default()
        },
    )
    .unwrap();

    let ext = reg.syntax_extensions();

    // Hoisting comparator inside `@ 1d` must be rejected instead of leaking onto the base clock.
    let bad = parse_with_extensions("entry = (close crosses_above open) @ 1d\nexit = false\n", &ext);
    assert!(bad.diags.is_empty(), "{:?}", bad.diags);
    let expanded_bad = expand_program(&bad.program, &reg);
    assert!(
        expanded_bad.diags.iter().any(|d| d.code == "E0702"),
        "expected E0702 when hoisting inside `@ 1d`, got {:?}",
        expanded_bad.diags
    );

    // Pure (non-hoisting) suffix inside `@ 1d` continues to expand normally.
    let ok = parse_with_extensions("entry = (close > 10bps) @ 1d\nexit = false\n", &ext);
    assert!(ok.diags.is_empty(), "{:?}", ok.diags);
    let expanded_ok = expand_program(&ok.program, &reg);
    assert!(expanded_ok.diags.is_empty(), "{:?}", expanded_ok.diags);
}

#[test]
fn hoisted_statements_from_op_and_comparator_are_recursively_expanded() {
    static EMPTY_PARAMS: &[ParamSpec] = &[];
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("nest", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "nest",
        DslRegistration {
            suffixes: vec![bps_suffix()],
            operators: vec![PluginOperator {
                namespace: "nest".to_string(),
                spec: OpSpec {
                    name: "emit_bps",
                    params: EMPTY_PARAMS,
                    ret: ReturnTy::Num,
                    warmup: WarmupRule::Fixed(0),
                    state_bytes: 0,
                    cost: CostClass::Constant,
                    nan_rule: NanRule::Propagate,
                    backtest_support: BacktestSupport::Full,
                    doc_example: "nest.emit_bps()",
                    fixture_path: "",
                },
                expander: Arc::new(|_, hygiene, span| {
                    let tmp = Ident {
                        name: hygiene.fresh_name("bps"),
                        span,
                    };
                    Ok(ExpandedExpr {
                        hoisted: vec![Stmt::Assign {
                            name: tmp.clone(),
                            value: Expr::NumSuffix {
                                value: Decimal::from(25),
                                suffix: "bps".to_string(),
                                span,
                            },
                            span,
                        }],
                        expr: Expr::Name(tmp),
                    })
                }),
            }],
            comparators: vec![PluginComparator {
                name: "gt_bps".to_string(),
                expander: Arc::new(|lhs, rhs, hygiene, span| {
                    let tmp = Ident {
                        name: hygiene.fresh_name("thr"),
                        span,
                    };
                    Ok(ExpandedExpr {
                        hoisted: vec![Stmt::Assign {
                            name: tmp.clone(),
                            value: Expr::Binary {
                                op: BinOp::Add,
                                l: Box::new(rhs),
                                r: Box::new(Expr::NumSuffix {
                                    value: Decimal::from(10),
                                    suffix: "bps".to_string(),
                                    span,
                                }),
                                span,
                            },
                            span,
                        }],
                        expr: Expr::Compare {
                            first: Box::new(lhs),
                            rest: vec![(CompareOp::Builtin(CmpOp::Gt), Expr::Name(tmp))],
                            span,
                        },
                    })
                }),
            }],
            ..Default::default()
        },
    )
    .unwrap();

    let src = "\
entry = close gt_bps open
exit = close < nest.emit_bps()
";
    let parsed = parse_with_extensions(src, &reg.syntax_extensions());
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);
    let dumped = dump(&expanded.program);
    assert!(
        dumped.contains("(* 10 0.0001)")
            && dumped.contains("(* 25 0.0001)")
            && !dumped.contains("10bps")
            && !dumped.contains("25bps"),
        "suffix in hoisted statement was not expanded: {dumped}"
    );
    let checked = check(&expanded.program, &std_registry(), &CheckConfig::default());
    assert!(checked.diags.is_empty(), "{:?}", checked.diags);
}

#[test]
fn hoisting_plugin_in_def_param_default_rejected_e0702() {
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("cross", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "cross",
        DslRegistration {
            comparators: vec![crosses_above_comparator()],
            suffixes: vec![bps_suffix()],
            ..Default::default()
        },
    )
    .unwrap();

    let ext = reg.syntax_extensions();
    let bad = parse_with_extensions(
        "def f(flag = close crosses_above open) = flag\nentry = f()\nexit = false\n",
        &ext,
    );
    assert!(bad.diags.is_empty(), "{:?}", bad.diags);
    let expanded_bad = expand_program(&bad.program, &reg);
    assert!(
        expanded_bad.diags.iter().any(|d| d.code == "E0702"),
        "expected E0702 for hoisted def param default, got {:?}",
        expanded_bad.diags
    );

    // Pure non-hoisting suffix in parameter default stays allowed.
    let ok = parse_with_extensions(
        "def g(x = 10bps) = close > x\nentry = g()\nexit = false\n",
        &ext,
    );
    assert!(ok.diags.is_empty(), "{:?}", ok.diags);
    let expanded_ok = expand_program(&ok.program, &reg);
    assert!(expanded_ok.diags.is_empty(), "{:?}", expanded_ok.diags);
}

#[test]
fn plugin_operator_validates_arity_and_named_args_before_expander() {
    static ONE_PARAM: &[ParamSpec] = &[ParamSpec {
        name: "x",
        ty: ParamTy::Num,
        default: None,
    }];
    let mut reg = PluginRegistry::new();
    reg.install_plugin(manifest("safe", "1.0.0", "h1", &[Capability::RegisterDsl]))
        .unwrap();
    reg.register_dsl(
        "safe",
        DslRegistration {
            operators: vec![PluginOperator {
                namespace: "safe".to_string(),
                spec: OpSpec {
                    name: "id",
                    params: ONE_PARAM,
                    ret: ReturnTy::Num,
                    warmup: WarmupRule::Fixed(0),
                    state_bytes: 0,
                    cost: CostClass::Constant,
                    nan_rule: NanRule::Propagate,
                    backtest_support: BacktestSupport::Full,
                    doc_example: "safe.id(close)",
                    fixture_path: "",
                },
                // Intentionally indexes args[0] directly — must not panic on bad arity!
                expander: Arc::new(|args, _, _| Ok(ExpandedExpr::pure(args[0].value.clone()))),
            }],
            ..Default::default()
        },
    )
    .unwrap();

    for bad_src in [
        "entry = safe.id() > 0\nexit = false\n",
        "entry = safe.id(close, open) > 0\nexit = false\n",
        "entry = safe.id(wrong=close) > 0\nexit = false\n",
        "entry = safe.id(close, x=open) > 0\nexit = false\n",
    ] {
        let parsed = parse_with_extensions(bad_src, &reg.syntax_extensions());
        assert!(parsed.diags.is_empty(), "{bad_src}: {:?}", parsed.diags);
        let expanded = expand_program(&parsed.program, &reg);
        assert!(
            expanded.diags.iter().any(|d| d.code == "E0703"),
            "expected E0703 for `{bad_src}`, got {:?}",
            expanded.diags
        );
    }

    let ok_named = parse_with_extensions("entry = safe.id(x=close) > 0\nexit = false\n", &reg.syntax_extensions());
    assert!(ok_named.diags.is_empty());
    let expanded_ok = expand_program(&ok_named.program, &reg);
    assert!(expanded_ok.diags.is_empty(), "{:?}", expanded_ok.diags);
}
