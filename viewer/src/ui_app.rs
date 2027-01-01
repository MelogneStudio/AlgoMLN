use crate::candles::{CandleStatus, CatalogCandleLoader};
use crate::chartmelogne_adapter::to_chartmelogne_data;
use crate::format::format_inr;
use crate::loader::load_run_folder;
use crate::viewmodel::{
    BacktestViewModel, RangePreset, SortOrder, SymbolSortBy, SymbolStats,
};
use algomln::sim::EquityPoint;
use chartmelogne_core::candle_store::CandleStore;
use chartmelogne_core::format::{format_volume, to_fixed};
use chartmelogne_core::price_axis::{generate_price_ticks_into, PriceTickOptions};
use chartmelogne_core::time_axis::{TimeAxis, TimeAxisOptions};
use chartmelogne_core::tooltip::compute_tooltip_placement;
use chartmelogne_core::types::{CandleData, ChartMarker, ChartType, ViewportMode};
use chartmelogne_core::viewport::{Viewport, ViewportOptions};
use chartmelogne_render::{ChartRenderer, ViewParams};
use i_slint_backend_winit::WinitWindowAccessor;
#[cfg(windows)]
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};
use slint::wgpu_30::wgpu;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
#[cfg(windows)]
use windows_sys::Win32::Foundation::HWND;
#[cfg(windows)]
use windows_sys::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
};
#[cfg(windows)]
use windows_sys::Win32::UI::Controls::MARGINS;
use winit::window::ResizeDirection;

slint::include_modules!();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphicsBackendChoice {
    VulkanTransparent,
    SolidFallback,
}

struct ChartState {
    store: CandleStore,
    viewport: Viewport,
    time_axis: TimeAxis,
    last_drag_x: f32,
    last_drag_y: f32,
    is_dragging: bool,
    crosshair_active: bool,
    crosshair_screen_x: f32,
    crosshair_screen_y: f32,
    chart_type: ChartType,
    show_volume: bool,
    chart_dirty: bool,
    gpu_upload_pending: bool,
    prev_y_min: Option<f64>,
    prev_y_max: Option<f64>,
    prev_phys_h: u32,
    prev_grid_y: Vec<f32>,
    hovered_marker_id: Option<String>,
}

impl ChartState {
    fn new(candle_data: CandleData, markers: Vec<ChartMarker>, chart_type: ChartType, show_volume: bool) -> Self {
        let count = candle_data.time.len();
        let mut store = CandleStore::new(count.max(1), 330);
        if count > 0 {
            let _ = store.set_data(&candle_data, true);
            for m in markers {
                store.add_marker(m);
            }
        }
        let mut viewport = Viewport::new(ViewportOptions::default());
        viewport.set_total_bars(count);
        let initial_bars = (count as f64).clamp(10.0, 300.0);
        let initial_from = (count as f64 - initial_bars).max(0.0);
        viewport.set_visible_range(initial_from, initial_from + initial_bars);
        let (min_p, max_p) = store.get_visible_min_max(viewport.from_index, viewport.from_index + viewport.bars_visible);
        viewport.update_auto_y(min_p, max_p, true);

        let time_axis = TimeAxis::new(TimeAxisOptions {
            utc_offset_minutes: Some(330),
            ..Default::default()
        });

        Self {
            store,
            viewport,
            time_axis,
            last_drag_x: 0.0,
            last_drag_y: 0.0,
            is_dragging: false,
            crosshair_active: false,
            crosshair_screen_x: 0.0,
            crosshair_screen_y: 0.0,
            chart_type,
            show_volume,
            chart_dirty: true,
            gpu_upload_pending: true,
            prev_y_min: None,
            prev_y_max: None,
            prev_phys_h: 0,
            prev_grid_y: Vec::new(),
            hovered_marker_id: None,
        }
    }

    fn set_dataset(
        &mut self,
        candle_data: CandleData,
        markers: Vec<ChartMarker>,
        chart_type: ChartType,
        show_volume: bool,
    ) {
        let count = candle_data.time.len();
        let mut store = CandleStore::new(count.max(1), 330);
        if count > 0 {
            let _ = store.set_data(&candle_data, true);
            for m in markers {
                store.add_marker(m);
            }
        }
        self.store = store;
        self.viewport.set_total_bars(count);
        let bars = (count as f64).clamp(10.0, 300.0);
        let from = (count as f64 - bars).max(0.0);
        self.viewport.set_visible_range(from, from + bars);
        self.viewport.y_mode = ViewportMode::Auto;
        let (min_p, max_p) = self.store.get_visible_min_max(self.viewport.from_index, self.viewport.from_index + self.viewport.bars_visible);
        self.viewport.update_auto_y(min_p, max_p, true);
        self.chart_type = chart_type;
        self.show_volume = show_volume;
        self.prev_y_min = None;
        self.prev_y_max = None;
        self.hovered_marker_id = None;
        self.gpu_upload_pending = true;
        self.chart_dirty = true;
    }

    fn set_time_window_sec(&mut self, from_sec: i64, to_sec: i64) {
        let times = &self.store.time;
        if times.is_empty() {
            return;
        }
        let from_ms = (from_sec as f64) * 1000.0;
        let to_ms = (to_sec as f64) * 1000.0;
        let i0 = times.partition_point(|&t| t < from_ms);
        let i1 = times.partition_point(|&t| t <= to_ms).max(i0 + 1).min(times.len());
        let start = (i0 as f64).min((times.len().saturating_sub(1)) as f64);
        let end = (i1 as f64).max(start + 2.0);
        self.viewport.set_visible_range(start, end);
        self.viewport.y_mode = ViewportMode::Auto;
        let (min_p, max_p) = self.store.get_visible_min_max(self.viewport.from_index, self.viewport.from_index + self.viewport.bars_visible);
        self.viewport.update_auto_y(min_p, max_p, true);
        self.prev_y_min = None;
        self.prev_y_max = None;
        self.chart_dirty = true;
    }

