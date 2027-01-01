use crate::viewmodel::{
    MarkerSide, PlainChartMarker, PlainTooltipTone, SymbolChartData,
};
use algomln::indicators::Candle;
use chartmelogne_core::types::{
    CandleData, ChartMarker, MarkerTooltip, TooltipRow, TooltipTone,
};

fn sanitize_volume(v: f64) -> u32 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= u32::MAX as f64 {
        u32::MAX
    } else {
        v.round() as u32
    }
}

/// Convert plain-data `Candle` slice to ChartMelogne `CandleData` (epoch milliseconds).
/// Drops candles with no finite OHLC prices, repairs partially non-finite OHLC fields
/// from a finite price on the same bar, and clamps/sanitizes volume into `u32`.
pub fn to_chartmelogne_candles(candles: &[Candle]) -> CandleData {
    let mut time = Vec::with_capacity(candles.len());
    let mut open = Vec::with_capacity(candles.len());
    let mut high = Vec::with_capacity(candles.len());
    let mut low = Vec::with_capacity(candles.len());
    let mut close = Vec::with_capacity(candles.len());
    let mut volume = Vec::with_capacity(candles.len());

    for c in candles {
        let Some(anchor) = [c.close, c.open, c.high, c.low]
            .into_iter()
            .find(|p| p.is_finite())
        else {
            continue;
        };
        let o = if c.open.is_finite() { c.open } else { anchor };
        let cl = if c.close.is_finite() { c.close } else { anchor };
        let h = if c.high.is_finite() {
            c.high
        } else {
            anchor.max(o).max(cl)
        };
        let l = if c.low.is_finite() {
            c.low
        } else {
            anchor.min(o).min(cl)
        };

        time.push((c.timestamp as f64) * 1000.0);
        open.push(o);
        high.push(h);
        low.push(l);
        close.push(cl);
        volume.push(sanitize_volume(c.volume));
    }

    CandleData {
        time,
        open,
        high,
        low,
        close,
        volume,
        flags: None,
    }
}

/// Convert a `PlainChartMarker` into a ChartMelogne `ChartMarker` (epoch milliseconds).
pub fn to_chartmelogne_marker(marker: &PlainChartMarker) -> ChartMarker {
    let time_ms = (marker.time as f64) * 1000.0;
    let base = match marker.side {
        MarkerSide::Buy => ChartMarker::up_at_time_and_price(time_ms, marker.price),
        MarkerSide::Sell => ChartMarker::down_at_time_and_price(time_ms, marker.price),
    };
    let rows = marker
        .tooltip
        .rows
        .iter()
        .map(|r| {
            let tone = match r.tone {
                PlainTooltipTone::Neutral => TooltipTone::Neutral,
                PlainTooltipTone::Positive => TooltipTone::Positive,
                PlainTooltipTone::Negative => TooltipTone::Negative,
            };
            TooltipRow::new(r.label.clone(), r.value.clone()).with_tone(tone)
        })
        .collect();
    let tooltip = MarkerTooltip::new(marker.tooltip.title.clone(), rows);
    base.with_id(marker.id.clone()).with_tooltip(tooltip)
}

/// Convert `SymbolChartData` into ChartMelogne `(CandleData, Vec<ChartMarker>)`.
pub fn to_chartmelogne_data(data: &SymbolChartData) -> (CandleData, Vec<ChartMarker>) {
    let candles = to_chartmelogne_candles(&data.candles);
    let markers = data.markers.iter().map(to_chartmelogne_marker).collect();
    (candles, markers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candles::CandleStatus;
    use crate::viewmodel::{PlainMarkerTooltip, PlainTooltipRow};
    use chartmelogne_core::types::MarkerDirection;

    #[test]
    fn test_adapter_maps_candles_markers_and_tooltips() {
        let data = SymbolChartData {
            symbol: "RELIANCE".to_string(),
            status: CandleStatus::Ready,
            candles: vec![Candle {
                timestamp: 1_735_703_340,
                open: 1215.0,
                high: 1216.0,
                low: 1214.5,
                close: 1215.6,
                volume: 100.0,
            }],
            markers: vec![PlainChartMarker {
                id: "trade-0-entry".to_string(),
                time: 1_735_703_340,
                price: 1215.6,
                side: MarkerSide::Buy,
                tooltip: PlainMarkerTooltip {
                    title: "RELIANCE Entry".to_string(),
                    rows: vec![PlainTooltipRow {
                        label: "P&L".to_string(),
                        value: "+₹30".to_string(),
                        tone: PlainTooltipTone::Positive,
                    }],
                },
            }],
        };

        let (candles, markers) = to_chartmelogne_data(&data);
        assert_eq!(candles.time, vec![1_735_703_340_000.0]);
        assert_eq!(candles.volume, vec![100]);
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].id.as_deref(), Some("trade-0-entry"));
        assert_eq!(markers[0].direction, MarkerDirection::Up);
        assert_eq!(markers[0].time, Some(1_735_703_340_000.0));
        assert_eq!(markers[0].price, Some(1215.6));
        let tt = markers[0].tooltip.as_ref().unwrap();
        assert_eq!(tt.title, "RELIANCE Entry");
        assert_eq!(tt.rows[0].tone, TooltipTone::Positive);
    }

    #[test]
    fn test_adapter_sanitizes_volume_and_non_finite_ohlc() {
        let candles = vec![
            // All OHLC non-finite -> dropped
            Candle {
                timestamp: 100,
                open: f64::NAN,
                high: f64::INFINITY,
                low: f64::NEG_INFINITY,
                close: f64::NAN,
                volume: 50.0,
            },
            // Partially non-finite OHLC + +Inf volume
            Candle {
                timestamp: 200,
                open: f64::NAN,
                high: f64::INFINITY,
                low: 95.0,
                close: 100.0,
                volume: f64::INFINITY,
            },
            // Negative volume -> 0
            Candle {
                timestamp: 300,
                open: 10.0,
                high: 12.0,
                low: 9.0,
                close: 11.0,
                volume: -42.0,
            },
            // Volume above u32::MAX -> clamped to u32::MAX
            Candle {
                timestamp: 400,
                open: 20.0,
                high: 22.0,
                low: 19.0,
                close: 21.0,
                volume: (u32::MAX as f64) + 1_000_000.0,
            },
            // NaN volume -> 0
            Candle {
                timestamp: 500,
                open: 30.0,
                high: 32.0,
                low: f64::NAN,
                close: 28.0,
                volume: f64::NAN,
            },
        ];

        let out = to_chartmelogne_candles(&candles);
        assert_eq!(out.time, vec![200_000.0, 300_000.0, 400_000.0, 500_000.0]);
        assert_eq!(out.open[0], 100.0);
        assert_eq!(out.high[0], 100.0);
        assert_eq!(out.low[0], 95.0);
        assert_eq!(out.close[0], 100.0);
        assert_eq!(out.low[3], 28.0);
        assert_eq!(out.volume, vec![0, 0, u32::MAX, 0]);
    }
}
