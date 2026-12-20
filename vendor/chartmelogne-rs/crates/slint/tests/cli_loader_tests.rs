use chartmelogne_core::candle_store::CandleStore;
use chartmelogne_core::types::MarkerDirection;
use chartmelogne_slint::cli::{
    algo_palette_color, parse_cli_args, parse_series_spec, BackendChoice, InputSource, SeriesKind,
    SeriesPane,
};
use chartmelogne_slint::loader::{
    load_candles, load_markers_csv, load_series_csv, parse_timestamp_ms, RAW_MAGIC,
};
use chartmelogne_slint::manifest::load_manifest;
use chartmelogne_slint::stream::{apply_stream_event, parse_ndjson_line, StreamBatchResult};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("chartmelogne_test_{name}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_cli_parsing_and_series_opts() {
    let args = parse_cli_args(vec![
        "SBIN.csv".into(),
        "--markers".into(),
        "trades.csv".into(),
        "--series".into(),
        r"C:\data\ema20.csv:overlay,color=blue,kind=line,column=ema".into(),
        "--backend".into(),
        "vulkan".into(),
        "--title".into(),
        "SBIN 1m".into(),
        "--screenshot".into(),
        "out.png".into(),
        "--symbol".into(),
        "SBIN".into(),
        "--quiet".into(),
    ])
    .unwrap()
    .unwrap();

    assert!(matches!(args.input, InputSource::Candles(ref p) if p == &PathBuf::from("SBIN.csv")));
    assert_eq!(args.markers, vec![PathBuf::from("trades.csv")]);
    assert_eq!(args.series.len(), 1);
    assert_eq!(args.series[0].path, PathBuf::from(r"C:\data\ema20.csv"));
    assert_eq!(args.series[0].pane, SeriesPane::Overlay);
    assert_eq!(args.series[0].kind, SeriesKind::Line);
    assert_eq!(args.series[0].column.as_deref(), Some("ema"));
    assert_eq!(args.backend, BackendChoice::Vulkan);
    assert_eq!(args.title.as_deref(), Some("SBIN 1m"));
    assert_eq!(args.screenshot, Some(PathBuf::from("out.png")));
    assert_eq!(args.symbol.as_deref(), Some("SBIN"));
    assert!(args.quiet);

    // Manifest and stdin detection
    let m = parse_cli_args(vec!["run.toml".into()]).unwrap().unwrap();
    assert!(matches!(m.input, InputSource::Manifest(_)));

    let s = parse_cli_args(vec!["-".into()]).unwrap().unwrap();
    assert!(matches!(s.input, InputSource::StdinNdjson));

    // Missing input fails
    assert!(parse_cli_args(vec!["--quiet".into()]).is_err());

    // Non-palette color fails
    assert!(parse_series_spec("ema.csv:color=purple").is_err());
    assert!(algo_palette_color("grey").is_ok());
    assert!(algo_palette_color("green").is_ok());
    assert!(algo_palette_color("red").is_ok());
    assert!(algo_palette_color("yellow").is_ok());
    assert!(algo_palette_color("blue").is_ok());
}

#[test]
fn test_timestamp_normalization() {
    // Epoch seconds -> ms
    assert_eq!(parse_timestamp_ms("1700000000").unwrap(), 1_700_000_000_000);
    // Epoch ms -> ms
    assert_eq!(
        parse_timestamp_ms("1700000000123").unwrap(),
        1_700_000_000_123
    );
    // ISO-8601 UTC
    assert_eq!(
        parse_timestamp_ms("2024-01-01T00:00:00Z").unwrap(),
        1_704_067_200_000
    );
    // ISO-8601 with +05:30 offset
    assert_eq!(
        parse_timestamp_ms("2024-01-01T05:30:00+05:30").unwrap(),
        1_704_067_200_000
    );
}

