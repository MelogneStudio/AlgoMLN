use std::path::Path;
use std::sync::Arc;

use algomln_plugin::{
    build_engine, check_no_chained_comparators, compute_plugin_run_fingerprint,
    load_manifest_from_str, plugin_check, register_manifest_dsl, visual_descriptor,
    BacktestSection, BacktestSupport, CallSiteState, Capabilities, CompareOutcome, DslArg,
    DslBlockDef, DslComparatorDef, DslExtendCap, DslFunctionDef, DslParamDef, DslSection,
    DslSuffixDef, DslValue, HostCeilings, HostRuntimeConfig, Limits, LoaderOptions, Manifest,
    PluginHost, PluginMeta, PurePluginInstance, VisualNodeDef, VisualSection,
};
use mln_exec::{eval_oracle, Bar, Executor, SeriesInputs};
use mln_ir::lower_default;
use mln_lang::parse_with_extensions;
use mln_plugin::{expand_program, PluginRegistry};
use rust_decimal::Decimal;
use wasmtime::Module;

fn dsl_manifest_with(id: &str, version: &str, dsl: DslSection, visual: VisualSection) -> Manifest {
    Manifest {
        schema: 1,
        plugin: PluginMeta {
            id: id.to_string(),
            name: format!("Plugin {id}"),
            version: version.to_string(),
            description: None,
            entrypoint: "plugin.wasm".to_string(),
            sha256: None,
            min_host: None,
        },
        capabilities: Capabilities {
            dsl_extend: Some(DslExtendCap {
                names: vec![id.to_string()],
                aliases: Vec::new(),
            }),
            ..Capabilities::default()
        },
        config: Vec::new(),
        limits: Limits::default(),
        backtest: Some(BacktestSection {
            support: BacktestSupport::Full,
            skippable: false,
            skip_default: None,
        }),
        dsl,
        visual,
    }
}

fn sma_like_wat() -> Vec<u8> {
    // Pure stateful 2-bar average:
    // state (16 bytes): [0..8] = prev f64, [8..16] = count i64
    // op_sma2(state_ptr: i32, x: f64, period: i32) -> f64
    // Returns NaN on bar 0 (warmup = 1 = period - 1 for period 2), then (prev + x)/2.
    let wat = r#"
    (module
      (memory (export "memory") 1)
      (func (export "_algomln_abi_version") (result i32) (i32.const 1))
      (func (export "op_sma2") (param $sp i32) (param $x f64) (param $period i32) (result f64)
        (local $cnt i64)
        (local $prev f64)
        ;; if x is NaN, propagate NaN
        (if (f64.ne (local.get $x) (local.get $x))
          (then (return (local.get $x)))
        )
        (local.set $prev (f64.load (local.get $sp)))
        (local.set $cnt (i64.load (i32.add (local.get $sp) (i32.const 8))))
        (f64.store (local.get $sp) (local.get $x))
        (i64.store (i32.add (local.get $sp) (i32.const 8)) (i64.add (local.get $cnt) (i64.const 1)))
        ;; warmup: return NaN while cnt < 1 (i.e. bar 0 returns NaN)
        (if (i64.lt_s (local.get $cnt) (i64.const 1))
          (then (return (f64.div (f64.const 0.0) (f64.const 0.0))))
        )
        (f64.div (f64.add (local.get $prev) (local.get $x)) (f64.const 2.0))
      )
      (func (export "cmp_near") (param $a f64) (param $b f64) (result i32)
        (local $diff f64)
        (if (i32.or (f64.ne (local.get $a) (local.get $a)) (f64.ne (local.get $b) (local.get $b)))
          (then (return (i32.const -1)))
        )
        (local.set $diff (f64.abs (f64.sub (local.get $a) (local.get $b))))
        (if (f64.le (local.get $diff) (f64.const 1.0))
          (then (return (i32.const 1)))
        )
        (i32.const 0)
      )
      (func (export "suffix_bp") (param $v f64) (result f64)
        (f64.mul (local.get $v) (f64.const 0.0001))
      )
    )
    "#;
    wat::parse_str(wat).expect("valid WAT")
}

