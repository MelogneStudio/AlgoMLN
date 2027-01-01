use crate::candles::{CandleLoader, CandleStatus, LazyCandleManager};
use crate::format::{format_inr, format_price_inr, format_timestamp_ist};
use crate::loader::{RunData, RunMetrics, TradeRecord};
use algomln::indicators::Candle;
use algomln::sim::EquityPoint;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct SymbolStats {
    pub symbol: String,
    pub trade_count: usize,
    pub net_pnl: f64,
    pub has_open_position: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioTotals {
    pub total_trades: usize,
    pub total_net_pnl: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolSortBy {
    Name,
    Trades,
    Pnl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Portfolio,
    Symbol(String),
    Trade { symbol: String, trade_index: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangePreset {
    OneDay,
    OneWeek,
    OneMonth,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerSide {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlainTooltipTone {
    Neutral,
    Positive,
    Negative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainTooltipRow {
    pub label: String,
    pub value: String,
    pub tone: PlainTooltipTone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainMarkerTooltip {
    pub title: String,
    pub rows: Vec<PlainTooltipRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlainChartMarker {
    pub id: String,
    pub time: i64,
    pub price: f64,
    pub side: MarkerSide,
    pub tooltip: PlainMarkerTooltip,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SymbolChartData {
    pub symbol: String,
    pub status: CandleStatus,
    pub candles: Vec<Candle>,
    pub markers: Vec<PlainChartMarker>,
}

/// UI-independent view-model for the backtest viewer.
pub struct BacktestViewModel {
    run: RunData,
    symbol_stats: Vec<SymbolStats>,
    portfolio_totals: PortfolioTotals,
    selection: Selection,
    candles: LazyCandleManager,
}

impl BacktestViewModel {
    pub fn new(run: RunData, candle_loader: Arc<dyn CandleLoader>) -> Self {
        Self::with_cache_capacity(run, candle_loader, 8)
    }

    pub fn with_cache_capacity(
        run: RunData,
        candle_loader: Arc<dyn CandleLoader>,
        cache_capacity: usize,
    ) -> Self {
        let symbol_stats = compute_symbol_stats(&run);
        let portfolio_totals = compute_portfolio_totals(&run.trades);
        Self {
            run,
            symbol_stats,
            portfolio_totals,
            selection: Selection::Portfolio,
            candles: LazyCandleManager::new(candle_loader, cache_capacity),
        }
    }

    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    pub fn selected_symbol(&self) -> Option<&str> {
        match &self.selection {
            Selection::Portfolio => None,
            Selection::Symbol(s) | Selection::Trade { symbol: s, .. } => Some(s.as_str()),
        }
    }

    pub fn selected_trade_index(&self) -> Option<usize> {
        match self.selection {
            Selection::Trade { trade_index, .. } => Some(trade_index),
            _ => None,
        }
    }

    pub fn portfolio_totals(&self) -> &PortfolioTotals {
        &self.portfolio_totals
    }

    pub fn run_summary(&self) -> &RunMetrics {
        &self.run.metrics
    }

    pub fn equity_series(&self) -> &[EquityPoint] {
        &self.run.equity
    }

    /// Return per-symbol stats filtered by case-insensitive substring and sorted.
    pub fn symbols_filtered(
        &self,
        query: &str,
        sort_by: SymbolSortBy,
        order: SortOrder,
    ) -> Vec<SymbolStats> {
        let q = query.trim().to_ascii_lowercase();
        let mut out: Vec<SymbolStats> = self
            .symbol_stats
            .iter()
            .filter(|s| q.is_empty() || s.symbol.to_ascii_lowercase().contains(&q))
            .cloned()
            .collect();

        out.sort_by(|a, b| {
            let ord = match sort_by {
                SymbolSortBy::Name => a.symbol.cmp(&b.symbol),
                SymbolSortBy::Trades => a.trade_count.cmp(&b.trade_count),
                SymbolSortBy::Pnl => {
                    return match (a.net_pnl.is_nan(), b.net_pnl.is_nan()) {
                        (true, true) => a.symbol.cmp(&b.symbol),
                        (true, false) => std::cmp::Ordering::Greater,
                        (false, true) => std::cmp::Ordering::Less,
                        (false, false) => {
                            let ord = a.net_pnl.total_cmp(&b.net_pnl);
                            let directed = match order {
                                SortOrder::Ascending => ord,
                                SortOrder::Descending => ord.reverse(),
                            };
                            directed.then_with(|| a.symbol.cmp(&b.symbol))
                        }
                    };
                }
            };
            let directed = match order {
                SortOrder::Ascending => ord,
                SortOrder::Descending => ord.reverse(),
            };
            directed.then_with(|| a.symbol.cmp(&b.symbol))
        });
        out
    }

    /// Select the portfolio overview (clears symbol/trade selection).
    pub fn select_portfolio(&mut self) {
        self.selection = Selection::Portfolio;
        self.candles.clear_selection();
    }

    /// Select a symbol and lazily load only its candles off the UI thread.
    pub fn select_symbol(&mut self, symbol: &str) -> bool {
        let Some(canonical) = self
            .symbol_stats
            .iter()
            .find(|s| s.symbol.eq_ignore_ascii_case(symbol))
            .map(|s| s.symbol.clone())
        else {
            return false;
        };
        self.selection = Selection::Symbol(canonical.clone());
        self.candles
            .request(&canonical, self.run.manifest.timeframe, self.run.manifest.range);
        true
    }

    /// Select a trade by its index in `run.trades`. Also selects its symbol and loads its candles.
    pub fn select_trade(&mut self, trade_index: usize) -> bool {
        let Some(trade) = self.run.trades.get(trade_index) else {
            return false;
        };
        let symbol = trade.symbol.clone();
        self.selection = Selection::Trade {
            symbol: symbol.clone(),
            trade_index,
        };
        self.candles
            .request(&symbol, self.run.manifest.timeframe, self.run.manifest.range);
        true
    }

    /// Time range `(entry_ts, exit_ts)` of the currently selected trade, if any.
    pub fn focused_time_range(&self) -> Option<(i64, i64)> {
        let idx = self.selected_trade_index()?;
        let t = self.run.trades.get(idx)?;
        Some((t.entry_ts.min(t.exit_ts), t.entry_ts.max(t.exit_ts)))
    }

    /// Compute `(from_ts, to_ts)` for a range preset anchored at `anchor`
    /// (or selected trade's entry/exit midpoint if selected, otherwise end of run).
    pub fn preset_range(&self, preset: RangePreset, anchor: Option<i64>) -> Option<(i64, i64)> {
        let (run_start, run_end) = self.run_bounds()?;
        if preset == RangePreset::All {
            return Some((run_start, run_end));
        }

        let span = match preset {
            RangePreset::OneDay => 86_400,
            RangePreset::OneWeek => 7 * 86_400,
            RangePreset::OneMonth => 30 * 86_400,
            RangePreset::All => unreachable!(),
        };

        let explicit_or_trade_anchor = anchor.or_else(|| {
            self.selected_trade_index()
                .and_then(|idx| self.run.trades.get(idx))
                .map(|t| t.entry_ts + (t.exit_ts - t.entry_ts) / 2)
        });

        match explicit_or_trade_anchor {
            Some(mid) => {
                let half = span / 2;
                let mut from = mid.saturating_sub(half);
                let mut to = mid.saturating_add(half);
                if from < run_start {
                    from = run_start;
                    to = (from.saturating_add(span)).min(run_end);
                }
                if to > run_end {
                    to = run_end;
                    from = (to.saturating_sub(span)).max(run_start);
                }
                Some((from, to))
            }
            None => {
                let from = run_end.saturating_sub(span).max(run_start);
                Some((from, run_end))
            }
        }
    }

    /// Return `(global_trade_index, &TradeRecord)` for all trades (if Portfolio is selected)
    /// or filtered to the selected symbol.
    pub fn visible_trades(&self) -> Vec<(usize, &TradeRecord)> {
        match self.selected_symbol() {
            None => self.run.trades.iter().enumerate().collect(),
            Some(sym) => self
                .run
                .trades
                .iter()
                .enumerate()
                .filter(|(_, t)| t.symbol.eq_ignore_ascii_case(sym))
                .collect(),
        }
    }

    pub fn poll_candles(&mut self) -> bool {
        self.candles.poll()
    }

    pub fn wait_for_candles(&mut self, timeout: Duration) -> bool {
        self.candles.wait_until_settled(timeout)
    }

    pub fn candle_status(&self) -> &CandleStatus {
        self.candles.status()
    }

    /// Plain-data chart payload (candles + entry/exit markers with tooltips) for the selected symbol.
    pub fn selected_chart_data(&self) -> Option<SymbolChartData> {
        let sym = self.selected_symbol()?;
        let markers = build_markers_for_symbol(&self.run.trades, sym);
        Some(SymbolChartData {
            symbol: sym.to_string(),
            status: self.candles.status().clone(),
            candles: self.candles.active_candles().to_vec(),
            markers,
        })
    }

    fn run_bounds(&self) -> Option<(i64, i64)> {
        let eq_first = self.run.equity.first().map(|e| e.ts);
        let eq_last = self.run.equity.last().map(|e| e.ts);
        let trade_min = self.run.trades.iter().map(|t| t.entry_ts).min();
        let trade_max = self.run.trades.iter().map(|t| t.exit_ts).max();

        let start = self.run.manifest.range.from.or(eq_first).or(trade_min)?;
        let end = self.run.manifest.range.to.or(eq_last).or(trade_max)?;
        Some((start.min(end), start.max(end)))
    }
}

fn compute_symbol_stats(run: &RunData) -> Vec<SymbolStats> {
    let mut all_syms = BTreeSet::new();
    for s in &run.manifest.symbols {
        all_syms.insert(s.clone());
    }
    for t in &run.trades {
        all_syms.insert(t.symbol.clone());
    }
    for p in &run.open_positions {
        all_syms.insert(p.symbol.clone());
    }

    let mut counts: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    for t in &run.trades {
        let entry = counts.entry(t.symbol.clone()).or_insert((0, 0.0));
        entry.0 += 1;
        entry.1 += t.net_pnl;
    }

    let open_syms: BTreeSet<String> = run
        .open_positions
        .iter()
        .filter(|p| p.qty != 0)
        .map(|p| p.symbol.clone())
        .collect();

    all_syms
        .into_iter()
        .map(|symbol| {
            let (trade_count, net_pnl) = counts.get(&symbol).copied().unwrap_or((0, 0.0));
            let has_open_position = open_syms.contains(&symbol);
            SymbolStats {
                symbol,
                trade_count,
                net_pnl,
                has_open_position,
            }
        })
        .collect()
}

fn compute_portfolio_totals(trades: &[TradeRecord]) -> PortfolioTotals {
    PortfolioTotals {
        total_trades: trades.len(),
        total_net_pnl: trades.iter().map(|t| t.net_pnl).sum(),
    }
}

fn build_markers_for_symbol(trades: &[TradeRecord], symbol: &str) -> Vec<PlainChartMarker> {
    let mut markers = Vec::new();
    for (idx, trade) in trades.iter().enumerate() {
        if !trade.symbol.eq_ignore_ascii_case(symbol) {
            continue;
        }
        markers.push(make_trade_marker(
            format!("trade-{idx}-entry"),
            format!("{} Entry", trade.symbol),
            trade.entry_ts,
            trade.avg_entry,
            MarkerSide::Buy,
            trade.qty,
            trade.net_pnl,
        ));
        markers.push(make_trade_marker(
            format!("trade-{idx}-exit"),
            format!("{} Exit", trade.symbol),
            trade.exit_ts,
            trade.avg_exit,
            MarkerSide::Sell,
            trade.qty,
            trade.net_pnl,
        ));
    }
    markers
}

fn make_trade_marker(
    id: String,
    title: String,
    time: i64,
    price: f64,
    side: MarkerSide,
    qty: u64,
    net_pnl: f64,
) -> PlainChartMarker {
    let (side_str, side_tone) = match side {
        MarkerSide::Buy => ("Buy", PlainTooltipTone::Positive),
        MarkerSide::Sell => ("Sell", PlainTooltipTone::Negative),
    };
    let pnl_tone = if net_pnl > 0.0 {
        PlainTooltipTone::Positive
    } else if net_pnl < 0.0 {
        PlainTooltipTone::Negative
    } else {
        PlainTooltipTone::Neutral
    };
    PlainChartMarker {
        id,
        time,
        price,
        side,
        tooltip: PlainMarkerTooltip {
            title,
            rows: vec![
                PlainTooltipRow {
                    label: "Time".to_string(),
                    value: format_timestamp_ist(time),
                    tone: PlainTooltipTone::Neutral,
                },
                PlainTooltipRow {
                    label: "Price".to_string(),
                    value: format_price_inr(price),
                    tone: PlainTooltipTone::Neutral,
                },
                PlainTooltipRow {
                    label: "Side".to_string(),
                    value: side_str.to_string(),
                    tone: side_tone,
                },
                PlainTooltipRow {
                    label: "Quantity".to_string(),
                    value: qty.to_string(),
                    tone: PlainTooltipTone::Neutral,
                },
                PlainTooltipRow {
                    label: "P&L".to_string(),
                    value: format_inr(net_pnl, true),
                    tone: pnl_tone,
                },
            ],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candles::CandleLoadError;
    use crate::loader::RunManifest;
    use algomln::sim::{DateRange, Timeframe};

    struct NoopLoader;

    impl CandleLoader for NoopLoader {
        fn load_symbol_candles(
            &self,
            _symbol: &str,
            _tf: Timeframe,
            _range: DateRange,
        ) -> Result<Vec<Candle>, CandleLoadError> {
            Err(CandleLoadError::Unavailable("unused".to_string()))
        }
    }

    fn make_trade(symbol: &str, net_pnl: f64) -> TradeRecord {
        TradeRecord {
            symbol: symbol.to_string(),
            entry_ts: 1,
            exit_ts: 2,
            qty: 1,
            avg_entry: 100.0,
            avg_entry_paise: 10_000,
            avg_exit: 100.0,
            avg_exit_paise: 10_000,
            fees: 0.0,
            fees_paise: 0,
            net_pnl,
            net_pnl_paise: 0,
            exit_reason: "Rule".to_string(),
        }
    }

    #[test]
    fn test_symbols_filtered_handles_nan_pnl_with_total_order() {
        let run = RunData {
            manifest: RunManifest {
                symbols: vec![
                    "NAN_B".to_string(),
                    "POS".to_string(),
                    "NEG".to_string(),
                    "NAN_A".to_string(),
                    "INF".to_string(),
                ],
                timeframe: Timeframe::M1,
                range: DateRange::default(),
                initial_cash: Some(100_000.0),
            },
            metrics: RunMetrics::default(),
            equity: Vec::new(),
            trades: vec![
                make_trade("NAN_B", f64::NAN),
                make_trade("POS", 10.0),
                make_trade("NEG", -5.0),
                make_trade("NAN_A", f64::NAN),
                make_trade("INF", f64::INFINITY),
            ],
            fills: Vec::new(),
            open_positions: Vec::new(),
        };
        let vm = BacktestViewModel::new(run, Arc::new(NoopLoader));

        let asc: Vec<String> = vm
            .symbols_filtered("", SymbolSortBy::Pnl, SortOrder::Ascending)
            .into_iter()
            .map(|s| s.symbol)
            .collect();
        assert_eq!(asc, vec!["NEG", "POS", "INF", "NAN_A", "NAN_B"]);

        let desc: Vec<String> = vm
            .symbols_filtered("", SymbolSortBy::Pnl, SortOrder::Descending)
            .into_iter()
            .map(|s| s.symbol)
            .collect();
        assert_eq!(desc, vec!["INF", "POS", "NEG", "NAN_A", "NAN_B"]);
    }
}
