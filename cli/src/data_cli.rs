use algomln_data::{
    Bar, BulkConfig, BulkDownloader, Catalog, Store, Tf, Updater, DEFAULT_BUDGET_CAP,
};
use chrono::{Datelike, NaiveDate, Utc};
use chrono_tz::Asia::Kolkata;
use dhan_api::{DhanClient, KeychainEnvTokenProvider};
use std::{
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
};

fn parse_data_opts(
    sub: &str,
    rest: &[String],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let (bool_flags, value_flags): (&[&str], &[&str]) = match sub {
        "status" | "verify" => (&[], &["--data"]),
        "update" => (
            &["--allow-unresolved"],
            &[
                "--data",
                "--master",
                "--index",
                "--strategy",
                "--symbols",
                "--tf",
                "--from",
                "--to",
                "--reference",
            ],
        ),
        "import" => (&[], &["--data", "--symbol", "--file", "--tf", "--csv-tz"]),
        "bulk" => (
            &["--dry-run", "--symbols-only", "--strict"],
            &[
                "--data",
                "--universe",
                "--master",
                "--tf",
                "--from",
                "--to",
                "--budget",
                "--symbols",
                "--reference",
                "--concurrency",
                "--listing-dates",
            ],
        ),
        _ => return Err(format!("unknown data command {sub}")),
    };
    let mut opts = std::collections::BTreeMap::new();
    let mut it = rest.iter();
    while let Some(k) = it.next() {
        if !k.starts_with("--") {
            return Err(format!("unexpected argument {k}"));
        }
        if bool_flags.contains(&k.as_str()) {
            opts.insert(k.clone(), "true".into());
            continue;
        }
        if value_flags.contains(&k.as_str()) {
            let val = it
                .next()
                .ok_or_else(|| format!("missing value for {k}"))?;
            opts.insert(k.clone(), val.clone());
            continue;
        }
        return Err(format!("unknown option {k} for data {sub}"));
    }
    Ok(opts)
}

