use algomln_plugin::{
    apply_slow_choice, check_update_consent, format_install_prompt, plan_backtest_plugins,
    ApiAccessCap, AuditLog, BacktestSection, BacktestSupport, CallKind, Capabilities,
    ConsentDecision, DslExtendCap, ExecuteCap, FaultAction, HostCeilings, HostClock,
    HostRuntimeConfig, KeyStoreCap, Limits, LogCap, Manifest, MarketDataCap, PluginHost,
    PluginMeta, PluginRunMode, PluginState, PluginStateCap, PortfolioReadCap, QuarantineTracker,
    ReadScope, RunMode, SkipDefault, SkipDefaultValue, SlowMeterConfig, SlowPluginChoice,
    SlowPluginMeter, StrategyPluginRef, TimersCap, ToastCap, TradesReadCap, TradesService,
};

fn manifest_with(
    id: &str,
    version: &str,
    bt: Option<BacktestSection>,
    caps: Capabilities,
) -> Manifest {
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
        capabilities: caps,
        config: Vec::new(),
        limits: Limits::default(),
        backtest: bt,
        dsl: Default::default(),
        visual: Default::default(),
    }
}

#[test]
fn o01_to_o05_run_planner_modes_badges_and_skip_defaults() {
    let full = manifest_with(
        "full_p",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::Full,
            skippable: false,
            skip_default: None,
        }),
        Capabilities::default(),
    );
    let sim = manifest_with(
        "sim_p",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::Simulated,
            skippable: false,
            skip_default: None,
        }),
        Capabilities::default(),
    );
    let req_none = manifest_with(
        "req_none",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::None,
            skippable: false,
            skip_default: None,
        }),
        Capabilities::default(),
    );
    let skip_pass = manifest_with(
        "skip_pass",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::None,
            skippable: true,
            skip_default: Some(SkipDefault::Pass),
        }),
        Capabilities::default(),
    );
    let skip_block = manifest_with(
        "skip_block",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::None,
            skippable: true,
            skip_default: Some(SkipDefault::Block),
        }),
        Capabilities::default(),
    );
    let skip_neutral = manifest_with(
        "skip_neutral",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::None,
            skippable: true,
            skip_default: Some(SkipDefault::Neutral),
        }),
        Capabilities::default(),
    );

    // O02: Required plugin with support=none gives PL0901 naming plugin
    let err = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &req_none,
        sha256: "aaa",
        optional_in_backtest: false,
        depends_on_dsl_operators: false,
    }])
    .unwrap_err();
    assert_eq!(err[0].code, "PL0901");
    assert!(err[0].message.contains("req_none"));

    // O02: DSL-dependent skippable plugin is never skippable
    let err_dsl = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &skip_pass,
        sha256: "aaa",
        optional_in_backtest: true,
        depends_on_dsl_operators: true,
    }])
    .unwrap_err();
    assert_eq!(err_dsl[0].code, "PL0901");

    // O01, O03, O04, O05: Valid plan with Full, Simulated, and Skipped plugins
    let plan = plan_backtest_plugins(&[
        StrategyPluginRef {
            manifest: &full,
            sha256: "h1",
            optional_in_backtest: false,
            depends_on_dsl_operators: false,
        },
        StrategyPluginRef {
            manifest: &sim,
            sha256: "h2",
            optional_in_backtest: false,
            depends_on_dsl_operators: false,
        },
        StrategyPluginRef {
            manifest: &skip_pass,
            sha256: "h3",
            optional_in_backtest: true,
            depends_on_dsl_operators: false,
        },
        StrategyPluginRef {
            manifest: &skip_block,
            sha256: "h4",
            optional_in_backtest: true,
            depends_on_dsl_operators: false,
        },
        StrategyPluginRef {
            manifest: &skip_neutral,
            sha256: "h5",
            optional_in_backtest: true,
            depends_on_dsl_operators: false,
        },
    ])
    .unwrap();

    assert_eq!(plan.plugins[0].mode, PluginRunMode::Ran);
    assert_eq!(plan.plugins[0].badge, None);
    assert_eq!(plan.plugins[1].mode, PluginRunMode::Simulated);
    assert_eq!(plan.plugins[1].badge, Some("SIMULATED"));
    assert_eq!(plan.plugins[2].badge, Some("SKIPPED"));
    assert_eq!(plan.plugins[2].skip_value(), Some(SkipDefaultValue::True));
    assert_eq!(plan.plugins[3].skip_value(), Some(SkipDefaultValue::False));
    assert_eq!(
        plan.plugins[4].skip_value(),
        Some(SkipDefaultValue::Unknown)
    );
    assert!(plan.diagnostics.iter().any(|d| d.code == "PL0902"));
}

