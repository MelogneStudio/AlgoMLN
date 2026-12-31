use std::sync::{Arc, Mutex};

use crate::abi::{
    HostClock, RunMode, ABI_ERR_INVALID_ARG, ABI_ERR_RATE_LIMITED, ABI_ERR_TOO_LARGE, ABI_OK,
};

pub const MAX_LOG_BYTES: usize = 2048;
pub const LOG_DROP_SHORT_CIRCUIT: u64 = 999;
pub const MAX_TOAST_TITLE_CHARS: usize = 80;
pub const MAX_TOAST_BODY_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl LogLevel {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(LogLevel::Debug),
            1 => Some(LogLevel::Info),
            2 => Some(LogLevel::Warn),
            3 => Some(LogLevel::Error),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Info = 0,
    Warn = 1,
    Error = 2,
}

impl ToastLevel {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(ToastLevel::Info),
            1 => Some(ToastLevel::Warn),
            2 => Some(ToastLevel::Error),
            _ => None, // critical/risk (>=3) or negative rejected with -2 (A07)
        }
    }
}

#[derive(Debug)]
struct LogInner {
    plugin_id: String,
    mode: RunMode,
    burst_cap: f64,
    burst_tokens: f64,
    last_burst_ms: i64,
    per_min_cap: f64,
    sustained_tokens: f64,
    last_sustained_ms: i64,
    minute_start_ms: i64,
    last_summary_ms: i64,
    drops_in_minute: u64,
    drops_since_summary: u64,
    short_circuited: bool,
    lines: Vec<String>,
}

/// Per-plugin rate-limited logger with two token buckets and 999-drop short-circuiting.
#[derive(Debug, Clone)]
pub struct LogService {
    inner: Arc<Mutex<LogInner>>,
}

impl LogService {
    pub fn new(
        plugin_id: impl Into<String>,
        mode: RunMode,
        burst: u32,
        per_min: u32,
        now_ms: i64,
    ) -> Self {
        let burst_f = f64::from(burst.max(1));
        let per_min_f = f64::from(per_min.max(1));
        Self {
            inner: Arc::new(Mutex::new(LogInner {
                plugin_id: plugin_id.into(),
                mode,
                burst_cap: burst_f,
                burst_tokens: burst_f,
                last_burst_ms: now_ms,
                per_min_cap: per_min_f,
                sustained_tokens: burst_f.min(per_min_f),
                last_sustained_ms: now_ms,
                minute_start_ms: now_ms,
                last_summary_ms: now_ms,
                drops_in_minute: 0,
                drops_since_summary: 0,
                short_circuited: false,
                lines: Vec::new(),
            })),
        }
    }

    /// Checks whether the plugin has hit the 999-drop cap for the current minute (A02a).
    /// Must be called BEFORE reading guest memory!
    pub fn is_short_circuited(&self, clock: &HostClock) -> bool {
        let now = clock.now_ms();
        let mut g = self.inner.lock().unwrap();
        roll_minute_if_needed(&mut g, now);
        if g.short_circuited {
            g.drops_in_minute = g.drops_in_minute.saturating_add(1);
            g.drops_since_summary = g.drops_since_summary.saturating_add(1);
            maybe_emit_10s_summary(&mut g, now);
            true
        } else {
            false
        }
    }