pub fn main_entry(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let Some(sub) = args.first().cloned() else {
        return Err("usage: algomln data <status|verify|update|import|bulk> [options]".into());
    };
    let opts = parse_data_opts(&sub, &args[1..])?;
    let root = PathBuf::from(opts.get("--data").map(String::as_str).unwrap_or("data"));
    let db = root.join("catalog.sqlite");
    let dry_run = sub == "bulk" && opts.contains_key("--dry-run");
    let mut cat = if sub == "status" || dry_run {
        Catalog::open_read_only(&db)?
    } else {
        Catalog::open(&db)?
    };
    let store = Store::new(&root);
    match sub.as_str() {
        "status" => {
            println!("catalog: {}", db.display());
            let (total_eq, fno_eq) = cat.instrument_counts()?;
            println!("instruments: {total_eq} equities ({fno_eq} F&O-eligible)");
            for series in cat.status_rows()? {
                println!(
                    "{} {}: {} bars",
                    series.symbol, series.timeframe, series.bars
                );
                for range in series.coverage {
                    println!("  {}..{} {}", range.from, range.to, range.kind);
                }
            }
            for row in cat.quality_rows()? {
                println!(
                    "quality {} {} {} {}",
                    row.symbol, row.tf, row.date, row.kind
                );
            }
        }
        "verify" => {
            store.reconcile(&mut cat)?;
            println!("catalog reconciled")
        }
        "update" => {
            let master = opts
                .get("--master")
                .ok_or("data update requires --master <api-scrip-master-detailed.csv>")?;
            let parsed = dhan_api::parse_scrip_master_detailed(std::fs::File::open(master)?)?;
            let fno_count = parsed.universe.iter().filter(|r| r.is_fno).count();
            println!(
                "scrip master: {} equities ({} F&O-eligible)",
                parsed.universe.len(),
                fno_count
            );
            cat.refresh_instruments(&parsed.universe, Utc::now().timestamp())?;

            let allow_unresolved = opts.contains_key("--allow-unresolved");
            let indices_cache =
                crate::index_cli::indices_cache_dir(opts.get("--data").map(std::path::Path::new));
            let registry = algomln_data::IndexRegistry::load_with_cache_dir(Some(indices_cache));
            let resolver = algomln_data::TradeInResolver::new(&registry);

            let trade_in = if let Some(idx) = opts.get("--index") {
                algomln::ast::TradeIn::Index(idx.clone())
            } else if let Some(strat_path) = opts.get("--strategy") {
                let code = std::fs::read_to_string(strat_path)?;
                let prog = algomln::compile(&code)
                    .map_err(|e| format!("failed to compile strategy {strat_path}: {e}"))?;
                prog.strategy().trade_in.clone()
            } else if let Some(syms) = opts.get("--symbols") {
                if let Some(rest) = syms
                    .strip_prefix("INDEX ")
                    .or_else(|| syms.strip_prefix("index "))
                {
                    algomln::ast::TradeIn::Index(rest.trim().to_string())
                } else if let Some(idx) = algomln_data::IndexAlias::from_keyword(syms) {
                    algomln::ast::TradeIn::Index(idx.dsl_keyword().to_string())
                } else {
                    algomln::ast::TradeIn::Symbols(
                        syms.split(',')
                            .map(str::trim)
                            .filter(|x| !x.is_empty())
                            .map(str::to_owned)
                            .collect(),
                    )
                }
            } else {
                return Err(
                    "data update requires --symbols A,B or --index <alias> or --strategy <file>"
                        .into(),
                );
            };

            let (resolved_instruments, report) = resolver
                .resolve_catalog(&trade_in, &cat, allow_unresolved)
                .map_err(|e| format!("{e}"))?;

            for idx_rep in &report.indices {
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

            let symbols: Vec<String> = resolved_instruments.into_iter().map(|s| s.symbol).collect();
            let tf = Tf::parse(opts.get("--tf").map(String::as_str).unwrap_or("1m"))
                .ok_or("invalid timeframe")?;
            let to = opts
                .get("--to")
                .map(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d"))
                .transpose()?
                .unwrap_or_else(|| Utc::now().with_timezone(&Kolkata).date_naive());
            let from = opts
                .get("--from")
                .map(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d"))
                .transpose()?
                .unwrap_or(to - chrono::Days::new(365 * 5));
            if from > to {
                return Err("from date cannot be after to date".into());
            }
            let (client, base) = client()?;
            let mut did_work = false;
            for symbol in &symbols {
                let (id, _) = cat.resolve(symbol)?;
                let instrument = cat.instrument(&id)?;
                let reference_id = cat
                    .resolve(
                        opts.get("--reference")
                            .map(String::as_str)
                            .unwrap_or("RELIANCE"),
                    )
                    .map(|x| x.0)
                    .ok();
                let mut updater = Updater {
                    client: Box::new(client.clone_with_base(&base)?),
                    catalog: Catalog::open(&db)?,
                    store: Store::new(&root),
                    max_retries: 3,
                    margin_seconds: 30,
                    reference_symbol_id: reference_id,
                    budget_cap: algomln_data::DEFAULT_BUDGET_CAP,
                };
                did_work |= updater.update(&id, tf, &instrument, from, to)?;
            }
            if did_work {
                println!("updated {} for {} symbol(s)", tf.as_str(), symbols.len())
            } else {
                println!(
                    "already up to date: {} symbol(s) {}",
                    symbols.len(),
                    tf.as_str()
                )
            }
        }
        "import" => {
            let symbol = opts
                .get("--symbol")
                .ok_or("data import requires --symbol")?;
            let file = PathBuf::from(opts.get("--file").ok_or("data import requires --file")?);
            let tf = Tf::parse(opts.get("--tf").map(String::as_str).unwrap_or("1m"))
                .ok_or("invalid timeframe")?;
            let (id, _) = cat.resolve(symbol)?;
            let bars = import_file(&file, opts.get("--csv-tz").map(String::as_str))?;
            if bars.iter().any(|b| !algomln_data::validate_bar(b)) {
                return Err("import contains invalid bars".into());
            }
            let parts = store.write_partitions(&id, tf, &bars)?;
            let sid = cat.series_for_import(&id, tf)?;
            for part in &parts {
                cat.record_partition_with_bars(sid, &store, part, &bars)?;
            }
            println!("imported {} bars for {symbol}", bars.len())
        }
        "bulk" => {
            if opts
                .get("--universe")
                .map(String::as_str)
                .unwrap_or("nse-eq")
                != "nse-eq"
            {
                return Err("data bulk only supports --universe nse-eq".into());
            }
            let master = opts
                .get("--master")
                .ok_or("data bulk requires --master <api-scrip-master-detailed.csv>")?;
            let parsed = dhan_api::parse_scrip_master_detailed(std::fs::File::open(master)?)?;
            let fno_count = parsed.universe.iter().filter(|r| r.is_fno).count();
            println!(
                "scrip master: {} equities ({} F&O-eligible)",
                parsed.universe.len(),
                fno_count
            );
            if !dry_run {
                cat.refresh_instruments(&parsed.universe, Utc::now().timestamp())?;
            }
            let tfs = opts
                .get("--tf")
                .map(String::as_str)
                .unwrap_or("1d,1m")
                .split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(|x| Tf::parse(x).ok_or_else(|| format!("invalid timeframe {x}")))
                .collect::<Result<Vec<_>, _>>()?;
            if tfs.is_empty() {
                return Err("data bulk requires at least one --tf".into());
            }
            // 1d first for all symbols, then 1m (spec 4), regardless of input order.
            let mut tfs = tfs;
            tfs.sort_by_key(|t| if *t == Tf::D1 { 0 } else { 1 });
            let to = opts
                .get("--to")
                .map(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d"))
                .transpose()?
                .unwrap_or_else(last_completed_session);
            let from = opts
                .get("--from")
                .map(|x| NaiveDate::parse_from_str(x, "%Y-%m-%d"))
                .transpose()?
                .ok_or("data bulk requires --from <YYYY-MM-DD>")?;
            if from > to {
                return Err("from date cannot be after to date".into());
            }
            let budget_cap = opts
                .get("--budget")
                .map(|x| x.parse::<u64>())
                .transpose()
                .map_err(|e| format!("invalid --budget: {e}"))?
                .unwrap_or(DEFAULT_BUDGET_CAP);
            let symbols_only = opts.contains_key("--symbols-only");
            if symbols_only && !opts.contains_key("--symbols") {
                return Err("data bulk --symbols-only requires --symbols <file>".into());
            }
            let priority_symbols: Vec<String> = match opts.get("--symbols") {
                Some(path) => std::fs::read_to_string(path)?
                    .lines()
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_owned)
                    .collect(),
                None => Vec::new(),
            };
            if !priority_symbols.is_empty() {
                let wanted: std::collections::HashSet<String> = priority_symbols
                    .iter()
                    .map(|s| s.to_ascii_uppercase())
                    .collect();
                let extra: Vec<_> = parsed
                    .all_nse_equity
                    .iter()
                    .filter(|s| wanted.contains(&s.symbol))
                    .cloned()
                    .collect();
                if !dry_run && !extra.is_empty() {
                    cat.refresh_instruments(&extra, Utc::now().timestamp())?;
                }
            }
            let reference_symbol_id = cat
                .resolve(
                    opts.get("--reference")
                        .map(String::as_str)
                        .unwrap_or("RELIANCE"),
                )
                .map(|x| x.0)
                .ok();
            // Up to N symbols fetched in parallel (spec 6). Defaults to 4 to
            // overlap request latency; the shared limiter still spaces request
            // starts >=250 ms apart. `--concurrency 1` forces the serial path
            // (exact budget/auth accounting).
            let concurrency = opts
                .get("--concurrency")
                .map(|x| x.parse::<usize>())
                .transpose()
                .map_err(|e| format!("invalid --concurrency: {e}"))?
                .unwrap_or(4)
                .max(1);
            let today_date = Utc::now().with_timezone(&Kolkata).date_naive();
            let listing_cache = root.join("equity_l.csv");
            let listing_by_isin = algomln_data::load_listing_dates(
                &listing_cache,
                opts.get("--listing-dates").map(std::path::Path::new),
                today_date,
            )?;
            let listing_dates =
                algomln_data::join_listing_dates_by_isin(&parsed.isin_by_id, &listing_by_isin);

            let mut config = BulkConfig::new(from, to, tfs);
            config.budget_cap = budget_cap;
            config.priority_symbols = priority_symbols;
            config.symbols_only = symbols_only;
            config.reference_symbol_id = reference_symbol_id;
            config.concurrency = concurrency;
            config.strict = opts.contains_key("--strict");
            config.excluded_reasons = parsed.excluded_reasons;
            config.listing_dates = listing_dates;
            let db = db.clone();
            let root = root.clone();
            if dry_run {
                let noop_client = || {
                    struct DryRunApi;
                    impl algomln_data::HistoryApi for DryRunApi {
                        fn intraday(
                            &self,
                            _: &str,
                            _: &str,
                            _: &str,
                            _: NaiveDate,
                            _: NaiveDate,
                        ) -> Result<Vec<Bar>, algomln_data::DataError> {
                            Err(algomln_data::DataError::Invalid(
                                "network disabled in --dry-run".into(),
                            ))
                        }
                        fn daily(
                            &self,
                            _: &str,
                            _: &str,
                            _: NaiveDate,
                            _: NaiveDate,
                        ) -> Result<Vec<Bar>, algomln_data::DataError> {
                            Err(algomln_data::DataError::Invalid(
                                "network disabled in --dry-run".into(),
                            ))
                        }
                    }
                    Box::new(DryRunApi) as Box<dyn algomln_data::HistoryApi>
                };
                let bulk = BulkDownloader {
                    make_client: noop_client,
                    catalog_path: db,
                    store_root: root,
                    config,
                    stop: Arc::new(AtomicBool::new(false)),
                };
                let report = bulk.dry_run()?;
                let today = Utc::now().with_timezone(&Kolkata).date_naive().to_string();
                let remaining = cat.budget_used(&today)?;
                let budget_left = budget_cap.saturating_sub(remaining);
                println!(
                    "dry-run: {} symbols (clamped {})",
                    report.symbols_total, report.symbols_clamped
                );
                let mut total = 0usize;
                for (tf, n) in &report.planned {
                    let minutes = (*n as f64) / 4.0 / 60.0;
                    println!("  {tf}: {n} requests, est {minutes:.1} min at 4 req/s");
                    total += *n;
                }
                let fits = (total as u64) <= budget_left;
                println!(
                    "  total {total} requests; remaining budget today {budget_left}/{budget_cap}; fits today: {}",
                    if fits { "yes" } else { "no" }
                );
                return Ok(());
            }
            let (client, base) = client()?;
            // Validate client cloning eagerly so errors propagate cleanly before spawning workers.
            let _ = client.clone_with_base(&base)?;
            let make_client = move || match client.clone_with_base(&base) {
                Ok(c) => Box::new(c) as Box<dyn algomln_data::HistoryApi>,
                Err(e) => {
                    struct CloneErrApi(String);
                    impl algomln_data::HistoryApi for CloneErrApi {
                        fn intraday(
                            &self,
                            _: &str,
                            _: &str,
                            _: &str,
                            _: NaiveDate,
                            _: NaiveDate,
                        ) -> Result<Vec<Bar>, algomln_data::DataError> {
                            Err(algomln_data::DataError::Invalid(self.0.clone()))
                        }
                        fn daily(
                            &self,
                            _: &str,
                            _: &str,
                            _: NaiveDate,
                            _: NaiveDate,
                        ) -> Result<Vec<Bar>, algomln_data::DataError> {
                            Err(algomln_data::DataError::Invalid(self.0.clone()))
                        }
                    }
                    Box::new(CloneErrApi(format!("failed to clone Dhan client: {e}")))
                        as Box<dyn algomln_data::HistoryApi>
                }
            };
            let stop = Arc::new(AtomicBool::new(false));
            // Ctrl-C flips the shared stop flag (spec 7). The downloader checks
            // it between symbols, lets the in-flight request finish, and persists
            // budget + catalog before returning. The handler only sets the flag,
            // so repeated Ctrl-C is idempotent (no forced mid-write abort).
            {
                let stop = stop.clone();
                if let Err(e) = ctrlc::set_handler(move || {
                    eprintln!(
                        "\ninterrupt received; finishing the in-flight request and saving progress..."
                    );
                    stop.store(true, std::sync::atomic::Ordering::SeqCst);
                }) {
                    eprintln!("warning: could not install Ctrl-C handler: {e}");
                }
            }
            let bulk = BulkDownloader {
                make_client,
                catalog_path: db,
                store_root: root,
                config,
                stop,
            };
            let report = bulk.run(|p| {
                eprint!("\r{}", p.line());
            })?;
            eprintln!();
            let today = Utc::now().with_timezone(&Kolkata).date_naive().to_string();
            println!(
                "bulk finished: {}/{} symbols | clamped {} | bisected {} | failed {} (total failures {}) | requests used {} | budget {}/{}",
                report.symbols_completed,
                report.symbols_total,
                report.symbols_clamped,
                report.symbols_bisected,
                report.symbols_failed,
                report.failures,
                report.requests_used,
                cat.budget_used(&today)?,
                budget_cap,
            );
            let fp = cat.catalog_fingerprint()?;
            println!("catalog fingerprint: {fp}");
            let used = cat.budget_used(&today)?;
            bulk_exit_result(
                report.symbols_failed,
                report.interrupted,
                report.budget_reached,
                used,
                budget_cap,
            )?;
        }
        _ => return Err(format!("unknown data command {sub}").into()),
    }
    Ok(())
}
/// Last completed NSE session, excluding today (spec 2/10: today's session is
/// excluded until the daily-close settle time is verified). Weekends roll back
/// to Friday; exchange holidays are not modelled here.
fn last_completed_session() -> NaiveDate {
    let mut d = Utc::now().with_timezone(&Kolkata).date_naive() - chrono::Days::new(1);
    while matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
        d = d - chrono::Days::new(1);
    }
    d
}
fn client() -> Result<(DhanClient, String), Box<dyn std::error::Error>> {
    let base = std::env::var("DHAN_API_BASE").unwrap_or_else(|_| "https://api.dhan.co/v2".into());
    Ok((
        DhanClient::with_base(Arc::new(KeychainEnvTokenProvider::default()), &base)?,
        base,
    ))
}
fn import_file(
    path: &std::path::Path,
    tz: Option<&str>,
) -> Result<Vec<Bar>, Box<dyn std::error::Error>> {
    if path
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case("parquet"))
    {
        return Ok(algomln_data::read_partition(path)?);
    }
    let mut rdr = csv::Reader::from_path(path)?;
    let h = rdr.headers()?.clone();
    let idx = |n: &str| {
        h.iter()
            .position(|x| x.eq_ignore_ascii_case(n))
            .ok_or_else(|| format!("CSV missing {n}"))
    };
    let (ts, o, hi, lo, c, v) = (
        idx("ts")?,
        idx("open")?,
        idx("high")?,
        idx("low")?,
        idx("close")?,
        idx("volume")?,
    );
    let mut out = Vec::new();
    for row in rdr.records() {
        let r = row?;
        let raw = &r[ts];
        let stamp = if let Ok(i) = raw.parse::<i64>() {
            i
        } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
            dt.timestamp()
        } else {
            let naive = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S")?;
            let zone = tz.unwrap_or("Asia/Kolkata").parse::<chrono_tz::Tz>()?;
            naive
                .and_local_timezone(zone)
                .single()
                .ok_or("ambiguous local CSV timestamp")?
                .timestamp()
        };
        out.push(Bar {
            ts: stamp,
            open: r[o].parse()?,
            high: r[hi].parse()?,
            low: r[lo].parse()?,
            close: r[c].parse()?,
            volume: r[v].parse()?,
        });
    }
    Ok(out)
}

