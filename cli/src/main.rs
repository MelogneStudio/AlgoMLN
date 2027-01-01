use algomln::sim::{self, DateRange, FeeModel, FileSource, GapPolicy, RunConfig, Timeframe};
mod chart_cli;
mod data_cli;
mod index_cli;
use chrono::{FixedOffset, NaiveDate, TimeZone};
use std::{collections::BTreeMap, env, path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
fn run_cli() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let command = args.next().ok_or("usage: algomln run|data|index|chart|view ...")?;
    if command == "--help" || command == "-h" {
        println!("algomln run <strategy> [--data DIR] [--tf 1m] [--from DATE] [--to DATE] [--update --master CSV] [--allow-gaps] [--allow-unresolved] [--replay FILE] [--live] [--record FILE] [--mode ticker|quote] [--exec dry|sandbox|live] [--show]\nalgomln data <update|status|verify|import|bulk> [options]\nalgomln index <list|show|refresh> [options]\nalgomln chart [RUN_DIR] [--data DIR] [--symbol SYM] [--source trades|fills] [--out DIR] [--chartmelogne PATH] [--screenshot FILE] [--no-launch]\nalgomln view [RUN_DIR] [--data DIR]");
        return Ok(());
    }
    if command == "data" {
        return data_cli::main_entry(args.collect());
    }
    if command == "index" {
        return index_cli::main_entry(args.collect());
    }
    if command == "chart" {
        return chart_cli::main_entry(args.collect());
    }
    if command == "view" {
        return view_entry(args.collect());
    }
    if command != "run" {
        return Err(
            "usage: algomln run <file.algomln> ... | algomln data <update|status|verify|import|bulk> | algomln index <list|show|refresh> | algomln chart [RUN_DIR] ... | algomln view [RUN_DIR]"
                .into(),
        );
    }
    let strategy = PathBuf::from(args.next().ok_or("missing strategy file")?);
    let mut opts = BTreeMap::new();
    while let Some(k) = args.next() {
        if !k.starts_with("--") {
            return Err(format!("unexpected argument {k}").into());
        }
        if matches!(
            k.as_str(),
            "--skip-bad"
                | "--debug-invariants"
                | "--update"
                | "--allow-gaps"
                | "--timings"
                | "--live"
                | "--allow-unresolved"
                | "--show"
        ) {
            opts.insert(k, "true".into());
            continue;
        }
        if ![
            "--data",
            "--master",
            "--reference",
            "--tf",
            "--symbols",
            "--from",
            "--to",
            "--cash",
            "--warmup-bars",
            "--latency",
            "--slippage-bps",
            "--fee-bps",
            "--partial-fills",
            "--gap-policy",
            "--csv-tz",
            "--out",
            "--replay",
            "--record",
            "--mode",
            "--exec",
        ]
        .contains(&k.as_str())
        {
            return Err(format!("unknown option {k}").into());
        }
        opts.insert(
            k.clone(),
            args.next()
                .ok_or_else(|| format!("missing value for {k}"))?,
        );
    }
    let data = PathBuf::from(opts.get("--data").map(String::as_str).unwrap_or("data"));
    let exec_mode_str = opts.get("--exec").map(String::as_str).unwrap_or("dry");
    let exec_mode: dhan_api::exec::ExecutionMode = exec_mode_str.parse()?;
    validate_exec_mode(exec_mode)?;
    println!("execution mode (start): {exec_mode}");
    let tf = Timeframe::parse(opts.get("--tf").map(String::as_str).unwrap_or("1m"))
        .ok_or("invalid --tf")?;
    let date = |key: &str| -> Result<Option<i64>, Box<dyn std::error::Error>> {
        let Some(s) = opts.get(key) else {
            return Ok(None);
        };
        let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")?;
        let dt = d.and_hms_opt(0, 0, 0).unwrap();
        Ok(Some(
            FixedOffset::east_opt(19800)
                .unwrap()
                .from_local_datetime(&dt)
                .single()
                .unwrap()
                .timestamp(),
        ))
    };
    let code = std::fs::read_to_string(&strategy)?;
    let program = algomln::compile(&code).map_err(|e| format!("strategy compile failed: {e}"))?;
    let to = date("--to")?.map(|t| t.saturating_add(86_399));
    let from = date("--from")?;
    validate_date_range(from, to)?;
    let range = DateRange {
        from,
        to,
    };
    let db_path = data.join("catalog.sqlite");
    if opts.contains_key("--update") {
        let master = opts
            .get("--master")
            .ok_or("--update requires --master <api-scrip-master-detailed.csv>")?;
        let rows = dhan_api::parse_scrip_master(std::fs::File::open(master)?)?;
        let fno_count = rows.iter().filter(|r| r.is_fno).count();
        println!(
            "scrip master: {} equities ({} F&O-eligible)",
            rows.len(),
            fno_count
        );
        let mut cat = algomln_data::Catalog::open(&db_path)?;
        cat.refresh_instruments(&rows, chrono::Utc::now().timestamp())?;
    }

    let trade_in = match opts.get("--symbols") {
        Some(s) => algomln::ast::TradeIn::Symbols(
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        None => program.strategy().trade_in.clone(),
    };

    let allow_unresolved = opts.contains_key("--allow-unresolved");
    let indices_cache = index_cli::indices_cache_dir(opts.get("--data").map(std::path::Path::new));
    let registry = algomln_data::IndexRegistry::load_with_cache_dir(Some(indices_cache));
    let resolver = algomln_data::TradeInResolver::new(&registry);

    let legacy_csv_mode = !opts.contains_key("--update")
        && !opts.contains_key("--replay")
        && !opts.contains_key("--live")
        && (opts.contains_key("--csv-tz") || opts.contains_key("--skip-bad"));

    let (symbols, resolution_report) = if legacy_csv_mode {
        resolve_symbols_for_legacy_csv(&trade_in, &registry, allow_unresolved)
            .map_err(|e| format!("{e}"))?
    } else {
        let cat = if opts.contains_key("--update") {
            algomln_data::Catalog::open(&db_path)?
        } else {
            algomln_data::Catalog::open_read_only(&db_path)?
        };
        let (resolved_instruments, report) = resolver
            .resolve_catalog(&trade_in, &cat, allow_unresolved)
            .map_err(|e| format!("{e}"))?;
        let syms = resolved_instruments.into_iter().map(|s| s.symbol).collect();
        (syms, report)
    };

    for idx_rep in &resolution_report.indices {
        let skipped_str = if idx_rep.unresolved_symbols.is_empty() {
            String::new()
        } else {
            format!(" (skipped: {})", idx_rep.unresolved_symbols.join(", "))
        };
        println!(
            "index {}: as_of {}, {} constituents, {} resolved{}",
            idx_rep.alias,
            idx_rep.as_of,
            idx_rep.constituent_count,
            idx_rep.resolved_count,
            skipped_str
        );
    }
    let warmup_bars = opts
        .get("--warmup-bars")
        .map_or(Ok(program.warmup_bars()), |s| {
            s.parse().map_err(|e| format!("invalid --warmup-bars: {e}"))
        })?;
    let mut catalog = algomln_data::CatalogSource::new(
        algomln_data::Store::new(&data),
        data.join("catalog.sqlite"),
    );
    catalog.warmup_bars = warmup_bars;
    catalog.allow_gaps = opts.contains_key("--allow-gaps");

    if opts.contains_key("--update") {
        let db = data.join("catalog.sqlite");
        let cat = algomln_data::Catalog::open(&db)?;
        let to_d = opts
            .get("--to")
            .map(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d"))
            .transpose()?
            .unwrap_or_else(|| chrono::Utc::now().with_timezone(&chrono_tz::Asia::Kolkata).date_naive());
        let from_d = opts
            .get("--from")
            .map(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d"))
            .transpose()?
            .unwrap_or(to_d - chrono::Days::new(365 * 5));
        if from_d > to_d {
            return Err("from date cannot be after to date".into());
        }

        let data_tf = algomln_data::Tf::parse(tf.as_str()).unwrap();
        let mut symbols_with_gaps = Vec::new();
        for symbol in &symbols {
            let gaps = catalog.gaps(symbol, data_tf, from_d, to_d);
            if !gaps.is_empty() {
                symbols_with_gaps.push((symbol, gaps));
            }
        }

        if !symbols_with_gaps.is_empty() {
            let base =
                std::env::var("DHAN_API_BASE").unwrap_or_else(|_| "https://api.dhan.co/v2".into());
            let token = std::sync::Arc::new(dhan_api::KeychainEnvTokenProvider::default());
            let reference_id = cat
                .resolve(
                    opts.get("--reference")
                        .map(String::as_str)
                        .unwrap_or("RELIANCE"),
                )
                .map(|x| x.0)
                .ok();
            if let Some(reference_id) = reference_id.as_deref() {
                if !symbols
                    .iter()
                    .any(|s| cat.resolve(s).is_ok_and(|(id, _)| id == reference_id))
                {
                    let instrument = cat.instrument(reference_id)?;
                    algomln_data::Updater {
                        client: Box::new(dhan_api::DhanClient::with_base(token.clone(), &base)?),
                        catalog: algomln_data::Catalog::open(&db)?,
                        store: algomln_data::Store::new(&data),
                        max_retries: 3,
                        margin_seconds: 30,
                        reference_symbol_id: Some(reference_id.to_owned()),
                        budget_cap: algomln_data::DEFAULT_BUDGET_CAP,
                    }
                    .update(
                        reference_id,
                        data_tf,
                        &instrument,
                        from_d,
                        to_d,
                    )?;
                }
            }
            for (symbol, gaps) in symbols_with_gaps {
                let (id, _) = cat.resolve(symbol)?;
                let instrument = cat.instrument(&id)?;
                let mut updater = algomln_data::Updater {
                    client: Box::new(dhan_api::DhanClient::with_base(token.clone(), &base)?),
                    catalog: algomln_data::Catalog::open(&db)?,
                    store: algomln_data::Store::new(&data),
                    max_retries: 3,
                    margin_seconds: 30,
                    reference_symbol_id: reference_id.clone(),
                    budget_cap: algomln_data::DEFAULT_BUDGET_CAP,
                };
                for (gap_from, gap_to) in gaps {
                    updater.update(&id, data_tf, &instrument, gap_from, gap_to)?;
                }
            }
        }
    }
    let mut legacy = FileSource::new(data.clone());
    legacy.csv_tz = opts.get("--csv-tz").cloned();
    legacy.skip_bad = opts.contains_key("--skip-bad");

    let live_source_holder;
    let src: &dyn algomln::sim::CandleSource = if let Some(replay_path) = opts.get("--replay") {
        let replay = dhan_api::feed::ReplaySource::from_file(replay_path)?;
        let db = data.join("catalog.sqlite");
        let (sym_map, _) = build_live_symbols_info(&db, &symbols)?;
        let mut cat_src = algomln_data::CatalogSource::new(
            algomln_data::Store::new(&data),
            data.join("catalog.sqlite"),
        );
        cat_src.warmup_bars = warmup_bars;
        cat_src.allow_gaps = opts.contains_key("--allow-gaps");
        live_source_holder = Some(
            algomln_data::LiveCandleSource::new(Box::new(replay), sym_map).with_catalog(cat_src),
        );
        live_source_holder.as_ref().unwrap()
    } else if opts.contains_key("--live") {
        let token = std::env::var("DHAN_ACCESS_TOKEN")
            .map_err(|_| "missing DHAN_ACCESS_TOKEN for live feed")?;
        let db = data.join("catalog.sqlite");
        let (sym_map, instruments) = build_live_symbols_info(&db, &symbols)?;
        let mode = match opts.get("--mode").map(String::as_str).unwrap_or("ticker") {
            "ticker" => dhan_api::feed::RequestCode::Ticker,
            "quote" => dhan_api::feed::RequestCode::Quote,
            other => return Err(format!("invalid --mode '{other}': expected 'ticker' or 'quote'").into()),
        };
        let mut feed_cfg = dhan_api::feed::FeedConfig::new(token, instruments)
            .with_request_code(mode);
        if let Some(rec) = opts.get("--record") {
            feed_cfg = feed_cfg.with_record_path(rec);
        }
        let live = dhan_api::feed::LiveSource::connect(feed_cfg)?;
        let mut cat_src = algomln_data::CatalogSource::new(
            algomln_data::Store::new(&data),
            data.join("catalog.sqlite"),
        );
        cat_src.warmup_bars = warmup_bars;
        cat_src.allow_gaps = opts.contains_key("--allow-gaps");
        live_source_holder = Some(
            algomln_data::LiveCandleSource::new(Box::new(live), sym_map).with_catalog(cat_src),
        );
        live_source_holder.as_ref().unwrap()
    } else if opts.contains_key("--csv-tz") || opts.contains_key("--skip-bad") {
        &legacy
    } else {
        &catalog
    };
    let number = |key: &str, default: f64| {
        opts.get(key).map_or(Ok(default), |s| {
            s.parse().map_err(|e| format!("invalid {key}: {e}"))
        })
    };
    let fee = FeeModel {
        bps: number("--fee-bps", 0.0)?,
        flat_per_order: 0.0,
        min_per_order: 0.0,
    };
    if fee.bps < 0.0 || !fee.bps.is_finite() {
        return Err("--fee-bps must be finite and non-negative".into());
    }
    let partial = opts
        .get("--partial-fills")
        .map(|s| s.parse::<f64>())
        .transpose()?;
    if partial.is_some_and(|p| !p.is_finite() || p <= 0.0 || p > 100.0) {
        return Err("--partial-fills must be in (0, 100]".into());
    }
    let latency = opts.get("--latency").map_or(Ok(1), |s| {
        s.parse::<u64>()
            .map_err(|e| format!("invalid --latency: {e}"))
    })?;
    if latency == 0 {
        return Err("--latency must be at least 1 candle".into());
    }
    let slip = number("--slippage-bps", 0.0)?;
    if !slip.is_finite() || !(0.0..10000.0).contains(&slip) {
        return Err("--slippage-bps must be in [0, 10000)".into());
    }
    let initial_cash = number("--cash", 100_000.0)?;
    validate_initial_cash(initial_cash)?;
    let config = RunConfig {
        timeframe: tf,
        range,
        initial_cash,
        warmup_bars: opts
            .get("--warmup-bars")
            .map_or(Ok(program.warmup_bars()), |s| {
                s.parse().map_err(|e| format!("invalid --warmup-bars: {e}"))
            })?,
        latency,
        slippage_bps: slip,
        fee_model: fee,
        partial_fills_pct: partial,
        gap_policy: match opts
            .get("--gap-policy")
            .map(String::as_str)
            .unwrap_or("none")
        {
            "none" => GapPolicy::None,
            "fill" => GapPolicy::FillFlatInSession,
            x => return Err(format!("invalid --gap-policy {x:?}").into()),
        },
        debug_invariants: opts.contains_key("--debug-invariants"),
    };
    let fp_start = src.fingerprint(&symbols, config.timeframe, config.range);
    let run_fp_start = algomln_data::format_run_fingerprint(&fp_start, &resolution_report);
    println!("dataset fingerprint: {run_fp_start}");
    if !legacy_csv_mode {
        if let Ok(info) = catalog.resolved_info(&symbols, config.timeframe, config.range) {
            let from_str = info
                .resolved_from
                .map(|t| {
                    chrono::DateTime::from_timestamp(t, 0)
                        .map(|dt| dt.to_rfc3339())
                        .unwrap_or_else(|| t.to_string())
                })
                .unwrap_or_else(|| "none".into());
            let to_str = info
                .resolved_to
                .map(|t| {
                    chrono::DateTime::from_timestamp(t, 0)
                        .map(|dt| dt.to_rfc3339())
                        .unwrap_or_else(|| t.to_string())
                })
                .unwrap_or_else(|| "none".into());
            let warmup_str = info
                .warmup_start
                .map(|d| d.to_string())
                .unwrap_or_else(|| "none".into());
            println!("resolved range: {from_str} ..= {to_str}");
            println!("warmup start: {warmup_str}");
            println!(
                "symbols: total={}, F&O={}, non-F&O={}",
                symbols.len(),
                info.fno_count,
                info.non_fno_count
            );
        }
    }
    let tf = config.timeframe;
    let range = config.range;
    let mut result = sim::run(&program, src, config, Some(symbols.clone()))?;
    let fp_end = src.fingerprint(&symbols, tf, range);
    let run_fp_end = algomln_data::format_run_fingerprint(&fp_end, &resolution_report);
    println!("dataset fingerprint (end): {run_fp_end}");
    if fp_start != fp_end {
        eprintln!("WARNING: dataset fingerprint changed mid-run! (data update detected)");
        if let Some(obj) = result.manifest.as_object_mut() {
            obj.insert("fingerprint_changed".into(), serde_json::Value::Bool(true));
        }
    }
    if let Some(obj) = result.manifest.as_object_mut() {
        obj.insert("run_fingerprint".into(), serde_json::Value::String(run_fp_start));
        obj.insert("resolved_symbols".into(), serde_json::to_value(&symbols)?);
        if !resolution_report.indices.is_empty() {
            obj.insert("indices".into(), serde_json::to_value(&resolution_report.indices)?);
        }
        obj.insert("execution_mode".into(), serde_json::Value::String(exec_mode.to_string()));
    }
    println!("execution mode (end): {exec_mode}");
    let out_start = std::time::Instant::now();
    let out_dir = opts
        .get("--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("run-output"));
    sim::write_results(&out_dir, &result)?;
    let out_time = out_start.elapsed();
    if opts.contains_key("--timings") {
        println!("timings:");
        println!("  load/merge:        {:?}", result.timings.load_merge);
        println!("  engine+indicators: {:?}", result.timings.engine_indicators);
        println!("  trader:            {:?}", result.timings.trader);
        println!("  output writing:    {:?}", out_time);
    }
    if opts.contains_key("--show") {
        launch_viewer(&out_dir, &data)?;
    }
    Ok(())
}

fn view_entry(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("usage: algomln view [RUN_DIR] [--data DIR]");
        return Ok(());
    }
    let mut run_dir: Option<PathBuf> = None;
    let mut data_dir = PathBuf::from("data");
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") {
            if run_dir.is_none() {
                run_dir = Some(PathBuf::from(arg));
                continue;
            }
            return Err(format!("unexpected argument {arg}").into());
        }
        if arg == "--data" {
            data_dir = PathBuf::from(it.next().ok_or("missing value for --data")?);
        } else {
            return Err(format!("unknown option {arg}").into());
        }
    }
    let run_dir = run_dir.unwrap_or_else(|| PathBuf::from("run-output"));
    launch_viewer(&run_dir, &data_dir)
}

#[cfg(feature = "viewer")]
fn launch_viewer(
    run_dir: &std::path::Path,
    data_dir: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    algomln_viewer::ui_app::run_viewer_window(run_dir, data_dir)?;
    Ok(())
}

#[cfg(not(feature = "viewer"))]
fn launch_viewer(
    _run_dir: &std::path::Path,
    _data_dir: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    Err(
        "viewer UI is not enabled in this build; rebuild or run with `--features viewer` (e.g. `cargo run -p algomln-cli --features viewer -- view run-output`)"
            .into(),
    )
}

fn build_live_symbols_info(
    db: &std::path::Path,
    symbols: &[String],
) -> Result<
    (
        std::collections::HashMap<String, (i32, bool)>,
        Vec<dhan_api::feed::InstrumentSubscription>,
    ),
    Box<dyn std::error::Error>,
> {
    let cat = algomln_data::Catalog::open_read_only(db)
        .map_err(|e| format!("failed to open catalog {}: {e}", db.display()))?;
    let mut sym_map = std::collections::HashMap::with_capacity(symbols.len());
    let mut instruments = Vec::with_capacity(symbols.len());
    for sym in symbols {
        let inst = cat
            .resolve_full(sym)
            .map_err(|e| format!("failed to resolve symbol '{sym}' in catalog: {e}"))?;
        let id: i32 = inst.security_id.parse().map_err(|e| {
            format!(
                "invalid numeric security_id '{}' for symbol '{sym}': {e}",
                inst.security_id
            )
        })?;
        sym_map.insert(sym.clone(), (id, inst.is_fno));
        instruments.push(dhan_api::feed::InstrumentSubscription::nse_eq(
            &inst.security_id,
        ));
    }
    Ok((sym_map, instruments))
}

fn resolve_symbols_for_legacy_csv(
    trade_in: &algomln::ast::TradeIn,
    registry: &algomln_data::IndexRegistry,
    allow_unresolved: bool,
) -> Result<(Vec<String>, algomln_data::ResolutionReport), String> {
    match trade_in {
        algomln::ast::TradeIn::Symbols(raw) => {
            let mut set = std::collections::BTreeSet::new();
            for s in raw {
                let t = s.trim();
                if !t.is_empty() {
                    set.insert(t.to_ascii_uppercase());
                }
            }
            let syms: Vec<String> = set.into_iter().collect();
            let report = algomln_data::ResolutionReport {
                indices: Vec::new(),
                total_resolved: syms.len(),
                allow_unresolved,
            };
            Ok((syms, report))
        }
        algomln::ast::TradeIn::Index(index_name) => {
            let alias = algomln_data::IndexAlias::from_keyword(index_name)
                .ok_or_else(|| format!("[{}] unknown index '{index_name}'", algomln_data::ERR_UNKNOWN_INDEX))?;
            let entry = registry
                .get_entry(alias)
                .ok_or_else(|| format!("[{}] unknown index '{index_name}'", algomln_data::ERR_UNKNOWN_INDEX))?;
            let mut set = std::collections::BTreeSet::new();
            for s in &entry.symbols {
                let t = s.trim();
                if !t.is_empty() {
                    set.insert(t.to_ascii_uppercase());
                }
            }
            let syms: Vec<String> = set.into_iter().collect();
            let report = algomln_data::ResolutionReport {
                indices: vec![algomln_data::IndexResolutionReport {
                    alias: alias.dsl_keyword().to_string(),
                    display_name: alias.display_name().to_string(),
                    as_of: entry.as_of,
                    constituent_count: entry.symbols.len(),
                    resolved_count: syms.len(),
                    unresolved_symbols: Vec::new(),
                }],
                total_resolved: syms.len(),
                allow_unresolved,
            };
            Ok((syms, report))
        }
    }
}

fn validate_initial_cash(cash: f64) -> Result<(), String> {
    if !cash.is_finite() || cash <= 0.0 {
        return Err("--cash must be finite and greater than 0".into());
    }
    Ok(())
}

fn validate_exec_mode(exec_mode: dhan_api::exec::ExecutionMode) -> Result<(), String> {
    if exec_mode != dhan_api::exec::ExecutionMode::Dry {
        return Err(format!(
            "execution mode '{exec_mode}' is not yet wired into `algomln run`; only 'dry' simulation is supported"
        ));
    }
    Ok(())
}

fn validate_date_range(from: Option<i64>, to: Option<i64>) -> Result<(), String> {
    if let (Some(f), Some(t)) = (from, to) {
        if f > t {
            return Err("from date cannot be after to date".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inverted_date_range_is_rejected() {
        // from: 2024-05-10 00:00:00 IST (ts: 1715281200)
        // to:   2024-05-01 23:59:59 IST (ts: 1714589999)
        let from = Some(1715281200);
        let to = Some(1714589999);
        let res = validate_date_range(from, to);
        assert!(res.is_err());
        assert_eq!(res.unwrap_err(), "from date cannot be after to date");
    }

    #[test]
    fn test_valid_date_range_is_accepted() {
        let from = Some(1714500000);
        let to = Some(1715281200);
        assert!(validate_date_range(from, to).is_ok());
        assert!(validate_date_range(None, to).is_ok());
        assert!(validate_date_range(from, None).is_ok());
        assert!(validate_date_range(None, None).is_ok());
    }

    #[test]
    fn test_exec_mode_parsing() {
        use dhan_api::exec::ExecutionMode;
        assert_eq!("dry".parse::<ExecutionMode>().unwrap(), ExecutionMode::Dry);
        assert_eq!("sandbox".parse::<ExecutionMode>().unwrap(), ExecutionMode::Sandbox);
        assert_eq!("live".parse::<ExecutionMode>().unwrap(), ExecutionMode::Live);
        assert!("invalid".parse::<ExecutionMode>().is_err());
    }

    #[test]
    fn test_non_dry_exec_mode_is_rejected() {
        use dhan_api::exec::ExecutionMode;
        assert!(validate_exec_mode(ExecutionMode::Dry).is_ok());
        let sandbox_err = validate_exec_mode(ExecutionMode::Sandbox).unwrap_err();
        assert!(sandbox_err.contains("not yet wired") || sandbox_err.contains("unsupported"));
        let live_err = validate_exec_mode(ExecutionMode::Live).unwrap_err();
        assert!(live_err.contains("not yet wired") || live_err.contains("unsupported"));
    }

    #[test]
    fn test_build_live_symbols_info_uses_actual_is_fno_and_propagates_errors() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_cli_live_info_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let mut cat = algomln_data::Catalog::open(&db).unwrap();
        let scrips = vec![
            dhan_api::Scrip {
                security_id: "100".into(),
                symbol: "FNO_SYM".into(),
                lot_size: 1,
                tick_size_paise: 5,
                instrument: "EQUITY".into(),
                is_fno: true,
            },
            dhan_api::Scrip {
                security_id: "200".into(),
                symbol: "CASH_SYM".into(),
                lot_size: 1,
                tick_size_paise: 5,
                instrument: "EQUITY".into(),
                is_fno: false,
            },
            dhan_api::Scrip {
                security_id: "NOT_A_NUM".into(),
                symbol: "BAD_ID".into(),
                lot_size: 1,
                tick_size_paise: 5,
                instrument: "EQUITY".into(),
                is_fno: false,
            },
        ];
        cat.refresh_instruments(&scrips, 0).unwrap();
        drop(cat);

        let (map, subs) =
            build_live_symbols_info(&db, &["FNO_SYM".into(), "CASH_SYM".into()]).unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(map.get("FNO_SYM"), Some(&(100, true)));
        assert_eq!(map.get("CASH_SYM"), Some(&(200, false)));

        assert!(build_live_symbols_info(&db, &["MISSING".into()]).is_err());
        assert!(build_live_symbols_info(&db, &["BAD_ID".into()]).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_validate_initial_cash_rejects_non_positive_and_non_finite() {
        assert!(validate_initial_cash(100_000.0).is_ok());
        assert!(validate_initial_cash(0.01).is_ok());
        assert!(validate_initial_cash(0.0).is_err());
        assert!(validate_initial_cash(-100.0).is_err());
        assert!(validate_initial_cash(f64::NAN).is_err());
        assert!(validate_initial_cash(f64::INFINITY).is_err());
        assert!(validate_initial_cash(f64::NEG_INFINITY).is_err());
    }

    #[test]
    fn test_resolve_symbols_for_legacy_csv_needs_no_catalog() {
        let registry = algomln_data::IndexRegistry::load_with_cache_dir(None);
        let trade_in_syms = algomln::ast::TradeIn::Symbols(vec![
            " reliance ".into(),
            "TCS".into(),
            "RELIANCE".into(),
            "".into(),
        ]);
        let (syms, report) =
            resolve_symbols_for_legacy_csv(&trade_in_syms, &registry, false).unwrap();
        assert_eq!(syms, vec!["RELIANCE", "TCS"]);
        assert_eq!(report.total_resolved, 2);
        assert!(report.indices.is_empty());

        let trade_in_idx = algomln::ast::TradeIn::Index("NIFTY_BANK".into());
        let (idx_syms, idx_report) =
            resolve_symbols_for_legacy_csv(&trade_in_idx, &registry, false).unwrap();
        assert!(!idx_syms.is_empty());
        assert_eq!(idx_report.indices.len(), 1);
        assert_eq!(idx_report.indices[0].alias, "NIFTY_BANK");

        let bad_idx = algomln::ast::TradeIn::Index("NO_SUCH_INDEX".into());
        assert!(resolve_symbols_for_legacy_csv(&bad_idx, &registry, false).is_err());
    }
}
