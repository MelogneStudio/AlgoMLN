use crate::feed::auth::{build_feed_url, parse_and_validate_token, AuthError};
use crate::feed::candle::SessionWindow;
use crate::feed::decoder::{decode, Packet};
use crate::feed::metrics::ConnectionMetrics;
use crate::feed::normalize::{
    ltp_to_paise, Deduper, LttDetectionResult, LttDetector, LttDetectorConfig, Tick,
};
use crate::feed::record::RecordWriter;
use crate::feed::source::{FeedEvent, TickSource};
use crate::feed::subscribe::{batch_subscriptions, InstrumentSubscription, RequestCode, SubscriptionError};
use crate::feed::watchdog::{FeedClock, FeedWatchdog, SystemFeedClock, WatchdogAction};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::time::sleep;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::protocol::Message;

pub const DEFAULT_FEED_URL: &str = "wss://api-feed.dhan.co";
pub const DEFAULT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(40);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);
pub const DEFAULT_FEED_CHANNEL_CAPACITY: usize = 10_000;

#[derive(Clone)]
pub struct FeedConfig {
    pub base_url: String,
    pub token: String,
    pub instruments: Vec<InstrumentSubscription>,
    pub request_code: RequestCode,
    pub record_path: Option<PathBuf>,
    pub planned_session_duration: Option<Duration>,
    pub watchdog_timeout: Duration,
    pub session_window: SessionWindow,
    pub clock: Arc<dyn FeedClock>,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub max_reconnect_attempts: Option<usize>,
    pub ltt_detector_config: LttDetectorConfig,
    pub channel_capacity: usize,
}

impl std::fmt::Debug for FeedConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedConfig")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .field("instruments", &self.instruments)
            .field("request_code", &self.request_code)
            .field("record_path", &self.record_path)
            .field("planned_session_duration", &self.planned_session_duration)
            .field("watchdog_timeout", &self.watchdog_timeout)
            .field("session_window", &self.session_window)
            .field("clock", &self.clock)
            .field("initial_backoff", &self.initial_backoff)
            .field("max_backoff", &self.max_backoff)
            .field("max_reconnect_attempts", &self.max_reconnect_attempts)
            .field("ltt_detector_config", &self.ltt_detector_config)
            .field("channel_capacity", &self.channel_capacity)
            .finish()
    }
}

impl FeedConfig {
    pub fn new(token: impl Into<String>, instruments: Vec<InstrumentSubscription>) -> Self {
        Self {
            base_url: DEFAULT_FEED_URL.to_string(),
            token: token.into(),
            instruments,
            request_code: RequestCode::Ticker,
            record_path: None,
            planned_session_duration: None,
            watchdog_timeout: DEFAULT_WATCHDOG_TIMEOUT,
            session_window: SessionWindow::for_instrument(true),
            clock: Arc::new(SystemFeedClock),
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            max_reconnect_attempts: None,
            ltt_detector_config: LttDetectorConfig::default(),
            channel_capacity: DEFAULT_FEED_CHANNEL_CAPACITY,
        }
    }

    pub fn with_record_path<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.record_path = Some(path.as_ref().to_path_buf());
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn FeedClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_session_window(mut self, window: SessionWindow) -> Self {
        self.session_window = window;
        self
    }

    pub fn with_is_fno(mut self, is_fno: bool) -> Self {
        self.session_window = SessionWindow::for_instrument(is_fno);
        self
    }

    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = capacity;
        self
    }

    pub fn with_request_code(mut self, code: RequestCode) -> Self {
        self.request_code = code;
        self
    }
}

#[derive(Debug, Error)]
pub enum FeedError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Subscription(#[from] SubscriptionError),
    #[error("connection error: {0}")]
    Connection(String),
}

pub struct LiveSource {
    rx: Receiver<FeedEvent>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<tokio::sync::Notify>,
    _worker: Option<std::thread::JoinHandle<()>>,
    metrics: Arc<std::sync::Mutex<ConnectionMetrics>>,
    channel_capacity: usize,
}