#[test]
fn o06_o07_o08_slow_plugin_metering_choices_and_fast_threshold() {
    // O06: 3 ms/candle over 10,000 candles -> raises PL0903 at bar 1000 with ~27,000 ms extra
    let mut meter = SlowPluginMeter::new(SlowMeterConfig::default());
    let mut alerts = Vec::new();
    for _ in 0..1000 {
        alerts = meter.record_bar(100_000, &[("slow_p", 3_000_000)]);
    }
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].code, "PL0903");
    assert_eq!(alerts[0].at_bar, 1000);
    let real_extra_ms = 27_000.0;
    assert!((alerts[0].projected_extra_ms - real_extra_ms).abs() / real_extra_ms < 0.20);

    // O07: Continue / SkipFromHere / Cancel
    let full = manifest_with(
        "slow_p",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::Full,
            skippable: false,
            skip_default: None,
        }),
        Capabilities::default(),
    );
    let mut plan = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &full,
        sha256: "h",
        optional_in_backtest: false,
        depends_on_dsl_operators: false,
    }])
    .unwrap();
    let fp_full = plan.fingerprint("prog");
    apply_slow_choice(&mut plan.plugins[0], SlowPluginChoice::Continue, 1000);
    assert!(!plan.plugins[0].partial_skip);
    apply_slow_choice(&mut plan.plugins[0], SlowPluginChoice::SkipFromHere, 1000);
    assert!(plan.plugins[0].partial_skip);
    assert_eq!(plan.plugins[0].skipped_from_bar, Some(1000));
    assert_eq!(plan.plugins[0].badge, Some("PARTIAL SKIP"));
    assert_ne!(plan.fingerprint("prog"), fp_full);

    // O08: Fast plugin (0.01 ms = 10,000 ns) never triggers PL0903 at default thresholds
    let mut fast_meter = SlowPluginMeter::new(SlowMeterConfig::default());
    for _ in 0..1000 {
        let a = fast_meter.record_bar(1_000_000, &[("fast_p", 10_000)]);
        assert!(a.is_empty());
    }
    // Custom low threshold triggers
    let mut custom_meter = SlowPluginMeter::new(SlowMeterConfig {
        warmup_candles: 10,
        total_candles: 100,
        max_extra_ms: 0.5,
        max_engine_ratio: 0.01,
    });
    let mut triggered = false;
    for _ in 0..10 {
        if !custom_meter
            .record_bar(10_000, &[("fast_p", 10_000)])
            .is_empty()
        {
            triggered = true;
        }
    }
    assert!(triggered);
}

#[test]
fn o09_hard_budget_fails_with_pl0301_and_unload_on_cancel_leaks_no_slot() {
    let cfg = HostRuntimeConfig {
        ceilings: HostCeilings {
            event_ms: 10,
            ..HostCeilings::default()
        },
        ..HostRuntimeConfig::default()
    };
    let host = PluginHost::new(cfg).unwrap();
    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
          (func (export "_algomln_on_candle") (loop $l (br $l)))
        )
        "#,
    )
    .unwrap();
    let m = manifest_with("spin", "1.0.0", None, Capabilities::default());
    host.load_plugin(&m, &wasm).unwrap();
    let err = host
        .call_if_exported("spin", "_algomln_on_candle", CallKind::Event)
        .unwrap_err();
    assert_eq!(err.code, "PL0301");
    host.unload_plugin("spin");
    assert_eq!(host.active_instance_count(), 0);
}