#[test]
fn test_csv_candles_sort_dedup_and_validation() {
    let dir = temp_dir("candles");
    let csv_path = dir.join("candles.csv");
    // Unsorted + duplicate timestamp 1700000060 + mixed case header + no volume column
    fs::write(
        &csv_path,
        "Time,Open,HIGH,low,Close\n\
         1700000120,102,105,101,104\n\
         1700000060,100,102,99,101\n\
         1700000060,100,103,99,102\n",
    )
    .unwrap();

    let data = load_candles(&csv_path, true).unwrap();
    assert_eq!(data.time.len(), 2);
    assert_eq!(data.time[0], 1_700_000_060_000.0);
    // Duplicate kept last row (close = 102)
    assert_eq!(data.close[0], 102.0);
    assert_eq!(data.time[1], 1_700_000_120_000.0);
    assert_eq!(data.volume, vec![0, 0]);

    // Invalid OHLC fails with row number
    let bad_path = dir.join("bad.csv");
    fs::write(&bad_path, "time,open,high,low,close\n1700000000,100,95,90,92\n").unwrap();
    let err = load_candles(&bad_path, true).unwrap_err();
    assert!(err.contains("row 2"), "unexpected error: {err}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_raw_binary_candles() {
    let dir = temp_dir("raw");
    let bin_path = dir.join("candles.cmln");

    let mut buf = Vec::new();
    buf.extend_from_slice(RAW_MAGIC);
    buf.extend_from_slice(&1u32.to_le_bytes()); // version 1
    buf.extend_from_slice(&2u64.to_le_bytes()); // count 2
    buf.push(1u8); // has_volume
    buf.extend_from_slice(&[0u8; 7]); // reserved

    // time: [i64; 2]
    buf.extend_from_slice(&1_700_000_000_000i64.to_le_bytes());
    buf.extend_from_slice(&1_700_000_060_000i64.to_le_bytes());
    // open, high, low, close: [f32; 2] each
    for v in [100.0f32, 101.0, 105.0, 106.0, 99.0, 100.0, 101.0, 104.0] {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    // volume: [u32; 2]
    buf.extend_from_slice(&500u32.to_le_bytes());
    buf.extend_from_slice(&800u32.to_le_bytes());

    fs::write(&bin_path, &buf).unwrap();
    let data = load_candles(&bin_path, true).unwrap();
    assert_eq!(data.time.len(), 2);
    assert_eq!(data.open, vec![100.0, 101.0]);
    assert_eq!(data.volume, vec![500, 800]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_markers_and_series_and_manifest() {
    let dir = temp_dir("manifest");
    let candles_path = dir.join("SBIN.csv");
    fs::write(
        &candles_path,
        "time,open,high,low,close,volume\n\
         1700000000,100,102,99,101,1000\n\
         1700000060,101,104,100,103,1200\n\
         1700000120,103,105,102,104,900\n",
    )
    .unwrap();

    let markers_path = dir.join("trades.csv");
    fs::write(
        &markers_path,
        "entry_time,exit_time,side,id\n\
         1700000000,1700000120,buy,T1\n\
         1700000060,1800000000,sell,T2\n",
    )
    .unwrap();

    let series_path = dir.join("ema20.csv");
    fs::write(&series_path, "ema\n\n101.5\n").unwrap();

    let manifest_path = dir.join("chart.toml");
    fs::write(
        &manifest_path,
        r#"
title = "SBIN Test"
[candles]
path = "SBIN.csv"

[[markers]]
path = "trades.csv"

[[series]]
path = "ema20.csv"
column = "ema"
pane = "overlay"
color = "blue"
"#,
    )
    .unwrap();

    let m = load_manifest(&manifest_path).unwrap();
    assert_eq!(m.title.as_deref(), Some("SBIN Test"));
    let data = load_candles(&m.candles_path, true).unwrap();
    let mut store = CandleStore::new(data.time.len(), 330);
    store.set_data(&data, true).unwrap();

    let markers = load_markers_csv(&m.marker_paths[0], &store, true).unwrap();
    // T1 -> 2 markers (bar 0 Up, bar 2 Down); T2 -> entry bar 1 Down, exit unmatched (skipped)
    assert_eq!(markers.len(), 3);
    assert_eq!(markers[0].candle_index, Some(0));
    assert_eq!(markers[0].direction, MarkerDirection::Up);
    assert_eq!(markers[1].candle_index, Some(2));
    assert_eq!(markers[1].direction, MarkerDirection::Down);
    assert_eq!(markers[2].candle_index, Some(1));
    assert_eq!(markers[2].direction, MarkerDirection::Down);
    assert!(markers[0].time.is_none());

    let ind = load_series_csv(&m.series_specs[0], &store, true).unwrap();
    assert_eq!(ind.values.len(), 3);
    assert_eq!(ind.values[0], None);
    assert_eq!(ind.values[1], Some(101.5));
    assert_eq!(ind.values[2], None); // NaN-padded

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_ndjson_stream_events() {
    let mut store = CandleStore::new(16, 330);
    let mut batch = StreamBatchResult::default();

    let ev1 = parse_ndjson_line(r#"{"t":1700000000,"o":100,"h":105,"l":99,"c":102,"v":500}"#).unwrap();
    apply_stream_event(&mut store, ev1, true, &mut batch);
    assert_eq!(store.count(), 1);
    assert!(batch.candle_appended);

    // Same timestamp -> update_last
    let ev2 = parse_ndjson_line(r#"{"t":1700000000,"o":100,"h":106,"l":99,"c":104,"v":700}"#).unwrap();
    apply_stream_event(&mut store, ev2, true, &mut batch);
    assert_eq!(store.count(), 1);
    assert_eq!(store.get_close(0), 104.0);
    assert!(batch.candle_updated_last);

    // Older timestamp -> ignored
    let ev_old = parse_ndjson_line(r#"{"t":1699999940,"o":98,"h":99,"l":97,"c":98,"v":100}"#).unwrap();
    apply_stream_event(&mut store, ev_old, true, &mut batch);
    assert_eq!(store.count(), 1);

    // Marker + series
    let ev_m = parse_ndjson_line(r#"{"type":"marker","t":1700000000,"kind":"up"}"#).unwrap();
    apply_stream_event(&mut store, ev_m, true, &mut batch);
    assert_eq!(store.markers.len(), 1);

    let ev_s = parse_ndjson_line(r#"{"type":"series","id":"ema20","v":101.25}"#).unwrap();
    apply_stream_event(&mut store, ev_s, true, &mut batch);
    assert_eq!(store.indicators.len(), 1);
    assert_eq!(store.indicators[0].values, vec![Some(101.25)]);
}