fn sma2_def() -> DslFunctionDef {
    DslFunctionDef {
        name: "sma2".to_string(),
        params: vec![
            DslParamDef {
                name: "x".to_string(),
                ty: "series".to_string(),
                default: None,
            },
            DslParamDef {
                name: "period".to_string(),
                ty: "int".to_string(),
                default: None,
            },
        ],
        returns: "series".to_string(),
        warmup: "1".to_string(),
        state: "fixed:16".to_string(),
        cost: "constant".to_string(),
        nan: "propagate".to_string(),
        backtest: "full".to_string(),
        export: "op_sma2".to_string(),
    }
}

#[test]
fn x01_pure_dsl_plugin_loads_registers_and_passes_check() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![sma2_def()],
            comparators: vec![DslComparatorDef {
                name: "near".to_string(),
                export: "cmp_near".to_string(),
            }],
            suffixes: vec![DslSuffixDef {
                suffix: "bp".to_string(),
                export: "suffix_bp".to_string(),
            }],
            blocks: Vec::new(),
        },
        VisualSection::default(),
    );

    assert!(plugin_check(&engine, &wasm, &manifest, &cfg).is_ok());

    let mut reg = PluginRegistry::new();
    register_manifest_dsl(&mut reg, &manifest, "deadbeef", &engine, &wasm, &cfg)
        .expect("register DSL");
    assert!(reg
        .syntax_extensions()
        .comparators
        .iter()
        .any(|c| c == "near"));
    assert!(reg.syntax_extensions().suffixes.iter().any(|s| s == "bp"));
}

