use crate::cli::{warn, SeriesKind, SeriesPane, SeriesSpec};
use chartmelogne_core::candle_store::CandleStore;
use chartmelogne_core::types::{CandleData, ChartMarker, HostIndicator, MarkerDirection};
use memmap2::Mmap;
use std::fs::File;
use std::path::Path;

pub const RAW_MAGIC: &[u8; 4] = b"CMLN";
pub const RAW_HEADER_SIZE: usize = 24;

/// Parse epoch seconds, epoch milliseconds, or ISO-8601 into epoch milliseconds (i64).
pub fn parse_timestamp_ms(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("Empty timestamp".to_string());
    }

    // Fast path: numeric epoch seconds or milliseconds
    if let Ok(n) = s.parse::<i64>() {
        // |n| < 1e11 => seconds (valid through year 5138); >= 1e11 => milliseconds
        return Ok(if n.abs() < 100_000_000_000 {
            n * 1000
        } else {
            n
        });
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() {
            return Ok(if f.abs() < 100_000_000_000.0 {
                (f * 1000.0).round() as i64
            } else {
                f.round() as i64
            });
        }
    }

    // ISO-8601: YYYY-MM-DD[T| ]HH:MM:SS[.fff][Z|+HH:MM|-HH:MM]
    parse_iso8601_ms(s)
}

fn parse_iso8601_ms(s: &str) -> Result<i64, String> {
    let bytes = s.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(format!("Invalid timestamp '{s}'"));
    }
    let year: i64 = s[0..4].parse().map_err(|_| format!("Invalid year in '{s}'"))?;
    let month: u32 = s[5..7].parse().map_err(|_| format!("Invalid month in '{s}'"))?;
    let day: u32 = s[8..10].parse().map_err(|_| format!("Invalid day in '{s}'"))?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("Out-of-range date in '{s}'"));
    }

    let days = days_from_civil(year, month, day);
    let mut rest = &s[10..];
    if rest.is_empty() {
        return Ok(days * 86_400_000);
    }

    if rest.starts_with('T') || rest.starts_with('t') || rest.starts_with(' ') {
        rest = &rest[1..];
    } else {
        return Err(format!("Invalid ISO-8601 separator in '{s}'"));
    }

    // Split timezone suffix if present
    let (time_part, tz_offset_ms) = if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        (stripped, 0i64)
    } else if let Some(pos) = rest.rfind(['+', '-']) {
        let tz = &rest[pos..];
        let sign = if tz.starts_with('-') { -1i64 } else { 1i64 };
        let tz_digits = &tz[1..];
        let (th, tm): (i64, i64) = if let Some((h, m)) = tz_digits.split_once(':') {
            (
                h.parse().map_err(|_| format!("Invalid timezone in '{s}'"))?,
                m.parse().map_err(|_| format!("Invalid timezone in '{s}'"))?,
            )
        } else if tz_digits.len() == 4 {
            (
                tz_digits[0..2].parse().map_err(|_| format!("Invalid timezone in '{s}'"))?,
                tz_digits[2..4].parse().map_err(|_| format!("Invalid timezone in '{s}'"))?,
            )
        } else if tz_digits.len() == 2 {
            (
                tz_digits.parse().map_err(|_| format!("Invalid timezone in '{s}'"))?,
                0,
            )
        } else {
            return Err(format!("Invalid timezone in '{s}'"));
        };
        (&rest[..pos], sign * (th * 3600 + tm * 60) * 1000)
    } else {
        (rest, 0i64)
    };

    let (hms, frac_ms) = if let Some((main, frac)) = time_part.split_once('.') {
        let mut ms_str = frac.chars().take(3).collect::<String>();
        while ms_str.len() < 3 {
            ms_str.push('0');
        }
        let ms: i64 = ms_str.parse().map_err(|_| format!("Invalid fractional seconds in '{s}'"))?;
        (main, ms)
    } else {
        (time_part, 0i64)
    };

    let mut parts = hms.split(':');
    let hour: i64 = parts
        .next()
        .ok_or_else(|| format!("Missing hour in '{s}'"))?
        .parse()
        .map_err(|_| format!("Invalid hour in '{s}'"))?;
    let minute: i64 = parts
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| format!("Invalid minute in '{s}'"))?;
    let second: i64 = parts
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| format!("Invalid second in '{s}'"))?;

    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return Err(format!("Out-of-range time in '{s}'"));
    }

    let total_ms = days * 86_400_000 + (hour * 3600 + minute * 60 + second) * 1000 + frac_ms - tz_offset_ms;
    Ok(total_ms)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