    fn reset_view(&mut self) {
        let count = self.store.count();
        self.viewport.set_total_bars(count);
        let bars = (count as f64).clamp(10.0, 300.0);
        let from = (count as f64 - bars).max(0.0);
        self.viewport.set_visible_range(from, from + bars);
        self.viewport.y_mode = ViewportMode::Auto;
        if count > 0 {
            let (min_p, max_p) = self.store.get_visible_min_max(
                self.viewport.from_index,
                self.viewport.from_index + self.viewport.bars_visible,
            );
            self.viewport.update_auto_y(min_p, max_p, true);
        }
        self.prev_y_min = None;
        self.prev_y_max = None;
        self.chart_dirty = true;
    }
}

fn empty_candle_data() -> CandleData {
    CandleData {
        time: Vec::new(),
        open: Vec::new(),
        high: Vec::new(),
        low: Vec::new(),
        close: Vec::new(),
        volume: Vec::new(),
        flags: None,
    }
}

fn clear_chart_overlays(ui: &BacktestViewerWindow, state: &mut ChartState) {
    state.crosshair_active = false;
    state.hovered_marker_id = None;
    state.prev_y_min = None;
    state.prev_y_max = None;
    state.prev_grid_y.clear();
    ui.set_price_ticks(ModelRc::new(VecModel::from(Vec::new())));
    ui.set_time_ticks(ModelRc::new(VecModel::from(Vec::new())));
    ui.set_crosshair_active(false);
    ui.set_hud_active(false);
    ui.set_tooltip_visible(false);
}

/// Convert portfolio equity series into an area-chart `CandleData` (epoch ms).
pub fn build_equity_candle_data(equity: &[EquityPoint]) -> CandleData {
    let n = equity.len();
    let mut time = Vec::with_capacity(n);
    let mut open = Vec::with_capacity(n);
    let mut high = Vec::with_capacity(n);
    let mut low = Vec::with_capacity(n);
    let mut close = Vec::with_capacity(n);
    let volume = vec![0u32; n];

    for p in equity {
        time.push((p.ts as f64) * 1000.0);
        open.push(p.equity);
        high.push(p.equity);
        low.push(p.equity);
        close.push(p.equity);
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

/// Launch the Slint backtest viewer window for `run_dir` using candles from `data_dir`.
pub fn run_viewer_window(run_dir: &Path, data_dir: &Path) -> Result<(), String> {
    let run = load_run_folder(run_dir).map_err(|e| format!("failed to load run: {e}"))?;
    let loader = Arc::new(CatalogCandleLoader::new(data_dir));
    let vm = Rc::new(RefCell::new(BacktestViewModel::new(run, loader)));

    // Probe backend capability: DX12 first (opaque only in wgpu 30), Vulkan second (Inherit -> Mica),
    // solid #050505 fallback if neither supports transparency.
    let backend_choice = select_and_configure_backend();

    let ui = BacktestViewerWindow::new()
        .map_err(|e| format!("failed to create viewer window (no display or GPU?): {e}"))?;

    ui.set_window_title(format!("AlgoMLN — {}", run_dir.display()).into());
    ui.set_show_axes(true);
    ui.set_show_crosshair(true);
    ui.set_show_tooltip(true);
    ui.set_show_markers(true);
    ui.set_allow_zoom(true);
    ui.set_allow_pan(true);

    // Default to first symbol in Candlestick mode (falls back to Portfolio equity curve if no symbols)
    let first_symbol = vm
        .borrow()
        .symbols_filtered("", SymbolSortBy::Name, SortOrder::Ascending)
        .into_iter()
        .next()
        .map(|s| s.symbol);

    let chart_state = Rc::new(RefCell::new(ChartState::new(
        empty_candle_data(),
        Vec::new(),
        ChartType::Candlestick,
        true,
    )));

    let sort_by = Rc::new(RefCell::new(SymbolSortBy::Name));
    let sort_order = Rc::new(RefCell::new(SortOrder::Ascending));
    let search_query = Rc::new(RefCell::new(String::new()));
    let poll_timer = Rc::new(slint::Timer::default());

    if let Some(sym) = first_symbol {
        activate_symbol(
            &ui,
            &vm,
            &chart_state,
            &poll_timer,
            &sym,
            &search_query.borrow(),
            *sort_by.borrow(),
            *sort_order.borrow(),
        );
    } else {
        let initial_equity = build_equity_candle_data(vm.borrow().equity_series());
        let has_equity = !initial_equity.time.is_empty();
        chart_state
            .borrow_mut()
            .set_dataset(initial_equity, Vec::new(), ChartType::Area, false);
        ui.set_chart_type("area".into());
        ui.set_show_volume(false);
        if has_equity {
            ui.set_chart_status("ready".into());
        } else {
            clear_chart_overlays(&ui, &mut chart_state.borrow_mut());
            ui.set_chart_status("unavailable".into());
            ui.set_chart_status_message("No equity data in this run".into());
        }
        sync_sidebar_ui(&ui, &vm.borrow(), &search_query.borrow(), *sort_by.borrow(), *sort_order.borrow());
    }

    let want_mica = backend_choice != GraphicsBackendChoice::SolidFallback;

    wire_window_chrome(&ui);
    wire_chart_callbacks(&ui, &chart_state);
    wire_viewer_callbacks(
        &ui,
        &vm,
        &chart_state,
        &poll_timer,
        &sort_by,
        &sort_order,
        &search_query,
    );
    wire_wgpu_renderer(&ui, &chart_state, want_mica)?;

    ui.show()
        .map_err(|e| format!("failed to show viewer window: {e}"))?;
    if want_mica {
        let mica_ok = apply_win11_mica_and_corners(ui.window());
        ui.set_mica_active(mica_ok);
    } else {
        apply_win11_corners_only(ui.window());
        ui.set_mica_active(false);
    }

    slint::run_event_loop()
        .map_err(|e| format!("viewer event loop error: {e}"))?;
    Ok(())
}

fn select_and_configure_backend() -> GraphicsBackendChoice {
    let vk_instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let has_vulkan = pollster::block_on(vk_instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))
    .is_ok();

    let mut wgpu_settings = slint::wgpu_30::WGPUSettings::default();
    let choice = if has_vulkan {
        wgpu_settings.backends = wgpu::Backends::VULKAN;
        GraphicsBackendChoice::VulkanTransparent
    } else {
        #[cfg(windows)]
        {
            wgpu_settings.backends = wgpu::Backends::DX12;
        }
        #[cfg(not(windows))]
        {
            wgpu_settings.backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        }
        GraphicsBackendChoice::SolidFallback
    };

    let _ = slint::BackendSelector::new()
        .require_wgpu_30(slint::wgpu_30::WGPUConfiguration::Automatic(wgpu_settings))
        .select();
    choice
}

#[cfg(windows)]
fn win32_hwnd(win: &slint::Window) -> Option<HWND> {
    let wh = win.window_handle();
    let handle = wh.window_handle().ok()?;
    let _ = wh.display_handle();
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
        _ => None,
    }
}

