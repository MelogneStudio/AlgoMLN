use crate::viewmodel::{
    MarkerSide, PlainChartMarker, PlainTooltipTone, SymbolChartData,
};
use algomln::indicators::Candle;
use chartmelogne_core::types::{
    CandleData, ChartMarker, MarkerTooltip, TooltipRow, TooltipTone,
};

/// Convert plain-data `Candle` slice to ChartMelogne `CandleData` (epoch milliseconds).
pub fn to_chartmelogne_candles(candles: &[Candle]) -> CandleData {
    let mut time = Vec::with_capacity(candles.len());
    let mut open = Vec::with_capacity(candles.len());
    let mut high = Vec::with_capacity(candles.len());
    let mut low = Vec::with_capacity(candles.len());
    let mut close = Vec::with_capacity(candles.len());
    let mut volume = Vec::with_capacity(candles.len());

    for c in candles {
        time.push((c.timestamp as f64) * 1000.0);
        open.push(c.open);
        high.push(c.high);
        low.push(c.low);
        close.push(c.close);
        volume.push(c.volume.max(0.0).round() as u32);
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
}