#[inline]
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Load candles from CSV, raw binary (.cmln/.bin), or fail fast on unsupported formats (e.g. .parquet).
pub fn load_candles(path: &Path, quiet: bool) -> Result<CandleData, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "parquet" {
        return Err(format!(
            "{}: Parquet support is not enabled in this build; convert to CSV or raw binary (.cmln)",
            path.display()
        ));
    }

    let file = File::open(path).map_err(|e| format!("{}: failed to open: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: failed to stat: {e}", path.display()))?;
    if meta.len() == 0 {
        return Err(format!("{}: file is empty", path.display()));
    }

    // Memory-map for fast streaming without reading into a single String
    let mmap = unsafe { Mmap::map(&file) }
        .map_err(|e| format!("{}: failed to memory-map: {e}", path.display()))?;
    let bytes: &[u8] = &mmap;

    if bytes.len() >= RAW_HEADER_SIZE && &bytes[0..4] == RAW_MAGIC {
        return load_raw_binary_candles(path, bytes, quiet);
    }

    if ext == "cmln" || ext == "bin" {
        return Err(format!(
            "{}: invalid raw binary header (expected 'CMLN' magic)",
            path.display()
        ));
    }

    load_csv_candles(path, bytes, quiet)
}

fn load_raw_binary_candles(path: &Path, bytes: &[u8], quiet: bool) -> Result<CandleData, String> {
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != 1 {
        return Err(format!(
            "{}: unsupported raw binary version {version}",
            path.display()
        ));
    }
    let count = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
    let has_volume = bytes[16] != 0;
    if count == 0 {
        return Err(format!("{}: file contains 0 candles", path.display()));
    }

    let row_stride = 8 + 4 * 4 + if has_volume { 4 } else { 0 };
    let expected = RAW_HEADER_SIZE + count * row_stride;
    if bytes.len() < expected {
        return Err(format!(
            "{}: truncated raw binary file (expected {expected} bytes, got {})",
            path.display(),
            bytes.len()
        ));
    }

    let mut offset = RAW_HEADER_SIZE;
    let mut time = Vec::with_capacity(count);
    for _ in 0..count {
        let t = i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        time.push(t as f64);
        offset += 8;
    }

    let read_f32_col = |off: &mut usize| -> Vec<f64> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let v = f32::from_le_bytes(bytes[*off..*off + 4].try_into().unwrap());
            out.push(v as f64);
            *off += 4;
        }
        out
    };

    let open = read_f32_col(&mut offset);
    let high = read_f32_col(&mut offset);
    let low = read_f32_col(&mut offset);
    let close = read_f32_col(&mut offset);
    let volume = if has_volume {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let v = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
            out.push(v);
            offset += 4;
        }
        out
    } else {
        vec![0u32; count]
    };

    normalize_and_validate_candles(path, time, open, high, low, close, volume, quiet)
}