#[cfg(windows)]
fn apply_win11_mica_and_corners(win: &slint::Window) -> bool {
    let Some(hwnd) = win32_hwnd(win) else {
        return false;
    };
    unsafe {
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let hr_ext = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let mica: i32 = 2; // DWMSBT_MAINWINDOW
        let hr_mica = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            &mica as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        hr_ext == 0 && hr_mica == 0
    }
}

#[cfg(not(windows))]
fn apply_win11_mica_and_corners(_win: &slint::Window) -> bool {
    false
}

#[cfg(windows)]
fn apply_win11_corners_only(win: &slint::Window) {
    let Some(hwnd) = win32_hwnd(win) else {
        return;
    };
    unsafe {
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn apply_win11_corners_only(_win: &slint::Window) {}

fn sync_sidebar_ui(
    ui: &BacktestViewerWindow,
    vm: &BacktestViewModel,
    query: &str,
    sort_by: SymbolSortBy,
    order: SortOrder,
) {
    let totals = vm.portfolio_totals();
    ui.set_has_any_trades(totals.total_trades > 0);
    ui.set_portfolio_selected(vm.selected_symbol().is_none());
    ui.set_portfolio_trades_text(totals.total_trades.to_string().into());
    ui.set_portfolio_pnl_text(format_inr(totals.total_net_pnl, true).into());
    ui.set_portfolio_pnl_sign(pnl_sign(totals.total_net_pnl));

    let selected = vm.selected_symbol();
    let rows: Vec<SymbolRowUi> = vm
        .symbols_filtered(query, sort_by, order)
        .into_iter()
        .map(|s: SymbolStats| SymbolRowUi {
            selected: selected.is_some_and(|sel| sel.eq_ignore_ascii_case(&s.symbol)),
            symbol: s.symbol.into(),
            trades_text: s.trade_count.to_string().into(),
            pnl_text: format_inr(s.net_pnl, true).into(),
            pnl_sign: pnl_sign(s.net_pnl),
            has_open_position: s.has_open_position,
        })
        .collect();
    ui.set_symbol_rows(ModelRc::new(VecModel::from(rows)));

    ui.set_sort_column(
        match sort_by {
            SymbolSortBy::Name => "name",
            SymbolSortBy::Trades => "trades",
            SymbolSortBy::Pnl => "pnl",
        }
        .into(),
    );
    ui.set_sort_ascending(order == SortOrder::Ascending);
}

fn pnl_sign(v: f64) -> i32 {
    if v.round() > 0.0 {
        1
    } else if v.round() < 0.0 {
        -1
    } else {
        0
    }
}

fn wire_window_chrome(ui: &BacktestViewerWindow) {
    {
        let weak = ui.as_weak();
        ui.on_drag_window(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_resize_window(move |dir| {
            let edge = match dir.as_str() {
                "n" => ResizeDirection::North,
                "s" => ResizeDirection::South,
                "e" => ResizeDirection::East,
                "w" => ResizeDirection::West,
                "nw" => ResizeDirection::NorthWest,
                "ne" => ResizeDirection::NorthEast,
                "sw" => ResizeDirection::SouthWest,
                "se" => ResizeDirection::SouthEast,
                _ => return,
            };
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_resize_window(edge);
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_maximize(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let next = !w.is_maximized();
                    w.set_maximized(next);
                    ui.set_is_maximized(next);
                });
            }
        });
    }
    ui.on_close_window(|| {
        let _ = slint::quit_event_loop();
    });
}

fn wire_viewer_callbacks(
    ui: &BacktestViewerWindow,
    vm: &Rc<RefCell<BacktestViewModel>>,
    chart_state: &Rc<RefCell<ChartState>>,
    poll_timer: &Rc<slint::Timer>,
    sort_by: &Rc<RefCell<SymbolSortBy>>,
    sort_order: &Rc<RefCell<SortOrder>>,
    search_query: &Rc<RefCell<String>>,
) {
    // Search live filter
    {
        let weak = ui.as_weak();
        let vm = Rc::clone(vm);
        let sort_by = Rc::clone(sort_by);
        let sort_order = Rc::clone(sort_order);
        let search_query = Rc::clone(search_query);
        ui.on_search_changed(move |text| {
            *search_query.borrow_mut() = text.to_string();
            if let Some(ui) = weak.upgrade() {
                sync_sidebar_ui(&ui, &vm.borrow(), &search_query.borrow(), *sort_by.borrow(), *sort_order.borrow());
            }
        });
    }

    // Search Enter -> select top match
    {
        let weak = ui.as_weak();
        let vm = Rc::clone(vm);
        let chart_state = Rc::clone(chart_state);
        let poll_timer = Rc::clone(poll_timer);
        let sort_by = Rc::clone(sort_by);
        let sort_order = Rc::clone(sort_order);
        let search_query = Rc::clone(search_query);
        ui.on_search_accepted(move || {
            let top = {
                let b = vm.borrow();
                b.symbols_filtered(&search_query.borrow(), *sort_by.borrow(), *sort_order.borrow())
                    .into_iter()
                    .next()
                    .map(|s| s.symbol)
            };
            if let (Some(sym), Some(ui)) = (top, weak.upgrade()) {
                activate_symbol(&ui, &vm, &chart_state, &poll_timer, &sym, &search_query.borrow(), *sort_by.borrow(), *sort_order.borrow());
            }
        });
    }

    // Sort header click
    {
        let weak = ui.as_weak();
        let vm = Rc::clone(vm);
        let sort_by = Rc::clone(sort_by);
        let sort_order = Rc::clone(sort_order);
        let search_query = Rc::clone(search_query);
        ui.on_sort_clicked(move |col| {
            let clicked = match col.as_str() {
                "trades" => SymbolSortBy::Trades,
                "pnl" => SymbolSortBy::Pnl,
                _ => SymbolSortBy::Name,
            };
            let mut sb = sort_by.borrow_mut();
            let mut so = sort_order.borrow_mut();
            if *sb == clicked {
                *so = match *so {
                    SortOrder::Ascending => SortOrder::Descending,
                    SortOrder::Descending => SortOrder::Ascending,
                };
            } else {
                *sb = clicked;
                *so = match clicked {
                    SymbolSortBy::Name => SortOrder::Ascending,
                    SymbolSortBy::Trades | SymbolSortBy::Pnl => SortOrder::Descending,
                };
            }
            if let Some(ui) = weak.upgrade() {
                sync_sidebar_ui(&ui, &vm.borrow(), &search_query.borrow(), *sb, *so);
            }
        });
    }

    // Portfolio clicked -> equity curve
    {
        let weak = ui.as_weak();
        let vm = Rc::clone(vm);
        let chart_state = Rc::clone(chart_state);
        let poll_timer = Rc::clone(poll_timer);
        let sort_by = Rc::clone(sort_by);
        let sort_order = Rc::clone(sort_order);
        let search_query = Rc::clone(search_query);
        ui.on_portfolio_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            poll_timer.stop();
            let eq = {
                let mut b = vm.borrow_mut();
                b.select_portfolio();
                build_equity_candle_data(b.equity_series())
            };
            let has_eq = !eq.time.is_empty();
            chart_state
                .borrow_mut()
                .set_dataset(eq, Vec::new(), ChartType::Area, false);
            ui.set_chart_type("area".into());
            ui.set_show_volume(false);
            ui.set_auto_y_mode(true);
            ui.set_active_preset("".into());
            if has_eq {
                ui.set_chart_status("ready".into());
            } else {
                clear_chart_overlays(&ui, &mut chart_state.borrow_mut());
                ui.set_chart_status("unavailable".into());
                ui.set_chart_status_message("No equity data in this run".into());
            }
            sync_sidebar_ui(&ui, &vm.borrow(), &search_query.borrow(), *sort_by.borrow(), *sort_order.borrow());
            ui.window().request_redraw();
        });
    }

    // Symbol chip clicked -> lazy load & chart
    {
        let weak = ui.as_weak();
        let vm = Rc::clone(vm);
        let chart_state = Rc::clone(chart_state);
        let poll_timer = Rc::clone(poll_timer);
        let sort_by = Rc::clone(sort_by);
        let sort_order = Rc::clone(sort_order);
        let search_query = Rc::clone(search_query);
        ui.on_symbol_clicked(move |sym| {
            if let Some(ui) = weak.upgrade() {
                activate_symbol(&ui, &vm, &chart_state, &poll_timer, sym.as_str(), &search_query.borrow(), *sort_by.borrow(), *sort_order.borrow());
            }
        });
    }

    // Range presets: 1D / 1W / 1M / All
    {
        let weak = ui.as_weak();
        let vm = Rc::clone(vm);
        let chart_state = Rc::clone(chart_state);
        ui.on_preset_selected(move |preset_str| {
            let preset = match preset_str.as_str() {
                "1D" => RangePreset::OneDay,
                "1W" => RangePreset::OneWeek,
                "1M" => RangePreset::OneMonth,
                "All" => RangePreset::All,
                _ => return,
            };
            if let Some((from, to)) = vm.borrow().preset_range(preset, None) {
                chart_state.borrow_mut().set_time_window_sec(from, to);
                if let Some(ui) = weak.upgrade() {
                    ui.set_auto_y_mode(true);
                    ui.set_active_preset(preset_str);
                    ui.window().request_redraw();
                }
            }
        });
    }
}