fn bulk_exit_result(
    symbols_failed: usize,
    interrupted: bool,
    budget_reached: bool,
    budget_used: u64,
    budget_cap: u64,
) -> Result<(), String> {
    if budget_reached {
        return Err(format!(
            "daily budget reached ({budget_used}/{budget_cap}); rerun tomorrow, progress is saved"
        ));
    }
    if interrupted {
        return Err("interrupted; progress is saved, rerun to continue".into());
    }
    if symbols_failed > 0 {
        return Err(format!(
            "bulk download finished with {symbols_failed} failed symbol(s)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_last_completed_session_is_trading_day() {
        let session = last_completed_session();
        assert!(
            session.weekday() != chrono::Weekday::Sat && session.weekday() != chrono::Weekday::Sun,
            "last completed session cannot be Saturday or Sunday"
        );
    }

    #[test]
    fn test_bulk_exit_result_reports_failed_interrupted_and_budget() {
        assert!(bulk_exit_result(0, false, false, 10, 100).is_ok());
        assert!(bulk_exit_result(0, false, true, 100, 100).is_err());
        assert!(bulk_exit_result(3, false, false, 10, 100).is_err());
        assert!(bulk_exit_result(0, true, false, 10, 100).is_err());
    }

    #[test]
    fn test_parse_data_opts_rejects_unknown_and_misplaced_flags() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        // Valid invocations across subcommands.
        let bulk = parse_data_opts(
            "bulk",
            &s(&["--master", "m.csv", "--from", "2024-01-01", "--budget", "1000", "--dry-run"]),
        )
        .unwrap();
        assert_eq!(bulk.get("--budget").map(String::as_str), Some("1000"));
        assert_eq!(bulk.get("--dry-run").map(String::as_str), Some("true"));
        assert!(parse_data_opts("status", &s(&["--data", "d"])).is_ok());
        assert!(parse_data_opts("update", &s(&["--master", "m.csv", "--allow-unresolved"])).is_ok());
        assert!(parse_data_opts("import", &s(&["--symbol", "TCS", "--file", "a.csv", "--csv-tz", "UTC"])).is_ok());

        // Typo'd / unknown / misplaced flags rejected cleanly.
        assert!(parse_data_opts("bulk", &s(&["--dr-run", "--from", "2024-01-01"])).is_err());
        assert!(parse_data_opts("bulk", &s(&["--budgt", "1000"])).is_err());
        assert!(parse_data_opts("status", &s(&["--dry-run"])).is_err());
        assert!(parse_data_opts("import", &s(&["--strict"])).is_err());
        assert!(parse_data_opts("update", &s(&["--budget", "100"])).is_err());
        assert!(parse_data_opts("bogus", &s(&[])).is_err());
        assert!(parse_data_opts("bulk", &s(&["--from"])).is_err());
    }
}
