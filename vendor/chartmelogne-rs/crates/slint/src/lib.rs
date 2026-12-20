pub mod cli;
pub mod loader;
pub mod manifest;
pub mod screenshot;
pub mod stream;

pub use chartmelogne_core::{
    candle_store::{CandleStore, MarkerHit},
    format::{format_volume, to_fixed},
    price_axis::{generate_price_ticks_into, PriceTickOptions},
    synthetic::{compute_ema, compute_sma, generate_synthetic_candles, SyntheticDataOptions},
    time_axis::{TimeAxis, TimeAxisOptions},
    tooltip::{compute_tooltip_placement, TooltipPlacement},
    types::{
        CandleData, ChartMarker, ChartType, HostIndicator, MarkerDirection, MarkerTooltip,
        TooltipRow, TooltipTheme, TooltipTone, ViewportMode,
    },
    viewport::Viewport,
};
pub use chartmelogne_render::{ChartRenderer, ViewParams};
pub use slint::wgpu_30::wgpu;
pub use slint::{ComponentHandle, ModelRc, VecModel};

slint::include_modules!();

pub struct ChartAppConfig {
    pub candle_data: CandleData,
    pub utc_offset_minutes: i32,
    pub allow_zoom: bool,
    pub allow_pan: bool,
    pub show_crosshair: bool,
    pub show_tooltip: bool,
    pub show_axes: bool,
    pub chart_type: ChartType,
    pub show_volume: bool,
    pub show_indicators: bool,
    pub indicators: Vec<HostIndicator>,
    pub show_markers: bool,
    pub markers: Vec<ChartMarker>,
    pub tooltip_theme: TooltipTheme,
    pub marker_hit_radius_px: f32,
    pub background_color: [f32; 4],
    pub up_color: [f32; 4],
    pub down_color: [f32; 4],
    pub initial_bars_visible: Option<f64>,
    pub initial_from: Option<f64>,
    pub title: Option<String>,
}

impl Default for ChartAppConfig {
    fn default() -> Self {
        let options = SyntheticDataOptions {
            count: 450_000,
            start_price: 1000.0,
            seed: 1337,
            ..Default::default()
        };
        let candle_data = generate_synthetic_candles(options);

        // Host provides pre-calculated indicators
        let ema20 = compute_ema(&candle_data.close, 20);
        let sma50 = compute_sma(&candle_data.close, 50);

        let indicators = vec![
            HostIndicator::new("EMA 20", [0.941, 0.725, 0.043, 1.0], ema20),
            HostIndicator::new("SMA 50", [0.612, 0.153, 0.690, 1.0], sma50),
        ];

        // Host provides markers: pre-mapped (index), auto-mapped (timestamp), and stacking
        let mut markers = Vec::new();
        if candle_data.time.len() > 150 {
            // Pre-mapped by candle index: placed below candle low
            markers.push(ChartMarker::up(50).with_text("BUY"));
            // Second marker on the same candle: automatically stacks below the first
            markers.push(ChartMarker::up(50).with_text("BUY 2"));
            // Auto-mapped from timestamp: placed above candle high
            markers.push(ChartMarker::down_at_time(candle_data.time[120]).with_text("SELL"));
        }

        Self {
            candle_data,
            utc_offset_minutes: 330,
            allow_zoom: true,
            allow_pan: true,
            show_crosshair: true,
            show_tooltip: true,
            show_axes: true,
            chart_type: ChartType::Candlestick,
            show_volume: true,
            show_indicators: true,
            indicators,
            show_markers: true,
            markers,
            tooltip_theme: TooltipTheme::default(),
            marker_hit_radius_px: 12.0,
            background_color: [0.0745, 0.0902, 0.1333, 1.0], // #131722
            up_color: [0.0314, 0.600, 0.506, 1.0],           // #089981
            down_color: [0.937, 0.325, 0.314, 1.0],         // #ef5350
            initial_bars_visible: None,
            initial_from: None,
            title: None,
        }
    }
}

pub struct ChartAppState {
    pub store: CandleStore,
    pub viewport: Viewport,
    pub time_axis: TimeAxis,
    pub last_drag_x: f32,
    pub last_drag_y: f32,
    pub is_dragging: bool,
    pub crosshair_active: bool,
    pub crosshair_screen_x: f32,
    pub crosshair_screen_y: f32,
    pub allow_zoom: bool,
    pub allow_pan: bool,
    pub show_crosshair: bool,
    pub show_tooltip: bool,
    pub show_axes: bool,
    pub chart_type: ChartType,
    pub show_volume: bool,
    pub show_indicators: bool,
    pub tooltip_theme: TooltipTheme,
    pub marker_hit_radius_px: f32,
    pub hovered_marker_pos: Option<usize>,
    pub hovered_marker_id: Option<String>,
    pub drag_start_x: f32,
    pub drag_start_y: f32,
    pub last_emitted_from: f64,
    pub last_emitted_to: f64,
    pub background_color: [f32; 4],
    pub up_color: [f32; 4],
    pub down_color: [f32; 4],
    pub chart_dirty: bool,
    pub prev_y_min: f64,
    pub prev_y_max: f64,
    pub prev_phys_h: u32,
    pub prev_grid_y: Vec<f32>,
    pub stream_gpu_sync: bool,
}

impl ChartAppState {
    pub fn set_visible_range(&mut self, start: f64, end: f64) {
        let from_clamped = start.max(0.0);
        let to_clamped = end.max(from_clamped + 5.0);
        self.viewport.set_visible_range(from_clamped, to_clamped);
        if self.viewport.y_mode == ViewportMode::Auto {
            let (min_p, max_p) = self.store.get_visible_min_max(
                self.viewport.from_index,
                self.viewport.from_index + self.viewport.bars_visible,
            );
            self.viewport.update_auto_y(min_p, max_p, true);
        }
        self.chart_dirty = true;
    }

    pub fn get_visible_range(&self) -> (f64, f64) {
        (
            self.viewport.from_index,
            self.viewport.from_index + self.viewport.bars_visible,
        )
    }