fn activate_symbol(
    ui: &BacktestViewerWindow,
    vm: &Rc<RefCell<BacktestViewModel>>,
    chart_state: &Rc<RefCell<ChartState>>,
    poll_timer: &Rc<slint::Timer>,
    symbol: &str,
    query: &str,
    sort_by: SymbolSortBy,
    sort_order: SortOrder,
) {
    {
        let mut b = vm.borrow_mut();
        if !b.select_symbol(symbol) {
            return;
        }
    }
    poll_timer.stop();
    ui.set_active_preset("".into());
    sync_sidebar_ui(ui, &vm.borrow(), query, sort_by, sort_order);

    {
        let b = vm.borrow();
        if matches!(b.candle_status(), CandleStatus::Idle)
            || apply_loaded_symbol_if_settled(ui, &b, chart_state)
        {
            return;
        }
    }

    // Background load in progress: poll briefly until settled, then stop timer
    ui.set_chart_status("loading".into());
    let weak = ui.as_weak();
    let vm_rc = Rc::clone(vm);
    let cs_rc = Rc::clone(chart_state);
    let timer_weak = Rc::downgrade(poll_timer);
    poll_timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(ui) = weak.upgrade() else {
            if let Some(t) = timer_weak.upgrade() {
                t.stop();
            }
            return;
        };
        let mut b = vm_rc.borrow_mut();
        b.poll_candles();
        if matches!(b.candle_status(), CandleStatus::Idle)
            || apply_loaded_symbol_if_settled(&ui, &b, &cs_rc)
        {
            if let Some(t) = timer_weak.upgrade() {
                t.stop();
            }
        }
    });
}