#[test]
fn x02_missing_export_gives_pl0503_and_collision_gives_pl0502() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = wat::parse_str(
        r#"(module (func (export "_algomln_abi_version") (result i32) (i32.const 1)))"#,
    )
    .unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![DslFunctionDef {
                state: "fixed:0".to_string(),
                export: "missing_op".to_string(),
                ..sma2_def()
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let err = match PurePluginInstance::new(engine.clone(), &module, &manifest, &cfg) {
        Ok(_) => panic!("expected PL0503"),
        Err(e) => e,
    };
    assert_eq!(err.code, "PL0503");

    let toml = r#"
schema = 1
[plugin]
id = "dup"
name = "Dup"
version = "1.0.0"
entrypoint = "plugin.wasm"
[capabilities.dsl_extend]
names = ["dup"]
[[dsl.functions]]
name = "sma"
returns = "series"
export = "op_sma"
"#;
    let err = load_manifest_from_str(toml, Path::new("."), &LoaderOptions::default()).unwrap_err();
    assert!(err.iter().any(|d| d.code == "PL0111"));

    // Registering a duplicate plugin ID into PluginRegistry gives PL0502.
    let mut reg = PluginRegistry::new();
    let wasm2 = sma_like_wat();
    let m2 = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![sma2_def()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    register_manifest_dsl(&mut reg, &m2, "sha1", &engine, &wasm2, &cfg).unwrap();
    let dup_err = register_manifest_dsl(&mut reg, &m2, "sha1", &engine, &wasm2, &cfg).unwrap_err();
    assert_eq!(dup_err.code, "PL0502");
}

#[test]
fn x03_dsl_section_without_dsl_extend_capability_gives_pl0501() {
    let toml = r#"
schema = 1
[plugin]
id = "nocap"
name = "NoCap"
version = "1.0.0"
entrypoint = "plugin.wasm"
[[dsl.functions]]
name = "my_fn"
returns = "series"
export = "op_my_fn"
"#;
    let err = load_manifest_from_str(toml, Path::new("."), &LoaderOptions::default()).unwrap_err();
    assert!(err.iter().any(|d| d.code == "PL0501"));
}

#[test]
fn x04_pure_instance_rejects_imports_with_pl0504() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = wat::parse_str(
        r#"
        (module
          (import "algomln" "log" (func $log (param i32 i32 i32) (result i32)))
          (func (export "op_fn") (param f64) (result f64) (local.get 0))
        )
        "#,
    )
    .unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let manifest = dsl_manifest_with(
        "impure",
        "1.0.0",
        DslSection {
            functions: vec![DslFunctionDef {
                name: "fn1".to_string(),
                params: vec![DslParamDef {
                    name: "x".to_string(),
                    ty: "series".to_string(),
                    default: None,
                }],
                returns: "series".to_string(),
                warmup: "0".to_string(),
                state: "fixed:0".to_string(),
                cost: "constant".to_string(),
                nan: "propagate".to_string(),
                backtest: "full".to_string(),
                export: "op_fn".to_string(),
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );

    let err = match PurePluginInstance::new(engine, &module, &manifest, &cfg) {
        Ok(_) => panic!("expected PL0504"),
        Err(e) => e,
    };
    assert_eq!(err.code, "PL0504");
}

#[test]
fn x05_warmup_honesty_passes_when_honest_and_fails_pl0505_on_mismatch() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();

    let honest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![sma2_def()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    assert!(plugin_check(&engine, &wasm, &honest, &cfg).is_ok());

    let dishonest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![DslFunctionDef {
                warmup: "3".to_string(), // claims 3 leading NaNs, actually emits 1
                ..sma2_def()
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let errs = plugin_check(&engine, &wasm, &dishonest, &cfg).unwrap_err();
    assert!(errs.iter().any(|d| d.code == "PL0505"));
}

#[test]
fn x06_snapshot_and_restore_matches_uninterrupted_run() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let module = Module::new(&engine, &wasm).unwrap();
    let def = sma2_def();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![def.clone()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );

    let mut uninterrupted =
        PurePluginInstance::new(engine.clone(), &module, &manifest, &cfg).unwrap();
    let mut state_a = CallSiteState::new(16);
    let mut out_a = Vec::new();
    for bar in 0..8 {
        let v = uninterrupted
            .call_function(
                &def,
                &mut state_a,
                &[DslArg::F64(100.0 + bar as f64), DslArg::I32(2)],
            )
            .unwrap();
        out_a.push(v);
    }

    let mut first_half = PurePluginInstance::new(engine.clone(), &module, &manifest, &cfg).unwrap();
    let mut state_b = CallSiteState::new(16);
    let mut out_b = Vec::new();
    for bar in 0..4 {
        out_b.push(
            first_half
                .call_function(
                    &def,
                    &mut state_b,
                    &[DslArg::F64(100.0 + bar as f64), DslArg::I32(2)],
                )
                .unwrap(),
        );
    }
    let snapshot = state_b.clone();
    let mut resumed_inst = PurePluginInstance::new(engine, &module, &manifest, &cfg).unwrap();
    let mut resumed_state = snapshot;
    for bar in 4..8 {
        out_b.push(
            resumed_inst
                .call_function(
                    &def,
                    &mut resumed_state,
                    &[DslArg::F64(100.0 + bar as f64), DslArg::I32(2)],
                )
                .unwrap(),
        );
    }

    for (a, b) in out_a.iter().zip(out_b.iter()) {
        match (a, b) {
            (DslValue::F64(x), DslValue::F64(y)) => {
                assert!((x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits());
            }
            _ => panic!("expected f64"),
        }
    }
}

#[test]
fn x07_comparator_returns_bool_and_nan_gives_unknown() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let module = Module::new(&engine, &wasm).unwrap();
    let cmp = DslComparatorDef {
        name: "near".to_string(),
        export: "cmp_near".to_string(),
    };
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            comparators: vec![cmp.clone()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );

    let mut inst = PurePluginInstance::new(engine, &module, &manifest, &cfg).unwrap();
    assert_eq!(
        inst.call_comparator(&cmp, 100.0, 100.5).unwrap(),
        CompareOutcome::True
    );
    assert_eq!(
        inst.call_comparator(&cmp, 100.0, 105.0).unwrap(),
        CompareOutcome::False
    );
    assert_eq!(
        inst.call_comparator(&cmp, f64::NAN, 100.0).unwrap(),
        CompareOutcome::Unknown
    );
    assert_eq!(
        inst.call_comparator(&cmp, 100.0, f64::NAN).unwrap(),
        CompareOutcome::Unknown
    );
}

#[test]
fn x08_chained_plugin_comparator_is_rejected() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            comparators: vec![DslComparatorDef {
                name: "near".to_string(),
                export: "cmp_near".to_string(),
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let mut reg = PluginRegistry::new();
    register_manifest_dsl(&mut reg, &manifest, "sha", &engine, &wasm, &cfg).unwrap();

    let parsed = parse_with_extensions("sig = close near open near low", &reg.syntax_extensions());
    assert!(parsed.diags.is_empty());
    let diags = check_no_chained_comparators(&parsed.program, &["near"]);
    assert!(diags.iter().any(|d| d.code == "PL0506"));
}

#[test]
fn x09_suffix_resolves_to_exact_decimal_and_unknown_suffix_suggests_plugin() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            suffixes: vec![DslSuffixDef {
                suffix: "bp".to_string(),
                export: "suffix_bp".to_string(),
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let mut reg = PluginRegistry::new();
    register_manifest_dsl(&mut reg, &manifest, "sha", &engine, &wasm, &cfg).unwrap();

    let parsed = parse_with_extensions("x = 10bp", &reg.syntax_extensions());
    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty());
    match &expanded.program.stmts[0] {
        mln_lang::Stmt::Assign {
            value: mln_lang::Expr::Num { value, .. },
            ..
        } => {
            assert_eq!(*value, Decimal::new(1, 3)); // 0.001
        }
        other => panic!("unexpected stmt: {other:?}"),
    }

    // Without plugin installed, unknown suffix produces a diagnostic.
    let empty_reg = PluginRegistry::new();
    let mut ext = empty_reg.syntax_extensions();
    ext.suffixes.insert("bp".to_string());
    let parsed2 = parse_with_extensions("x = 10bp", &ext);
    let expanded2 = expand_program(&parsed2.program, &empty_reg);
    assert!(expanded2
        .diags
        .iter()
        .any(|d| d.code == "E0702" && d.message.contains("bp")));
}

#[test]
fn x10_operator_over_op_ms_budget_times_out_with_pl0301() {
    let cfg = HostRuntimeConfig {
        ceilings: HostCeilings {
            op_ms: 5,
            ..HostCeilings::default()
        },
        ..HostRuntimeConfig::default()
    };
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = wat::parse_str(
        r#"
        (module
          (func (export "op_spin") (param f64) (result f64)
            (loop $l
              (br $l)
            )
            (local.get 0)
          )
        )
        "#,
    )
    .unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let def = DslFunctionDef {
        name: "spin".to_string(),
        params: vec![DslParamDef {
            name: "x".to_string(),
            ty: "series".to_string(),
            default: None,
        }],
        returns: "series".to_string(),
        warmup: "0".to_string(),
        state: "fixed:0".to_string(),
        cost: "constant".to_string(),
        nan: "propagate".to_string(),
        backtest: "full".to_string(),
        export: "op_spin".to_string(),
    };
    let manifest = dsl_manifest_with(
        "spin",
        "1.0.0",
        DslSection {
            functions: vec![def.clone()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let mut inst = PurePluginInstance::new(engine, &module, &manifest, &cfg).unwrap();
    let mut state = CallSiteState::new(0);
    let err = inst
        .call_function(&def, &mut state, &[DslArg::F64(1.0)])
        .unwrap_err();
    assert_eq!(err.code, "PL0301");
}

#[test]
fn x11_oob_memory_access_traps_safely_without_crashing_host() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "op_oob") (param $sp i32) (param $x f64) (result f64)
            (f64.load (i32.const 9999999))
          )
        )
        "#,
    )
    .unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let def = DslFunctionDef {
        name: "oob".to_string(),
        params: vec![DslParamDef {
            name: "x".to_string(),
            ty: "series".to_string(),
            default: None,
        }],
        returns: "series".to_string(),
        warmup: "0".to_string(),
        state: "fixed:8".to_string(),
        cost: "constant".to_string(),
        nan: "propagate".to_string(),
        backtest: "full".to_string(),
        export: "op_oob".to_string(),
    };
    let manifest = dsl_manifest_with(
        "oob",
        "1.0.0",
        DslSection {
            functions: vec![def.clone()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let mut inst = PurePluginInstance::new(engine, &module, &manifest, &cfg).unwrap();
    let mut state = CallSiteState::new(8);
    let err = inst
        .call_function(&def, &mut state, &[DslArg::F64(1.0)])
        .unwrap_err();
    assert_eq!(err.code, "PL0303");
}

#[test]
fn x12_impure_operator_with_hidden_global_fails_plugin_check_pl0505() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = wat::parse_str(
        r#"
        (module
          (global $hidden (mut f64) (f64.const 0.0))
          (func (export "op_impure") (param $x f64) (result f64)
            (global.set $hidden (f64.add (global.get $hidden) (f64.const 1.0)))
            (f64.add (local.get $x) (global.get $hidden))
          )
        )
        "#,
    )
    .unwrap();
    let manifest = dsl_manifest_with(
        "impure",
        "1.0.0",
        DslSection {
            functions: vec![DslFunctionDef {
                name: "impure".to_string(),
                params: vec![DslParamDef {
                    name: "x".to_string(),
                    ty: "series".to_string(),
                    default: None,
                }],
                returns: "series".to_string(),
                warmup: "0".to_string(),
                state: "fixed:0".to_string(),
                cost: "constant".to_string(),
                nan: "propagate".to_string(),
                backtest: "full".to_string(),
                export: "op_impure".to_string(),
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let errs = plugin_check(&engine, &wasm, &manifest, &cfg).unwrap_err();
    assert!(errs.iter().any(|d| d.code == "PL0505"));
}

#[test]
fn x13_hygienic_block_template_expansion_avoids_name_capture() {
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let manifest = dsl_manifest_with(
        "risk",
        "1.0.0",
        DslSection {
            blocks: vec![DslBlockDef {
                keyword: "guard_cap".to_string(),
                clauses: Vec::new(),
                expand: "declarative".to_string(),
                template: Some("{{fresh:tmp}} = {{arg}}\nentry = {{fresh:tmp}}".to_string()),
            }],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let mut reg = PluginRegistry::new();
    register_manifest_dsl(&mut reg, &manifest, "sha", &engine, &wasm, &cfg).unwrap();

    // User already defines `tmp = 42`; hygienic expansion must not overwrite `tmp`.
    let src = "tmp = 42\nguard_cap close > open:\n    x = 1";
    let parsed = parse_with_extensions(src, &reg.syntax_extensions());
    assert!(parsed.diags.is_empty(), "{:?}", parsed.diags);
    let expanded = expand_program(&parsed.program, &reg);
    assert!(expanded.diags.is_empty(), "{:?}", expanded.diags);
    assert_eq!(expanded.program.stmts.len(), 3);
    match &expanded.program.stmts[1] {
        mln_lang::Stmt::Assign { name, .. } => {
            assert_ne!(name.name, "tmp");
            assert!(name.name.starts_with("__mln_hyg_"));
        }
        other => panic!("expected hygienic assign, got {other:?}"),
    }
}

#[test]
fn x14_unload_blocked_by_running_strategy_with_pl0507_and_force_unload_halts() {
    let host = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
        )
        "#,
    )
    .unwrap();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection::default(),
        VisualSection::default(),
    );
    host.load_plugin(&manifest, &wasm).unwrap();
    host.register_strategy_deps("strat-1", &["tech".to_string()]);

    let err = host.try_unload_plugin("tech").unwrap_err();
    assert_eq!(err.code, "PL0507");

    let halted = host.force_unload_plugin("tech");
    assert_eq!(halted, vec!["strat-1".to_string()]);
    assert!(host.is_strategy_halted("strat-1"));
    assert!(host.state("tech").is_none());
}

#[test]
fn x15_plugin_version_or_hash_change_changes_run_fingerprint() {
    let m1 = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection::default(),
        VisualSection::default(),
    );
    let m2 = dsl_manifest_with(
        "tech",
        "1.0.1",
        DslSection::default(),
        VisualSection::default(),
    );

    let fp1 = compute_plugin_run_fingerprint("prog_abc", &[(&m1, "sha_111")]);
    let fp2 = compute_plugin_run_fingerprint("prog_abc", &[(&m2, "sha_111")]);
    let fp3 = compute_plugin_run_fingerprint("prog_abc", &[(&m1, "sha_222")]);

    assert_ne!(fp1, fp2);
    assert_ne!(fp1, fp3);
}

#[test]
fn x16_visual_descriptor_custom_vs_formula_fallback() {
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![
                sma2_def(),
                DslFunctionDef {
                    name: "raw_fn".to_string(),
                    export: "op_sma2".to_string(),
                    ..sma2_def()
                },
            ],
            ..DslSection::default()
        },
        VisualSection {
            nodes: vec![VisualNodeDef {
                function: "sma2".to_string(),
                label: "2-Bar SMA".to_string(),
                inputs: vec!["Series".to_string(), "Period".to_string()],
                outputs: vec!["Avg".to_string()],
            }],
        },
    );

    let custom = visual_descriptor(&manifest, "sma2").unwrap();
    assert!(custom.is_custom);
    assert_eq!(custom.label, "2-Bar SMA");

    let fallback = visual_descriptor(&manifest, "raw_fn").unwrap();
    assert!(!fallback.is_custom);
    assert_eq!(fallback.label, "raw_fn");
    assert_eq!(fallback.inputs, vec!["x", "period"]);
}

#[test]
fn x17_plugin_operator_matches_native_oracle_and_incremental_executor() {
    // Compare plugin `op_sma2` against native MLN `(close + close[1]) / 2` across oracle and executor.
    let cfg = HostRuntimeConfig::default();
    let engine = Arc::new(build_engine(&cfg).unwrap());
    let wasm = sma_like_wat();
    let module = Module::new(&engine, &wasm).unwrap();
    let def = sma2_def();
    let manifest = dsl_manifest_with(
        "tech",
        "1.0.0",
        DslSection {
            functions: vec![def.clone()],
            ..DslSection::default()
        },
        VisualSection::default(),
    );
    let mut inst = PurePluginInstance::new(engine, &module, &manifest, &cfg).unwrap();
    let mut state = CallSiteState::new(16);

    let closes = [10.0, 12.0, 14.0, 16.0, 18.0];
    let bars: Vec<Bar> = closes
        .iter()
        .enumerate()
        .map(|(i, &c)| Bar::new(1_700_000_000 + (i as i64) * 60, c, c, c, c, 100.0))
        .collect();

    let src = "avg2 = (close + close[1]) / 2\nentry = avg2 > 13\nexit = false";
    let parsed = mln_lang::parse(src);
    let ir = lower_default(&parsed.program).unwrap();

    let inputs = SeriesInputs {
        open: closes.to_vec(),
        high: closes.to_vec(),
        low: closes.to_vec(),
        close: closes.to_vec(),
        volume: vec![100.0; closes.len()],
    };
    let oracle_out = eval_oracle(&ir, &inputs).unwrap();

    let mut exec = Executor::new(&ir).unwrap();
    let mut exec_out = Vec::new();
    exec.run_chunk_into(&bars, &mut exec_out).unwrap();

    for (i, &c) in closes.iter().enumerate() {
        let plugin_val = match inst
            .call_function(&def, &mut state, &[DslArg::F64(c), DslArg::I32(2)])
            .unwrap()
        {
            DslValue::F64(v) => v,
            _ => unreachable!(),
        };
        let oracle_sig = u8::from(matches!(oracle_out.entry[i], mln_std::TriBool::True));
        let exec_sig = exec_out[i].entry_signal;
        assert_eq!(oracle_sig, exec_sig);
        if i == 0 {
            assert!(plugin_val.is_nan());
        } else {
            let expected = (closes[i - 1] + closes[i]) / 2.0;
            assert!((plugin_val - expected).abs() < 1e-12);
            assert_eq!(u8::from(plugin_val > 13.0), exec_sig);
        }
    }
}