    /// Processes a log call after reading raw bytes from guest memory.
    pub fn log_bytes(&self, level_raw: i32, bytes: &[u8], clock: &HostClock) -> i32 {
        let now = clock.now_ms();
        let mut g = self.inner.lock().unwrap();
        roll_minute_if_needed(&mut g, now);

        if g.short_circuited {
            g.drops_in_minute = g.drops_in_minute.saturating_add(1);
            g.drops_since_summary = g.drops_since_summary.saturating_add(1);
            maybe_emit_10s_summary(&mut g, now);
            return ABI_ERR_RATE_LIMITED;
        }

        let Some(level) = LogLevel::from_i32(level_raw) else {
            return ABI_ERR_INVALID_ARG;
        };

        // Refill burst (burst_cap / 1000 ms) and sustained (per_min_cap / 60_000 ms).
        let elapsed_burst = now.saturating_sub(g.last_burst_ms).max(0) as f64;
        g.burst_tokens = (g.burst_tokens + elapsed_burst * (g.burst_cap / 1000.0)).min(g.burst_cap);
        g.last_burst_ms = now;

        let elapsed_sus = now.saturating_sub(g.last_sustained_ms).max(0) as f64;
        g.sustained_tokens =
            (g.sustained_tokens + elapsed_sus * (g.per_min_cap / 60_000.0)).min(g.per_min_cap);
        g.last_sustained_ms = now;

        if g.burst_tokens < 1.0 || g.sustained_tokens < 1.0 {
            g.drops_in_minute += 1;
            g.drops_since_summary += 1;
            if g.drops_in_minute >= LOG_DROP_SHORT_CIRCUIT {
                g.short_circuited = true;
            }
            maybe_emit_10s_summary(&mut g, now);
            return ABI_ERR_RATE_LIMITED;
        }

        g.burst_tokens -= 1.0;
        g.sustained_tokens -= 1.0;

        let text = format_log_text(bytes);
        let line = format!(
            "[{}|{}|{}] {}",
            g.plugin_id,
            g.mode.as_str(),
            level.as_str(),
            text
        );
        g.lines.push(line);
        maybe_emit_10s_summary(&mut g, now);
        ABI_OK
    }

    /// Flushes any pending summary line at the end of a minute or on shutdown.
    pub fn flush_summary(&self, now_ms: i64) {
        let mut g = self.inner.lock().unwrap();
        roll_minute_if_needed(&mut g, now_ms);
        if g.drops_since_summary > 0 {
            emit_summary(&mut g);
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.inner.lock().unwrap().lines.clone()
    }

    pub fn dropped_total(&self) -> u64 {
        self.inner.lock().unwrap().drops_in_minute
    }
}

fn roll_minute_if_needed(g: &mut LogInner, now: i64) {
    if now.saturating_sub(g.minute_start_ms) >= 60_000 {
        if g.drops_since_summary > 0 {
            emit_summary(g);
        }
        g.minute_start_ms = now;
        g.last_summary_ms = now;
        g.drops_in_minute = 0;
        g.drops_since_summary = 0;
        g.short_circuited = false;
    }
}

fn maybe_emit_10s_summary(g: &mut LogInner, now: i64) {
    if g.drops_since_summary > 0 && now.saturating_sub(g.last_summary_ms) >= 10_000 {
        emit_summary(g);
        g.last_summary_ms = now;
    }
}

fn emit_summary(g: &mut LogInner) {
    let count_str = if g.drops_in_minute >= LOG_DROP_SHORT_CIRCUIT {
        "999+".to_string()
    } else {
        g.drops_since_summary.to_string()
    };
    g.lines.push(format!(
        "[{}|{}|summary] {} log lines dropped",
        g.plugin_id,
        g.mode.as_str(),
        count_str
    ));
    g.drops_since_summary = 0;
}

fn format_log_text(bytes: &[u8]) -> String {
    const MARKER: &str = "...[truncated]";
    if bytes.len() <= MAX_LOG_BYTES {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let cap = MAX_LOG_BYTES - MARKER.len();
    let lossy = String::from_utf8_lossy(&bytes[..cap]);
    format!("{lossy}{MARKER}")
}

/// Rendered toast notification emitted by a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastRecord {
    pub plugin_name: String,
    pub level: ToastLevel,
    pub title: String,
    pub body: String,
    pub timestamp_ms: i64,
}

#[derive(Debug)]
struct ToastInner {
    plugin_name: String,
    mode: RunMode,
    per_min: u32,
    window_start_ms: i64,
    used_in_window: u32,
    error_reserved_used: u32,
    error_reserved_cap: u32,
    toasts: Vec<ToastRecord>,
}

/// Per-plugin toast notification service with sanitization and reserved error sub-bucket.
#[derive(Debug, Clone)]
pub struct ToastService {
    inner: Arc<Mutex<ToastInner>>,
}

impl ToastService {
    pub fn new(plugin_name: impl Into<String>, mode: RunMode, per_min: u32, now_ms: i64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ToastInner {
                plugin_name: plugin_name.into(),
                mode,
                per_min: per_min.max(1),
                window_start_ms: now_ms,
                used_in_window: 0,
                error_reserved_used: 0,
                error_reserved_cap: 3,
                toasts: Vec::new(),
            })),
        }
    }

    pub fn send_toast(
        &self,
        level_raw: i32,
        title_bytes: &[u8],
        body_bytes: &[u8],
        clock: &HostClock,
    ) -> i32 {
        let Some(level) = ToastLevel::from_i32(level_raw) else {
            return ABI_ERR_INVALID_ARG;
        };
        let title = sanitize_toast_text(&String::from_utf8_lossy(title_bytes));
        let body = sanitize_toast_text(&String::from_utf8_lossy(body_bytes));
        if title.chars().count() > MAX_TOAST_TITLE_CHARS
            || body.chars().count() > MAX_TOAST_BODY_CHARS
        {
            return ABI_ERR_TOO_LARGE;
        }

        let now = clock.now_ms();
        let mut g = self.inner.lock().unwrap();
        if now.saturating_sub(g.window_start_ms) >= 60_000 {
            g.window_start_ms = now;
            g.used_in_window = 0;
            g.error_reserved_used = 0;
        }

        if g.used_in_window < g.per_min {
            g.used_in_window += 1;
        } else if level == ToastLevel::Error && g.error_reserved_used < g.error_reserved_cap {
            g.error_reserved_used += 1;
        } else {
            return ABI_ERR_RATE_LIMITED;
        }

        let rec = ToastRecord {
            plugin_name: g.plugin_name.clone(),
            level,
            title,
            body,
            timestamp_ms: now,
        };
        g.toasts.push(rec);
        ABI_OK
    }

    /// Returns all collected toasts (in backtests, collected for the run report).
    pub fn toasts(&self) -> Vec<ToastRecord> {
        self.inner.lock().unwrap().toasts.clone()
    }

    pub fn mode(&self) -> RunMode {
        self.inner.lock().unwrap().mode
    }
}