fn load_csv_candles(path: &Path, bytes: &[u8], quiet: bool) -> Result<CandleData, String> {
    let mut lines = CsvByteLines::new(bytes);
    let header_bytes = lines
        .next()
        .ok_or_else(|| format!("{}: missing CSV header", path.display()))?;
    let header_str = std::str::from_utf8(strip_utf8_bom(header_bytes))
        .map_err(|_| format!("{}: row 1: invalid UTF-8 in header", path.display()))?;

    let mut idx_time = None;
    let mut idx_open = None;
    let mut idx_high = None;
    let mut idx_low = None;
    let mut idx_close = None;
    let mut idx_volume = None;

    for (col_idx, col_name) in header_str.split(',').enumerate() {
        match col_name.trim().to_ascii_lowercase().as_str() {
            "time" | "timestamp" | "date" | "datetime" => idx_time = Some(col_idx),
            "open" | "o" => idx_open = Some(col_idx),
            "high" | "h" => idx_high = Some(col_idx),
            "low" | "l" => idx_low = Some(col_idx),
            "close" | "c" => idx_close = Some(col_idx),
            "volume" | "vol" | "v" => idx_volume = Some(col_idx),
            _ => {}
        }
    }

    let i_t = idx_time.ok_or_else(|| format!("{}: row 1: missing 'time' column", path.display()))?;
    let i_o = idx_open.ok_or_else(|| format!("{}: row 1: missing 'open' column", path.display()))?;
    let i_h = idx_high.ok_or_else(|| format!("{}: row 1: missing 'high' column", path.display()))?;
    let i_l = idx_low.ok_or_else(|| format!("{}: row 1: missing 'low' column", path.display()))?;
    let i_c = idx_close.ok_or_else(|| format!("{}: row 1: missing 'close' column", path.display()))?;
    let min_cols = [i_t, i_o, i_h, i_l, i_c]
        .into_iter()
        .chain(idx_volume)
        .max()
        .unwrap_or(0)
        + 1;

    // Rough capacity estimate (~48 bytes per CSV row) to avoid repeated reallocs
    let est_rows = (bytes.len() / 48).max(64);
    let mut time = Vec::with_capacity(est_rows);
    let mut open = Vec::with_capacity(est_rows);
    let mut high = Vec::with_capacity(est_rows);
    let mut low = Vec::with_capacity(est_rows);
    let mut close = Vec::with_capacity(est_rows);
    let mut volume = Vec::with_capacity(est_rows);

    let mut row_num = 1usize;
    let mut fields: Vec<&str> = Vec::with_capacity(16);

    for line_bytes in lines {
        row_num += 1;
        if line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let line_str = std::str::from_utf8(line_bytes)
            .map_err(|_| format!("{}: row {row_num}: invalid UTF-8", path.display()))?;

        fields.clear();
        fields.extend(line_str.split(','));
        if fields.len() < min_cols {
            return Err(format!(
                "{}: row {row_num}: expected at least {min_cols} columns, got {}",
                path.display(),
                fields.len()
            ));
        }

        let t_ms = parse_timestamp_ms(fields[i_t])
            .map_err(|e| format!("{}: row {row_num}: {e}", path.display()))?;
        let o = parse_price_f32(fields[i_o], path, row_num, "open")?;
        let h = parse_price_f32(fields[i_h], path, row_num, "high")?;
        let l = parse_price_f32(fields[i_l], path, row_num, "low")?;
        let c = parse_price_f32(fields[i_c], path, row_num, "close")?;

        let max_oc = o.max(c);
        let min_oc = o.min(c);
        if h < max_oc || l > min_oc {
            return Err(format!(
                "{}: row {row_num}: invalid OHLC relationship (o={o}, h={h}, l={l}, c={c})",
                path.display()
            ));
        }

        let v = if let Some(iv) = idx_volume {
            let vs = fields[iv].trim();
            if vs.is_empty() {
                0u32
            } else {
                vs.parse::<f64>()
                    .map(|x| x.max(0.0).round() as u32)
                    .map_err(|_| format!("{}: row {row_num}: invalid volume '{vs}'", path.display()))?
            }
        } else {
            0u32
        };

        time.push(t_ms as f64);
        open.push(o);
        high.push(h);
        low.push(l);
        close.push(c);
        volume.push(v);
    }

    if time.is_empty() {
        return Err(format!("{}: no candle rows found", path.display()));
    }

    normalize_and_validate_candles(path, time, open, high, low, close, volume, quiet)
}

#[inline]
fn parse_price_f32(raw: &str, path: &Path, row_num: usize, col: &str) -> Result<f64, String> {
    let s = raw.trim();
    let v: f32 = s
        .parse()
        .map_err(|_| format!("{}: row {row_num}: invalid {col} '{s}'", path.display()))?;
    if !v.is_finite() {
        return Err(format!(
            "{}: row {row_num}: non-finite {col} '{s}'",
            path.display()
        ));
    }
    Ok(v as f64)
}

