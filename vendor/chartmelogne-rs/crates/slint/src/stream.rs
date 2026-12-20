use crate::cli::{algo_palette_color, warn};
use crate::loader::{parse_marker_kind, parse_timestamp_ms};
use chartmelogne_core::candle_store::CandleStore;
use chartmelogne_core::types::{Bar, ChartMarker, HostIndicator, MarkerDirection};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::sync::mpsc::{self, Receiver};
use std::thread;

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Candle(Bar),
    Marker {
        time_ms: f64,
        direction: MarkerDirection,
        price: Option<f64>,
        text: Option<String>,
    },
    SeriesValue {
        id: String,
        value: Option<f64>,
    },
}

pub fn parse_ndjson_line(line: &str) -> Result<StreamEvent, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("Invalid JSON: {e}"))?;
    let obj = v.as_object().ok_or("Expected JSON object")?;

    if let Some(ty) = obj.get("type").and_then(|x| x.as_str()) {
        match ty {
            "marker" => {
                let t_val = obj.get("t").ok_or("Marker missing 't'")?;
                let time_ms = parse_json_time_ms(t_val)? as f64;
                let kind_str = obj
                    .get("kind")
                    .and_then(|x| x.as_str())
                    .ok_or("Marker missing 'kind'")?;
                let direction = parse_marker_kind(kind_str)?;
                let price = obj.get("price").and_then(|x| x.as_f64());
                let text = obj
                    .get("id")
                    .or_else(|| obj.get("text"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                return Ok(StreamEvent::Marker {
                    time_ms,
                    direction,
                    price,
                    text,
                });
            }
            "series" => {
                let id = obj
                    .get("id")
                    .and_then(|x| x.as_str())
                    .ok_or("Series line missing 'id'")?
                    .to_string();
                let value = match obj.get("v") {
                    Some(Value::Null) | None => None,
                    Some(x) => match x.as_f64() {
                        Some(f) if f.is_finite() => Some(f),
                        _ => None,
                    },
                };
                return Ok(StreamEvent::SeriesValue { id, value });
            }
            other => return Err(format!("Unknown NDJSON event type '{other}'")),
        }
    }

    // Candle line: {"t":..,"o":..,"h":..,"l":..,"c":..,"v":..}
    let t_val = obj.get("t").ok_or("Candle missing 't'")?;
    let time = parse_json_time_ms(t_val)? as f64;
    let open = obj
        .get("o")
        .and_then(|x| x.as_f64())
        .ok_or("Candle missing 'o'")?;
    let high = obj
        .get("h")
        .and_then(|x| x.as_f64())
        .ok_or("Candle missing 'h'")?;
    let low = obj
        .get("l")
        .and_then(|x| x.as_f64())
        .ok_or("Candle missing 'l'")?;
    let close = obj
        .get("c")
        .and_then(|x| x.as_f64())
        .ok_or("Candle missing 'c'")?;

    if !(open.is_finite() && high.is_finite() && low.is_finite() && close.is_finite()) {
        return Err("Non-finite OHLC value in candle".to_string());
    }
    if high < open.max(close) || low > open.min(close) {
        return Err(format!(
            "Invalid OHLC relationship (o={open}, h={high}, l={low}, c={close})"
        ));
    }

    let volume = obj
        .get("v")
        .and_then(|x| x.as_f64())
        .map(|x| x.max(0.0).round() as u32)
        .unwrap_or(0);

    Ok(StreamEvent::Candle(Bar {
        time,
        open,
        high,
        low,
        close,
        volume,
        flags: None,
    }))
}

fn parse_json_time_ms(v: &Value) -> Result<i64, String> {
    if let Some(n) = v.as_i64() {
        Ok(if n.abs() < 100_000_000_000 {
            n * 1000
        } else {
            n
        })
    } else if let Some(f) = v.as_f64() {
        if !f.is_finite() {
            return Err("Non-finite timestamp".to_string());
        }
        Ok(if f.abs() < 100_000_000_000.0 {
            (f * 1000.0).round() as i64
        } else {
            f.round() as i64
        })
    } else if let Some(s) = v.as_str() {
        parse_timestamp_ms(s)
    } else {
        Err("Invalid timestamp type".to_string())
    }
}

/// Spawn a background thread reading NDJSON from stdin.
/// Waits for the first valid candle before returning so we never open an empty window.
pub fn start_stdin_stream(quiet: bool) -> Result<(Bar, Receiver<StreamEvent>), String> {
    let (tx, rx) = mpsc::channel::<StreamEvent>();

    thread::Builder::new()
        .name("chartmelogne-stdin".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            let reader = BufReader::new(stdin.lock());
            for (idx, line_res) in reader.lines().enumerate() {
                let row = idx + 1;
                let line = match line_res {
                    Ok(l) => l,
                    Err(e) => {
                        warn(quiet, &format!("stdin row {row}: read error: {e}"));
                        break;
                    }
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_ndjson_line(trimmed) {
                    Ok(ev) => {
                        if tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        warn(quiet, &format!("stdin row {row}: {e}"));
                    }
                }
            }
        })
        .map_err(|e| format!("Failed to spawn stdin reader thread: {e}"))?;

    // Wait for the first candle so we never open an empty window.
    // Buffer any marker/series events that arrive before it.
    let mut buffered = Vec::new();
    loop {
        match rx.recv() {
            Ok(StreamEvent::Candle(bar)) => {
                // Re-send buffered events? We can't push back to rx, so wrap in a second channel if needed.
                // Simpler: if nothing buffered (common case), return directly; otherwise forward.
                if buffered.is_empty() {
                    return Ok((bar, rx));
                }
                let (fwd_tx, fwd_rx) = mpsc::channel::<StreamEvent>();
                for ev in buffered {
                    let _ = fwd_tx.send(ev);
                }
                thread::spawn(move || {
                    while let Ok(ev) = rx.recv() {
                        if fwd_tx.send(ev).is_err() {
                            break;
                        }
                    }
                });
                return Ok((bar, fwd_rx));
            }
            Ok(other) => buffered.push(other),
            Err(_) => {
                return Err("stdin closed without receiving any candle data".to_string());
            }
        }
    }
}

/// Apply a single StreamEvent to CandleStore, returning what changed.
#[derive(Default)]
pub struct StreamBatchResult {
    pub candle_appended: bool,
    pub candle_updated_last: bool,
    pub markers_changed: bool,
    pub series_changed: bool,
}

pub fn apply_stream_event(
    store: &mut CandleStore,
    ev: StreamEvent,
    quiet: bool,
    res: &mut StreamBatchResult,
) {
    match ev {
        StreamEvent::Candle(bar) => {
            let count = store.count();
            if count == 0 {
                store.append(bar);
                res.candle_appended = true;
            } else {
                let last_t = store.time[count - 1];
                if bar.time == last_t {
                    store.update_last(bar);
                    res.candle_updated_last = true;
                } else if bar.time > last_t {
                    store.append(bar);
                    res.candle_appended = true;
                } else {
                    warn(
                        quiet,
                        &format!(
                            "stdin: ignoring out-of-order candle timestamp {} < last {}",
                            bar.time, last_t
                        ),
                    );
                }
            }
        }
        StreamEvent::Marker {
            time_ms,
            direction,
            price,
            text,
        } => {
            let count = store.count();
            if count == 0 || time_ms < store.time[0] || time_ms > store.time[count - 1] {
                warn(
                    quiet,
                    &format!("stdin: marker timestamp {time_ms} has no matching bar"),
                );
                return;
            }
            if let Some(bar_idx) = store.find_bar_index_by_time(time_ms) {
                let mut m = ChartMarker::new(bar_idx, direction);
                m.price = price;
                m.text = text;
                store.add_marker(m);
                res.markers_changed = true;
            }
        }
        StreamEvent::SeriesValue { id, value } => {
            append_series_value(store, &id, value);
            res.series_changed = true;
        }
    }
}

pub fn append_series_value(store: &mut CandleStore, id: &str, value: Option<f64>) {
    let target_len = store.count();
    if let Some(ind) = store.indicators.iter_mut().find(|i| i.id == id) {
        if ind.values.len() + 1 < target_len {
            ind.values.resize(target_len - 1, None);
        }
        if ind.values.len() == target_len && !ind.values.is_empty() {
            // Update last if already at target_len (e.g. update_last_candle)
            let last = ind.values.len() - 1;
            ind.values[last] = value;
        } else {
            ind.values.push(value);
        }
    } else {
        let mut values = vec![None; target_len.saturating_sub(1)];
        values.push(value);
        let color = algo_palette_color("blue").unwrap();
        let ind = HostIndicator::new(id, color, values).with_id(id);
        store.add_indicator(ind);
    }
}
