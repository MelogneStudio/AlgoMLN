use algomln::indicators::Candle;
use algomln::sim::{DateRange, Timeframe};
use algomln_viewer::{
    load_run_folder, BacktestViewModel, CandleLoadError, CandleLoader, CandleStatus, LoaderError,
    MarkerSide, PlainTooltipTone, RangePreset, Selection, SortOrder, SymbolSortBy,
};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct RecordingCandleLoader {
    candles_by_symbol: HashMap<String, Vec<Candle>>,
    calls: Mutex<Vec<(String, Timeframe, DateRange)>>,
}

impl RecordingCandleLoader {
    fn new(candles_by_symbol: HashMap<String, Vec<Candle>>) -> Self {
        Self {
            candles_by_symbol,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn loaded_symbols(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(s, _, _)| s.clone())
            .collect()
    }
}

impl CandleLoader for RecordingCandleLoader {
    fn load_symbol_candles(
        &self,
        symbol: &str,
        tf: Timeframe,
        range: DateRange,
    ) -> Result<Vec<Candle>, CandleLoadError> {
        self.calls
            .lock()
            .unwrap()
            .push((symbol.to_string(), tf, range));
        match self.candles_by_symbol.get(symbol) {
            Some(c) if !c.is_empty() => Ok(c.clone()),
            _ => Err(CandleLoadError::Unavailable(format!(
                "no candles for {symbol}"
            ))),
        }
    }
}

fn write_fixture_run(
    name: &str,
    symbols: &[&str],
    trades_rows: &[&str],
    fills_rows: &[&str],
    open_positions_json: &str,
) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("algomln_viewer_{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let syms_json: Vec<String> = symbols.iter().map(|s| format!("\"{s}\"")).collect();
    let manifest = format!(
        r#"{{
  "config": {{
    "initial_cash": 100000.0,
    "range": {{ "from": 1735689600, "to": 1738368000 }},
    "timeframe": "M1"
  }},
  "range": {{ "from": 1735689600, "to": 1738368000 }},
  "symbols": [{}],
  "timeframe": "M1"
}}"#,
        syms_json.join(", ")
    );
    fs::write(dir.join("manifest.json"), manifest).unwrap();

    let metrics = r#"{
  "portfolio": { "trades": 4, "net_pnl": 350.0, "win_rate_pct": 50.0 },
  "symbols": {}
}"#;
    fs::write(dir.join("metrics.json"), metrics).unwrap();

    let equity = concat!(
        "ts,cash,cash_paise,positions_value,positions_value_paise,equity,equity_paise\n",
        "1735689600,100000.0,10000000,0.0,0,100000.0,10000000\n",
        "1738368000,100350.0,10035000,0.0,0,100350.0,10035000\n"
    );
    fs::write(dir.join("equity.csv"), equity).unwrap();

    let mut trades = String::from(
        "symbol,entry_ts,exit_ts,qty,avg_entry,avg_entry_paise,avg_exit,avg_exit_paise,fees,fees_paise,net_pnl,net_pnl_paise,exit_reason\n",
    );
    for r in trades_rows {
        trades.push_str(r);
        trades.push('\n');
    }
    fs::write(dir.join("trades.csv"), trades).unwrap();

    let mut fills = String::from(
        "ts,symbol,order_id,side,qty,price,price_paise,fees,fees_paise,reason\n",
    );
    for r in fills_rows {
        fills.push_str(r);
        fills.push('\n');
    }
    fs::write(dir.join("fills.csv"), fills).unwrap();

    fs::write(dir.join("open_positions.json"), open_positions_json).unwrap();
    dir
}

fn sample_candle(ts: i64, price: f64) -> Candle {
    Candle {
        timestamp: ts,
        open: price,
        high: price + 2.0,
        low: price - 2.0,
        close: price + 1.0,
        volume: 500.0,
    }
}