fn normalize_and_validate_candles(
    path: &Path,
    mut time: Vec<f64>,
    mut open: Vec<f64>,
    mut high: Vec<f64>,
    mut low: Vec<f64>,
    mut close: Vec<f64>,
    mut volume: Vec<u32>,
    quiet: bool,
) -> Result<CandleData, String> {
    let n = time.len();
    let mut needs_sort = false;
    let mut has_dups = false;
    for i in 1..n {
        if time[i] < time[i - 1] {
            needs_sort = true;
            break;
        }
        if time[i] == time[i - 1] {
            has_dups = true;
        }
    }

    if needs_sort {
        warn(
            quiet,
            &format!("{}: candles are not sorted ascending by time; sorting", path.display()),
        );
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| time[a].total_cmp(&time[b]).then_with(|| a.cmp(&b)));

        let mut s_time = Vec::with_capacity(n);
        let mut s_open = Vec::with_capacity(n);
        let mut s_high = Vec::with_capacity(n);
        let mut s_low = Vec::with_capacity(n);
        let mut s_close = Vec::with_capacity(n);
        let mut s_vol = Vec::with_capacity(n);
        for &idx in &order {
            s_time.push(time[idx]);
            s_open.push(open[idx]);
            s_high.push(high[idx]);
            s_low.push(low[idx]);
            s_close.push(close[idx]);
            s_vol.push(volume[idx]);
        }
        time = s_time;
        open = s_open;
        high = s_high;
        low = s_low;
        close = s_close;
        volume = s_vol;

        for i in 1..n {
            if time[i] == time[i - 1] {
                has_dups = true;
                break;
            }
        }
    }

    if has_dups {
        let mut write = 0usize;
        let mut dup_count = 0usize;
        for read in 0..n {
            if write > 0 && time[read] == time[write - 1] {
                // Keep the last one
                time[write - 1] = time[read];
                open[write - 1] = open[read];
                high[write - 1] = high[read];
                low[write - 1] = low[read];
                close[write - 1] = close[read];
                volume[write - 1] = volume[read];
                dup_count += 1;
            } else {
                if write != read {
                    time[write] = time[read];
                    open[write] = open[read];
                    high[write] = high[read];
                    low[write] = low[read];
                    close[write] = close[read];
                    volume[write] = volume[read];
                }
                write += 1;
            }
        }
        time.truncate(write);
        open.truncate(write);
        high.truncate(write);
        low.truncate(write);
        close.truncate(write);
        volume.truncate(write);
        warn(
            quiet,
            &format!(
                "{}: found {dup_count} duplicate timestamp(s); kept last occurrence",
                path.display()
            ),
        );
    }

    Ok(CandleData {
        time,
        open,
        high,
        low,
        close,
        volume,
        flags: None,
    })
}