impl LiveSource {
    /// Connects to Dhan live market feed in a background thread with an async runtime.
    /// Validates the token against current time and refuses connection if expired.
    pub fn connect(config: FeedConfig) -> Result<Self, FeedError> {
        let now = Utc::now().timestamp();
        let claims = parse_and_validate_token(&config.token, now)?;

        if let Some(planned) = config.planned_session_duration {
            let remaining = claims.time_to_expiry(now);
            if remaining < planned.as_secs() as i64 {
                eprintln!(
                    "WARNING: Dhan token expires in {remaining}s, which is less than the planned session duration of {}s",
                    planned.as_secs()
                );
            }
        }

        // Validate instrument batching before connecting
        let _ = batch_subscriptions(config.request_code, &config.instruments)?;

        let channel_capacity = config.channel_capacity;
        let (tx, rx) = sync_channel::<FeedEvent>(channel_capacity);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_clone = Arc::clone(&shutdown);
        let shutdown_notify = Arc::new(tokio::sync::Notify::new());
        let shutdown_notify_clone = Arc::clone(&shutdown_notify);

        let metrics = Arc::new(std::sync::Mutex::new(ConnectionMetrics::new()));
        let metrics_clone = Arc::clone(&metrics);

        let handle = std::thread::Builder::new()
            .name("dhan-feed-worker".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = tx.send(FeedEvent::Disconnected { reason: None });
                        eprintln!("failed to create tokio runtime for feed: {e}");
                        return;
                    }
                };

                rt.block_on(run_feed_loop(
                    config,
                    claims.client_id,
                    tx,
                    shutdown_clone,
                    shutdown_notify_clone,
                    metrics_clone,
                ));
            })
            .map_err(|e| FeedError::Connection(e.to_string()))?;

        Ok(Self {
            rx,
            shutdown,
            shutdown_notify,
            _worker: Some(handle),
            metrics,
            channel_capacity,
        })
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_one();
    }

    pub fn channel_capacity(&self) -> usize {
        self.channel_capacity
    }

    pub fn metrics(&self) -> ConnectionMetrics {
        self.metrics.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn dropped_ticks(&self) -> u64 {
        self.metrics.lock().unwrap_or_else(|e| e.into_inner()).dropped_ticks
    }
}

impl Drop for LiveSource {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self._worker.take() {
            let _ = worker.join();
        }
    }
}

impl TickSource for LiveSource {
    fn current_time_utc(&self) -> Option<i64> {
        Some(Utc::now().timestamp())
    }

    fn next(&mut self) -> Option<FeedEvent> {
        self.rx.recv().ok()
    }
}

async fn sleep_or_shutdown(
    delay: Duration,
    shutdown: &AtomicBool,
    notify: &tokio::sync::Notify,
) -> bool {
    if shutdown.load(Ordering::SeqCst) {
        return false;
    }
    tokio::select! {
        _ = sleep(delay) => !shutdown.load(Ordering::SeqCst),
        _ = notify.notified() => false,
    }
}

