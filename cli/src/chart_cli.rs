use algomln::indicators::Candle;
use algomln::sim::{CandleSource, DateRange, Timeframe};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerSource {
    Trades,
    Fills,
}

impl MarkerSource {
    fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "trades" => Ok(Self::Trades),
            "fills" => Ok(Self::Fills),
            other => Err(format!(
                "invalid --source '{other}' (expected 'trades' or 'fills')"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunManifestInfo {
    pub symbols: Vec<String>,
    pub timeframe: Timeframe,
    pub range: DateRange,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    #[serde(default)]
    symbols: Vec<String>,
    #[serde(default)]
    resolved_symbols: Vec<String>,
    timeframe: Option<String>,
    range: Option<RawRange>,
    config: Option<RawManifestConfig>,
}

#[derive(Debug, Deserialize)]
struct RawManifestConfig {
    timeframe: Option<String>,
    range: Option<RawRange>,
}

#[derive(Debug, Deserialize)]
struct RawRange {
    from: Option<i64>,
    to: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct TradeCsvRow {
    symbol: String,
    entry_ts: i64,
    exit_ts: i64,
    qty: i64,
    avg_entry: String,
    avg_exit: String,
    net_pnl: f64,
    #[serde(default)]
    side: Option<String>,
}

fn parse_marker_side(s: &str) -> Result<&'static str, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "buy" | "long" => Ok("buy"),
        "sell" | "short" => Ok("sell"),
        other => Err(format!(
            "invalid marker side '{other}' (expected buy/long/sell/short)"
        )),
    }
}

#[derive(Debug, Deserialize)]
struct FillCsvRow {
    ts: i64,
    symbol: String,
    order_id: String,
    side: String,
    qty: i64,
    price: String,
}

/// Entrypoint for `algomln chart`.
pub fn main_entry(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: algomln chart [RUN_DIR] [--data DIR] [--symbol SYM] [--source trades|fills] [--out DIR] [--chartmelogne PATH] [--screenshot FILE] [--no-launch]"
        );
        return Ok(());
    }