/// Load markers from CSV. Resolves time-based markers to bar indices via CandleStore::find_bar_index_by_time
/// and stores only the bar index on ChartMarker.
pub fn load_markers_csv(
    path: &Path,
    store: &CandleStore,
    quiet: bool,
) -> Result<Vec<ChartMarker>, String> {
    let file = File::open(path).map_err(|e| format!("{}: failed to open: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: failed to stat: {e}", path.display()))?;
    if meta.len() == 0 {
        return Err(format!("{}: file is empty", path.display()));
    }
    let mmap = unsafe { Mmap::map(&file) }
        .map_err(|e| format!("{}: failed to memory-map: {e}", path.display()))?;

    let mut lines = CsvByteLines::new(&mmap);
    let header_bytes = lines
        .next()
        .ok_or_else(|| format!("{}: missing CSV header", path.display()))?;
    let header_str = std::str::from_utf8(strip_utf8_bom(header_bytes))
        .map_err(|_| format!("{}: row 1: invalid UTF-8 in header", path.display()))?;

    let mut i_time = None;
    let mut i_bar = None;
    let mut i_kind = None;
    let mut i_price = None;
    let mut i_id = None;

    // Entry/exit pair columns
    let mut i_entry_time = None;
    let mut i_exit_time = None;
    let mut i_entry_bar = None;
    let mut i_exit_bar = None;
    let mut i_entry_price = None;
    let mut i_exit_price = None;
    let mut i_side = None;

    for (idx, col) in header_str.split(',').enumerate() {
        match col.trim().to_ascii_lowercase().as_str() {
            "time" | "timestamp" => i_time = Some(idx),
            "bar" | "bar_index" | "index" => i_bar = Some(idx),
            "kind" | "direction" | "dir" => i_kind = Some(idx),
            "price" => i_price = Some(idx),
            "id" | "label" | "text" => i_id = Some(idx),
            "entry_time" | "entry" => i_entry_time = Some(idx),
            "exit_time" | "exit" => i_exit_time = Some(idx),
            "entry_bar" => i_entry_bar = Some(idx),
            "exit_bar" => i_exit_bar = Some(idx),
            "entry_price" => i_entry_price = Some(idx),
            "exit_price" => i_exit_price = Some(idx),
            "side" => i_side = Some(idx),
            _ => {}
        }
    }

    let is_entry_exit = (i_entry_time.is_some() || i_entry_bar.is_some())
        && (i_exit_time.is_some() || i_exit_bar.is_some());

    if !is_entry_exit && ((i_time.is_none() && i_bar.is_none()) || i_kind.is_none()) {
        return Err(format!(
            "{}: row 1: markers CSV requires (time|bar, kind) or (entry/exit pair)",
            path.display()
        ));
    }

    let candle_count = store.count();
    let first_t = if candle_count > 0 { store.time[0] } else { 0.0 };
    let last_t = if candle_count > 0 {
        store.time[candle_count - 1]
    } else {
        0.0
    };

    let mut out = Vec::new();
    let mut unmatched = 0usize;
    let mut row_num = 1usize;
    let mut fields: Vec<&str> = Vec::with_capacity(16);

    for line_bytes in lines {
        row_num += 1;
        if line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let line_str = std::str::from_utf8(line_bytes)
            .map_err(|_| format!("{}: row {row_num}: invalid UTF-8", path.display()))?;
        fields.clear();
        fields.extend(line_str.split(','));

        let label = i_id
            .and_then(|idx| fields.get(idx))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());

        if is_entry_exit {
            let (entry_dir, exit_dir) = if let Some(is) = i_side.or(i_kind) {
                let raw = fields
                    .get(is)
                    .ok_or_else(|| format!("{}: row {row_num}: missing side/kind column", path.display()))?;
                match raw.trim().to_ascii_lowercase().as_str() {
                    "sell" | "short" | "down" => (MarkerDirection::Down, MarkerDirection::Up),
                    "buy" | "long" | "up" | "" => (MarkerDirection::Up, MarkerDirection::Down),
                    other => {
                        return Err(format!(
                            "{}: row {row_num}: invalid marker side '{other}'",
                            path.display()
                        ))
                    }
                }
            } else {
                (MarkerDirection::Up, MarkerDirection::Down)
            };

            let entry_bar = resolve_marker_bar(
                path,
                row_num,
                &fields,
                i_entry_bar,
                i_entry_time,
                store,
                candle_count,
                first_t,
                last_t,
            )?;
            let exit_bar = resolve_marker_bar(
                path,
                row_num,
                &fields,
                i_exit_bar,
                i_exit_time,
                store,
                candle_count,
                first_t,
                last_t,
            )?;

            let entry_price = parse_opt_price(path, row_num, &fields, i_entry_price)?;
            let exit_price = parse_opt_price(path, row_num, &fields, i_exit_price)?;

            if let Some(bar) = entry_bar {
                let mut m = ChartMarker::new(bar, entry_dir);
                m.price = entry_price;
                if let Some(id) = label {
                    m.text = Some(id.to_string());
                }
                out.push(m);
            } else {
                unmatched += 1;
            }

            if let Some(bar) = exit_bar {
                let mut m = ChartMarker::new(bar, exit_dir);
                m.price = exit_price;
                if let Some(id) = label {
                    m.text = Some(id.to_string());
                }
                out.push(m);
            } else {
                unmatched += 1;
            }
        } else {
            let kind_raw = fields
                .get(i_kind.unwrap())
                .ok_or_else(|| format!("{}: row {row_num}: missing 'kind' column", path.display()))?;
            let dir = parse_marker_kind(kind_raw)
                .map_err(|e| format!("{}: row {row_num}: {e}", path.display()))?;

            let bar = resolve_marker_bar(
                path,
                row_num,
                &fields,
                i_bar,
                i_time,
                store,
                candle_count,
                first_t,
                last_t,
            )?;
            let price = parse_opt_price(path, row_num, &fields, i_price)?;

            if let Some(b) = bar {
                let mut m = ChartMarker::new(b, dir);
                m.price = price;
                if let Some(id) = label {
                    m.text = Some(id.to_string());
                }
                out.push(m);
            } else {
                unmatched += 1;
            }
        }
    }

    if unmatched > 0 {
        warn(
            quiet,
            &format!(
                "{}: skipped {unmatched} marker(s) with no matching candle bar",
                path.display()
            ),
        );
    }

    Ok(out)
}

pub fn parse_marker_kind(raw: &str) -> Result<MarkerDirection, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "up" | "buy" => Ok(MarkerDirection::Up),
        "down" | "sell" => Ok(MarkerDirection::Down),
        other => Err(format!(
            "Invalid marker kind '{other}', expected up|down|buy|sell"
        )),
    }
}