async fn run_feed_loop(
    config: FeedConfig,
    client_id: String,
    tx: SyncSender<FeedEvent>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<tokio::sync::Notify>,
    shared_metrics: Arc<std::sync::Mutex<ConnectionMetrics>>,
) {
    let mut deduper = Deduper::new();
    let mut metrics = ConnectionMetrics::new();
    let mut reconnect_attempt: usize = 0;
    let mut seen_code_counts: std::collections::HashMap<u8, usize> = std::collections::HashMap::new();
    let debug_frames = std::env::var("DHAN_FEED_DEBUG_FRAMES")
        .map_or(false, |v| v == "1" || v.eq_ignore_ascii_case("true"));
    let mut recorder = match config.record_path.as_ref() {
        Some(p) => match RecordWriter::open(p) {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!(
                    "ERROR: failed to open feed record file '{}': {e}",
                    p.display()
                );
                None
            }
        },
        None => None,
    };
    let mut last_drop_log = std::time::Instant::now() - Duration::from_secs(10);
    let mut last_status_line = std::time::Instant::now();

    let subscribe_batches = match batch_subscriptions(config.request_code, &config.instruments) {
        Ok(b) => b,
        Err(_) => return,
    };

    while !shutdown.load(Ordering::SeqCst) {
        let url = build_feed_url(&config.base_url, &config.token, &client_id);

        let connect_res = match tokio::time::timeout(
            DEFAULT_CONNECT_TIMEOUT,
            connect_async(&url),
        )
        .await
        {
            Ok(res) => res.map_err(|e| e.to_string()),
            Err(_) => Err(format!(
                "connect timeout after {}s",
                DEFAULT_CONNECT_TIMEOUT.as_secs()
            )),
        };
        let (ws_stream, _) = match connect_res {
            Ok(stream) => stream,
            Err(e) => {
                metrics.reconnects += 1;
                eprintln!(
                    "feed connection failed: {}",
                    redact_token_in_message(&e.to_string(), &config.token)
                );

                reconnect_attempt += 1;
                if let Ok(mut lock) = shared_metrics.try_lock() {
                    *lock = metrics.clone();
                }
                if let Some(max) = config.max_reconnect_attempts {
                    if reconnect_attempt > max {
                        let _ = send_event_with_backpressure(
                            &tx,
                            FeedEvent::Disconnected { reason: None },
                            config.channel_capacity,
                            &mut metrics,
                            &mut last_drop_log,
                        );
                        break;
                    }
                }

                let delay = compute_reconnect_delay(
                    config.initial_backoff,
                    config.max_backoff,
                    reconnect_attempt,
                );
                if !sleep_or_shutdown(delay, &shutdown, &shutdown_notify).await {
                    break;
                }
                continue;
            }
        };

        let (mut write, mut read) = ws_stream.split();

        // Resubscribe all instruments
        let mut subscribe_ok = true;
        for batch in &subscribe_batches {
            if let Ok(json_str) = serde_json::to_string(batch) {
                if let Err(e) = write.send(Message::Text(json_str.into())).await {
                    eprintln!("failed to send subscribe message: {e}");
                    subscribe_ok = false;
                    break;
                }
            }
        }

        if !subscribe_ok {
            metrics.reconnects += 1;
            reconnect_attempt += 1;
            if let Ok(mut lock) = shared_metrics.try_lock() {
                *lock = metrics.clone();
            }
            if let Some(max) = config.max_reconnect_attempts {
                if reconnect_attempt > max {
                    let _ = send_event_with_backpressure(
                        &tx,
                        FeedEvent::Disconnected { reason: None },
                        config.channel_capacity,
                        &mut metrics,
                        &mut last_drop_log,
                    );
                    break;
                }
            }
            let delay = compute_reconnect_delay(
                config.initial_backoff,
                config.max_backoff,
                reconnect_attempt,
            );
            if !sleep_or_shutdown(delay, &shutdown, &shutdown_notify).await {
                break;
            }
            continue;
        }

        reconnect_attempt = 0;
        if !send_event_with_backpressure(
            &tx,
            FeedEvent::Connected,
            config.channel_capacity,
            &mut metrics,
            &mut last_drop_log,
        ) {
            return;
        }

        let mut watchdog = FeedWatchdog::new(
            config.session_window,
            config.watchdog_timeout,
            Arc::clone(&config.clock),
        );
        let mut ltt_detector = LttDetector::new(config.ltt_detector_config.clone());
        let mut ticker = tokio::time::interval(Duration::from_millis(1000));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut disconnect_emitted = false;

        loop {
            if shutdown.load(Ordering::SeqCst) {
                if let Some(r) = recorder.as_mut() {
                    let _ = r.flush();
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), write.close()).await;
                let _ = send_event_with_backpressure(
                    &tx,
                    FeedEvent::Disconnected { reason: None },
                    config.channel_capacity,
                    &mut metrics,
                    &mut last_drop_log,
                );
                return;
            }

            tokio::select! {
                _ = shutdown_notify.notified() => {
                    if let Some(r) = recorder.as_mut() {
                        let _ = r.flush();
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(1), write.close()).await;
                    let _ = send_event_with_backpressure(
                        &tx,
                        FeedEvent::Disconnected { reason: None },
                        config.channel_capacity,
                        &mut metrics,
                        &mut last_drop_log,
                    );
                    return;
                }
                msg_opt = read.next() => {
                    let msg = match msg_opt {
                        Some(Ok(m)) => m,
                        Some(Err(e)) => {
                            eprintln!("websocket read error: {e}");
                            break;
                        }
                        None => {
                            eprintln!("websocket stream closed by server");
                            break;
                        }
                    };

                    watchdog.record_activity();

                    match msg {
                        Message::Ping(data) => {
                            match tokio::time::timeout(
                                Duration::from_secs(5),
                                write.send(Message::Pong(data)),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    eprintln!("failed to send pong: {e}");
                                    break;
                                }
                                Err(_) => {
                                    eprintln!("timed out sending pong; reconnecting...");
                                    break;
                                }
                            }
                        }
                        Message::Pong(_) => {
                            // Heartbeat ok
                        }
                        Message::Binary(bytes) => {
                            let now_ns = Utc::now().timestamp_nanos_opt().unwrap_or(0);
                            let recv_ns = now_ns.max(0) as u64;
                            let now_f64 = now_ns as f64 / 1_000_000_000.0;

                            if let Some(r) = recorder.as_mut() {
                                if let Err(e) = r.record_frame(now_f64, &bytes) {
                                    eprintln!("WARNING: failed to write frame to record file: {e}");
                                }
                            }

                            if debug_frames && !bytes.is_empty() {
                                let code = bytes[0];
                                let count = seen_code_counts.entry(code).or_insert(0);
                                if *count < 20 {
                                    *count += 1;
                                    let preview_len = bytes.len().min(16);
                                    let mut hex_preview = String::with_capacity(preview_len * 2);
                                    for b in &bytes[..preview_len] {
                                        use std::fmt::Write;
                                        let _ = write!(hex_preview, "{:02x}", b);
                                    }
                                    eprintln!(
                                        "[RAW FRAME] code: {}, len: {}, hex16: {} (sample {}/20)",
                                        code,
                                        bytes.len(),
                                        hex_preview,
                                        *count
                                    );
                                }
                            }

                            let (header, packet) = match decode(&bytes) {
                                Ok(res) => res,
                                Err(e) => {
                                    metrics.decode_errors += 1;
                                    eprintln!("packet decode error: {e}");
                                    continue;
                                }
                            };

                            metrics.record_packet(header.code, now_f64);

                            match packet {
                                Packet::Ticker { ltp, ltt } => {
                                    let ltt_res = ltt_detector.detect(ltt, now_f64 as i64);
                                    let time_utc = match ltt_res {
                                        LttDetectionResult::Valid { time_utc, convention } => {
                                            metrics.detected_convention = Some(convention);
                                            metrics.last_ltt = Some(time_utc);
                                            metrics.last_recv_minus_ltt = Some(now_f64 - time_utc as f64);
                                            metrics.record_latency(now_f64, time_utc);
                                            time_utc
                                        }
                                        LttDetectionResult::NoTradeTime => {
                                            metrics.zero_ltt_ticks += 1;
                                            continue;
                                        }
                                        LttDetectionResult::Stale { raw_ltt, .. } => {
                                            metrics.stale_ticks += 1;
                                            metrics.last_ltt = Some(raw_ltt);
                                            metrics.last_recv_minus_ltt = Some(now_f64 - raw_ltt as f64);
                                            continue;
                                        }
                                    };
                                    let price_paise = ltp_to_paise(ltp);

                                    if !deduper.accept(header.security_id, time_utc, price_paise) {
                                        metrics.deduped_ticks += 1;
                                        continue;
                                    }

                                    let tick = FeedEvent::Tick(Tick {
                                        security_id: header.security_id,
                                        price_paise,
                                        time_utc,
                                        volume: None,
                                        recv_ns,
                                    });
                                    if !send_event_with_backpressure(
                                        &tx,
                                        tick,
                                        config.channel_capacity,
                                        &mut metrics,
                                        &mut last_drop_log,
                                    ) {
                                        return;
                                    }
                                }
                                Packet::Quote { ltp, ltt, volume, .. } | Packet::Full { ltp, ltt, volume, .. } => {
                                    let ltt_res = ltt_detector.detect(ltt, now_f64 as i64);
                                    let time_utc = match ltt_res {
                                        LttDetectionResult::Valid { time_utc, convention } => {
                                            metrics.detected_convention = Some(convention);
                                            metrics.last_ltt = Some(time_utc);
                                            metrics.last_recv_minus_ltt = Some(now_f64 - time_utc as f64);
                                            metrics.record_latency(now_f64, time_utc);
                                            time_utc
                                        }
                                        LttDetectionResult::NoTradeTime => {
                                            metrics.zero_ltt_ticks += 1;
                                            continue;
                                        }
                                        LttDetectionResult::Stale { raw_ltt, .. } => {
                                            metrics.stale_ticks += 1;
                                            metrics.last_ltt = Some(raw_ltt);
                                            metrics.last_recv_minus_ltt = Some(now_f64 - raw_ltt as f64);
                                            continue;
                                        }
                                    };
                                    let price_paise = ltp_to_paise(ltp);

                                    if !deduper.accept(header.security_id, time_utc, price_paise) {
                                        metrics.deduped_ticks += 1;
                                        continue;
                                    }

                                    let tick = FeedEvent::Tick(Tick {
                                        security_id: header.security_id,
                                        price_paise,
                                        time_utc,
                                        volume: Some(volume as i64),
                                        recv_ns,
                                    });
                                    if !send_event_with_backpressure(
                                        &tx,
                                        tick,
                                        config.channel_capacity,
                                        &mut metrics,
                                        &mut last_drop_log,
                                    ) {
                                        return;
                                    }
                                }
                                Packet::PrevClose { close, oi } => {
                                    let ev = FeedEvent::PrevClose {
                                        security_id: header.security_id,
                                        price_paise: ltp_to_paise(close),
                                        oi,
                                    };
                                    if !send_event_with_backpressure(
                                        &tx,
                                        ev,
                                        config.channel_capacity,
                                        &mut metrics,
                                        &mut last_drop_log,
                                    ) {
                                        return;
                                    }
                                }
                                Packet::Disconnect { reason } => {
                                    eprintln!("received feed disconnect code: {reason}");
                                    if let Some(r) = recorder.as_mut() {
                                        if let Err(e) = r.flush() {
                                            eprintln!("WARNING: failed to flush record file: {e}");
                                        }
                                    }
                                    let _ = tx.try_send(FeedEvent::Disconnected { reason: Some(reason) });
                                    disconnect_emitted = true;
                                    if reason == 805 {
                                        // Spec: Code 805 means more than 5 connections exist, so do not retry in a loop
                                        eprintln!("fatal error: Dhan code 805 (connection limit exceeded)");
                                        return;
                                    }
                                    break;
                                }
                                Packet::Unknown { code: _ } => {
                                    metrics.unknown_codes += 1;
                                }
                                Packet::Oi { .. } => {}
                            }
                        }
                        Message::Close(cf) => {
                            eprintln!("websocket closed: {cf:?}");
                            break;
                        }
                        _ => {}
                    }
                }
                _ = ticker.tick() => {
                    if let Some(r) = recorder.as_mut() {
                        if let Err(e) = r.flush() {
                            eprintln!("WARNING: failed to flush record file: {e}");
                        }
                    }

                    // Update shared metrics
                    if let Ok(mut lock) = shared_metrics.try_lock() {
                        *lock = metrics.clone();
                    }

                    // 1-minute periodic status line
                    if last_status_line.elapsed() >= Duration::from_secs(60) {
                        eprintln!("{}", metrics.status_line());
                        last_status_line = std::time::Instant::now();
                    }

                    // Watchdog check: only arms inside trading window, timeout triggers reconnect
                    if let WatchdogAction::TriggeredTimeout { elapsed_secs, timeout_secs } = watchdog.check_now() {
                        eprintln!("watchdog timeout (no activity for {elapsed_secs}s >= {timeout_secs}s inside trading window); reconnecting...");
                        break;
                    }
                }
            }
        }

        if !disconnect_emitted {
            let _ = tx.try_send(FeedEvent::Disconnected { reason: None });
        }
        metrics.reconnects += 1;
        reconnect_attempt += 1;
        if let Ok(mut lock) = shared_metrics.try_lock() {
            *lock = metrics.clone();
        }
        if let Some(max) = config.max_reconnect_attempts {
            if reconnect_attempt > max {
                break;
            }
        }
        let delay = compute_reconnect_delay(
            config.initial_backoff,
            config.max_backoff,
            reconnect_attempt,
        );
        if !sleep_or_shutdown(delay, &shutdown, &shutdown_notify).await {
            break;
        }
    }
}