    let mut run_dir: Option<PathBuf> = None;
    let mut opts = BTreeMap::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") {
            if run_dir.is_none() {
                run_dir = Some(PathBuf::from(arg));
                continue;
            }
            return Err(format!("unexpected argument {arg}").into());
        }
        if arg == "--no-launch" {
            opts.insert(arg, "true".to_string());
            continue;
        }
        if ![
            "--data",
            "--symbol",
            "--source",
            "--out",
            "--chartmelogne",
            "--screenshot",
        ]
        .contains(&arg.as_str())
        {
            return Err(format!("unknown option {arg}").into());
        }
        let val = it
            .next()
            .ok_or_else(|| format!("missing value for {arg}"))?;
        opts.insert(arg, val);
    }

    let run_dir = run_dir.unwrap_or_else(|| PathBuf::from("run-output"));
    let data_dir = PathBuf::from(opts.get("--data").map(String::as_str).unwrap_or("data"));
    let source_kind = match opts.get("--source") {
        Some(s) => MarkerSource::parse(s)?,
        None => MarkerSource::Trades,
    };

    let manifest_path = run_dir.join("manifest.json");
    let manifest_raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed to read {}: {e}", manifest_path.display()))?;
    let manifest = parse_manifest(&manifest_raw)?;

    let symbol = resolve_symbol(&manifest.symbols, opts.get("--symbol").map(String::as_str))?;
    if manifest.symbols.len() > 1 && !opts.contains_key("--symbol") {
        println!(
            "multiple symbols in run ({}); showing {symbol} (pass --symbol <SYM> to choose another)",
            manifest.symbols.join(", ")
        );
    }

    let out_base = opts
        .get("--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| run_dir.join("charts"));
    let chart_dir = chart_output_dir(&out_base, &symbol)?;
    fs::create_dir_all(&chart_dir)?;

    let candles = load_symbol_candles(&data_dir, &symbol, manifest.timeframe, manifest.range)?;
    if candles.is_empty() {
        return Err(format!(
            "no candles found for {symbol} ({}) in {}",
            manifest.timeframe.as_str(),
            data_dir.display()
        )
        .into());
    }

    let candles_path = chart_dir.join("candles.csv");
    write_candles_csv(&candles_path, &candles)?;

    let markers_path = chart_dir.join("markers.csv");
    let marker_count = match source_kind {
        MarkerSource::Trades => {
            let trades_path = run_dir.join("trades.csv");
            export_trade_markers_csv(&trades_path, &markers_path, &symbol)?
        }
        MarkerSource::Fills => {
            let fills_path = run_dir.join("fills.csv");
            export_fill_markers_csv(&fills_path, &markers_path, &symbol)?
        }
    };

    let toml_path = chart_dir.join("chart.toml");
    write_chart_manifest(&toml_path, &symbol, manifest.timeframe, marker_count > 0)?;

    println!(
        "exported {} candles and {} marker rows for {symbol} -> {}",
        candles.len(),
        marker_count,
        toml_path.display()
    );

    if opts.contains_key("--no-launch") {
        return Ok(());
    }

    let bin = find_chartmelogne_bin(opts.get("--chartmelogne").map(Path::new))?;
    let mut cmd = Command::new(&bin);
    cmd.arg(&toml_path);
    if let Some(shot) = opts.get("--screenshot") {
        cmd.arg("--screenshot").arg(shot);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to launch {}: {e}", bin.display()))?;
    if !status.success() {
        return Err(format!("chartmelogne exited with {status}").into());
    }
    Ok(())
}

/// Parse `manifest.json` from a backtest run-output folder.
pub fn parse_manifest(raw: &str) -> Result<RunManifestInfo, String> {
    let parsed: RawManifest =
        serde_json::from_str(raw).map_err(|e| format!("invalid manifest.json: {e}"))?;

    let symbols = if !parsed.resolved_symbols.is_empty() {
        parsed.resolved_symbols
    } else {
        parsed.symbols
    };
    if symbols.is_empty() {
        return Err("manifest.json contains no symbols".to_string());
    }

    let tf_str = parsed
        .timeframe
        .or_else(|| parsed.config.as_ref().and_then(|c| c.timeframe.clone()))
        .ok_or_else(|| "manifest.json missing timeframe".to_string())?;
    let timeframe = parse_manifest_timeframe(&tf_str)?;

    let raw_range = parsed
        .range
        .or_else(|| parsed.config.and_then(|c| c.range));
    let range = match raw_range {
        Some(r) => DateRange {
            from: r.from,
            to: r.to,
        },
        None => DateRange::default(),
    };

    Ok(RunManifestInfo {
        symbols,
        timeframe,
        range,
    })
}

fn parse_manifest_timeframe(s: &str) -> Result<Timeframe, String> {
    match s {
        "M1" | "1m" => Ok(Timeframe::M1),
        "M5" | "5m" => Ok(Timeframe::M5),
        "M15" | "15m" => Ok(Timeframe::M15),
        "M25" | "25m" => Ok(Timeframe::M25),
        "M60" | "60m" => Ok(Timeframe::M60),
        "D1" | "1d" => Ok(Timeframe::D1),
        other => Err(format!("unsupported timeframe in manifest.json: '{other}'")),
    }
}

/// Select the requested symbol (case-insensitive match against manifest symbols) or default to the first.
pub fn resolve_symbol(symbols: &[String], requested: Option<&str>) -> Result<String, String> {
    let Some(req) = requested else {
        return symbols
            .first()
            .cloned()
            .ok_or_else(|| "manifest.json contains no symbols".to_string());
    };
    symbols
        .iter()
        .find(|s| s.eq_ignore_ascii_case(req))
        .cloned()
        .ok_or_else(|| {
            format!(
                "symbol '{req}' not in backtest run (available: {})",
                symbols.join(", ")
            )
        })
}

fn load_symbol_candles(
    data_dir: &Path,
    symbol: &str,
    tf: Timeframe,
    range: DateRange,
) -> Result<Vec<Candle>, Box<dyn std::error::Error>> {
    let mut source = algomln_data::CatalogSource::new(
        algomln_data::Store::new(data_dir),
        data_dir.join("catalog.sqlite"),
    );
    source.warmup_bars = 0;
    let stream = source.open(&[symbol.to_string()], tf, range)?;
    let mut candles = Vec::new();
    for item in stream {
        let (_sym, candle) = item?;
        candles.push(candle);
    }
    Ok(candles)
}

/// Write candles in ChartMelogne CSV format (`time,open,high,low,close,volume`).
pub fn write_candles_csv(path: &Path, candles: &[Candle]) -> Result<(), std::io::Error> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);
    writeln!(w, "time,open,high,low,close,volume")?;
    for c in candles {
        writeln!(
            w,
            "{},{},{},{},{},{}",
            c.timestamp,
            c.open,
            c.high,
            c.low,
            c.close,
            c.volume.max(0.0).round() as u64
        )?;
    }
    w.flush()?;
    Ok(())
}