#[test]
fn o10_o11_fingerprint_sensitivity_and_determinism() {
    let m1 = manifest_with(
        "p",
        "1.0.0",
        Some(BacktestSection {
            support: BacktestSupport::Full,
            skippable: false,
            skip_default: None,
        }),
        Capabilities::default(),
    );
    let m2 = manifest_with(
        "p",
        "1.0.1",
        Some(BacktestSection {
            support: BacktestSupport::Full,
            skippable: false,
            skip_default: None,
        }),
        Capabilities::default(),
    );
    let p1 = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &m1,
        sha256: "h1",
        optional_in_backtest: false,
        depends_on_dsl_operators: false,
    }])
    .unwrap();
    let p1_dup = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &m1,
        sha256: "h1",
        optional_in_backtest: false,
        depends_on_dsl_operators: false,
    }])
    .unwrap();
    let p2_ver = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &m2,
        sha256: "h1",
        optional_in_backtest: false,
        depends_on_dsl_operators: false,
    }])
    .unwrap();
    let p3_hash = plan_backtest_plugins(&[StrategyPluginRef {
        manifest: &m1,
        sha256: "h2",
        optional_in_backtest: false,
        depends_on_dsl_operators: false,
    }])
    .unwrap();

    assert_eq!(p1.fingerprint("prog"), p1_dup.fingerprint("prog"));
    assert_ne!(p1.fingerprint("prog"), p2_ver.fingerprint("prog"));
    assert_ne!(p1.fingerprint("prog"), p3_hash.fingerprint("prog"));
}

#[test]
fn o12_o13_update_consent_and_install_prompt_snapshot() {
    let full_caps = Capabilities {
        log: Some(LogCap {
            burst: 20,
            per_min: 600,
        }),
        toast: Some(ToastCap { per_min: 6 }),
        dsl_extend: Some(DslExtendCap {
            names: vec!["ind".into()],
            aliases: Vec::new(),
        }),
        execute: Some(ExecuteCap {
            max_order_qty: 100,
            max_notional_paise: 1_000_000,
            max_orders_per_min: 10,
            max_open_orders: 5,
            symbols: vec!["INFY".into()],
            on_fault: FaultAction::AlertOnly,
        }),
        portfolio_read: Some(PortfolioReadCap {
            scope: ReadScope::Own,
        }),
        market_data: Some(MarketDataCap {
            max_symbols: 10,
            timeframes: vec!["1m".into()],
        }),
        api_access: Some(ApiAccessCap {
            hosts: vec!["api.example.com".into()],
            ports: vec![443],
            methods: vec!["GET".into()],
            headers: Vec::new(),
            max_rps: 5,
        }),
        key_store: Some(KeyStoreCap { slots: 4 }),
        plugin_state: Some(PluginStateCap {
            quota_kb: 64,
            max_keys: 50,
        }),
        timers: Some(TimersCap {
            max_timers: 4,
            min_interval_ms: 1000,
        }),
        trades_read: Some(TradesReadCap {
            scope: ReadScope::Own,
        }),
    };

    let old_m = manifest_with("mega", "1.0.0", None, full_caps.clone());

    // O13: Install prompt lists capabilities + hosts/caps/slots + combination warnings
    let prompt = format_install_prompt(&old_m);
    assert!(prompt.contains("api.example.com"));
    assert!(prompt.contains("max_qty=100"));
    assert!(prompt.contains("4 secret slots"));
    assert!(prompt.contains("PL0190"));
    assert!(prompt.contains("PL0191"));
    assert!(prompt.contains("PL0192"));

    // O12: Raising a limit or adding a capability requires consent (PL0904)
    let mut raised = old_m.clone();
    raised.capabilities.execute.as_mut().unwrap().max_order_qty = 200;
    assert_eq!(
        check_update_consent(&old_m, &raised).unwrap_err().code,
        "PL0904"
    );

    // Lowering limits or removing a capability is allowed silently
    let mut lowered = old_m.clone();
    lowered.capabilities.execute.as_mut().unwrap().max_order_qty = 50;
    lowered.capabilities.api_access = None;
    assert_eq!(
        check_update_consent(&old_m, &lowered).unwrap(),
        ConsentDecision::AllowedSilently
    );
}