    pub fn get_visible_time_range(&self) -> (f64, f64) {
        let count = self.store.count();
        if count == 0 {
            return (0.0, 0.0);
        }
        let i0 = (self.viewport.from_index.floor().max(0.0) as usize).min(count - 1);
        let i1 = ((self.viewport.from_index + self.viewport.bars_visible)
            .ceil()
            .max(0.0) as usize)
            .min(count - 1);
        (self.store.time[i0], self.store.time[i1])
    }
}

#[inline]
pub fn rgba_to_slint_color(c: [f32; 4]) -> slint::Color {
    slint::Color::from_argb_u8(
        (c[3].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

/// Macro that connects full chart interaction (panning, wheel zoom, tick generation,
/// cursor crosshair, host-provided indicators, and wgpu 30 rendering loop) to any Slint window
/// or component exposing the ChartWidget property and callback interface.
#[macro_export]
macro_rules! attach_chart_controller {
    ($ui_expr:expr, $config_expr:expr) => {{
        use std::cell::RefCell;
        use std::rc::Rc;
        use $crate::{
            compute_tooltip_placement, format_volume, generate_price_ticks_into,
            rgba_to_slint_color, to_fixed, CandleStore, ChartAppState, ChartRenderer,
            IndicatorUi, ModelRc, PriceTickOptions, PriceTickUi, TimeAxis, TimeAxisOptions,
            TimeTickUi, TooltipRowUi, TooltipTone, VecModel, ViewParams, Viewport, ViewportMode,
        };
        use $crate::wgpu;

        let ui = $ui_expr;
        let config = $config_expr;

        ui.set_allow_zoom(config.allow_zoom);
        ui.set_allow_pan(config.allow_pan);
        ui.set_show_crosshair(config.show_crosshair);
        ui.set_show_tooltip(config.show_tooltip);
        ui.set_show_axes(config.show_axes);
        ui.set_chart_type(config.chart_type.to_string().into());
        ui.set_show_volume(config.show_volume);
        ui.set_show_indicators(config.show_indicators);

        let tt = &config.tooltip_theme;
        ui.set_tooltip_bg(rgba_to_slint_color(tt.background));
        ui.set_tooltip_border_color(rgba_to_slint_color(tt.border_color));
        ui.set_tooltip_border_width(tt.border_width);
        ui.set_tooltip_radius(tt.border_radius);
        ui.set_tooltip_padding_x(tt.padding_x);
        ui.set_tooltip_padding_y(tt.padding_y);
        ui.set_tooltip_title_color(rgba_to_slint_color(tt.title_color));
        ui.set_tooltip_label_color(rgba_to_slint_color(tt.label_color));
        ui.set_tooltip_neutral_color(rgba_to_slint_color(tt.neutral_color));
        ui.set_tooltip_positive_color(rgba_to_slint_color(tt.positive_color));
        ui.set_tooltip_negative_color(rgba_to_slint_color(tt.negative_color));
        ui.set_tooltip_title_font_size(tt.title_font_size);
        ui.set_tooltip_label_font_size(tt.label_font_size);
        ui.set_tooltip_value_font_size(tt.value_font_size);
        ui.set_tooltip_label_font_family(tt.label_font_family.clone().into());
        ui.set_tooltip_value_font_family(tt.value_font_family.clone().into());

        let up_slint_color = slint::Color::from_argb_u8(
            (config.up_color[3].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.up_color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.up_color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.up_color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        );
        let down_slint_color = slint::Color::from_argb_u8(
            (config.down_color[3].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.down_color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.down_color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.down_color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        );
        let bg_slint_color = slint::Color::from_argb_u8(
            (config.background_color[3].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.background_color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.background_color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (config.background_color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        );
        ui.set_background_color(bg_slint_color);
        ui.set_up_color(up_slint_color);
        ui.set_down_color(down_slint_color);

        let count = config.candle_data.time.len();
        let mut store = CandleStore::new(count, config.utc_offset_minutes);
        store
            .set_data(&config.candle_data, true)
            .expect("CandleStore set_data failed");

        for ind in &config.indicators {
            store.add_indicator(ind.clone());
        }

        for m in &config.markers {
            store.add_marker(m.clone());
        }
        store.ensure_marker_index();

        let mut viewport = Viewport::new(chartmelogne_core::viewport::ViewportOptions::default());
        viewport.set_total_bars(count);
        let initial_bars_visible = config.initial_bars_visible.unwrap_or_else(|| {
            let ui_bars = ui.get_visible_bars() as f64;
            if ui_bars > 10.0 && (ui_bars - 300.0).abs() > 0.01 {
                ui_bars
            } else {
                300.0
            }
        });
        let initial_from = config.initial_from.unwrap_or_else(|| {
            let ui_from = ui.get_visible_from() as f64;
            if ui_from > 0.0 {
                ui_from
            } else {
                (count as f64 - initial_bars_visible).max(0.0)
            }
        });
        viewport.set_visible_range(initial_from, initial_from + initial_bars_visible);
        ui.set_visible_bars(viewport.bars_visible as f32);
        ui.set_visible_from(viewport.from_index as f32);
        ui.set_visible_to((viewport.from_index + viewport.bars_visible) as f32);
        ui.set_total_bars(count as f32);
        ui.set_visible_range_str(format!("{} bars", viewport.bars_visible.round() as usize).into());

        let (min, max) = store.get_visible_min_max(viewport.from_index, viewport.from_index + viewport.bars_visible);
        viewport.update_auto_y(min, max, true);

        let time_axis = TimeAxis::new(TimeAxisOptions {
            utc_offset_minutes: Some(config.utc_offset_minutes),
            ..Default::default()
        });

        let init_from = viewport.from_index;
        let init_to = viewport.from_index + viewport.bars_visible;
        let state = Rc::new(RefCell::new(ChartAppState {
            store,
            viewport,
            time_axis,
            last_drag_x: 0.0,
            last_drag_y: 0.0,
            is_dragging: false,
            crosshair_active: false,
            crosshair_screen_x: 0.0,
            crosshair_screen_y: 0.0,
            allow_zoom: config.allow_zoom,
            allow_pan: config.allow_pan,
            show_crosshair: config.show_crosshair,
            show_tooltip: config.show_tooltip,
            show_axes: config.show_axes,
            chart_type: config.chart_type,
            show_volume: config.show_volume,
            show_indicators: config.show_indicators,
            tooltip_theme: config.tooltip_theme.clone(),
            marker_hit_radius_px: config.marker_hit_radius_px,
            hovered_marker_pos: None,
            hovered_marker_id: None,
            drag_start_x: 0.0,
            drag_start_y: 0.0,
            last_emitted_from: init_from,
            last_emitted_to: init_to,
            background_color: config.background_color,
            up_color: config.up_color,
            down_color: config.down_color,
            chart_dirty: true,
            prev_y_min: f64::NAN,
            prev_y_max: f64::NAN,
            prev_phys_h: 0,
            prev_grid_y: Vec::new(),
            stream_gpu_sync: false,
        }));

        let renderer_slot: Rc<RefCell<Option<ChartRenderer>>> = Rc::new(RefCell::new(None));

        // 1. Drag Start
        {
            let st_rc = Rc::clone(&state);
            ui.on_drag_started(move |x, y| {
                let mut st = st_rc.borrow_mut();
                st.is_dragging = true;
                st.drag_start_x = x;
                st.drag_start_y = y;
                st.last_drag_x = x;
                st.last_drag_y = y;
                st.crosshair_active = true;
                st.crosshair_screen_x = x;
                st.crosshair_screen_y = y;
            });
        }

        // 2. Dragged (Pan)
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_dragged(move |x, y| {
                let mut st = st_rc.borrow_mut();
                if st.is_dragging {
                    let dx = x - st.last_drag_x;
                    let dy = y - st.last_drag_y;
                    st.last_drag_x = x;
                    st.last_drag_y = y;
                    st.crosshair_active = true;
                    st.crosshair_screen_x = x;
                    st.crosshair_screen_y = y;

                    if st.allow_pan {
                        if let Some(ui) = ui_handle.upgrade() {
                            let dpr = ui.window().scale_factor();
                            st.viewport.pan_by_pixels((dx as f64) * (dpr as f64));

                            if st.viewport.y_mode == ViewportMode::Manual {
                                st.viewport.pan_y_by_pixels((dy as f64) * (dpr as f64));
                            }

                            let (vf, vt) = st.get_visible_range();
                            if (vf - st.last_emitted_from).abs() > 1e-6 || (vt - st.last_emitted_to).abs() > 1e-6 {
                                st.last_emitted_from = vf;
                                st.last_emitted_to = vt;
                                let (t0, t1) = st.get_visible_time_range();
                                ui.invoke_visible_range_changed(vf as f32, vt as f32);
                                ui.invoke_visible_time_range_changed(t0 as f32, t1 as f32);
                            }

                            st.chart_dirty = true;
                            ui.window().request_redraw();
                        }
                    } else if let Some(ui) = ui_handle.upgrade() {
                        ui.window().request_redraw();
                    }
                }
            });
        }

        // 3. Drag Ended (also detects marker click when drag distance <= 4px)
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_drag_ended(move || {
                let mut st = st_rc.borrow_mut();
                st.is_dragging = false;
                let dist = (st.last_drag_x - st.drag_start_x).hypot(st.last_drag_y - st.drag_start_y);
                if dist <= 4.0 {
                    if let Some(ui) = ui_handle.upgrade() {
                        let dpr = ui.window().scale_factor();
                        let plot_w = ui.get_plot_width();
                        let plot_h = ui.get_plot_height();
                        let cx = st.last_drag_x;
                        let cy = st.last_drag_y;
                        let vf = st.viewport.from_index;
                        let bv = st.viewport.bars_visible;
                        let ym = st.viewport.y_min;
                        let yx = st.viewport.y_max;
                        let rad = st.marker_hit_radius_px;
                        if let Some(hit) = st.store.hit_test_marker(cx, cy, vf, bv, ym, yx, plot_w, plot_h, dpr, rad) {
                            if let Some(id) = st.store.markers[hit.marker_index].id.clone() {
                                ui.invoke_marker_clicked(id.into());
                            }
                        }
                    }
                }
            });
        }

        // 4. Scrolled (Zoom)
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_scrolled(move |delta_y, cursor_x| {
                let mut st = st_rc.borrow_mut();
                if !st.allow_zoom {
                    return;
                }
                if let Some(ui) = ui_handle.upgrade() {
                    let dpr = ui.window().scale_factor();
                    let clamped_delta = (delta_y as f64).clamp(-120.0, 120.0);
                    let zoom_factor = (-clamped_delta * 0.0018).exp();
                    let cursor_px = (cursor_x as f64) * (dpr as f64);
                    st.viewport.zoom_at(cursor_px, zoom_factor);
                    let (vf, vt) = st.get_visible_range();
                    if (vf - st.last_emitted_from).abs() > 1e-6 || (vt - st.last_emitted_to).abs() > 1e-6 {
                        st.last_emitted_from = vf;
                        st.last_emitted_to = vt;
                        let (t0, t1) = st.get_visible_time_range();
                        ui.invoke_visible_range_changed(vf as f32, vt as f32);
                        ui.invoke_visible_time_range_changed(t0 as f32, t1 as f32);
                    }
                    st.chart_dirty = true;
                    ui.window().request_redraw();
                }
            });
        }

        // 5. Price Axis Scrolled (Vertical Zoom)
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_price_axis_scrolled(move |delta_y, cursor_y| {
                let mut st = st_rc.borrow_mut();
                if !st.allow_zoom {
                    return;
                }
                if let Some(ui) = ui_handle.upgrade() {
                    let dpr = ui.window().scale_factor();
                    let clamped_delta = (delta_y as f64).clamp(-120.0, 120.0);
                    let zoom_factor = (-clamped_delta * 0.0018).exp();
                    let cursor_py = (cursor_y as f64) * (dpr as f64);

                    st.viewport.y_mode = ViewportMode::Manual;
                    ui.set_auto_y_mode(false);
                    st.viewport.zoom_y_at(cursor_py, zoom_factor);
                    st.chart_dirty = true;
                    ui.window().request_redraw();
                }
            });
        }

        // 6. Toggle Auto Y Callback
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_toggle_auto_y(move || {
                let mut st = st_rc.borrow_mut();
                st.viewport.y_mode = if st.viewport.y_mode == ViewportMode::Auto {
                    ViewportMode::Manual
                } else {
                    ViewportMode::Auto
                };
                if let Some(ui) = ui_handle.upgrade() {
                    let is_auto = st.viewport.y_mode == ViewportMode::Auto;
                    ui.set_auto_y_mode(is_auto);
                    if is_auto {
                        let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                        st.viewport.update_auto_y(min_p, max_p, true);
                    }
                    st.chart_dirty = true;
                    ui.window().request_redraw();
                }
            });
        }

        // 7. Toggle Allow Zoom Callback
        {
            let st_rc = Rc::clone(&state);
            ui.on_toggle_allow_zoom(move |val| {
                let mut st = st_rc.borrow_mut();
                st.allow_zoom = val;
            });
        }

        // Toggle Allow Pan Callback
        {
            let st_rc = Rc::clone(&state);
            ui.on_toggle_allow_pan(move |val| {
                let mut st = st_rc.borrow_mut();
                st.allow_pan = val;
            });
        }

        // Toggle Show Crosshair Callback
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_toggle_show_crosshair(move |val| {
                let mut st = st_rc.borrow_mut();
                st.show_crosshair = val;
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_show_crosshair(val);
                    ui.window().request_redraw();
                }
            });
        }

        // 8. Toggle Show Axes Callback
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_toggle_show_axes(move |val| {
                let mut st = st_rc.borrow_mut();
                st.show_axes = val;
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.window().request_redraw();
                }
            });
        }

        // 9. Toggle Chart Type Callback
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_toggle_chart_type(move |val| {
                let mut st = st_rc.borrow_mut();
                use std::str::FromStr;
                if let Ok(ct) = chartmelogne_core::types::ChartType::from_str(val.as_str()) {
                    st.chart_type = ct;
                    st.chart_dirty = true;
                }
                if let Some(ui) = ui_handle.upgrade() {
                    ui.window().request_redraw();
                }
            });
        }

        // 10. Toggle Show Volume Callback
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_toggle_show_volume(move |val| {
                let mut st = st_rc.borrow_mut();
                st.show_volume = val;
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.window().request_redraw();
                }
            });
        }

        // 11. Toggle Show Indicators Callback
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_toggle_show_indicators(move |val| {
                let mut st = st_rc.borrow_mut();
                st.show_indicators = val;
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.window().request_redraw();
                }
            });
        }

        // 12. Pointer Moved (Crosshair, Marker Hit-Test, Tooltip, Host Events)
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_pointer_moved(move |x, y| {
                let mut st = st_rc.borrow_mut();
                st.crosshair_active = st.show_crosshair;
                st.crosshair_screen_x = x;
                st.crosshair_screen_y = y;

                if let Some(ui) = ui_handle.upgrade() {
                    ui.invoke_pointer_position_changed(x, y);

                    let dpr = ui.window().scale_factor();
                    let plot_w = ui.get_plot_width();
                    let plot_h = ui.get_plot_height();
                    let vf = st.viewport.from_index;
                    let bv = st.viewport.bars_visible;
                    let ym = st.viewport.y_min;
                    let yx = st.viewport.y_max;
                    let rad = st.marker_hit_radius_px;

                    let hit = st.store.hit_test_marker(x, y, vf, bv, ym, yx, plot_w, plot_h, dpr, rad);
                    let new_pos = hit.map(|h| h.marker_index);

                    if new_pos != st.hovered_marker_pos {
                        st.hovered_marker_pos = new_pos;
                        let new_id = new_pos.and_then(|idx| st.store.markers[idx].id.clone());
                        if new_id != st.hovered_marker_id {
                            st.hovered_marker_id = new_id.clone();
                            ui.invoke_marker_hovered(new_id.unwrap_or_default().into());
                        }

                        if st.show_tooltip {
                            if let (Some(h), Some(idx)) = (hit, new_pos) {
                                let marker = &st.store.markers[idx];
                                if let Some(ref payload) = marker.tooltip {
                                    let tt = &st.tooltip_theme;
                                    let max_chars = payload
                                        .rows
                                        .iter()
                                        .map(|r| r.label.len() + r.value.len() + 3)
                                        .chain(std::iter::once(payload.title.len()))
                                        .max()
                                        .unwrap_or(10);
                                    let est_w = (max_chars as f32 * tt.value_font_size * 0.62 + tt.padding_x * 2.0 + 16.0).max(120.0);
                                    let title_h = if payload.title.is_empty() { 0.0 } else { tt.title_font_size + 8.0 };
                                    let rows_h = payload.rows.len() as f32 * (tt.label_font_size.max(tt.value_font_size) + 6.0);
                                    let est_h = tt.padding_y * 2.0 + title_h + rows_h;

                                    let pos = compute_tooltip_placement(
                                        h.center_x_logical,
                                        h.center_y_logical,
                                        est_w,
                                        est_h,
                                        plot_w,
                                        plot_h,
                                        10.0,
                                        6.0,
                                    );

                                    let mut ui_rows = Vec::with_capacity(payload.rows.len());
                                    for r in &payload.rows {
                                        let col = match r.tone {
                                            TooltipTone::Neutral => tt.neutral_color,
                                            TooltipTone::Positive => tt.positive_color,
                                            TooltipTone::Negative => tt.negative_color,
                                        };
                                        ui_rows.push(TooltipRowUi {
                                            label: r.label.clone().into(),
                                            value: r.value.clone().into(),
                                            value_color: rgba_to_slint_color(col),
                                        });
                                    }
                                    ui.set_tooltip_x(pos.x);
                                    ui.set_tooltip_y(pos.y);
                                    ui.set_tooltip_title(payload.title.clone().into());
                                    ui.set_tooltip_rows(ModelRc::new(VecModel::from(ui_rows)));
                                    ui.set_tooltip_visible(true);
                                } else {
                                    ui.set_tooltip_visible(false);
                                }
                            } else {
                                ui.set_tooltip_visible(false);
                            }
                        } else {
                            ui.set_tooltip_visible(false);
                        }
                    }

                    if st.show_crosshair {
                        ui.window().request_redraw();
                    }
                }
            });
        }

        // 13. Pointer Left
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_pointer_left(move || {
                let mut st = st_rc.borrow_mut();
                st.crosshair_active = false;
                st.hovered_marker_pos = None;
                let had_id = st.hovered_marker_id.take().is_some();
                if let Some(ui) = ui_handle.upgrade() {
                    if had_id {
                        ui.invoke_marker_hovered("".into());
                    }
                    ui.set_tooltip_visible(false);
                    ui.set_crosshair_active(false);
                    ui.set_hud_active(false);
                    ui.window().request_redraw();
                }
            });
        }

        // 14. Navigation & Viewport Range Callbacks
        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_zoom_in(move || {
                let mut st = st_rc.borrow_mut();
                if st.allow_zoom {
                    let center_px = st.viewport.width_px / 2.0;
                    st.viewport.zoom_at(center_px, 0.8);
                    let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                    st.viewport.update_auto_y(min_p, max_p, true);
                    st.chart_dirty = true;
                    if let Some(ui) = ui_handle.upgrade() {
                        ui.set_visible_bars(st.viewport.bars_visible as f32);
                        ui.set_visible_from(st.viewport.from_index as f32);
                        ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                        ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                        ui.window().request_redraw();
                    }
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_zoom_out(move || {
                let mut st = st_rc.borrow_mut();
                if st.allow_zoom {
                    let center_px = st.viewport.width_px / 2.0;
                    st.viewport.zoom_at(center_px, 1.25);
                    let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                    st.viewport.update_auto_y(min_p, max_p, true);
                    st.chart_dirty = true;
                    if let Some(ui) = ui_handle.upgrade() {
                        ui.set_visible_bars(st.viewport.bars_visible as f32);
                        ui.set_visible_from(st.viewport.from_index as f32);
                        ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                        ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                        ui.window().request_redraw();
                    }
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_reset_zoom(move || {
                let mut st = st_rc.borrow_mut();
                let count = st.store.count() as f64;
                let default_bars = 300.0f64.min(count.max(10.0));
                let from = (count - default_bars).max(0.0);
                st.viewport.set_visible_range(from, from + default_bars);
                st.viewport.y_mode = ViewportMode::Auto;
                let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                st.viewport.update_auto_y(min_p, max_p, true);
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_auto_y_mode(true);
                    ui.set_visible_bars(st.viewport.bars_visible as f32);
                    ui.set_visible_from(st.viewport.from_index as f32);
                    ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                    ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                    ui.window().request_redraw();
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_scroll_to_end(move || {
                let mut st = st_rc.borrow_mut();
                let count = st.store.count() as f64;
                let bars = st.viewport.bars_visible;
                let from = (count - bars).max(0.0);
                st.viewport.set_visible_range(from, from + bars);
                let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                st.viewport.update_auto_y(min_p, max_p, true);
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_visible_bars(st.viewport.bars_visible as f32);
                    ui.set_visible_from(st.viewport.from_index as f32);
                    ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                    ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                    ui.window().request_redraw();
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_scroll_to_start(move || {
                let mut st = st_rc.borrow_mut();
                let bars = st.viewport.bars_visible;
                st.viewport.set_visible_range(0.0, bars);
                let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                st.viewport.update_auto_y(min_p, max_p, true);
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_visible_bars(st.viewport.bars_visible as f32);
                    ui.set_visible_from(st.viewport.from_index as f32);
                    ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                    ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                    ui.window().request_redraw();
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_pan_bars(move |delta_bars| {
                let mut st = st_rc.borrow_mut();
                if st.allow_pan {
                    let px = (delta_bars as f64) * st.viewport.px_per_bar();
                    st.viewport.pan_by_pixels(-px);
                    let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                    st.viewport.update_auto_y(min_p, max_p, true);
                    st.chart_dirty = true;
                    if let Some(ui) = ui_handle.upgrade() {
                        ui.set_visible_bars(st.viewport.bars_visible as f32);
                        ui.set_visible_from(st.viewport.from_index as f32);
                        ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                        ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                        ui.window().request_redraw();
                    }
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_set_visible_bars(move |bars| {
                let mut st = st_rc.borrow_mut();
                let target_bars = (bars as f64).clamp(10.0, 100_000.0);
                let right_edge = st.viewport.from_index + st.viewport.bars_visible;
                let new_from = (right_edge - target_bars).max(0.0);
                st.viewport.set_visible_range(new_from, new_from + target_bars);
                let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                st.viewport.update_auto_y(min_p, max_p, true);
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_visible_bars(st.viewport.bars_visible as f32);
                    ui.set_visible_from(st.viewport.from_index as f32);
                    ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                    ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                    ui.window().request_redraw();
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_set_visible_range(move |from, to| {
                let mut st = st_rc.borrow_mut();
                st.set_visible_range(from as f64, to as f64);
                let (vf, vt) = st.get_visible_range();
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_visible_bars(st.viewport.bars_visible as f32);
                    ui.set_visible_from(vf as f32);
                    ui.set_visible_to(vt as f32);
                    ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                    if (vf - st.last_emitted_from).abs() > 1e-6 || (vt - st.last_emitted_to).abs() > 1e-6 {
                        st.last_emitted_from = vf;
                        st.last_emitted_to = vt;
                        let (t0, t1) = st.get_visible_time_range();
                        ui.invoke_visible_range_changed(vf as f32, vt as f32);
                        ui.invoke_visible_time_range_changed(t0 as f32, t1 as f32);
                    }
                    ui.window().request_redraw();
                }
            });
        }

        {
            let st_rc = Rc::clone(&state);
            let ui_handle = ui.as_weak();
            ui.on_set_from_index(move |from| {
                let mut st = st_rc.borrow_mut();
                let from_clamped = (from as f64).max(0.0);
                let bars = st.viewport.bars_visible;
                st.viewport.set_visible_range(from_clamped, from_clamped + bars);
                let (min_p, max_p) = st.store.get_visible_min_max(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible);
                st.viewport.update_auto_y(min_p, max_p, true);
                st.chart_dirty = true;
                if let Some(ui) = ui_handle.upgrade() {
                    ui.set_visible_bars(st.viewport.bars_visible as f32);
                    ui.set_visible_from(st.viewport.from_index as f32);
                    ui.set_visible_to((st.viewport.from_index + st.viewport.bars_visible) as f32);
                    ui.set_visible_range_str(format!("{} bars", st.viewport.bars_visible.round() as usize).into());
                    ui.window().request_redraw();
                }
            });
        }

        // --- WGPU RENDERING NOTIFIER ---
        {
            let st_rc = Rc::clone(&state);
            let r_rc = Rc::clone(&renderer_slot);
            let ui_handle = ui.as_weak();

            if let Err(e) = ui.window().set_rendering_notifier(move |rendering_state, graphics_api| {
                let slint::GraphicsAPI::WGPU30 { device, queue, .. } = graphics_api else {
                    return;
                };

                match rendering_state {
                    slint::RenderingState::RenderingSetup => {
                        let mut renderer = ChartRenderer::new(device, queue, wgpu::TextureFormat::Rgba8Unorm);
                        let st = st_rc.borrow();
                        renderer.upload_all(&st.store.ohlc, st.store.count());
                        renderer.upload_volume(&st.store.volume_instances, st.store.count());

                        for ind in &st.store.indicators {
                            let rel_vals = st.store.get_indicator_relative_f32(ind);
                            renderer.upload_indicator(
                                &ind.id,
                                ind.color,
                                ind.line_width,
                                &rel_vals,
                                ind.values.len(),
                            );
                        }

                        let marker_instances = st.store.get_markers_gpu_instances();
                        if !marker_instances.is_empty() {
                            renderer.upload_markers(&marker_instances);
                        }

                        let mut r_slot = r_rc.borrow_mut();
                        *r_slot = Some(renderer);
                    }

                    slint::RenderingState::BeforeRendering => {
                        let Some(ui) = ui_handle.upgrade() else { return };

                        let dpr = ui.window().scale_factor();
                        let logical_w = ui.get_plot_width().max(64.0);
                        let logical_h = ui.get_plot_height().max(64.0);
                        let phys_w = ((logical_w as f64) * (dpr as f64)).round() as u32;
                        let phys_h = ((logical_h as f64) * (dpr as f64)).round() as u32;

                        let (view_params, needs_resize, should_render, stream_sync) = {
                            let mut st = st_rc.borrow_mut();
                            let stream_sync = st.stream_gpu_sync;
                            st.stream_gpu_sync = false;
                            let (cur_w, cur_h) = {
                                let r_slot = r_rc.borrow();
                                r_slot.as_ref().map(|r| (r.plot_width(), r.plot_height())).unwrap_or((0, 0))
                            };
                            let needs_resize = cur_w != phys_w || cur_h != phys_h;
                            let should_render = st.chart_dirty || needs_resize;
                            st.chart_dirty = false;

                            let ChartAppState {
                                ref mut store,
                                ref mut viewport,
                                ref mut time_axis,
                                crosshair_active,
                                crosshair_screen_x,
                                crosshair_screen_y,
                                allow_zoom,
                                allow_pan,
                                show_crosshair,
                                show_axes,
                                chart_type,
                                show_volume,
                                show_indicators,
                                background_color,
                                up_color,
                                down_color,
                                ref mut prev_y_min,
                                ref mut prev_y_max,
                                ref mut prev_phys_h,
                                ref mut prev_grid_y,
                                ..
                            } = *st;

                            let cur_up_color = slint::Color::from_argb_u8(
                                (up_color[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                                (up_color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                                (up_color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                                (up_color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                            );
                            let cur_down_color = slint::Color::from_argb_u8(
                                (down_color[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                                (down_color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                                (down_color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                                (down_color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                            );

                            if should_render {
                                viewport.set_size(phys_w as f64, phys_h as f64, dpr as f64);
                                let (min_p, max_p) = store.get_visible_min_max(viewport.from_index, viewport.from_index + viewport.bars_visible);
                                viewport.update_auto_y(min_p, max_p, true);

                                ui.set_visible_bars(viewport.bars_visible as f32);
                                ui.set_visible_from(viewport.from_index as f32);
                                ui.set_visible_to((viewport.from_index + viewport.bars_visible) as f32);
                                ui.set_total_bars(store.count() as f32);
                                ui.set_visible_range_str(format!("{} bars", viewport.bars_visible.round() as usize).into());
                            }

                            let y_min = viewport.y_min;
                            let y_max = viewport.y_max;
                            let y_span = y_max - y_min;
                            let y_scale = if y_span > 0.0 { (phys_h as f64) / y_span } else { 1.0 };
                            let px_per_bar = viewport.px_per_bar();
                            let from_index = viewport.from_index;
                            let bars_visible = viewport.bars_visible;

                            let mut grid_y = Vec::new();
                            let mut grid_x = Vec::new();

                            // 1 & 2. Generate Ticks and Grid (if show_axes and should_render)
                            if show_axes && should_render {
                                let price_scale_changed = (y_min - *prev_y_min).abs() > 1e-6
                                    || (y_max - *prev_y_max).abs() > 1e-6
                                    || phys_h != *prev_phys_h;

                                if price_scale_changed {
                                    let mut price_ticks = Vec::new();
                                    generate_price_ticks_into(y_min, y_max, phys_h as f64, &PriceTickOptions::default(), &mut price_ticks);
                                    let mut ui_price_ticks = Vec::with_capacity(price_ticks.len());
                                    prev_grid_y.clear();
                                    prev_grid_y.reserve(price_ticks.len());

                                    for tick in &price_ticks {
                                        let y_phys = (phys_h as f64) - (tick.price - y_min) * y_scale;
                                        if y_phys >= 0.0 && y_phys <= (phys_h as f64) {
                                            prev_grid_y.push(y_phys as f32);
                                            let y_logical = (y_phys / (dpr as f64)) as f32;
                                            ui_price_ticks.push(PriceTickUi {
                                                y_px: y_logical,
                                                label: tick.label.clone().into(),
                                            });
                                        }
                                    }

                                    ui.set_price_ticks(ModelRc::new(VecModel::from(ui_price_ticks)));
                                    *prev_y_min = y_min;
                                    *prev_y_max = y_max;
                                    *prev_phys_h = phys_h;
                                }
                                grid_y.extend_from_slice(prev_grid_y);

                                let time_ticks = time_axis.generate_ticks(
                                    &store.time,
                                    store.count(),
                                    from_index,
                                    bars_visible,
                                    phys_w as f64,
                                    Some(&store.day_starts),
                                    Some(store.day_count),
                                );
                                let mut ui_time_ticks = Vec::with_capacity(time_ticks.len());
                                grid_x.reserve(time_ticks.len());

                                for tick in time_ticks {
                                    let x_phys = (tick.bar_index as f64 + 0.5 - from_index) * px_per_bar;
                                    if x_phys >= 0.0 && x_phys <= (phys_w as f64) {
                                        grid_x.push(x_phys as f32);
                                        let x_logical = (x_phys / (dpr as f64)) as f32;
                                        ui_time_ticks.push(TimeTickUi {
                                            x_px: x_logical,
                                            label: tick.label.clone().into(),
                                        });
                                    }
                                }

                                ui.set_time_ticks(ModelRc::new(VecModel::from(ui_time_ticks)));
                            }

                            // 3. Last Price line and badge
                            if show_axes && should_render && store.count() > 0 {
                                let last_idx = store.count() - 1;
                                let last_close = store.get_close(last_idx);
                                let last_open = store.get_open(last_idx);
                                let is_up = last_close >= last_open;

                                let last_y_phys = (phys_h as f64) - (last_close - y_min) * y_scale;
                                let last_y_logical = (last_y_phys / (dpr as f64)) as f32;

                                ui.set_last_price_visible(true);
                                ui.set_last_price_y(last_y_logical);
                                ui.set_last_price_str(to_fixed(last_close, 2).into());
                                ui.set_last_price_color(if is_up {
                                    cur_up_color
                                } else {
                                    cur_down_color
                                });
                            } else if !show_axes {
                                ui.set_last_price_visible(false);
                            }

                            // 4. Crosshair, OHLC HUD, and TradingView Style Indicator List
                            let active_idx = if crosshair_active && logical_w > 0.0 && logical_h > 0.0 {
                                let cx_phys = (crosshair_screen_x as f64) * (dpr as f64);
                                let cy_phys = (crosshair_screen_y as f64) * (dpr as f64);

                                if cx_phys >= 0.0 && cx_phys <= (phys_w as f64) && cy_phys >= 0.0 && cy_phys <= (phys_h as f64) {
                                    let hovered_idx = (from_index + cx_phys / px_per_bar - 0.5)
                                        .round()
                                        .max(0.0)
                                        .min((store.count() - 1) as f64) as usize;

                                    let snapped_x_phys = (hovered_idx as f64 + 0.5 - from_index) * px_per_bar;
                                    let snapped_x_logical = (snapped_x_phys / (dpr as f64)) as f32;

                                    let hover_price = y_min + ((phys_h as f64) - cy_phys) / y_scale;
                                    let hover_time = store.time[hovered_idx];
                                    let parts = time_axis.get_local_parts(hover_time);
                                    let time_badge_str = format!("{} {:02}:{:02}", parts.day, parts.hours, parts.minutes);

                                    ui.set_crosshair_active(show_crosshair);
                                    ui.set_crosshair_x(crosshair_screen_x);
                                    ui.set_crosshair_y(crosshair_screen_y);
                                    ui.set_crosshair_snapped_x(snapped_x_logical);
                                    ui.set_crosshair_price(to_fixed(hover_price, 2).into());
                                    ui.set_crosshair_time(time_badge_str.into());

                                    let o = store.get_open(hovered_idx);
                                    let h = store.get_high(hovered_idx);
                                    let l = store.get_low(hovered_idx);
                                    let c = store.get_close(hovered_idx);
                                    let v = store.volume[hovered_idx];
                                    let is_up = c >= o;

                                    ui.set_hud_active(true);
                                    ui.set_hud_open(to_fixed(o, 2).into());
                                    ui.set_hud_high(to_fixed(h, 2).into());
                                    ui.set_hud_low(to_fixed(l, 2).into());
                                    ui.set_hud_close(to_fixed(c, 2).into());
                                    ui.set_hud_volume(format_volume(v).into());
                                    ui.set_hud_ohlc_color(if is_up {
                                        cur_up_color
                                    } else {
                                        cur_down_color
                                    });

                                    Some(hovered_idx)
                                } else {
                                    ui.set_crosshair_active(false);
                                    ui.set_hud_active(false);
                                    None
                                }
                            } else {
                                ui.set_crosshair_active(false);
                                ui.set_hud_active(false);
                                None
                            };

                            // Update TradingView Style Indicator HUD items
                            if show_indicators && !store.indicators.is_empty() {
                                let target_idx = active_idx.unwrap_or_else(|| {
                                    if store.count() > 0 { store.count() - 1 } else { 0 }
                                });
                                let mut ui_indicators = Vec::with_capacity(store.indicators.len());
                                for ind in &store.indicators {
                                    if !ind.visible {
                                        continue;
                                    }
                                    let val_str = match ind.values.get(target_idx) {
                                        Some(Some(v)) => to_fixed(*v, 2),
                                        _ => "n/a".to_string(),
                                    };
                                    let c = slint::Color::from_argb_u8(
                                        (ind.color[3] * 255.0).round() as u8,
                                        (ind.color[0] * 255.0).round() as u8,
                                        (ind.color[1] * 255.0).round() as u8,
                                        (ind.color[2] * 255.0).round() as u8,
                                    );
                                    ui_indicators.push(IndicatorUi {
                                        name: ind.name.clone().into(),
                                        value: val_str.into(),
                                        color: c,
                                    });
                                }
                                ui.set_indicators(ModelRc::new(VecModel::from(ui_indicators)));
                            }

                            let max_vol = if show_volume && should_render {
                                store.get_visible_max_volume(from_index, from_index + bars_visible) as f32
                            } else {
                                1.0
                            };

                            let view_params = ViewParams {
                                from_index: from_index as f32,
                                px_per_bar: px_per_bar as f32,
                                y_min: y_min as f32,
                                y_max: y_max as f32,
                                base_price: store.base_price() as f32,
                                count: store.count(),
                                dpr: dpr as f32,
                                up_color,
                                down_color,
                                clear_color: Some(wgpu::Color {
                                    r: background_color[0] as f64,
                                    g: background_color[1] as f64,
                                    b: background_color[2] as f64,
                                    a: background_color[3] as f64,
                                }),
                                grid_color: Some([0.1412, 0.1529, 0.1961, 1.0]),
                                horizontal_grid_y: grid_y,
                                vertical_grid_x: grid_x,
                                show_volume,
                                volume_max: max_vol,
                                volume_height_ratio: 0.20,
                                volume_up_color: [up_color[0], up_color[1], up_color[2], 0.35],
                                volume_down_color: [down_color[0], down_color[1], down_color[2], 0.35],
                                allow_zoom,
                                allow_pan,
                                show_axes,
                                chart_type,
                                show_indicators,
                                show_markers: true,
                            };

                            (view_params, needs_resize, should_render, stream_sync)
                        };

                        let mut r_slot = r_rc.borrow_mut();
                        let Some(ref mut renderer) = *r_slot else { return };

                        if stream_sync {
                            let st = st_rc.borrow();
                            let count = st.store.count();
                            renderer.upload_all(&st.store.ohlc, count);
                            renderer.upload_volume(&st.store.volume_instances, count);
                            for ind in &st.store.indicators {
                                let rel_vals = st.store.get_indicator_relative_f32(ind);
                                renderer.upload_indicator(
                                    &ind.id,
                                    ind.color,
                                    ind.line_width,
                                    &rel_vals,
                                    ind.values.len(),
                                );
                            }
                            let marker_instances = st.store.get_markers_gpu_instances();
                            if !marker_instances.is_empty() {
                                renderer.upload_markers(&marker_instances);
                            }
                        }

                        if needs_resize {
                            renderer.resize(phys_w, phys_h);
                            match slint::Image::try_from(renderer.texture().clone()) {
                                Ok(img) => ui.set_chart_texture(img),
                                Err(e) => eprintln!("Error creating Slint Image from wgpu::Texture: {:?}", e),
                            }
                        }

                        if should_render {
                            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("Frame Command Encoder"),
                            });
                            renderer.render(&mut encoder, &view_params);
                            queue.submit(Some(encoder.finish()));
                        }
                    }

                    slint::RenderingState::AfterRendering => {}
                    slint::RenderingState::RenderingTeardown => {
                        let mut r_slot = r_rc.borrow_mut();
                        *r_slot = None;
                    }
                    _ => {}
                }
            }) {
                eprintln!("Failed to set rendering notifier: {:?}", e);
            }
        }
        state
    }};
}

pub fn run_chart_app(config: ChartAppConfig) -> Result<(), slint::PlatformError> {
    run_chart_app_with_stream(config, None, false)
}

pub fn run_chart_app_with_stream(
    config: ChartAppConfig,
    stream_rx: Option<std::sync::mpsc::Receiver<stream::StreamEvent>>,
    quiet: bool,
) -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    if let Some(ref title) = config.title {
        ui.set_window_title(title.clone().into());
    }
    let state = attach_chart_controller!(&ui, &config);

    // Note: attach_chart_controller! binds `state` locally, so for live stdin streaming
    // we poll `stream_rx` on a 16ms Slint timer if provided.
    let _stream_timer = if let Some(rx) = stream_rx {
        let timer = slint::Timer::default();
        let ui_weak = ui.as_weak();
        let st_rc = std::rc::Rc::clone(&state);
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(16),
            move || {
                let mut batch = stream::StreamBatchResult::default();
                let mut any = false;
                {
                    let mut st = st_rc.borrow_mut();
                    while let Ok(ev) = rx.try_recv() {
                        stream::apply_stream_event(&mut st.store, ev, quiet, &mut batch);
                        any = true;
                    }
                    if any {
                        let count = st.store.count();
                        st.viewport.set_total_bars(count);
                        if batch.candle_appended {
                            let bars_vis = st.viewport.bars_visible;
                            let from = (count as f64 - bars_vis).max(0.0);
                            st.viewport.set_visible_range(from, from + bars_vis);
                        }
                        if matches!(st.viewport.y_mode, ViewportMode::Auto) {
                            let (min_p, max_p) = st.store.get_visible_min_max(
                                st.viewport.from_index,
                                st.viewport.from_index + st.viewport.bars_visible,
                            );
                            st.viewport.update_auto_y(min_p, max_p, true);
                        }
                        st.stream_gpu_sync = true;
                        st.chart_dirty = true;
                    }
                }
                if any {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.window().request_redraw();
                    }
                }
            },
        );
        Some(timer)
    } else {
        None
    };

    ui.run()
}

pub fn run_dashboard_app(config: ChartAppConfig) -> Result<(), slint::PlatformError> {
    let ui = DashboardWindow::new()?;
    let _state = attach_chart_controller!(&ui, &config);
    ui.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chart_app_config_custom_colors() {
        let mut config = ChartAppConfig::default();
        assert_eq!(config.background_color, [0.0745, 0.0902, 0.1333, 1.0]);
        assert_eq!(config.up_color, [0.0314, 0.600, 0.506, 1.0]);
        assert_eq!(config.down_color, [0.937, 0.325, 0.314, 1.0]);

        // Custom theme colors
        config.background_color = [0.0, 0.0, 0.0, 1.0];
        config.up_color = [0.0, 1.0, 0.0, 1.0];
        config.down_color = [1.0, 0.0, 0.0, 1.0];
        assert_eq!(config.background_color[0], 0.0);
        assert_eq!(config.up_color[1], 1.0);
        assert_eq!(config.down_color[0], 1.0);
    }

    #[test]
    fn test_chart_app_config_show_crosshair() {
        let mut config = ChartAppConfig::default();
        assert!(config.show_crosshair);

        config.show_crosshair = false;
        assert!(!config.show_crosshair);
    }
}