fn validate_price_field<'a>(s: &'a str, field: &str) -> Result<&'a str, String> {
    if s.is_empty()
        || s.contains(',')
        || s.contains('"')
        || s.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!("invalid {field} value in CSV: {s:?}"));
    }
    let parsed: f64 = s
        .parse()
        .map_err(|_| format!("invalid numeric {field} value in CSV: {s:?}"))?;
    if !parsed.is_finite() {
        return Err(format!("non-finite {field} value in CSV: {s:?}"));
    }
    Ok(s)
}

fn sanitize_marker_label(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == ',' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect()
}

fn escape_toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// Filter `trades.csv` for `symbol` and write ChartMelogne entry/exit markers CSV.
pub fn export_trade_markers_csv(
    trades_csv: &Path,
    out_csv: &Path,
    symbol: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut rdr = csv::Reader::from_path(trades_csv)
        .map_err(|e| format!("failed to open {}: {e}", trades_csv.display()))?;
    let mut w = csv::Writer::from_writer(BufWriter::new(File::create(out_csv)?));
    w.write_record(["entry_time", "exit_time", "entry_price", "exit_price", "side", "id"])?;
    let mut count = 0usize;
    for row in rdr.deserialize::<TradeCsvRow>() {
        let r = row?;
        if !r.symbol.eq_ignore_ascii_case(symbol) {
            continue;
        }
        let side = match r.side.as_deref() {
            Some(s) => parse_marker_side(s)?,
            None => "buy",
        };
        let avg_entry = validate_price_field(&r.avg_entry, "avg_entry")?;
        let avg_exit = validate_price_field(&r.avg_exit, "avg_exit")?;
        // ChartMelogne splits CSV lines by ',', so keep labels comma- and control-free.
        let label = sanitize_marker_label(&format!("q{} {:+.2}", r.qty, r.net_pnl));
        w.write_record([
            r.entry_ts.to_string(),
            r.exit_ts.to_string(),
            avg_entry.to_string(),
            avg_exit.to_string(),
            side.to_string(),
            label,
        ])?;
        count += 1;
    }
    w.flush()?;
    Ok(count)
}

/// Filter `fills.csv` for `symbol` and write ChartMelogne point markers CSV.
pub fn export_fill_markers_csv(
    fills_csv: &Path,
    out_csv: &Path,
    symbol: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut rdr = csv::Reader::from_path(fills_csv)
        .map_err(|e| format!("failed to open {}: {e}", fills_csv.display()))?;
    let mut w = csv::Writer::from_writer(BufWriter::new(File::create(out_csv)?));
    w.write_record(["time", "kind", "price", "id"])?;
    let mut count = 0usize;
    for row in rdr.deserialize::<FillCsvRow>() {
        let r = row?;
        if !r.symbol.eq_ignore_ascii_case(symbol) {
            continue;
        }
        let kind = parse_marker_side(&r.side)?;
        let price = validate_price_field(&r.price, "price")?;
        let clean_id = sanitize_marker_label(&r.order_id);
        let label = format!("{clean_id} q{}", r.qty);
        w.write_record([r.ts.to_string(), kind.to_string(), price.to_string(), label])?;
        count += 1;
    }
    w.flush()?;
    Ok(count)
}

/// Write a ChartMelogne TOML manifest pointing to `candles.csv` and `markers.csv`.
pub fn write_chart_manifest(
    path: &Path,
    symbol: &str,
    tf: Timeframe,
    has_markers: bool,
) -> Result<(), std::io::Error> {
    let title = escape_toml_basic_string(&format!("AlgoMLN - {} ({})", symbol, tf.as_str()));
    let sym = escape_toml_basic_string(symbol);
    let mut content = format!(
        "title = \"{title}\"\nsymbol = \"{sym}\"\n\n[candles]\npath = \"candles.csv\"\n"
    );
    if has_markers {
        content.push_str("\n[[markers]]\npath = \"markers.csv\"\n");
    }
    fs::write(path, content)
}

