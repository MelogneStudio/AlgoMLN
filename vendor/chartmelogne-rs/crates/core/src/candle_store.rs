use crate::types::{
    Bar, CandleData, ChartMarker, HostIndicator, MarkerDirection, MarkerGpuInstance,
    ValidationError,
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryDetails {
    pub time_bytes: usize,
    pub volume_bytes: usize,
    pub flags_bytes: usize,
    pub ohlc_bytes: usize,
    pub day_starts_bytes: usize,
    pub block_summary_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryUsage {
    pub store_bytes: usize,
    pub cpu_instance_buffer_bytes: usize,
    pub total_bytes: usize,
    pub details: MemoryDetails,
}

pub fn validate_candle_data(data: &CandleData, count: usize) -> Option<ValidationError> {
    let n = count.min(data.time.len());
    for i in 0..n {
        let t = data.time[i];
        let o = data.open[i];
        let h = data.high[i];
        let l = data.low[i];
        let c = data.close[i];

        if o.is_nan() || h.is_nan() || l.is_nan() || c.is_nan() {
            return Some(ValidationError {
                index: i,
                reason: format!("NaN value in OHLC at index {}", i),
            });
        }
        if i > 0 && t <= data.time[i - 1] {
            return Some(ValidationError {
                index: i,
                reason: format!(
                    "Timestamp not strictly increasing at index {}: {} <= {}",
                    i, t, data.time[i - 1]
                ),
            });
        }
        let max_oc = if o > c { o } else { c };
        let min_oc = if o < c { o } else { c };

        if h < max_oc {
            return Some(ValidationError {
                index: i,
                reason: format!("High ({}) < max(Open, Close) ({}) at index {}", h, max_oc, i),
            });
        }
        if l > min_oc {
            return Some(ValidationError {
                index: i,
                reason: format!("Low ({}) > min(Open, Close) ({}) at index {}", l, min_oc, i),
            });
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IndexedMarker {
    pub bar_index: usize,
    pub marker_pos: usize,
    pub y_rel: f32,
    pub dir: MarkerDirection,
    pub size: f32,
    pub stack_index: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarkerHit {
    pub marker_index: usize,
    pub center_x_logical: f32,
    pub center_y_logical: f32,
}

pub struct CandleStore {
    capacity: usize,
    count: usize,
    base_price: f64,

    pub utc_offset_minutes: i32,
    pub day_starts: Vec<u32>,
    pub day_count: usize,
    last_local_day: i64,

    pub block_size: usize,
    pub block_min: Vec<f64>,
    pub block_max: Vec<f64>,
    pub block_max_vol: Vec<u32>,
    pub block_count: usize,

    pub time: Vec<f64>,
    pub volume: Vec<u32>,
    pub flags: Vec<u8>,

    /// Interleaved f32 buffer relative to base_price (16 bytes per candle)
    /// Format per candle: [open - base, high - base, low - base, close - base]
    pub ohlc: Vec<f32>,

    /// Interleaved f32 buffer for volume histogram (8 bytes per bar)
    /// Format per bar: [volume as f32, is_up (1.0 or 0.0)]
    pub volume_instances: Vec<f32>,

    pub scratch_instance: [f32; 4],
    pub indicators: Vec<HostIndicator>,
    pub markers: Vec<ChartMarker>,
    marker_index: Vec<IndexedMarker>,
    marker_index_dirty: bool,
}

impl CandleStore {
    pub fn new(initial_capacity: usize, utc_offset_minutes: i32) -> Self {
        let cap = initial_capacity.max(64);
        let day_cap = 64.max((cap + 99) / 100);
        let block_cap = 16.max((cap + 255) / 256);

        Self {
            capacity: cap,
            count: 0,
            base_price: 0.0,

            utc_offset_minutes,
            day_starts: vec![0u32; day_cap],
            day_count: 0,
            last_local_day: i64::MIN,

            block_size: 256,
            block_min: vec![0.0; block_cap],
            block_max: vec![0.0; block_cap],
            block_max_vol: vec![0u32; block_cap],
            block_count: 0,

            time: vec![0.0; cap],
            volume: vec![0u32; cap],
            flags: vec![0u8; cap],
            ohlc: vec![0.0f32; cap * 4],
            volume_instances: vec![0.0f32; cap * 2],

            scratch_instance: [0.0; 4],
            indicators: Vec::new(),
            markers: Vec::new(),
            marker_index: Vec::new(),
            marker_index_dirty: false,
        }
    }

    #[inline]
    pub fn count(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn base_price(&self) -> f64 {
        self.base_price
    }

    #[inline]
    pub fn get_open(&self, i: usize) -> f64 {
        self.base_price + self.ohlc[i * 4] as f64
    }

    #[inline]
    pub fn get_high(&self, i: usize) -> f64 {
        self.base_price + self.ohlc[i * 4 + 1] as f64
    }

    #[inline]
    pub fn get_low(&self, i: usize) -> f64 {
        self.base_price + self.ohlc[i * 4 + 2] as f64
    }

    #[inline]
    pub fn get_close(&self, i: usize) -> f64 {
        self.base_price + self.ohlc[i * 4 + 3] as f64
    }

    /// Register or replace a host-provided indicator
    pub fn add_indicator(&mut self, indicator: HostIndicator) {
        if let Some(pos) = self.indicators.iter().position(|i| i.id == indicator.id) {
            self.indicators[pos] = indicator;
        } else {
            self.indicators.push(indicator);
        }
    }

    /// Remove an indicator by its id
    pub fn remove_indicator(&mut self, id: &str) -> bool {
        if let Some(pos) = self.indicators.iter().position(|i| i.id == id) {
            self.indicators.remove(pos);
            true
        } else {
            false
        }
    }

    /// Remove all registered indicators
    pub fn clear_indicators(&mut self) {
        self.indicators.clear();
    }

    /// Convert indicator values into relative f32 offsets for GPU uploading.
    /// NaN is used to represent missing or warmup bars.
    pub fn get_indicator_relative_f32(&self, indicator: &HostIndicator) -> Vec<f32> {
        let mut out = Vec::with_capacity(indicator.values.len());
        let base = self.base_price;
        for &val in &indicator.values {
            match val {
                Some(v) => out.push((v - base) as f32),
                None => out.push(f32::NAN),
            }
        }
        out
    }

    /// Add a signal or event marker (e.g. Up/Buy or Down/Sell triangle) to the store
    pub fn add_marker(&mut self, marker: ChartMarker) {
        self.markers.push(marker);
        self.marker_index_dirty = true;
    }

    /// Replace all markers in the store
    pub fn set_markers(&mut self, markers: Vec<ChartMarker>) {
        self.markers = markers;
        self.marker_index_dirty = true;
    }

    /// Remove all markers from the store
    pub fn clear_markers(&mut self) {
        self.markers.clear();
        self.marker_index.clear();
        self.marker_index_dirty = false;
    }

    /// Rebuild the spatial marker index if dirty (called on marker changes or before hit-testing).
    /// Idle cost when no markers exist or index is clean is zero.
    pub fn ensure_marker_index(&mut self) {
        if !self.marker_index_dirty {
            return;
        }
        self.marker_index.clear();
        if self.markers.is_empty() || self.count == 0 {
            self.marker_index_dirty = false;
            return;
        }

        self.marker_index.reserve(self.markers.len());
        let mut stack_counts: std::collections::HashMap<(usize, u8), u32> =
            std::collections::HashMap::new();

        for (pos, m) in self.markers.iter().enumerate() {
            let bar_idx = self.resolve_marker_bar_index(m).min(self.count - 1);
            let dir_key = match m.direction {
                MarkerDirection::Up => 0u8,
                MarkerDirection::Down => 1u8,
            };
            let entry = stack_counts.entry((bar_idx, dir_key)).or_insert(0);
            let stack_index = *entry as f32;
            *entry += 1;

            let y_rel = match m.direction {
                MarkerDirection::Up => self.ohlc[bar_idx * 4 + 2],   // Low
                MarkerDirection::Down => self.ohlc[bar_idx * 4 + 1], // High
            };

            self.marker_index.push(IndexedMarker {
                bar_index: bar_idx,
                marker_pos: pos,
                y_rel,
                dir: m.direction,
                size: m.size,
                stack_index,
            });
        }

        self.marker_index
            .sort_unstable_by(|a, b| a.bar_index.cmp(&b.bar_index).then_with(|| a.marker_pos.cmp(&b.marker_pos)));
        self.marker_index_dirty = false;
    }

    /// Hit-test markers using the sorted spatial index with zero per-frame heap allocation.
    ///
    /// # Coordinate & DPI Rule
    /// - `cursor_x_logical` / `cursor_y_logical` and `plot_w_logical` / `plot_h_logical` are in logical pixels.
    /// - Internally converts to physical pixels using `dpr` so hit radius scales linearly with DPI
    ///   (`hit_radius_phys = base_radius_logical * dpr`).
    ///
    /// # Overlap Rule
    /// - Selects the **nearest** marker to the cursor within `max(hit_radius_phys, marker.size * dpr * 0.55)`.
    /// - Exact distance ties (within `1e-3` physical px²) go to the **most recent** marker (highest insertion index).
    pub fn hit_test_marker(
        &mut self,
        cursor_x_logical: f32,
        cursor_y_logical: f32,
        from_index: f64,
        bars_visible: f64,
        y_min: f64,
        y_max: f64,
        plot_w_logical: f32,
        plot_h_logical: f32,
        dpr: f32,
        base_radius_logical: f32,
    ) -> Option<MarkerHit> {
        if self.markers.is_empty() || self.count == 0 || plot_w_logical <= 0.0 || plot_h_logical <= 0.0 {
            return None;
        }
        if bars_visible <= 0.0 || (y_max - y_min).abs() < 1e-12 {
            return None;
        }

        self.ensure_marker_index();
        if self.marker_index.is_empty() {
            return None;
        }

        let dpr = dpr.max(1.0);
        let plot_w_phys = plot_w_logical * dpr;
        let plot_h_phys = plot_h_logical * dpr;
        let cursor_x_phys = cursor_x_logical * dpr;
        let cursor_y_phys = cursor_y_logical * dpr;
        let hit_radius_phys = base_radius_logical.max(1.0) * dpr;

        let px_per_bar = plot_w_phys / (bars_visible as f32);
        let y_offset = (y_min - self.base_price) as f32;
        let y_scale = plot_h_phys / ((y_max - y_min) as f32);

        // Search window in bar indices: cursor_x +/- (hit_radius_phys + max_half_marker_px)
        let pad_px = hit_radius_phys + 32.0 * dpr;
        let min_bar_f = (from_index as f32) + (cursor_x_phys - pad_px) / px_per_bar - 1.0;
        let max_bar_f = (from_index as f32) + (cursor_x_phys + pad_px) / px_per_bar + 1.0;
        if max_bar_f < 0.0 {
            return None;
        }
        let min_bar = min_bar_f.max(0.0).floor() as usize;
        let max_bar = (max_bar_f.ceil() as usize).min(self.count - 1);

        let start = self.marker_index.partition_point(|e| e.bar_index < min_bar);
        let end = self.marker_index.partition_point(|e| e.bar_index <= max_bar);

        let margin = 4.0 * dpr;
        let spacing = 2.5 * dpr;

        let mut best: Option<(usize, f32, usize, f32, f32)> = None; // (marker_pos, dist_sq, pos, cx_phys, cy_phys)

        for entry in &self.marker_index[start..end] {
            let size_phys = entry.size * dpr;
            let h = size_phys * 0.90;

            let cx_phys = ((entry.bar_index as f32 + 0.5 - from_index as f32) * px_per_bar).floor() + 0.5;
            let anchor_bottom_up = (entry.y_rel - y_offset) * y_scale;

            let cy_bottom_up = match entry.dir {
                MarkerDirection::Up => {
                    anchor_bottom_up - margin - entry.stack_index * (h + spacing) - h * 0.5
                }
                MarkerDirection::Down => {
                    anchor_bottom_up + margin + entry.stack_index * (h + spacing) + h * 0.5
                }
            };
            let cy_phys = plot_h_phys - cy_bottom_up;

            let dx = cursor_x_phys - cx_phys;
            let dy = cursor_y_phys - cy_phys;
            let dist_sq = dx * dx + dy * dy;

            let eff_r = hit_radius_phys.max(size_phys * 0.55);
            if dist_sq <= eff_r * eff_r {
                let replace = match best {
                    None => true,
                    Some((_, best_dist_sq, best_pos, _, _)) => {
                        if (dist_sq - best_dist_sq).abs() <= 1e-3 {
                            entry.marker_pos > best_pos
                        } else {
                            dist_sq < best_dist_sq
                        }
                    }
                };
                if replace {
                    best = Some((entry.marker_pos, dist_sq, entry.marker_pos, cx_phys, cy_phys));
                }
            }
        }

        best.map(|(marker_index, _, _, cx_phys, cy_phys)| MarkerHit {
            marker_index,
            center_x_logical: cx_phys / dpr,
            center_y_logical: cy_phys / dpr,
        })
    }

    /// Read-only access to all registered markers
    pub fn markers(&self) -> &[ChartMarker] {
        &self.markers
    }

    /// Binary searches the candle timestamps to find the closest candle index for a given timestamp.
    /// Returns None if the store is empty.
    pub fn find_bar_index_by_time(&self, timestamp: f64) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        let times = &self.time[..self.count];
        match times.binary_search_by(|&t| t.total_cmp(&timestamp)) {
            Ok(exact) => Some(exact),
            Err(idx) => {
                if idx == 0 {
                    Some(0)
                } else if idx >= self.count {
                    Some(self.count - 1)
                } else {
                    let diff_left = (timestamp - times[idx - 1]).abs();
                    let diff_right = (times[idx] - timestamp).abs();
                    if diff_left <= diff_right {
                        Some(idx - 1)
                    } else {
                        Some(idx)
                    }
                }
            }
        }
    }

    /// Resolves the bar index for a marker.
    /// If pre-mapped (`marker.candle_index` is Some), returns it directly.
    /// If `marker.time` is specified, binary-searches the candle timestamps to find the closest candle.
    pub fn resolve_marker_bar_index(&self, marker: &ChartMarker) -> usize {
        if let Some(idx) = marker.candle_index {
            idx
        } else if let Some(t) = marker.time {
            self.find_bar_index_by_time(t).unwrap_or(0)
        } else {
            0
        }
    }

    /// Convert markers into GPU instance layout (relative to base_price).
    /// Upwards triangles anchor to candle LOW (placed below it).
    /// Downwards triangles anchor to candle HIGH (placed above it).
    /// Multiple triangles on the same candle are stacked with incrementing stack_index.
    pub fn get_markers_gpu_instances(&self) -> Vec<MarkerGpuInstance> {
        let base = self.base_price;
        let mut instances = Vec::with_capacity(self.markers.len());

        for m in &self.markers {
            let bar_idx = self.resolve_marker_bar_index(m);
            let valid_idx = if self.count > 0 {
                bar_idx.min(self.count - 1)
            } else {
                0
            };

            let dir_f32 = match m.direction {
                MarkerDirection::Up => 0.0,
                MarkerDirection::Down => 1.0,
            };

            // Count preceding markers at the same candle with the same direction without heap allocations
            let stack_count = instances
                .iter()
                .filter(|inst: &&MarkerGpuInstance| inst.x as usize == valid_idx && inst.dir == dir_f32)
                .count();

            let y_rel = match m.direction {
                MarkerDirection::Up => {
                    let low = if self.count > 0 {
                        self.get_low(valid_idx)
                    } else {
                        m.price.unwrap_or(0.0)
                    };
                    (low - base) as f32
                }
                MarkerDirection::Down => {
                    let high = if self.count > 0 {
                        self.get_high(valid_idx)
                    } else {
                        m.price.unwrap_or(0.0)
                    };
                    (high - base) as f32
                }
            };

            instances.push(MarkerGpuInstance {
                x: valid_idx as f32,
                y_rel,
                dir: dir_f32,
                size: m.size,
                stack_index: stack_count as f32,
                _pad0: 0.0,
                _pad1: 0.0,
                _pad2: 0.0,
                color: m.effective_color(),
            });
        }

        instances
    }

    pub fn get_bar(&self, i: usize) -> Bar {
        assert!(
            i < self.count,
            "Index {} out of bounds for CandleStore with count {}",
            i,
            self.count
        );
        let off = i * 4;
        Bar {
            time: self.time[i],
            open: self.base_price + self.ohlc[off] as f64,
            high: self.base_price + self.ohlc[off + 1] as f64,
            low: self.base_price + self.ohlc[off + 2] as f64,
            close: self.base_price + self.ohlc[off + 3] as f64,
            volume: self.volume[i],
            flags: Some(self.flags[i]),
        }
    }

    pub fn get_memory_usage(&self) -> MemoryUsage {
        let time_bytes = self.capacity * 8;
        let volume_bytes = self.capacity * 4;
        let flags_bytes = self.capacity * 1;
        let ohlc_bytes = self.capacity * 16;
        let day_starts_bytes = self.day_starts.len() * 4;
        let block_summary_bytes = (self.block_min.len() + self.block_max.len()) * 8;

        let store_bytes = time_bytes
            + volume_bytes
            + flags_bytes
            + ohlc_bytes
            + day_starts_bytes
            + block_summary_bytes;

        MemoryUsage {
            store_bytes,
            cpu_instance_buffer_bytes: 0,
            total_bytes: store_bytes,
            details: MemoryDetails {
                time_bytes,
                volume_bytes,
                flags_bytes,
                ohlc_bytes,
                day_starts_bytes,
                block_summary_bytes,
            },
        }
    }

    pub fn set_data(&mut self, data: &CandleData, debug: bool) -> Result<(), ValidationError> {
        let n = data.time.len();
        assert_eq!(data.open.len(), n, "Mismatched open length in setData");
        assert_eq!(data.high.len(), n, "Mismatched high length in setData");
        assert_eq!(data.low.len(), n, "Mismatched low length in setData");
        assert_eq!(data.close.len(), n, "Mismatched close length in setData");
        assert_eq!(data.volume.len(), n, "Mismatched volume length in setData");

        if debug {
            if let Some(err) = validate_candle_data(data, n) {
                return Err(err);
            }
        }

        if n > self.capacity {
            let mut new_cap = self.capacity;
            while new_cap < n {
                new_cap *= 2;
            }
            self.reallocate(new_cap);
        }

        self.count = n;
        self.time[..n].copy_from_slice(&data.time[..n]);
        self.volume[..n].copy_from_slice(&data.volume[..n]);

        if let Some(ref fl) = data.flags {
            self.flags[..n].copy_from_slice(&fl[..n]);
        } else {
            self.flags[..n].fill(0);
        }

        let base = if n > 0 { data.close[0] } else { 0.0 };
        self.base_price = base;

        // Prepare day_starts
        let utc_offset_ms = (self.utc_offset_minutes as f64) * 60_000.0;
        const INV_DAY_MS: f64 = 1.0 / 86_400_000.0;
        let day_cap = 128.max((n + 99) / 100);
        if self.day_starts.len() < day_cap {
            self.day_starts.resize(day_cap, 0);
        }

        // Prepare block min/max summaries (block size 256)
        let num_blocks = (n + 255) / 256;
        if self.block_min.len() < num_blocks {
            self.block_min.resize(num_blocks, 0.0);
            self.block_max.resize(num_blocks, 0.0);
            self.block_max_vol.resize(num_blocks, 0);
        }
        self.block_count = num_blocks;

        let mut days = 0;
        let mut prev_day = i64::MIN;
        let mut off = 0;
        let mut v_off = 0;

        // Fused cache-resident single pass over 256-bar blocks:
        // Packs OHLC & volume instances, tracks day boundaries, and accumulates block summaries
        for b in 0..num_blocks {
            let b_start = b << 8;
            let b_end = n.min(b_start + 256);
            let mut b_min_rel = f32::INFINITY;
            let mut b_max_rel = f32::NEG_INFINITY;
            let mut b_max_vol = 0u32;

            for i in b_start..b_end {
                let o = data.open[i];
                let h = data.high[i];
                let l = data.low[i];
                let c = data.close[i];
                let v = data.volume[i];

                let rel_o = (o - base) as f32;
                let rel_h = (h - base) as f32;
                let rel_l = (l - base) as f32;
                let rel_c = (c - base) as f32;

                self.ohlc[off] = rel_o;
                self.ohlc[off + 1] = rel_h;
                self.ohlc[off + 2] = rel_l;
                self.ohlc[off + 3] = rel_c;
                off += 4;

                self.volume_instances[v_off] = v as f32;
                self.volume_instances[v_off + 1] = if c >= o { 1.0 } else { 0.0 };
                v_off += 2;

                // Day boundary detection with reciprocal multiplication
                let local_day = ((self.time[i] + utc_offset_ms) * INV_DAY_MS).floor() as i64;
                if local_day != prev_day {
                    if days >= self.day_starts.len() {
                        self.day_starts.resize(self.day_starts.len() * 2, 0);
                    }
                    self.day_starts[days] = i as u32;
                    days += 1;
                    prev_day = local_day;
                }

                // Block min/max summary accumulation in relative space (exact bit parity with ohlc)
                if (self.flags[i] & 1) == 0 {
                    if rel_l < b_min_rel {
                        b_min_rel = rel_l;
                    }
                    if rel_h > b_max_rel {
                        b_max_rel = rel_h;
                    }
                    if v > b_max_vol {
                        b_max_vol = v;
                    }
                }
            }

            self.block_min[b] = if b_min_rel.is_infinite() {
                if b_start < n { base + self.ohlc[b_start * 4 + 2] as f64 } else { 0.0 }
            } else {
                base + b_min_rel as f64
            };
            self.block_max[b] = if b_max_rel.is_infinite() {
                if b_start < n { base + self.ohlc[b_start * 4 + 1] as f64 } else { 1.0 }
            } else {
                base + b_max_rel as f64
            };
            self.block_max_vol[b] = b_max_vol;
        }

        self.day_count = days;
        self.last_local_day = prev_day;
        if !self.markers.is_empty() {
            self.marker_index_dirty = true;
        }

        Ok(())
    }

    pub fn append(&mut self, bar: Bar) -> usize {
        let idx = self.count;
        if idx >= self.capacity {
            let new_cap = self.capacity * 2;
            self.reallocate(new_cap);
        }

        if idx == 0 {
            self.base_price = bar.close;
        }

        let base = self.base_price;
        self.time[idx] = bar.time;
        self.volume[idx] = bar.volume;
        self.flags[idx] = bar.flags.unwrap_or(0);

        let off = idx * 4;
        let rel_o = (bar.open - base) as f32;
        let rel_h = (bar.high - base) as f32;
        let rel_l = (bar.low - base) as f32;
        let rel_c = (bar.close - base) as f32;

        self.ohlc[off] = rel_o;
        self.ohlc[off + 1] = rel_h;
        self.ohlc[off + 2] = rel_l;
        self.ohlc[off + 3] = rel_c;

        let v_off = idx * 2;
        self.volume_instances[v_off] = bar.volume as f32;
        self.volume_instances[v_off + 1] = if bar.close >= bar.open { 1.0 } else { 0.0 };

        self.scratch_instance[0] = rel_o;
        self.scratch_instance[1] = rel_h;
        self.scratch_instance[2] = rel_l;
        self.scratch_instance[3] = rel_c;

        self.count += 1;

        // Update day_starts
        let utc_offset_ms = (self.utc_offset_minutes as f64) * 60_000.0;
        let local_day = ((bar.time + utc_offset_ms) / 86_400_000.0).floor() as i64;
        if self.day_count == 0 || local_day != self.last_local_day {
            if self.day_count >= self.day_starts.len() {
                self.day_starts.resize(128.max(self.day_starts.len() * 2), 0);
            }
            self.day_starts[self.day_count] = idx as u32;
            self.day_count += 1;
            self.last_local_day = local_day;
        }

        // Update block min/max summaries
        let b = idx >> 8;
        let is_hidden = bar.flags.map(|fl| (fl & 1) != 0).unwrap_or(false);
        if b >= self.block_count {
            if b >= self.block_min.len() {
                let next_cap = 16.max(self.block_min.len() * 2);
                self.block_min.resize(next_cap, 0.0);
                self.block_max.resize(next_cap, 0.0);
                self.block_max_vol.resize(next_cap, 0);
            }
            if !is_hidden {
                self.block_min[b] = bar.low;
                self.block_max[b] = bar.high;
                self.block_max_vol[b] = bar.volume;
            } else {
                self.block_min[b] = f64::INFINITY;
                self.block_max[b] = f64::NEG_INFINITY;
                self.block_max_vol[b] = 0;
            }
            self.block_count = b + 1;
        } else if !is_hidden {
            if bar.low < self.block_min[b] {
                self.block_min[b] = bar.low;
            }
            if bar.high > self.block_max[b] {
                self.block_max[b] = bar.high;
            }
            if bar.volume > self.block_max_vol[b] {
                self.block_max_vol[b] = bar.volume;
            }
        }

        idx
    }

    pub fn update_last(&mut self, bar: Bar) -> usize {
        if self.count == 0 {
            return self.append(bar);
        }
        let idx = self.count - 1;
        let base = self.base_price;

        let b = idx >> 8;
        let cur_min = self.block_min[b];
        let cur_max = self.block_max[b];
        let cur_max_vol = self.block_max_vol[b];

        let off = idx * 4;
        let prev_l = base + self.ohlc[off + 2] as f64;
        let prev_h = base + self.ohlc[off + 1] as f64;
        let prev_v = self.volume[idx];

        self.time[idx] = bar.time;
        self.volume[idx] = bar.volume;
        if let Some(fl) = bar.flags {
            self.flags[idx] = fl;
        }

        let rel_o = (bar.open - base) as f32;
        let rel_h = (bar.high - base) as f32;
        let rel_l = (bar.low - base) as f32;
        let rel_c = (bar.close - base) as f32;

        self.ohlc[off] = rel_o;
        self.ohlc[off + 1] = rel_h;
        self.ohlc[off + 2] = rel_l;
        self.ohlc[off + 3] = rel_c;

        let v_off = idx * 2;
        self.volume_instances[v_off] = bar.volume as f32;
        self.volume_instances[v_off + 1] = if bar.close >= bar.open { 1.0 } else { 0.0 };

        self.scratch_instance[0] = rel_o;
        self.scratch_instance[1] = rel_h;
        self.scratch_instance[2] = rel_l;
        self.scratch_instance[3] = rel_c;

        // Keep day_starts consistent
        let utc_offset_ms = (self.utc_offset_minutes as f64) * 60_000.0;
        let local_day = ((bar.time + utc_offset_ms) / 86_400_000.0).floor() as i64;
        if self.day_count > 0 && self.day_starts[self.day_count - 1] == idx as u32 {
            self.last_local_day = local_day;
        }

        // Fast-path O(1) block summary update
        let is_hidden = bar.flags.map(|fl| (fl & 1) != 0).unwrap_or(false);
        let extreme_retracted = is_hidden
            || ((prev_l - cur_min).abs() <= 1e-5 && bar.low > prev_l)
            || ((prev_h - cur_max).abs() <= 1e-5 && bar.high < prev_h)
            || (prev_v == cur_max_vol && bar.volume < prev_v);

        if !extreme_retracted && b < self.block_count {
            if !is_hidden {
                if bar.low < cur_min {
                    self.block_min[b] = bar.low;
                }
                if bar.high > cur_max {
                    self.block_max[b] = bar.high;
                }
                if bar.volume > cur_max_vol {
                    self.block_max_vol[b] = bar.volume;
                }
            }
        } else {
            // Fallback: rescan the partial block only if an extreme retracted
            let b_start = b << 8;
            let b_end = idx + 1;
            let mut b_min = f64::INFINITY;
            let mut b_max = f64::NEG_INFINITY;
            let mut b_max_vol = 0u32;
            for i in b_start..b_end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let i_off = i * 4;
                let l = base + self.ohlc[i_off + 2] as f64;
                let h = base + self.ohlc[i_off + 1] as f64;
                let v = self.volume[i];
                if l < b_min {
                    b_min = l;
                }
                if h > b_max {
                    b_max = h;
                }
                if v > b_max_vol {
                    b_max_vol = v;
                }
            }
            self.block_min[b] = if b_min.is_infinite() { bar.low } else { b_min };
            self.block_max[b] = if b_max.is_infinite() { bar.high } else { b_max };
            self.block_max_vol[b] = b_max_vol;
        }

        idx
    }

    pub fn get_visible_min_max(&self, from_index: f64, to_index: f64) -> (f64, f64) {
        if self.count == 0 {
            return (0.0, 1.0);
        }
        let start = 0.max(from_index.floor() as usize);
        let end = self.count.min(to_index.ceil() as usize);

        if start >= end {
            let idx = start.clamp(0, self.count - 1);
            return (self.get_low(idx), self.get_high(idx));
        }

        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let base = self.base_price;

        let start_block = (start + 255) / 256;
        let end_block = end / 256;

        if start_block >= end_block {
            for i in start..end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let off = i * 4;
                let l = base + self.ohlc[off + 2] as f64;
                let h = base + self.ohlc[off + 1] as f64;
                if l < min {
                    min = l;
                }
                if h > max {
                    max = h;
                }
            }
        } else {
            // 1. Partial head block
            let head_end = start_block << 8;
            for i in start..head_end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let off = i * 4;
                let l = base + self.ohlc[off + 2] as f64;
                let h = base + self.ohlc[off + 1] as f64;
                if l < min {
                    min = l;
                }
                if h > max {
                    max = h;
                }
            }

            // 2. Full blocks
            for b in start_block..end_block {
                let bl = self.block_min[b];
                let bh = self.block_max[b];
                if bl < min {
                    min = bl;
                }
                if bh > max {
                    max = bh;
                }
            }

            // 3. Partial tail block
            let tail_start = end_block << 8;
            for i in tail_start..end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let off = i * 4;
                let l = base + self.ohlc[off + 2] as f64;
                let h = base + self.ohlc[off + 1] as f64;
                if l < min {
                    min = l;
                }
                if h > max {
                    max = h;
                }
            }
        }

        if min.is_infinite() || max.is_infinite() {
            (0.0, 1.0)
        } else {
            (min, max)
        }
    }

    /// Direct byte slice of active packed OHLC instances for zero-copy GPU upload
    pub fn ohlc_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.ohlc[..self.count * 4])
    }

    /// Direct byte slice of active packed volume instances [volume as f32, is_up as f32]
    pub fn volume_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.volume_instances[..self.count * 2])
    }

    /// Maximum volume in the visible index range (block-accelerated)
    pub fn get_visible_max_volume(&self, from_index: f64, to_index: f64) -> u32 {
        if self.count == 0 {
            return 1;
        }
        let start = 0.max(from_index.floor() as usize);
        let end = self.count.min(to_index.ceil() as usize);

        if start >= end {
            let idx = start.clamp(0, self.count - 1);
            return self.volume[idx].max(1);
        }

        let mut max_vol = 1u32;
        let start_block = (start + 255) / 256;
        let end_block = end / 256;

        if start_block >= end_block {
            for i in start..end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let v = self.volume[i];
                if v > max_vol {
                    max_vol = v;
                }
            }
        } else {
            // Unaligned left fringe
            let left_end = (start_block << 8).min(end);
            for i in start..left_end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let v = self.volume[i];
                if v > max_vol {
                    max_vol = v;
                }
            }

            // Aligned blocks (256 bars per block)
            for b in start_block..end_block {
                let bv = self.block_max_vol[b];
                if bv > max_vol {
                    max_vol = bv;
                }
            }

            // Unaligned right fringe
            let right_start = end_block << 8;
            for i in right_start..end {
                if (self.flags[i] & 1) != 0 {
                    continue;
                }
                let v = self.volume[i];
                if v > max_vol {
                    max_vol = v;
                }
            }
        }
        max_vol
    }

    fn reallocate(&mut self, new_cap: usize) {
        self.capacity = new_cap;
        self.time.resize(new_cap, 0.0);
        self.volume.resize(new_cap, 0);
        self.flags.resize(new_cap, 0);
        self.ohlc.resize(new_cap * 4, 0.0);
        self.volume_instances.resize(new_cap * 2, 0.0);

        let block_cap = 16.max((new_cap + 255) / 256);
        if self.block_min.len() < block_cap {
            self.block_min.resize(block_cap, 0.0);
            self.block_max.resize(block_cap, 0.0);
            self.block_max_vol.resize(block_cap, 0);
        }
    }
}
