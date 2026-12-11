pub mod candles;
pub mod format;
pub mod loader;
pub mod viewmodel;

#[cfg(feature = "chartmelogne")]
pub mod chartmelogne_adapter;
#[cfg(feature = "ui")]
pub mod ui_app;

pub use candles::{CandleLoadError, CandleLoader, CandleStatus, CatalogCandleLoader, LazyCandleManager};
pub use format::{format_inr, format_price_inr, format_timestamp_ist};
pub use loader::{
    load_run_folder, FillRecord, FillSide, LoaderError, PortfolioMetrics, RunData, RunManifest,
    RunMetrics, SymbolMetrics, TradeRecord,
};
pub use viewmodel::{
    BacktestViewModel, MarkerSide, PlainChartMarker, PlainMarkerTooltip, PlainTooltipRow,
    PlainTooltipTone, PortfolioTotals, RangePreset, Selection, SortOrder, SymbolChartData,
    SymbolSortBy, SymbolStats,
};