fn parse_opt_price(
    path: &Path,
    row_num: usize,
    fields: &[&str],
    col: Option<usize>,
) -> Result<Option<f64>, String> {
    let Some(idx) = col else { return Ok(None) };
    let Some(raw) = fields.get(idx) else { return Ok(None) };
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let v: f64 = s
        .parse()
        .map_err(|_| format!("{}: row {row_num}: invalid price '{s}'", path.display()))?;
    if !v.is_finite() {
        return Err(format!("{}: row {row_num}: non-finite price '{s}'", path.display()));
    }
    Ok(Some(v))
}

#[allow(clippy::too_many_arguments)]
fn resolve_marker_bar(
    path: &Path,
    row_num: usize,
    fields: &[&str],
    i_bar: Option<usize>,
    i_time: Option<usize>,
    store: &CandleStore,
    candle_count: usize,
    first_t: f64,
    last_t: f64,
) -> Result<Option<usize>, String> {
    if let Some(ib) = i_bar {
        if let Some(raw) = fields.get(ib) {
            let s = raw.trim();
            if !s.is_empty() {
                let idx: usize = s
                    .parse()
                    .map_err(|_| format!("{}: row {row_num}: invalid bar index '{s}'", path.display()))?;
                return Ok(if idx < candle_count { Some(idx) } else { None });
            }
        }
    }
    if let Some(it) = i_time {
        if let Some(raw) = fields.get(it) {
            let s = raw.trim();
            if !s.is_empty() {
                let t_ms = parse_timestamp_ms(s)
                    .map_err(|e| format!("{}: row {row_num}: {e}", path.display()))?;
                let tf = t_ms as f64;
                if candle_count == 0 || tf < first_t || tf > last_t {
                    return Ok(None);
                }
                return Ok(store.find_bar_index_by_time(tf));
            }
        }
    }
    Err(format!(
        "{}: row {row_num}: missing bar or time value",
        path.display()
    ))
}