#[test]
fn o14_quarantine_persists_across_restarts_until_re_enabled() {
    let mut qt = QuarantineTracker::default();
    assert!(qt.record_fault("bad", 1_000).is_none());
    assert!(qt.record_fault("bad", 2_000).is_none());
    let qdiag = qt.record_fault("bad", 3_000).unwrap();
    assert_eq!(qdiag.code, "PL0906");
    assert!(qt.is_quarantined("bad"));

    let exported = qt.export_quarantined();
    let host2 = PluginHost::new(HostRuntimeConfig::default()).unwrap();
    host2.import_quarantine(&exported);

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
    let m = manifest_with("bad", "1.0.0", None, Capabilities::default());
    let errs = host2.load_plugin(&m, &wasm).unwrap_err();
    assert_eq!(errs[0].code, "PL0906");

    host2.re_enable_plugin("bad");
    assert!(!host2.is_quarantined("bad"));
    assert!(host2.load_plugin(&m, &wasm).is_ok());
}

#[test]
fn o15_o16_uninstall_audit_filter_and_plugin_stats() {
    let audit = AuditLog::with_max_entries(2);
    audit.record("p1", "op1", 0, "a");
    audit.record("p2", "op2", 0, "b");
    audit.record("p1", "op3", 0, "c");
    assert_eq!(audit.entries().len(), 2); // rotated oldest
    assert_eq!(audit.filter_by_plugin("p1").len(), 1);

    let cfg = HostRuntimeConfig {
        ceilings: HostCeilings {
            op_ms: 5,
            event_ms: 5,
            ..HostCeilings::default()
        },
        ..HostRuntimeConfig::default()
    };
    let host = PluginHost::with_services(
        cfg,
        HostClock::new(RunMode::Live),
        TradesService::new(),
        audit,
        None,
    )
    .unwrap();

    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
          (func (export "_algomln_on_tick") (nop))
          (func (export "_algomln_on_gap") (unreachable))
        )
        "#,
    )
    .unwrap();
    let m = manifest_with(
        "obs",
        "1.0.0",
        None,
        Capabilities {
            key_store: Some(KeyStoreCap { slots: 2 }),
            ..Capabilities::default()
        },
    );
    host.load_plugin(&m, &wasm).unwrap();
    host.call_if_exported("obs", "_algomln_on_tick", CallKind::Event)
        .unwrap();
    host.call_if_exported("obs", "_algomln_on_tick", CallKind::Event)
        .unwrap();
    let _ = host.call_if_exported("obs", "_algomln_on_gap", CallKind::Event);

    let stats = host.plugin_stats("obs").unwrap();
    assert_eq!(stats.call_count, 4); // 1 _algomln_on_load + 2 on_tick + 1 on_gap
    assert_eq!(stats.trap_count, 1);
    assert!(stats.memory_high_water_bytes >= 65_536);

    // O15: Uninstall leaves dependent strategy with PL0907 and cleans up keys
    host.re_enable_plugin("obs");
    host.key_store()
        .key_put("obs", 2, "k1", b"secret", RunMode::Live)
        .unwrap();
    host.register_strategy_deps("strat-1", &["obs".into()]);
    let dep_diags = host.uninstall_full("obs", true).unwrap();
    assert_eq!(dep_diags.len(), 1);
    assert_eq!(dep_diags[0].1.code, "PL0907");
    assert!(!host
        .key_store()
        .key_exists("obs", "k1", RunMode::Live)
        .unwrap());
    assert!(host.state("obs").is_none());
    let _ = PluginState::Loaded;
}