fn apply_loaded_symbol_if_settled(
    ui: &BacktestViewerWindow,
    vm: &BacktestViewModel,
    chart_state: &Rc<RefCell<ChartState>>,
) -> bool {
    match vm.candle_status() {
        CandleStatus::Loading | CandleStatus::Idle => false,
        CandleStatus::Ready => {
            if let Some(data) = vm.selected_chart_data() {
                let (candles, markers) = to_chartmelogne_data(&data);
                chart_state
                    .borrow_mut()
                    .set_dataset(candles, markers, ChartType::Candlestick, true);
                ui.set_chart_type("candlestick".into());
                ui.set_show_volume(true);
                ui.set_auto_y_mode(true);
                ui.set_chart_status("ready".into());
                ui.window().request_redraw();
            }
            true
        }
        CandleStatus::Unavailable => {
            let mut st = chart_state.borrow_mut();
            st.set_dataset(empty_candle_data(), Vec::new(), ChartType::Candlestick, false);
            clear_chart_overlays(ui, &mut st);
            ui.set_chart_status("unavailable".into());
            ui.set_chart_status_message("Candle data unavailable for this symbol".into());
            ui.window().request_redraw();
            true
        }
        CandleStatus::Error(msg) => {
            let mut st = chart_state.borrow_mut();
            st.set_dataset(empty_candle_data(), Vec::new(), ChartType::Candlestick, false);
            clear_chart_overlays(ui, &mut st);
            ui.set_chart_status("error".into());
            ui.set_chart_status_message(format!("Failed to load candles: {msg}").into());
            ui.window().request_redraw();
            true
        }
    }
}