#[test]
fn test_multi_symbol_stats_sort_filter_and_portfolio_totals() {
    let dir = write_fixture_run(
        "multi_symbol",
        &["RELIANCE", "TCS", "INFY"],
        &[
            "RELIANCE,1735703340,1735703460,2,1200.0,120000,1250.0,125000,0.0,0,100.0,10000,\"Rule(\"\"r1\"\")\"",
            "RELIANCE,1735704000,1735704120,1,1210.0,121000,1260.0,126000,0.0,0,50.0,5000,\"Rule(\"\"r1\"\")\"",
            "TCS,1735705000,1735705120,1,4000.0,400000,3900.0,390000,0.0,0,-100.0,-10000,\"Rule(\"\"r2\"\")\"",
            "INFY,1735706000,1735706120,3,1500.0,150000,1600.0,160000,0.0,0,300.0,30000,\"Rule(\"\"r1\"\")\"",
        ],
        &[],
        r#"[{"symbol":"TCS","qty":1,"avg_entry":4100.0,"last_close":4110.0,"unrealized":10.0,"avg_entry_paise":410000,"last_close_paise":411000,"unrealized_paise":1000}]"#,
    );

    let run = load_run_folder(&dir).unwrap();
    let loader = Arc::new(RecordingCandleLoader::new(HashMap::new()));
    let vm = BacktestViewModel::new(run, loader);

    let totals = vm.portfolio_totals();
    assert_eq!(totals.total_trades, 4);
    assert!((totals.total_net_pnl - 350.0).abs() < 1e-9);

    let by_name = vm.symbols_filtered("", SymbolSortBy::Name, SortOrder::Ascending);
    assert_eq!(
        by_name.iter().map(|s| s.symbol.as_str()).collect::<Vec<_>>(),
        vec!["INFY", "RELIANCE", "TCS"]
    );
    assert!(by_name[2].has_open_position);
    assert!(!by_name[0].has_open_position);

    let by_pnl_desc = vm.symbols_filtered("", SymbolSortBy::Pnl, SortOrder::Descending);
    assert_eq!(
        by_pnl_desc
            .iter()
            .map(|s| s.symbol.as_str())
            .collect::<Vec<_>>(),
        vec!["INFY", "RELIANCE", "TCS"]
    );

    let by_trades_desc = vm.symbols_filtered("", SymbolSortBy::Trades, SortOrder::Descending);
    assert_eq!(by_trades_desc[0].symbol, "RELIANCE");
    assert_eq!(by_trades_desc[0].trade_count, 2);

    let filtered = vm.symbols_filtered("rel", SymbolSortBy::Name, SortOrder::Ascending);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].symbol, "RELIANCE");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_every_trade_produces_entry_and_exit_markers_with_tooltips() {
    let dir = write_fixture_run(
        "markers",
        &["RELIANCE", "TCS", "INFY"],
        &[
            "RELIANCE,1735703340,1735703460,2,1200.0,120000,1250.0,125000,0.0,0,100.0,10000,\"Rule(\"\"r1\"\")\"",
            "RELIANCE,1735704000,1735704120,1,1210.0,121000,1190.0,119000,0.0,0,-20.0,-2000,\"Rule(\"\"r2\"\")\"",
            "TCS,1735705000,1735705120,1,4000.0,400000,3900.0,390000,0.0,0,-100.0,-10000,\"Rule(\"\"r2\"\")\"",
        ],
        &[],
        "[]",
    );

    let run = load_run_folder(&dir).unwrap();
    let loader = Arc::new(RecordingCandleLoader::new(HashMap::new()));
    let mut vm = BacktestViewModel::new(run, loader);

    assert!(vm.select_symbol("RELIANCE"));
    vm.wait_for_candles(Duration::from_secs(2));
    let chart = vm.selected_chart_data().unwrap();
    assert_eq!(chart.markers.len(), 4);

    assert_eq!(chart.markers[0].id, "trade-0-entry");
    assert_eq!(chart.markers[0].side, MarkerSide::Buy);
    assert_eq!(chart.markers[1].id, "trade-0-exit");
    assert_eq!(chart.markers[1].side, MarkerSide::Sell);

    let labels: Vec<&str> = chart.markers[0]
        .tooltip
        .rows
        .iter()
        .map(|r| r.label.as_str())
        .collect();
    assert_eq!(labels, vec!["Time", "Price", "Side", "Quantity", "P&L"]);
    assert_eq!(chart.markers[0].tooltip.rows[4].value, "+₹100");
    assert_eq!(chart.markers[0].tooltip.rows[4].tone, PlainTooltipTone::Positive);
    assert_eq!(chart.markers[3].tooltip.rows[4].value, "-₹20");
    assert_eq!(chart.markers[3].tooltip.rows[4].tone, PlainTooltipTone::Negative);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_lazy_candle_loader_loads_only_selected_symbol_and_caches() {
    let dir = write_fixture_run("lazy", &["RELIANCE", "TCS", "INFY"], &[], &[], "[]");
    let mut map = HashMap::new();
    map.insert("RELIANCE".to_string(), vec![sample_candle(1735703340, 1215.0)]);
    map.insert("TCS".to_string(), vec![sample_candle(1735703340, 4100.0)]);
    map.insert("INFY".to_string(), vec![sample_candle(1735703340, 1500.0)]);

    let loader = Arc::new(RecordingCandleLoader::new(map));
    let run = load_run_folder(&dir).unwrap();
    let mut vm = BacktestViewModel::new(run, loader.clone());

    assert!(loader.loaded_symbols().is_empty());

    assert!(vm.select_symbol("TCS"));
    assert!(vm.wait_for_candles(Duration::from_secs(2)));
    assert_eq!(vm.candle_status(), &CandleStatus::Ready);
    assert_eq!(loader.loaded_symbols(), vec!["TCS"]);

    assert!(vm.select_symbol("RELIANCE"));
    assert!(vm.wait_for_candles(Duration::from_secs(2)));
    assert_eq!(loader.loaded_symbols(), vec!["TCS", "RELIANCE"]);

    // Selecting cached symbol does not trigger another load
    assert!(vm.select_symbol("TCS"));
    assert_eq!(vm.candle_status(), &CandleStatus::Ready);
    assert_eq!(loader.loaded_symbols(), vec!["TCS", "RELIANCE"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_select_trade_and_preset_ranges_for_both_anchors() {
    let dir = write_fixture_run(
        "selection_presets",
        &["RELIANCE", "TCS", "INFY"],
        &[
            "TCS,1736000000,1736003600,1,4000.0,400000,4050.0,405000,0.0,0,50.0,5000,\"Rule(\"\"r1\"\")\"",
        ],
        &[],
        "[]",
    );
    let run = load_run_folder(&dir).unwrap();
    let loader = Arc::new(RecordingCandleLoader::new(HashMap::new()));
    let mut vm = BacktestViewModel::new(run, loader);

    // End-of-run anchor when no trade is selected
    let (all_from, all_to) = vm.preset_range(RangePreset::All, None).unwrap();
    assert_eq!((all_from, all_to), (1735689600, 1738368000));
    let (d1_from, d1_to) = vm.preset_range(RangePreset::OneDay, None).unwrap();
    assert_eq!((d1_from, d1_to), (1738368000 - 86_400, 1738368000));

    // Selecting a trade selects its symbol and centers presets on the trade
    assert!(vm.select_trade(0));
    assert_eq!(
        vm.selection(),
        &Selection::Trade {
            symbol: "TCS".to_string(),
            trade_index: 0
        }
    );
    assert_eq!(vm.selected_symbol(), Some("TCS"));
    assert_eq!(vm.focused_time_range(), Some((1736000000, 1736003600)));

    let (trade_d1_from, trade_d1_to) = vm.preset_range(RangePreset::OneDay, None).unwrap();
    assert_eq!(trade_d1_from, 1736001800 - 43_200);
    assert_eq!(trade_d1_to, 1736001800 + 43_200);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_missing_candles_zero_trade_run_and_open_position_degrade_gracefully() {
    let dir = write_fixture_run(
        "zero_trade_open_pos",
        &["RELIANCE", "TCS", "INFY"],
        &[],
        &[],
        r#"[{"symbol":"INFY","qty":5,"avg_entry":1500.0,"last_close":1510.0,"unrealized":50.0,"avg_entry_paise":150000,"last_close_paise":151000,"unrealized_paise":5000}]"#,
    );

    let run = load_run_folder(&dir).unwrap();
    assert!(run.trades.is_empty());
    assert_eq!(run.open_positions.len(), 1);

    // Loader has NO candles for INFY
    let loader = Arc::new(RecordingCandleLoader::new(HashMap::new()));
    let mut vm = BacktestViewModel::new(run, loader);

    assert_eq!(vm.portfolio_totals().total_trades, 0);
    assert_eq!(vm.portfolio_totals().total_net_pnl, 0.0);

    assert!(vm.select_symbol("INFY"));
    assert!(vm.wait_for_candles(Duration::from_secs(2)));
    assert_eq!(vm.candle_status(), &CandleStatus::Unavailable);

    let chart = vm.selected_chart_data().unwrap();
    assert!(chart.candles.is_empty());
    assert!(chart.markers.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_missing_run_file_returns_clear_error() {
    let dir = std::env::temp_dir().join("algomln_viewer_missing");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let err = load_run_folder(&dir).unwrap_err();
    assert!(matches!(err, LoaderError::MissingFile(_)));
    let _ = fs::remove_dir_all(&dir);
}