/// Load a host-calculated indicator series CSV aligned to the candle store.
pub fn load_series_csv(
    spec: &SeriesSpec,
    store: &CandleStore,
    quiet: bool,
) -> Result<HostIndicator, String> {
    let path = &spec.path;
    let file = File::open(path).map_err(|e| format!("{}: failed to open: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: failed to stat: {e}", path.display()))?;
    if meta.len() == 0 {
        return Err(format!("{}: file is empty", path.display()));
    }
    let mmap = unsafe { Mmap::map(&file) }
        .map_err(|e| format!("{}: failed to memory-map: {e}", path.display()))?;

    let mut lines = CsvByteLines::new(&mmap);
    let header_bytes = lines
        .next()
        .ok_or_else(|| format!("{}: missing CSV header", path.display()))?;
    let header_str = std::str::from_utf8(strip_utf8_bom(header_bytes))
        .map_err(|_| format!("{}: row 1: invalid UTF-8 in header", path.display()))?;

    let headers: Vec<&str> = header_str.split(',').map(|s| s.trim()).collect();
    let i_time = headers
        .iter()
        .position(|h| matches!(h.to_ascii_lowercase().as_str(), "time" | "timestamp" | "date" | "datetime"));

    let i_val = if let Some(ref col) = spec.column {
        headers
            .iter()
            .position(|h| h.eq_ignore_ascii_case(col))
            .ok_or_else(|| {
                format!(
                    "{}: row 1: column '{col}' not found in header",
                    path.display()
                )
            })?
    } else {
        headers
            .iter()
            .enumerate()
            .find(|(idx, _)| Some(*idx) != i_time)
            .map(|(idx, _)| idx)
            .ok_or_else(|| format!("{}: row 1: no value column found", path.display()))?
    };

    if spec.pane == SeriesPane::Pane {
        warn(
            quiet,
            &format!(
                "{}: separate indicator panes are not supported by the core renderer; rendering as overlay",
                path.display()
            ),
        );
    }
    if spec.kind != SeriesKind::Line {
        warn(
            quiet,
            &format!(
                "{}: indicator kind '{:?}' is rendered as a line by the core renderer",
                path.display(),
                spec.kind
            ),
        );
    }

    let candle_count = store.count();
    let mut values: Vec<Option<f64>> = vec![None; candle_count];
    let mut row_num = 1usize;
    let mut fields: Vec<&str> = Vec::with_capacity(16);

    if let Some(it) = i_time {
        let first_t = if candle_count > 0 { store.time[0] } else { 0.0 };
        let last_t = if candle_count > 0 {
            store.time[candle_count - 1]
        } else {
            0.0
        };
        let mut unmatched = 0usize;
        let mut data_rows = 0usize;

        for line_bytes in lines {
            row_num += 1;
            if headers.len() > 1 && line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let line_str = std::str::from_utf8(line_bytes)
                .map_err(|_| format!("{}: row {row_num}: invalid UTF-8", path.display()))?;
            fields.clear();
            fields.extend(line_str.split(','));
            let min_c = it.max(i_val) + 1;
            if fields.len() < min_c {
                return Err(format!(
                    "{}: row {row_num}: expected at least {min_c} columns, got {}",
                    path.display(),
                    fields.len()
                ));
            }
            data_rows += 1;
            let t_ms = parse_timestamp_ms(fields[it])
                .map_err(|e| format!("{}: row {row_num}: {e}", path.display()))?;
            let tf = t_ms as f64;
            let val = parse_series_value(fields[i_val], path, row_num)?;
            if candle_count == 0 || tf < first_t || tf > last_t {
                unmatched += 1;
                continue;
            }
            if let Some(bar_idx) = store.find_bar_index_by_time(tf) {
                values[bar_idx] = val;
            } else {
                unmatched += 1;
            }
        }
        if unmatched > 0 {
            warn(
                quiet,
                &format!(
                    "{}: {unmatched} series row(s) had timestamps outside candle range",
                    path.display()
                ),
            );
        }
        if data_rows != candle_count {
            warn(
                quiet,
                &format!(
                    "{}: series length ({data_rows}) differs from candle count ({candle_count}); aligned by time",
                    path.display()
                ),
            );
        }
    } else {
        let mut idx = 0usize;
        let mut total_rows = 0usize;
        for line_bytes in lines {
            row_num += 1;
            if headers.len() > 1 && line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let line_str = std::str::from_utf8(line_bytes)
                .map_err(|_| format!("{}: row {row_num}: invalid UTF-8", path.display()))?;
            fields.clear();
            fields.extend(line_str.split(','));
            if fields.len() <= i_val {
                return Err(format!(
                    "{}: row {row_num}: expected at least {} columns, got {}",
                    path.display(),
                    i_val + 1,
                    fields.len()
                ));
            }
            total_rows += 1;
            if idx < candle_count {
                values[idx] = parse_series_value(fields[i_val], path, row_num)?;
                idx += 1;
            }
        }
        if total_rows != candle_count {
            warn(
                quiet,
                &format!(
                    "{}: series length ({total_rows}) != candle count ({candle_count}); {}",
                    path.display(),
                    if total_rows > candle_count {
                        "truncated"
                    } else {
                        "NaN-padded"
                    }
                ),
            );
        }
    }

    let col_label = spec
        .column
        .clone()
        .unwrap_or_else(|| headers[i_val].to_string());
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("series");
    let id = if spec.column.is_some() {
        format!("{stem}:{col_label}")
    } else {
        stem.to_string()
    };

    Ok(HostIndicator::new(col_label, spec.color, values).with_id(id))
}

#[inline]
fn parse_series_value(raw: &str, path: &Path, row_num: usize) -> Result<Option<f64>, String> {
    let s = raw.trim();
    if s.is_empty()
        || s.eq_ignore_ascii_case("nan")
        || s.eq_ignore_ascii_case("na")
        || s.eq_ignore_ascii_case("null")
    {
        return Ok(None);
    }
    let v: f64 = s
        .parse()
        .map_err(|_| format!("{}: row {row_num}: invalid series value '{s}'", path.display()))?;
    Ok(if v.is_nan() { None } else { Some(v) })
}

#[inline]
fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

struct CsvByteLines<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CsvByteLines<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
}

impl<'a> Iterator for CsvByteLines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.bytes.len() {
            return None;
        }
        let start = self.pos;
        let rest = &self.bytes[start..];
        if let Some(rel_nl) = rest.iter().position(|&b| b == b'\n') {
            let mut end = start + rel_nl;
            self.pos = end + 1;
            if end > start && self.bytes[end - 1] == b'\r' {
                end -= 1;
            }
            Some(&self.bytes[start..end])
        } else {
            self.pos = self.bytes.len();
            let mut end = self.bytes.len();
            if end > start && self.bytes[end - 1] == b'\r' {
                end -= 1;
            }
            Some(&self.bytes[start..end])
        }
    }
}