fn wire_chart_callbacks(ui: &BacktestViewerWindow, state: &Rc<RefCell<ChartState>>) {
    {
        let st_rc = Rc::clone(state);
        ui.on_drag_started(move |x, y| {
            let mut st = st_rc.borrow_mut();
            st.is_dragging = true;
            st.last_drag_x = x;
            st.last_drag_y = y;
            st.crosshair_active = true;
            st.crosshair_screen_x = x;
            st.crosshair_screen_y = y;
        });
    }
    {
        let st_rc = Rc::clone(state);
        ui.on_drag_ended(move || {
            st_rc.borrow_mut().is_dragging = false;
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_dragged(move |x, y| {
            let mut st = st_rc.borrow_mut();
            if let Some(ui) = weak.upgrade() {
                let dpr = ui.window().scale_factor() as f64;
                let dx_phys = ((x - st.last_drag_x) as f64) * dpr;
                let dy_phys = ((y - st.last_drag_y) as f64) * dpr;
                st.last_drag_x = x;
                st.last_drag_y = y;
                st.crosshair_screen_x = x;
                st.crosshair_screen_y = y;
                st.viewport.pan_by_pixels(dx_phys);
                st.viewport.pan_y_by_pixels(dy_phys);
                st.chart_dirty = true;
                ui.window().request_redraw();
            }
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_pointer_moved(move |x, y| {
            let mut st = st_rc.borrow_mut();
            st.crosshair_active = true;
            st.crosshair_screen_x = x;
            st.crosshair_screen_y = y;
            st.chart_dirty = true;
            if let Some(ui) = weak.upgrade() {
                ui.window().request_redraw();
            }
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_pointer_left(move || {
            let mut st = st_rc.borrow_mut();
            st.crosshair_active = false;
            st.hovered_marker_id = None;
            st.chart_dirty = true;
            if let Some(ui) = weak.upgrade() {
                ui.set_crosshair_active(false);
                ui.set_hud_active(false);
                ui.set_tooltip_visible(false);
                ui.window().request_redraw();
            }
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_scrolled(move |delta_y, cursor_x| {
            let mut st = st_rc.borrow_mut();
            if let Some(ui) = weak.upgrade() {
                let dpr = ui.window().scale_factor() as f64;
                let clamped = (delta_y as f64).clamp(-120.0, 120.0);
                let zoom = (-clamped * 0.0018).exp();
                st.viewport.zoom_at((cursor_x as f64) * dpr, zoom);
                st.chart_dirty = true;
                ui.window().request_redraw();
            }
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_price_axis_scrolled(move |delta_y, cursor_y| {
            let mut st = st_rc.borrow_mut();
            if let Some(ui) = weak.upgrade() {
                let dpr = ui.window().scale_factor() as f64;
                let clamped = (delta_y as f64).clamp(-120.0, 120.0);
                let zoom = (-clamped * 0.0018).exp();
                st.viewport.y_mode = ViewportMode::Manual;
                ui.set_auto_y_mode(false);
                st.viewport.zoom_y_at((cursor_y as f64) * dpr, zoom);
                st.chart_dirty = true;
                ui.window().request_redraw();
            }
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_toggle_auto_y(move || {
            let mut st = st_rc.borrow_mut();
            let next_auto = !matches!(st.viewport.y_mode, ViewportMode::Auto);
            if next_auto {
                st.viewport.y_mode = ViewportMode::Auto;
                if st.store.count() > 0 {
                    let (min_p, max_p) = st.store.get_visible_min_max(
                        st.viewport.from_index,
                        st.viewport.from_index + st.viewport.bars_visible,
                    );
                    st.viewport.update_auto_y(min_p, max_p, true);
                }
                st.prev_y_min = None;
                st.prev_y_max = None;
            } else {
                st.viewport.y_mode = ViewportMode::Manual;
            }
            st.chart_dirty = true;
            if let Some(ui) = weak.upgrade() {
                ui.set_auto_y_mode(next_auto);
                ui.window().request_redraw();
            }
        });
    }
    {
        let st_rc = Rc::clone(state);
        let weak = ui.as_weak();
        ui.on_reset_zoom(move || {
            let mut st = st_rc.borrow_mut();
            st.reset_view();
            if let Some(ui) = weak.upgrade() {
                ui.set_auto_y_mode(true);
                ui.set_active_preset("".into());
                ui.window().request_redraw();
            }
        });
    }
}

fn wire_wgpu_renderer(
    ui: &BacktestViewerWindow,
    state: &Rc<RefCell<ChartState>>,
    want_mica: bool,
) -> Result<(), String> {
    let renderer_slot: Rc<RefCell<Option<ChartRenderer>>> = Rc::new(RefCell::new(None));
    let mica_applied = Rc::new(RefCell::new(false));
    let st_rc = Rc::clone(state);
    let r_rc = Rc::clone(&renderer_slot);
    let weak = ui.as_weak();

    ui.window()
        .set_rendering_notifier(move |rendering_state, graphics_api| {
            let slint::GraphicsAPI::WGPU30 { device, queue, .. } = graphics_api else {
                return;
            };
            match rendering_state {
                slint::RenderingState::RenderingSetup => {
                    let renderer =
                        ChartRenderer::new(device, queue, wgpu::TextureFormat::Rgba8Unorm);
                    *r_rc.borrow_mut() = Some(renderer);
                }
                slint::RenderingState::BeforeRendering => {
                    let Some(ui) = weak.upgrade() else { return };
                    if want_mica && !*mica_applied.borrow() {
                        let ok = apply_win11_mica_and_corners(ui.window());
                        ui.set_mica_active(ok);
                        *mica_applied.borrow_mut() = true;
                    }
                    let dpr = ui.window().scale_factor();
                    let logical_w = ui.get_plot_width().max(64.0);
                    let logical_h = ui.get_plot_height().max(64.0);
                    let phys_w = ((logical_w as f64) * (dpr as f64)).round() as u32;
                    let phys_h = ((logical_h as f64) * (dpr as f64)).round() as u32;

                    let mut r_slot = r_rc.borrow_mut();
                    let Some(ref mut renderer) = *r_slot else { return };

                    let (view_params, needs_resize, should_render) = {
                        let mut st = st_rc.borrow_mut();
                        if st.gpu_upload_pending {
                            renderer.upload_all(&st.store.ohlc, st.store.count());
                            renderer.upload_volume(&st.store.volume_instances, st.store.count());
                            let markers = st.store.get_markers_gpu_instances();
                            renderer.upload_markers(&markers);
                            st.gpu_upload_pending = false;
                        }

                        let needs_resize =
                            renderer.plot_width() != phys_w || renderer.plot_height() != phys_h;
                        let should_render = st.chart_dirty || needs_resize;
                        st.chart_dirty = false;

                        if should_render && st.store.count() > 0 {
                            st.viewport.set_size(phys_w as f64, phys_h as f64, dpr as f64);
                            let (min_p, max_p) = st.store.get_visible_min_max(
                                st.viewport.from_index,
                                st.viewport.from_index + st.viewport.bars_visible,
                            );
                            st.viewport.update_auto_y(min_p, max_p, true);
                        }

                        let y_min = st.viewport.y_min;
                        let y_max = st.viewport.y_max;
                        let y_span = y_max - y_min;
                        let y_scale = if y_span > 0.0 {
                            (phys_h as f64) / y_span
                        } else {
                            1.0
                        };
                        let px_per_bar = st.viewport.px_per_bar();

                        let mut grid_y = Vec::new();
                        let mut grid_x = Vec::new();

                        if should_render && st.store.count() > 0 {
                            let price_changed = price_ticks_need_rebuild(
                                y_min,
                                y_max,
                                phys_h,
                                st.prev_y_min,
                                st.prev_y_max,
                                st.prev_phys_h,
                            );
                            if price_changed {
                                let mut ticks = Vec::new();
                                generate_price_ticks_into(
                                    y_min,
                                    y_max,
                                    phys_h as f64,
                                    &PriceTickOptions::default(),
                                    &mut ticks,
                                );
                                let mut ui_ticks = Vec::with_capacity(ticks.len());
                                st.prev_grid_y.clear();
                                for t in &ticks {
                                    let yp = (phys_h as f64) - (t.price - y_min) * y_scale;
                                    if yp >= 0.0 && yp <= (phys_h as f64) {
                                        st.prev_grid_y.push(yp as f32);
                                        ui_ticks.push(PriceTickUi {
                                            y_px: (yp / (dpr as f64)) as f32,
                                            label: t.label.clone().into(),
                                        });
                                    }
                                }
                                ui.set_price_ticks(ModelRc::new(VecModel::from(ui_ticks)));
                                st.prev_y_min = Some(y_min);
                                st.prev_y_max = Some(y_max);
                                st.prev_phys_h = phys_h;
                            }
                            grid_y.extend_from_slice(&st.prev_grid_y);

                            let from_idx = st.viewport.from_index;
                            let bars_vis = st.viewport.bars_visible;
                            let ChartState {
                                ref store,
                                ref mut time_axis,
                                ..
                            } = *st;
                            let time_ticks = time_axis.generate_ticks(
                                &store.time,
                                store.count(),
                                from_idx,
                                bars_vis,
                                phys_w as f64,
                                Some(&store.day_starts),
                                Some(store.day_count),
                            );
                            let mut ui_time_ticks = Vec::with_capacity(time_ticks.len());
                            for tt in time_ticks {
                                let xp = ((tt.bar_index as f64) - from_idx) * px_per_bar;
                                if xp >= 0.0 && xp <= (phys_w as f64) {
                                    grid_x.push(xp as f32);
                                    ui_time_ticks.push(TimeTickUi {
                                        x_px: (xp / (dpr as f64)) as f32,
                                        label: tt.label.clone().into(),
                                    });
                                }
                            }
                            ui.set_time_ticks(ModelRc::new(VecModel::from(ui_time_ticks)));
                        }

                        // Crosshair & marker hover tooltip
                        if st.crosshair_active && st.store.count() > 0 {
                            let sx = st.crosshair_screen_x;
                            let sy = st.crosshair_screen_y;
                            if sx >= 0.0 && sx <= logical_w && sy >= 0.0 && sy <= logical_h {
                                let idx = (st.viewport.from_index + ((sx as f64) * (dpr as f64)) / px_per_bar)
                                    .round()
                                    .clamp(0.0, (st.store.count() - 1) as f64) as usize;
                                let snapped_x = (((idx as f64) - st.viewport.from_index) * px_per_bar / (dpr as f64)) as f32;
                                let price = y_max - ((sy as f64) * (dpr as f64)) / y_scale;
                                let parts = st.time_axis.get_local_parts(st.store.time[idx]);
                                let time_str = format!("{} {:02}:{:02}", parts.day, parts.hours, parts.minutes);
                                ui.set_crosshair_active(true);
                                ui.set_crosshair_x(sx);
                                ui.set_crosshair_y(sy);
                                ui.set_crosshair_snapped_x(snapped_x);
                                ui.set_crosshair_price(to_fixed(price, 2).into());
                                ui.set_crosshair_time(time_str.into());

                                let o = st.store.get_open(idx);
                                let h = st.store.get_high(idx);
                                let l = st.store.get_low(idx);
                                let c = st.store.get_close(idx);
                                let v = st.store.volume[idx];
                                ui.set_hud_active(true);
                                ui.set_hud_open(to_fixed(o, 2).into());
                                ui.set_hud_high(to_fixed(h, 2).into());
                                ui.set_hud_low(to_fixed(l, 2).into());
                                ui.set_hud_close(to_fixed(c, 2).into());
                                ui.set_hud_volume(format_volume(v).into());

                                // Marker hit test for tooltip
                                let bars_vis = st.viewport.bars_visible;
                                let from_idx = st.viewport.from_index;
                                if let Some(hit) = st.store.hit_test_marker(
                                    sx,
                                    sy,
                                    from_idx,
                                    bars_vis,
                                    y_min,
                                    y_max,
                                    logical_w,
                                    logical_h,
                                    dpr,
                                    12.0,
                                ) {
                                    let marker = &st.store.markers[hit.marker_index];
                                    if let Some(tt) = &marker.tooltip {
                                        let rows: Vec<TooltipRowUi> = tt
                                            .rows
                                            .iter()
                                            .map(|r| TooltipRowUi {
                                                label: r.label.clone().into(),
                                                value: r.value.clone().into(),
                                                value_color: match r.tone {
                                                    chartmelogne_core::types::TooltipTone::Neutral => {
                                                        slint::Color::from_rgb_u8(0xBD, 0xBD, 0xBD)
                                                    }
                                                    chartmelogne_core::types::TooltipTone::Positive => {
                                                        slint::Color::from_rgb_u8(0x65, 0xFF, 0x65)
                                                    }
                                                    chartmelogne_core::types::TooltipTone::Negative => {
                                                        slint::Color::from_rgb_u8(0xFF, 0x65, 0x65)
                                                    }
                                                },
                                            })
                                            .collect();
                                        let tooltip_w = 220.0f32;
                                        let tooltip_h = 36.0f32 + (rows.len() as f32) * 20.0f32;
                                        let placement = compute_tooltip_placement(
                                            hit.center_x_logical,
                                            hit.center_y_logical,
                                            tooltip_w,
                                            tooltip_h,
                                            logical_w,
                                            logical_h,
                                            12.0,
                                            8.0,
                                        );
                                        ui.set_tooltip_title(tt.title.clone().into());
                                        ui.set_tooltip_rows(ModelRc::new(VecModel::from(rows)));
                                        ui.set_tooltip_x(placement.x);
                                        ui.set_tooltip_y(placement.y);
                                        ui.set_tooltip_visible(true);
                                    }
                                } else {
                                    ui.set_tooltip_visible(false);
                                }
                            } else {
                                ui.set_crosshair_active(false);
                                ui.set_hud_active(false);
                                ui.set_tooltip_visible(false);
                            }
                        }

                        let max_vol = if st.show_volume && should_render {
                            st.store.get_visible_max_volume(st.viewport.from_index, st.viewport.from_index + st.viewport.bars_visible) as f32
                        } else {
                            1.0
                        };

                        let up_color = [0.396, 1.0, 0.396, 1.0];   // #65FF65
                        let down_color = [1.0, 0.396, 0.396, 1.0]; // #FF6565
                        let params = ViewParams {
                            from_index: st.viewport.from_index as f32,
                            px_per_bar: px_per_bar as f32,
                            y_min: y_min as f32,
                            y_max: y_max as f32,
                            base_price: st.store.base_price() as f32,
                            count: st.store.count(),
                            dpr: dpr as f32,
                            up_color,
                            down_color,
                            clear_color: Some(wgpu::Color::TRANSPARENT),
                            grid_color: Some([0.31, 0.31, 0.31, 0.35]),
                            horizontal_grid_y: grid_y,
                            vertical_grid_x: grid_x,
                            show_volume: st.show_volume,
                            volume_max: max_vol,
                            volume_height_ratio: 0.20,
                            volume_up_color: [up_color[0], up_color[1], up_color[2], 0.30],
                            volume_down_color: [down_color[0], down_color[1], down_color[2], 0.30],
                            allow_zoom: true,
                            allow_pan: true,
                            show_axes: true,
                            chart_type: st.chart_type,
                            show_indicators: false,
                            show_markers: true,
                        };
                        (params, needs_resize, should_render)
                    };

                    if needs_resize {
                        renderer.resize(phys_w, phys_h);
                        if let Ok(img) = slint::Image::try_from(renderer.texture().clone()) {
                            ui.set_chart_texture(img);
                        }
                    }
                    if should_render {
                        let mut encoder =
                            device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("Backtest Viewer Chart Encoder"),
                            });
                        renderer.render(&mut encoder, &view_params);
                        queue.submit(Some(encoder.finish()));
                    }
                }
                slint::RenderingState::RenderingTeardown => {
                    *r_rc.borrow_mut() = None;
                }
                _ => {}
            }
        })
        .map_err(|e| format!("failed to attach wgpu renderer: {e}"))?;
    Ok(())
}

fn price_ticks_need_rebuild(
    y_min: f64,
    y_max: f64,
    phys_h: u32,
    prev_y_min: Option<f64>,
    prev_y_max: Option<f64>,
    prev_phys_h: u32,
) -> bool {
    if phys_h != prev_phys_h {
        return true;
    }
    match (prev_y_min, prev_y_max) {
        (Some(pmin), Some(pmax)) if pmin.is_finite() && pmax.is_finite() => {
            !((y_min - pmin).abs() <= 1e-6 && (y_max - pmax).abs() <= 1e-6)
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_price_ticks_need_rebuild_after_dataset_reset() {
        // After set_dataset resets prev bounds to None (or if non-finite) while height stays unchanged,
        // price ticks MUST be rebuilt.
        assert!(price_ticks_need_rebuild(1200.0, 1300.0, 600, None, None, 600));
        assert!(price_ticks_need_rebuild(
            1200.0,
            1300.0,
            600,
            Some(f64::NAN),
            Some(f64::NAN),
            600
        ));
        assert!(!price_ticks_need_rebuild(
            1200.0,
            1300.0,
            600,
            Some(1200.0),
            Some(1300.0),
            600
        ));
        assert!(price_ticks_need_rebuild(
            1205.0,
            1300.0,
            600,
            Some(1200.0),
            Some(1300.0),
            600
        ));
        assert!(price_ticks_need_rebuild(
            1200.0,
            1300.0,
            700,
            Some(1200.0),
            Some(1300.0),
            600
        ));
    }

    #[test]
    fn test_build_equity_candle_data_maps_timestamps_and_prices() {
        let eq = vec![
            EquityPoint {
                ts: 1735638000,
                cash: 100000.0,
                positions_value: 0.0,
                equity: 100000.0,
                cash_paise: 10000000,
                positions_value_paise: 0,
                equity_paise: 10000000,
            },
            EquityPoint {
                ts: 1735638060,
                cash: 99000.0,
                positions_value: 1200.0,
                equity: 100200.0,
                cash_paise: 9900000,
                positions_value_paise: 120000,
                equity_paise: 10020000,
            },
        ];
        let data = build_equity_candle_data(&eq);
        assert_eq!(data.time, vec![1735638000_000.0, 1735638060_000.0]);
        assert_eq!(data.close, vec![100000.0, 100200.0]);
        assert_eq!(data.volume, vec![0, 0]);
    }

    #[test]
    fn test_time_window_and_reset_restore_auto_y_mode() {
        let eq = vec![
            EquityPoint {
                ts: 1735638000,
                cash: 100000.0,
                positions_value: 0.0,
                equity: 100000.0,
                cash_paise: 10000000,
                positions_value_paise: 0,
                equity_paise: 10000000,
            },
            EquityPoint {
                ts: 1735638060,
                cash: 100500.0,
                positions_value: 0.0,
                equity: 100500.0,
                cash_paise: 10050000,
                positions_value_paise: 0,
                equity_paise: 10050000,
            },
        ];
        let mut st = ChartState::new(
            build_equity_candle_data(&eq),
            Vec::new(),
            ChartType::Area,
            false,
        );
        st.viewport.y_mode = ViewportMode::Manual;
        st.set_time_window_sec(1735638000, 1735638060);
        assert!(matches!(st.viewport.y_mode, ViewportMode::Auto));

        st.viewport.y_mode = ViewportMode::Manual;
        st.reset_view();
        assert!(matches!(st.viewport.y_mode, ViewportMode::Auto));
    }
}
