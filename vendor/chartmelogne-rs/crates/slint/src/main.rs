use chartmelogne_core::candle_store::{validate_candle_data, CandleStore};
use chartmelogne_core::types::{CandleData, ChartType};
use chartmelogne_slint::cli::{
    fail, parse_cli_args, print_help, BackendChoice, InputSource, EXIT_BAD_ARGS, EXIT_BAD_DATA,
    EXIT_GPU_FAILED, EXIT_OK,
};
use chartmelogne_slint::loader::{load_candles, load_markers_csv, load_series_csv};
use chartmelogne_slint::manifest::load_manifest;
use chartmelogne_slint::screenshot::render_screenshot;
use chartmelogne_slint::stream::start_stdin_stream;
use chartmelogne_slint::{run_chart_app_with_stream, run_dashboard_app, ChartAppConfig};
use std::env;
use std::path::PathBuf;

fn main() {
    let args = match parse_cli_args(env::args().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => {
            print_help();
            std::process::exit(EXIT_OK);
        }
        Err(e) => fail(EXIT_BAD_ARGS, &e),
    };

    // Configure wgpu backend preference (default: DX12, then Vulkan)
    match args.backend {
        BackendChoice::Dx12 => env::set_var("WGPU_BACKEND", "dx12"),
        BackendChoice::Vulkan => env::set_var("WGPU_BACKEND", "vulkan"),
        BackendChoice::Auto => {
            if env::var_os("WGPU_BACKEND").is_none() {
                env::set_var("WGPU_BACKEND", "dx12,vulkan");
            }
        }
    }

    let mut marker_paths: Vec<PathBuf> = Vec::new();
    let mut series_specs = Vec::new();
    let mut manifest_title: Option<String> = None;
    let mut manifest_symbol: Option<String> = None;

    let (candle_data, stream_rx) = match &args.input {
        InputSource::StdinNdjson => {
            if args.screenshot.is_some() {
                fail(EXIT_BAD_ARGS, "--screenshot cannot be used with stdin '-' stream");
            }
            let (first_bar, rx) = match start_stdin_stream(args.quiet) {
                Ok(res) => res,
                Err(e) => fail(EXIT_BAD_DATA, &e),
            };
            let data = CandleData {
                time: vec![first_bar.time],
                open: vec![first_bar.open],
                high: vec![first_bar.high],
                low: vec![first_bar.low],
                close: vec![first_bar.close],
                volume: vec![first_bar.volume],
                flags: None,
            };
            marker_paths.extend(args.markers.clone());
            series_specs.extend(args.series.clone());
            (data, Some(rx))
        }
        InputSource::Manifest(manifest_path) => {
            let m = match load_manifest(manifest_path) {
                Ok(m) => m,
                Err(e) => fail(EXIT_BAD_DATA, &e),
            };
            manifest_title = m.title;
            manifest_symbol = m.symbol;
            marker_paths = m.marker_paths;
            series_specs = m.series_specs;
            // CLI flags override/extend manifest
            if !args.markers.is_empty() {
                marker_paths = args.markers.clone();
            }
            if !args.series.is_empty() {
                series_specs = args.series.clone();
            }
            let data = match load_candles(&m.candles_path, args.quiet) {
                Ok(d) => d,
                Err(e) => fail(EXIT_BAD_DATA, &e),
            };
            (data, None)
        }
        InputSource::Candles(candles_path) => {
            marker_paths = args.markers.clone();
            series_specs = args.series.clone();
            let data = match load_candles(candles_path, args.quiet) {
                Ok(d) => d,
                Err(e) => fail(EXIT_BAD_DATA, &e),
            };
            (data, None)
        }
    };

    if candle_data.time.is_empty() {
        fail(EXIT_BAD_DATA, "Input contains 0 candles");
    }
    if let Some(err) = validate_candle_data(&candle_data, candle_data.time.len()) {
        fail(
            EXIT_BAD_DATA,
            &format!("Candle validation failed at bar {}: {}", err.index, err.reason),
        );
    }

    // Build a CandleStore to resolve markers by time and align indicator series
    let mut resolver_store = CandleStore::new(candle_data.time.len(), 330);
    if let Err(e) = resolver_store.set_data(&candle_data, true) {
        fail(EXIT_BAD_DATA, &format!("CandleStore error at {}: {}", e.index, e.reason));
    }

    let mut markers = Vec::new();
    for mp in &marker_paths {
        match load_markers_csv(mp, &resolver_store, args.quiet) {
            Ok(mut ms) => markers.append(&mut ms),
            Err(e) => fail(EXIT_BAD_DATA, &e),
        }
    }

    let mut indicators = Vec::new();
    for sp in &series_specs {
        match load_series_csv(sp, &resolver_store, args.quiet) {
            Ok(ind) => indicators.push(ind),
            Err(e) => fail(EXIT_BAD_DATA, &e),
        }
    }

    let symbol = args.symbol.clone().or(manifest_symbol);
    let title = args
        .title
        .clone()
        .or(manifest_title)
        .or_else(|| symbol.as_ref().map(|s| format!("ChartMelogne - {s}")));

    let has_indicators = !indicators.is_empty() || stream_rx.is_some();
    let config = ChartAppConfig {
        candle_data,
        utc_offset_minutes: 330,
        allow_zoom: args.allow_zoom.unwrap_or(true),
        allow_pan: args.allow_pan.unwrap_or(true),
        show_crosshair: args.show_crosshair.unwrap_or(true),
        show_tooltip: true,
        show_axes: args.show_axes.unwrap_or(true),
        chart_type: args.chart_type.unwrap_or(ChartType::Candlestick),
        show_volume: args.show_volume.unwrap_or(true),
        show_indicators: args.show_indicators.unwrap_or(has_indicators),
        indicators,
        show_markers: true,
        markers,
        tooltip_theme: Default::default(),
        marker_hit_radius_px: 12.0,
        background_color: args
            .background_color
            .unwrap_or([0.0745, 0.0902, 0.1333, 1.0]),
        up_color: args.up_color.unwrap_or([0.0314, 0.600, 0.506, 1.0]),
        down_color: args.down_color.unwrap_or([0.937, 0.325, 0.314, 1.0]),
        initial_bars_visible: args.initial_bars_visible,
        initial_from: args.initial_from,
        title,
    };

    if let Some(ref out_png) = args.screenshot {
        if let Err((code, msg)) = render_screenshot(&config, args.backend, out_png) {
            fail(code, &msg);
        }
        std::process::exit(EXIT_OK);
    }

    let res = if args.dashboard {
        run_dashboard_app(config)
    } else {
        run_chart_app_with_stream(config, stream_rx, args.quiet)
    };

    if let Err(e) = res {
        fail(EXIT_GPU_FAILED, &format!("GPU/window initialization failed: {e}"));
    }
}