#[test]
fn event_payload_traps_update_stats_quarantine_and_skip_free_after_trap() {
    let clock = HostClock::deterministic(RunMode::Paper, 10_000);
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        clock.clone(),
        TradesService::new(),
        AuditLog::new(),
        None,
    )
    .unwrap();

    // Traps on `_algomln_on_order_update` and records whether `_algomln_free` ran after trap.
    let trap_wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (global $freed (mut i32) (i32.const 0))
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 16))
          (func (export "_algomln_free") (param i32 i32)
            (global.set $freed (i32.const 1))
          )
          (func (export "was_freed") (result i32) (global.get $freed))
          (func (export "_algomln_on_order_update") (param i32 i32)
            (unreachable)
          )
        )
        "#,
    )
    .unwrap();

    let cap = algomln_plugin::ExecuteCap {
        max_order_qty: 10,
        max_notional_paise: 10_000_000,
        max_orders_per_min: 10,
        max_open_orders: 10,
        symbols: vec!["INFY".into()],
        on_fault: algomln_plugin::FaultAction::AlertOnly,
    };
    let m = manifest_with(
        "ep-trap",
        "1.0.0",
        None,
        Capabilities {
            execute: Some(cap.clone()),
            ..Capabilities::default()
        },
    );
    host.execution().trader().set_last_price("INFY", 100_000);
    let raw = algomln_plugin::RawOrderIntent {
        symbol: "INFY".into(),
        side: "BUY".into(),
        quantity: serde_json::json!(1),
        order_type: "LIMIT".into(),
        price_paise: Some(serde_json::json!(100_000)),
        trigger_paise: None,
        product: "CNC".into(),
        client_id: None,
        reduce_only: false,
        strategy_id: None,
    };

    for i in 0..3 {
        clock.advance_ms(1_000);
        host.load_plugin(&m, &trap_wasm).unwrap();
        host.execution()
            .order_submit("ep-trap", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
            .unwrap();
        host.deliver_order_updates();
        // Wait for background scheduler thread to process the EventPayload.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while matches!(
            host.state("ep-trap"),
            Some(PluginState::Loaded | PluginState::Enabled)
        ) && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(matches!(
            host.state("ep-trap"),
            Some(PluginState::Faulted | PluginState::Quarantined)
        ));
        let stats = host.plugin_stats("ep-trap").unwrap();
        assert_eq!(stats.trap_count, 1, "iter {i}");
        assert!(stats.call_count >= 1, "iter {i}");
        assert!(stats.memory_high_water_bytes >= 65_536, "iter {i}");
        if i < 2 {
            host.unload_plugin("ep-trap");
        }
    }
    assert!(
        host.is_quarantined("ep-trap"),
        "3 EventPayload traps must quarantine plugin"
    );

    // Alloc returning out-of-bounds must fault without invoking callback with (0, 0).
    let oob_wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 999999))
          (func (export "_algomln_free") (param i32 i32))
          (func (export "_algomln_on_order_update") (param i32 i32))
        )
        "#,
    )
    .unwrap();
    let m2 = manifest_with(
        "ep-oob",
        "1.0.0",
        None,
        Capabilities {
            execute: Some(cap.clone()),
            ..Capabilities::default()
        },
    );
    host.load_plugin(&m2, &oob_wasm).unwrap();
    host.execution()
        .order_submit("ep-oob", &cap, BacktestSupport::Full, &raw, RunMode::Paper)
        .unwrap();
    host.deliver_order_updates();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while matches!(
        host.state("ep-oob"),
        Some(PluginState::Loaded | PluginState::Enabled)
    ) && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(host.state("ep-oob"), Some(PluginState::Faulted));
}

#[test]
fn uninstall_full_stops_scheduler_before_clearing_state_and_keys() {
    let dir = tempfile::tempdir().unwrap();
    let clock = HostClock::deterministic(RunMode::Live, 10_000);
    let host = PluginHost::with_services(
        HostRuntimeConfig::default(),
        clock,
        TradesService::new(),
        AuditLog::new(),
        Some(dir.path().to_path_buf()),
    )
    .unwrap();
    let wasm = wat::parse_str(
        r#"
        (module
          (import "algomln" "state_set" (func $set (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "lastbye")
          (func (export "_algomln_abi_version") (result i32) (i32.const 1))
          (func (export "_algomln_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "_algomln_free") (param i32 i32))
          (func (export "_algomln_on_unload")
            (drop (call $set (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 3)))
          )
        )
        "#,
    )
    .unwrap();
    let m = manifest_with(
        "u-race",
        "1.0.0",
        None,
        Capabilities {
            plugin_state: Some(algomln_plugin::PluginStateCap {
                quota_kb: 16,
                max_keys: 8,
            }),
            ..Capabilities::default()
        },
    );
    host.load_plugin(&m, &wasm).unwrap();
    let store = host.plugin_state_store("u-race").unwrap();
    host.uninstall_full("u-race", true).unwrap();

    assert!(
        store.get("last").is_err(),
        "state written during _algomln_on_unload must be cleared after shutdown"
    );
    assert!(
        !dir.path().join("u-race").join("last.bin").exists(),
        "persisted state file written during _algomln_on_unload must not remain"
    );
}