fn chartmelogne_bin_name() -> String {
    format!("chartmelogne{}", std::env::consts::EXE_SUFFIX)
}

fn find_chartmelogne_bin(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let env_bin = std::env::var_os("CHARTMELOGNE_BIN").map(PathBuf::from);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(PathBuf::from));
    let path_var = std::env::var_os("PATH");
    find_chartmelogne_bin_with(explicit, env_bin.as_deref(), exe_dir.as_deref(), path_var.as_deref())
}

fn find_chartmelogne_bin_with(
    explicit: Option<&Path>,
    env_bin: Option<&Path>,
    exe_dir: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, String> {
    let bin_name = chartmelogne_bin_name();
    if let Some(p) = explicit {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
        return Err(format!("chartmelogne binary not found at {}", p.display()));
    }
    if let Some(p) = env_bin {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
    }
    if let Some(dir) = exe_dir {
        let candidate = dir.join(&bin_name);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(&bin_name);
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "{bin_name} not found (pass --chartmelogne <PATH>, set CHARTMELOGNE_BIN, place it next to the algomln binary, or add it to PATH)"
    ))
}

fn chart_output_dir(out_base: &Path, symbol: &str) -> Result<PathBuf, String> {
    if symbol.trim().is_empty() {
        return Err("invalid symbol for chart export: cannot be empty".to_string());
    }
    if symbol == "."
        || symbol == ".."
        || symbol.contains('/')
        || symbol.contains('\\')
        || symbol.contains(':')
        || symbol.contains("..")
        || symbol.chars().any(char::is_control)
    {
        return Err(format!(
            "invalid symbol for chart export (unsafe path component): {symbol:?}"
        ));
    }
    let mut comps = Path::new(symbol).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(out_base.join(symbol)),
        _ => Err(format!(
            "invalid symbol for chart export (unsafe path component): {symbol:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_manifest_reads_symbols_tf_and_range() {
        let raw = r#"{
            "config": { "timeframe": "M1", "range": { "from": 1735669800, "to": 1736101799 } },
            "range": { "from": 1735669800, "to": 1736101799 },
            "symbols": ["RELIANCE", "TCS"],
            "timeframe": "M1"
        }"#;
        let info = parse_manifest(raw).unwrap();
        assert_eq!(info.symbols, vec!["RELIANCE", "TCS"]);
        assert_eq!(info.timeframe, Timeframe::M1);
        assert_eq!(info.range.from, Some(1735669800));
        assert_eq!(info.range.to, Some(1736101799));
    }

    #[test]
    fn test_resolve_symbol_defaults_to_first_and_rejects_unknown() {
        let syms = vec!["RELIANCE".to_string(), "TCS".to_string()];
        assert_eq!(resolve_symbol(&syms, None).unwrap(), "RELIANCE");
        assert_eq!(resolve_symbol(&syms, Some("tcs")).unwrap(), "TCS");
        assert!(resolve_symbol(&syms, Some("INFY")).is_err());
    }

    #[test]
    fn test_export_trade_markers_filters_by_symbol() {
        let dir = std::env::temp_dir().join("algomln_chart_test_trades");
        fs::create_dir_all(&dir).unwrap();
        let trades_csv = dir.join("trades.csv");
        let out_csv = dir.join("markers.csv");

        fs::write(
            &trades_csv,
            concat!(
                "symbol,entry_ts,exit_ts,qty,avg_entry,avg_entry_paise,avg_exit,avg_exit_paise,fees,fees_paise,net_pnl,net_pnl_paise,exit_reason\n",
                "RELIANCE,1735703340,1735703460,1,1215.6,121560,1215.9,121590,0.0,0,0.3,30,\"Rule(\"\"rule_2\"\")\"\n",
                "TCS,1735704720,1735704780,1,4101.0,410100,4095.7,409570,0.0,0,-5.3,-530,\"Rule(\"\"rule_2\"\")\"\n"
            ),
        )
        .unwrap();

        let count = export_trade_markers_csv(&trades_csv, &out_csv, "TCS").unwrap();
        assert_eq!(count, 1);
        let written = fs::read_to_string(&out_csv).unwrap();
        assert_eq!(
            written.lines().collect::<Vec<_>>(),
            vec![
                "entry_time,exit_time,entry_price,exit_price,side,id",
                "1735704720,1735704780,4101.0,4095.7,buy,q1 -5.30",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_export_fill_markers_filters_by_symbol() {
        let dir = std::env::temp_dir().join("algomln_chart_test_fills");
        fs::create_dir_all(&dir).unwrap();
        let fills_csv = dir.join("fills.csv");
        let out_csv = dir.join("markers.csv");

        fs::write(
            &fills_csv,
            concat!(
                "ts,symbol,order_id,side,qty,price,price_paise,fees,fees_paise,reason\n",
                "1735703340,RELIANCE,trader-1,Buy,1,1215.6,121560,0.0,0,\"Rule(\"\"rule_1\"\")\"\n",
                "1735704780,TCS,trader-12,Sell,2,4095.7,409570,0.0,0,\"Rule(\"\"rule_2\"\")\"\n"
            ),
        )
        .unwrap();

        let count = export_fill_markers_csv(&fills_csv, &out_csv, "RELIANCE").unwrap();
        assert_eq!(count, 1);
        let written = fs::read_to_string(&out_csv).unwrap();
        assert_eq!(
            written.lines().collect::<Vec<_>>(),
            vec![
                "time,kind,price,id",
                "1735703340,buy,1215.6,trader-1 q1",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_export_fill_markers_rejects_unknown_side() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_chart_test_bad_fill_side_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fills_csv = dir.join("fills.csv");
        let out_csv = dir.join("markers.csv");

        fs::write(
            &fills_csv,
            concat!(
                "ts,symbol,order_id,side,qty,price,price_paise,fees,fees_paise,reason\n",
                "1735703340,RELIANCE,trader-1,HOLD,1,1215.6,121560,0.0,0,\"Rule(\"\"rule_1\"\")\"\n"
            ),
        )
        .unwrap();

        let res = export_fill_markers_csv(&fills_csv, &out_csv, "RELIANCE");
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err());
    }

    #[test]
    fn test_export_trade_markers_honors_side_column_and_rejects_unknown() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_chart_test_trade_side_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let trades_csv = dir.join("trades.csv");
        let out_csv = dir.join("markers.csv");

        fs::write(
            &trades_csv,
            concat!(
                "symbol,entry_ts,exit_ts,qty,avg_entry,avg_entry_paise,avg_exit,avg_exit_paise,fees,fees_paise,net_pnl,net_pnl_paise,exit_reason,side\n",
                "TCS,1735704720,1735704780,1,4101.0,410100,4095.7,409570,0.0,0,5.3,530,\"Rule(\"\"rule_2\"\")\",Short\n"
            ),
        )
        .unwrap();

        let count = export_trade_markers_csv(&trades_csv, &out_csv, "TCS").unwrap();
        assert_eq!(count, 1);
        let written = fs::read_to_string(&out_csv).unwrap();
        assert_eq!(
            written.lines().collect::<Vec<_>>(),
            vec![
                "entry_time,exit_time,entry_price,exit_price,side,id",
                "1735704720,1735704780,4101.0,4095.7,sell,q1 +5.30",
            ]
        );

        fs::write(
            &trades_csv,
            concat!(
                "symbol,entry_ts,exit_ts,qty,avg_entry,avg_entry_paise,avg_exit,avg_exit_paise,fees,fees_paise,net_pnl,net_pnl_paise,exit_reason,side\n",
                "TCS,1735704720,1735704780,1,4101.0,410100,4095.7,409570,0.0,0,5.3,530,\"Rule(\"\"rule_2\"\")\",Bogus\n"
            ),
        )
        .unwrap();

        let bad = export_trade_markers_csv(&trades_csv, &out_csv, "TCS");
        let _ = fs::remove_dir_all(&dir);
        assert!(bad.is_err());
    }

    #[test]
    fn test_chart_output_dir_rejects_path_traversal_and_separators() {
        let base = Path::new("run-output/charts");
        assert_eq!(chart_output_dir(base, "RELIANCE").unwrap(), base.join("RELIANCE"));
        assert_eq!(chart_output_dir(base, "M&M").unwrap(), base.join("M&M"));
        assert_eq!(chart_output_dir(base, "BAJAJ-AUTO").unwrap(), base.join("BAJAJ-AUTO"));

        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../outside",
            "../../etc/passwd",
            "foo/bar",
            "foo\\bar",
            "/abs/path",
            "\\abs\\path",
            "C:\\temp\\x",
            "C:evil",
            "SYM\0EVIL",
            "SYM\nEVIL",
        ] {
            assert!(
                chart_output_dir(base, bad).is_err(),
                "expected symbol {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn test_write_chart_manifest_escapes_toml_string() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_chart_test_toml_escape_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let toml_path = dir.join("chart.toml");

        let tricky = "SYM\"\\\n[injected]\t\r\u{0007}";
        write_chart_manifest(&toml_path, tricky, Timeframe::M1, true).unwrap();
        let written = fs::read_to_string(&toml_path).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(!written.contains("\n[injected]"), "raw newline injected TOML section: {written}");
        assert!(
            written.contains(r#"symbol = "SYM\"\\\n[injected]\t\r\u0007""#),
            "unexpected escaped symbol line in: {written}"
        );
    }

    #[test]
    fn test_export_fill_markers_escapes_quotes_and_blocks_line_injection() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_chart_test_csv_escape_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fills_csv = dir.join("fills.csv");
        let out_csv = dir.join("markers.csv");

        fs::write(
            &fills_csv,
            concat!(
                "ts,symbol,order_id,side,qty,price,price_paise,fees,fees_paise,reason\n",
                "1735703340,RELIANCE,\"ord\"\"1,evil\n999\",Buy,1,1215.6,121560,0.0,0,\"Rule(\"\"r1\"\")\"\n"
            ),
        )
        .unwrap();

        let count = export_fill_markers_csv(&fills_csv, &out_csv, "RELIANCE").unwrap();
        let written = fs::read_to_string(&out_csv).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(count, 1);
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 2, "must not inject extra lines: {written:?}");
        assert!(
            lines[1].contains("\"ord\"\"1_evil_999 q1\""),
            "quotes must be RFC-4180 escaped and commas/newlines sanitized: {:?}",
            lines[1]
        );
    }

    #[test]
    fn test_export_trade_markers_rejects_injected_price_field() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_chart_test_price_inject_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let trades_csv = dir.join("trades.csv");
        let out_csv = dir.join("markers.csv");

        fs::write(
            &trades_csv,
            concat!(
                "symbol,entry_ts,exit_ts,qty,avg_entry,avg_entry_paise,avg_exit,avg_exit_paise,fees,fees_paise,net_pnl,net_pnl_paise,exit_reason\n",
                "TCS,1735704720,1735704780,1,\"4101.0\n999,buy\",410100,4095.7,409570,0.0,0,-5.3,-530,\"Rule(\"\"r2\"\")\"\n"
            ),
        )
        .unwrap();

        let res = export_trade_markers_csv(&trades_csv, &out_csv, "TCS");
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err());
    }

    #[test]
    fn test_find_chartmelogne_bin_uses_exe_suffix_path_and_skips_cwd() {
        let root = std::env::temp_dir().join(format!(
            "algomln_chart_test_bin_lookup_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let path_dir = root.join("bin");
        let exe_dir = root.join("exe");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&exe_dir).unwrap();

        let bin_name = chartmelogne_bin_name();
        let path_bin = path_dir.join(&bin_name);
        fs::write(&path_bin, b"stub").unwrap();

        // Must NOT pick up repo-root ./chartmelogne.exe when no explicit/env/exe_dir/PATH match exists.
        let none_res = find_chartmelogne_bin_with(None, None, Some(&exe_dir), None);
        assert!(
            none_res.is_err(),
            "must not fall back to CWD binary, got: {none_res:?}"
        );

        // Must find binary via PATH (and skip empty PATH segments).
        let joined_path = std::env::join_paths([PathBuf::new(), path_dir.clone()]).unwrap();
        let found = find_chartmelogne_bin_with(None, None, Some(&exe_dir), Some(joined_path.as_os_str()));
        let _ = fs::remove_dir_all(&root);
        assert_eq!(found.unwrap(), path_bin);
    }
}
