use algomln::sim::{DateRange, EquityPoint, OpenPosition, Timeframe};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoaderError {
    #[error("missing required run file: {0}")]
    MissingFile(PathBuf),
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("malformed {path}: {message}")]
    Malformed { path: PathBuf, message: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunManifest {
    pub symbols: Vec<String>,
    pub timeframe: Timeframe,
    pub range: DateRange,
    pub initial_cash: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct PortfolioMetrics {
    #[serde(default)]
    pub trades: u64,
    #[serde(default)]
    pub net_pnl: f64,
    #[serde(default)]
    pub net_pnl_paise: i64,
    #[serde(default)]
    pub return_pct: f64,
    #[serde(default)]
    pub win_rate_pct: f64,
    #[serde(default)]
    pub profit_factor: f64,
    #[serde(default)]
    pub max_drawdown_pct: f64,
    #[serde(default)]
    pub exposure_pct: f64,
    #[serde(default)]
    pub avg_win: f64,
    #[serde(default)]
    pub avg_loss: f64,
    #[serde(default)]
    pub open_positions: u64,
    #[serde(default)]
    pub start_equity_paise: i64,
    #[serde(default)]
    pub end_equity_paise: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct SymbolMetrics {
    #[serde(default)]
    pub trades: u64,
    #[serde(default)]
    pub net_pnl: f64,
    #[serde(default)]
    pub net_pnl_paise: i64,
    #[serde(default)]
    pub return_pct: f64,
    #[serde(default)]
    pub win_rate_pct: f64,
    #[serde(default)]
    pub profit_factor: f64,
    #[serde(default)]
    pub max_drawdown_pct: f64,
    #[serde(default)]
    pub exposure_pct: f64,
    #[serde(default)]
    pub avg_win: f64,
    #[serde(default)]
    pub avg_loss: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RunMetrics {
    pub portfolio: PortfolioMetrics,
    #[serde(default)]
    pub symbols: BTreeMap<String, SymbolMetrics>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TradeRecord {
    pub symbol: String,
    pub entry_ts: i64,
    pub exit_ts: i64,
    pub qty: u64,
    pub avg_entry: f64,
    pub avg_entry_paise: i64,
    pub avg_exit: f64,
    pub avg_exit_paise: i64,
    pub fees: f64,
    pub fees_paise: i64,
    pub net_pnl: f64,
    pub net_pnl_paise: i64,
    pub exit_reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillSide {
    Buy,
    Sell,
}

impl FillSide {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "buy" => Ok(Self::Buy),
            "sell" => Ok(Self::Sell),
            other => Err(format!("invalid fill side '{other}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FillRecord {
    pub ts: i64,
    pub symbol: String,
    pub order_id: String,
    pub side: FillSide,
    pub qty: u64,
    pub price: f64,
    pub price_paise: i64,
    pub fees: f64,
    pub fees_paise: i64,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct RunData {
    pub manifest: RunManifest,
    pub metrics: RunMetrics,
    pub equity: Vec<EquityPoint>,
    pub trades: Vec<TradeRecord>,
    pub fills: Vec<FillRecord>,
    pub open_positions: Vec<OpenPosition>,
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
    initial_cash: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawRange {
    from: Option<i64>,
    to: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RawEquityRow {
    ts: i64,
    cash: f64,
    cash_paise: i64,
    positions_value: f64,
    positions_value_paise: i64,
    equity: f64,
    equity_paise: i64,
}

#[derive(Debug, Deserialize)]
struct RawTradeRow {
    symbol: String,
    entry_ts: i64,
    exit_ts: i64,
    qty: u64,
    avg_entry: f64,
    avg_entry_paise: i64,
    avg_exit: f64,
    avg_exit_paise: i64,
    fees: f64,
    fees_paise: i64,
    net_pnl: f64,
    net_pnl_paise: i64,
    exit_reason: String,
}

#[derive(Debug, Deserialize)]
struct RawFillRow {
    ts: i64,
    symbol: String,
    order_id: String,
    side: String,
    qty: u64,
    price: f64,
    price_paise: i64,
    fees: f64,
    fees_paise: i64,
    reason: String,
}

/// Load a completed backtest run-output folder into plain structs.
pub fn load_run_folder(run_dir: &Path) -> Result<RunData, LoaderError> {
    let manifest = load_manifest(&run_dir.join("manifest.json"))?;
    let metrics = load_metrics(&run_dir.join("metrics.json"))?;
    let equity = load_equity_csv(&run_dir.join("equity.csv"))?;
    let trades = load_trades_csv(&run_dir.join("trades.csv"))?;
    let fills = load_fills_csv(&run_dir.join("fills.csv"))?;
    let open_positions = load_open_positions(&run_dir.join("open_positions.json"))?;

    Ok(RunData {
        manifest,
        metrics,
        equity,
        trades,
        fills,
        open_positions,
    })
}

fn read_required_string(path: &Path) -> Result<String, LoaderError> {
    if !path.exists() {
        return Err(LoaderError::MissingFile(path.to_path_buf()));
    }
    fs::read_to_string(path).map_err(|source| LoaderError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn load_manifest(path: &Path) -> Result<RunManifest, LoaderError> {
    let raw = read_required_string(path)?;
    let parsed: RawManifest = serde_json::from_str(&raw).map_err(|e| LoaderError::Malformed {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;

    let symbols = if !parsed.resolved_symbols.is_empty() {
        parsed.resolved_symbols
    } else {
        parsed.symbols
    };
    if symbols.is_empty() {
        return Err(LoaderError::Malformed {
            path: path.to_path_buf(),
            message: "manifest contains no symbols".to_string(),
        });
    }

    let tf_str = parsed
        .timeframe
        .or_else(|| parsed.config.as_ref().and_then(|c| c.timeframe.clone()))
        .ok_or_else(|| LoaderError::Malformed {
            path: path.to_path_buf(),
            message: "manifest missing timeframe".to_string(),
        })?;
    let timeframe = parse_timeframe(&tf_str).ok_or_else(|| LoaderError::Malformed {
        path: path.to_path_buf(),
        message: format!("unsupported timeframe '{tf_str}'"),
    })?;

    let initial_cash = parsed.config.as_ref().and_then(|c| c.initial_cash);
    let raw_range = parsed.range.or_else(|| parsed.config.and_then(|c| c.range));
    let range = raw_range
        .map(|r| DateRange {
            from: r.from,
            to: r.to,
        })
        .unwrap_or_default();

    Ok(RunManifest {
        symbols,
        timeframe,
        range,
        initial_cash,
    })
}

fn parse_timeframe(s: &str) -> Option<Timeframe> {
    match s {
        "M1" | "1m" => Some(Timeframe::M1),
        "M5" | "5m" => Some(Timeframe::M5),
        "M15" | "15m" => Some(Timeframe::M15),
        "M25" | "25m" => Some(Timeframe::M25),
        "M60" | "60m" => Some(Timeframe::M60),
        "D1" | "1d" => Some(Timeframe::D1),
        _ => None,
    }
}

fn load_metrics(path: &Path) -> Result<RunMetrics, LoaderError> {
    let raw = read_required_string(path)?;
    serde_json::from_str(&raw).map_err(|e| LoaderError::Malformed {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

fn load_open_positions(path: &Path) -> Result<Vec<OpenPosition>, LoaderError> {
    let raw = read_required_string(path)?;
    serde_json::from_str(&raw).map_err(|e| LoaderError::Malformed {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

fn load_equity_csv(path: &Path) -> Result<Vec<EquityPoint>, LoaderError> {
    let mut rdr = open_csv(path)?;
    let mut out = Vec::new();
    for row in rdr.deserialize::<RawEquityRow>() {
        let r = row.map_err(|e| LoaderError::Malformed {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        out.push(EquityPoint {
            ts: r.ts,
            cash: r.cash,
            positions_value: r.positions_value,
            equity: r.equity,
            cash_paise: r.cash_paise,
            positions_value_paise: r.positions_value_paise,
            equity_paise: r.equity_paise,
        });
    }
    Ok(out)
}

fn load_trades_csv(path: &Path) -> Result<Vec<TradeRecord>, LoaderError> {
    let mut rdr = open_csv(path)?;
    let mut out = Vec::new();
    for row in rdr.deserialize::<RawTradeRow>() {
        let r = row.map_err(|e| LoaderError::Malformed {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        out.push(TradeRecord {
            symbol: r.symbol,
            entry_ts: r.entry_ts,
            exit_ts: r.exit_ts,
            qty: r.qty,
            avg_entry: r.avg_entry,
            avg_entry_paise: r.avg_entry_paise,
            avg_exit: r.avg_exit,
            avg_exit_paise: r.avg_exit_paise,
            fees: r.fees,
            fees_paise: r.fees_paise,
            net_pnl: r.net_pnl,
            net_pnl_paise: r.net_pnl_paise,
            exit_reason: r.exit_reason,
        });
    }
    Ok(out)
}

fn load_fills_csv(path: &Path) -> Result<Vec<FillRecord>, LoaderError> {
    let mut rdr = open_csv(path)?;
    let mut out = Vec::new();
    for row in rdr.deserialize::<RawFillRow>() {
        let r = row.map_err(|e| LoaderError::Malformed {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        let side = FillSide::parse(&r.side).map_err(|message| LoaderError::Malformed {
            path: path.to_path_buf(),
            message,
        })?;
        out.push(FillRecord {
            ts: r.ts,
            symbol: r.symbol,
            order_id: r.order_id,
            side,
            qty: r.qty,
            price: r.price,
            price_paise: r.price_paise,
            fees: r.fees,
            fees_paise: r.fees_paise,
            reason: r.reason,
        });
    }
    Ok(out)
}

fn open_csv(path: &Path) -> Result<csv::Reader<fs::File>, LoaderError> {
    if !path.exists() {
        return Err(LoaderError::MissingFile(path.to_path_buf()));
    }
    csv::Reader::from_path(path).map_err(|e| LoaderError::Malformed {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}