fn compute_reconnect_delay(initial: Duration, max: Duration, attempt: usize) -> Duration {
    let shift = attempt.saturating_sub(1).min(10) as i32;
    let base_secs = initial.as_secs_f64() * 2.0f64.powi(shift);
    Duration::from_secs_f64(base_secs.min(max.as_secs_f64()))
}

#[inline]
fn send_event_with_backpressure(
    tx: &SyncSender<FeedEvent>,
    event: FeedEvent,
    capacity: usize,
    metrics: &mut ConnectionMetrics,
    last_drop_log: &mut std::time::Instant,
) -> bool {
    match tx.try_send(event) {
        Ok(()) => true,
        Err(std::sync::mpsc::TrySendError::Full(_)) => {
            metrics.dropped_ticks += 1;
            let now = std::time::Instant::now();
            if now.duration_since(*last_drop_log) >= Duration::from_secs(5) {
                eprintln!(
                    "WARNING: feed channel full ({capacity}/{capacity} queued), dropping ticks due to backpressure (total dropped: {})",
                    metrics.dropped_ticks
                );
                *last_drop_log = now;
            }
            true
        }
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
    }
}

pub(crate) fn redact_token_in_message(msg: &str, token: &str) -> String {
    let mut result = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(pos) = rest.find("token=") {
        result.push_str(&rest[..pos + 6]);
        result.push_str("[REDACTED]");
        let after = &rest[pos + 6..];
        let end = after
            .find(|c: char| c == '&' || c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    result.push_str(rest);
    if !token.is_empty() {
        result.replace(token, "[REDACTED]")
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_token_strips_query_param_and_raw_secret() {
        let secret = "eyJSECRET.PAYLOAD.SIG";
        let err = format!(
            "HTTP error connecting to wss://api-feed.dhan.co/?version=2&token={secret}&clientId=123&authType=2"
        );
        let redacted = redact_token_in_message(&err, secret);
        assert!(!redacted.contains(secret), "leaked secret: {redacted}");
        assert!(redacted.contains("token=[REDACTED]&clientId=123"), "got: {redacted}");

        let err2 = "bad redirect wss://example.com/?token=other_tok_123)";
        let redacted2 = redact_token_in_message(err2, secret);
        assert!(!redacted2.contains("other_tok_123"), "leaked param: {redacted2}");
        assert!(redacted2.contains("token=[REDACTED])"), "got: {redacted2}");
    }

    #[test]
    fn compute_reconnect_delay_is_exponential_and_capped() {
        let initial = Duration::from_secs(1);
        let max = Duration::from_secs(10);
        assert_eq!(compute_reconnect_delay(initial, max, 0), Duration::from_secs(1));
        assert_eq!(compute_reconnect_delay(initial, max, 1), Duration::from_secs(1));
        assert_eq!(compute_reconnect_delay(initial, max, 2), Duration::from_secs(2));
        assert_eq!(compute_reconnect_delay(initial, max, 3), Duration::from_secs(4));
        assert_eq!(compute_reconnect_delay(initial, max, 4), Duration::from_secs(8));
        assert_eq!(compute_reconnect_delay(initial, max, 5), Duration::from_secs(10));
        assert_eq!(compute_reconnect_delay(initial, max, 500), Duration::from_secs(10));
    }
}
