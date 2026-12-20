use crate::cli::BackendChoice;
use crate::ChartAppConfig;
use chartmelogne_core::candle_store::CandleStore;
use chartmelogne_core::price_axis::{generate_price_ticks_into, PriceTickOptions};
use chartmelogne_core::time_axis::{TimeAxis, TimeAxisOptions};
use chartmelogne_core::viewport::{Viewport, ViewportOptions};
use chartmelogne_render::{ChartRenderer, ViewParams};
use std::path::Path;

pub fn render_screenshot(
    config: &ChartAppConfig,
    backend: BackendChoice,
    out_path: &Path,
) -> Result<(), (i32, String)> {
    let (device, queue) = create_headless_device(backend)
        .map_err(|e| (crate::cli::EXIT_GPU_FAILED, e))?;

    let width: u32 = 1280;
    let height: u32 = 720;

    let count = config.candle_data.time.len();
    if count == 0 {
        return Err((crate::cli::EXIT_BAD_DATA, "Cannot render screenshot of 0 candles".to_string()));
    }

    let mut store = CandleStore::new(count, config.utc_offset_minutes);
    store
        .set_data(&config.candle_data, true)
        .map_err(|e| (crate::cli::EXIT_BAD_DATA, format!("Invalid candle data: {}", e.reason)))?;

    for ind in &config.indicators {
        store.add_indicator(ind.clone());
    }
    store.set_markers(config.markers.clone());

    let mut viewport = Viewport::new(ViewportOptions::default());
    viewport.set_size(width as f64, height as f64, 1.0);
    viewport.set_total_bars(count);
    let bars_visible = config.initial_bars_visible.unwrap_or(300.0).min(count as f64).max(1.0);
    let from = config
        .initial_from
        .unwrap_or_else(|| (count as f64 - bars_visible).max(0.0));
    viewport.set_visible_range(from, from + bars_visible);
    let (min_p, max_p) = store.get_visible_min_max(viewport.from_index, viewport.from_index + viewport.bars_visible);
    viewport.update_auto_y(min_p, max_p, true);

    let mut time_axis = TimeAxis::new(TimeAxisOptions {
        utc_offset_minutes: Some(config.utc_offset_minutes),
        ..Default::default()
    });

    let mut renderer = ChartRenderer::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm);
    renderer.resize(width, height);
    renderer.upload_all(&store.ohlc, count);
    renderer.upload_volume(&store.volume_instances, count);
    for ind in &store.indicators {
        let rel = store.get_indicator_relative_f32(ind);
        renderer.upload_indicator(&ind.id, ind.color, ind.line_width, &rel, ind.values.len());
    }
    let marker_instances = store.get_markers_gpu_instances();
    if !marker_instances.is_empty() {
        renderer.upload_markers(&marker_instances);
    }

    let mut price_ticks = Vec::new();
    let mut h_grid = Vec::new();
    if config.show_axes {
        generate_price_ticks_into(
            viewport.y_min,
            viewport.y_max,
            height as f64,
            &PriceTickOptions::default(),
            &mut price_ticks,
        );
        for t in &price_ticks {
            let py = (height as f64 - viewport.price_to_screen_px(t.price)) as f32;
            h_grid.push(py);
        }
    }

    let mut v_grid = Vec::new();
    if config.show_axes {
        let time_ticks = time_axis.generate_ticks(
            &store.time[..count],
            count,
            viewport.from_index,
            viewport.from_index + viewport.bars_visible,
            width as f64,
            Some(&store.day_starts[..store.day_count]),
            Some(store.day_count),
        );
        for t in time_ticks {
            let px = viewport.bar_index_to_screen_px(t.bar_index as f64) as f32;
            v_grid.push(px);
        }
    }

    let px_per_bar = width as f32 / viewport.bars_visible as f32;
    let vol_max = store.get_visible_max_volume(
        viewport.from_index,
        viewport.from_index + viewport.bars_visible,
    ) as f32;

    let bg = config.background_color;
    let view_params = ViewParams {
        from_index: viewport.from_index as f32,
        px_per_bar,
        y_min: viewport.y_min as f32,
        y_max: viewport.y_max as f32,
        base_price: store.base_price() as f32,
        count,
        dpr: 1.0,
        up_color: config.up_color,
        down_color: config.down_color,
        clear_color: Some(wgpu::Color {
            r: bg[0] as f64,
            g: bg[1] as f64,
            b: bg[2] as f64,
            a: bg[3] as f64,
        }),
        grid_color: None,
        horizontal_grid_y: h_grid,
        vertical_grid_x: v_grid,
        show_volume: config.show_volume,
        volume_max: vol_max.max(1.0),
        volume_height_ratio: 0.20,
        volume_up_color: [config.up_color[0], config.up_color[1], config.up_color[2], 0.35],
        volume_down_color: [config.down_color[0], config.down_color[1], config.down_color[2], 0.35],
        allow_zoom: config.allow_zoom,
        allow_pan: config.allow_pan,
        show_axes: config.show_axes,
        chart_type: config.chart_type,
        show_indicators: config.show_indicators,
        show_markers: config.show_markers,
    };

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Screenshot Render Encoder"),
    });
    renderer.render(&mut encoder, &view_params);
    queue.submit(Some(encoder.finish()));

    let img = read_texture_to_image(&device, &queue, renderer.texture(), width, height);
    img.save(out_path).map_err(|e| {
        (
            crate::cli::EXIT_BAD_DATA,
            format!("{}: failed to write PNG: {e}", out_path.display()),
        )
    })?;

    Ok(())
}

fn create_headless_device(backend: BackendChoice) -> Result<(wgpu::Device, wgpu::Queue), String> {
    let order: &[wgpu::Backends] = match backend {
        BackendChoice::Dx12 => &[wgpu::Backends::DX12],
        BackendChoice::Vulkan => &[wgpu::Backends::VULKAN],
        BackendChoice::Auto => &[wgpu::Backends::DX12, wgpu::Backends::VULKAN],
    };

    for &backends in order {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: Default::default(),
            backend_options: Default::default(),
            display: None,
        });
        let adapters = pollster::block_on(instance.enumerate_adapters(backends));
        if let Some(adapter) = adapters.first() {
            if let Ok(dq) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("ChartMelogne Screenshot Device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                memory_hints: wgpu::MemoryHints::default(),
                trace: wgpu::Trace::Off,
            })) {
                return Ok(dq);
            }
        }
    }

    Err(format!("Failed to initialize wgpu GPU device (backend={backend:?})"))
}

fn read_texture_to_image(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
) -> image::RgbaImage {
    let unaligned_bpr = width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let bytes_per_row = (unaligned_bpr + align - 1) / align * align;
    let buffer_size = (bytes_per_row * height) as u64;

    let output_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Screenshot Readback Buffer"),
        size: buffer_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Screenshot Readback Encoder"),
    });

    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &output_buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );

    queue.submit(Some(encoder.finish()));

    let slice = output_buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: None,
    });
    rx.recv().unwrap().unwrap();

    let data = slice.get_mapped_range().unwrap();
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height as usize {
        let row_start = y * bytes_per_row as usize;
        let row_end = row_start + (width * 4) as usize;
        pixels.extend_from_slice(&data[row_start..row_end]);
    }
    drop(data);
    output_buffer.unmap();

    image::RgbaImage::from_raw(width, height, pixels).unwrap()
}