/// Strips ANSI escape sequences (CSI/OSC/ESC), control characters, and `<...>` markup tags (A05).
pub fn sanitize_toast_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI sequence: ESC [ ... final byte (0x40..=0x7e).
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC sequence: ESC ] ... BEL (\x07) or ST (ESC \).
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(next) if next.is_ascii() => {
                    // Short escape sequence (e.g. ESC c, ESC ( B).
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        if c == '<' {
            // Only strip well-formed markup tags `<tag...>`, `<...>` starting with ASCII letter,
            // `/`, or `!` and closed by `>`, so comparisons like `Price < 100` stay intact.
            let mut look = chars.clone();
            let starts_tag = matches!(
                look.next(),
                Some(first) if first.is_ascii_alphabetic() || first == '/' || first == '!'
            );
            if starts_tag && look.any(|ch| ch == '>') {
                for ch in chars.by_ref() {
                    if ch == '>' {
                        break;
                    }
                }
                continue;
            }
            out.push(c);
            continue;
        }
        if c.is_control() {
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_toast_text_preserves_comparisons_and_strips_ansi_osc_tags() {
        assert_eq!(sanitize_toast_text("Price < 100"), "Price < 100");
        assert_eq!(
            sanitize_toast_text("RSI < 30 and MACD > 0"),
            "RSI < 30 and MACD > 0"
        );
        assert_eq!(sanitize_toast_text("Unclosed <tag stays"), "Unclosed <tag stays");
        assert_eq!(sanitize_toast_text("\x1b]0;Evil Title\x07Safe"), "Safe");
        assert_eq!(sanitize_toast_text("\x1b]2;Evil\x1b\\OK"), "OK");
        assert_eq!(
            sanitize_toast_text("\x1b[31m<b>Alert</b>\n\r"),
            "Alert"
        );
        assert_eq!(
            sanitize_toast_text("<i>Price</i>\tcrossed\x1b[0m!"),
            "Pricecrossed!"
        );
    }
}
