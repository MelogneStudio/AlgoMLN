use crate::exec::normalize::{parse_ws_order, NormalizedOrderUpdate};
use crate::feed::connection::redact_token_in_message;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};

pub const DEFAULT_WS_ORDER_UPDATE_URL: &str = "wss://api-order-update.dhan.co";
pub const DEFAULT_STALENESS_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub enum WsConnectionEvent {
    Connected,
    Reconnected,
    Disconnected(String),
}

pub struct OrderUpdateWsConfig {
    pub url: String,
    pub client_id: String,
    pub token: String,
    /// Optional dynamic token provider consulted on every reconnect attempt.
    pub token_provider: Option<std::sync::Arc<dyn crate::token::TokenProvider>>,
    pub staleness_timeout: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for OrderUpdateWsConfig {
    fn default() -> Self {
        Self {
            url: DEFAULT_WS_ORDER_UPDATE_URL.into(),
            client_id: String::new(),
            token: String::new(),
            token_provider: None,
            staleness_timeout: DEFAULT_STALENESS_TIMEOUT,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// Sends an event with a timeout while respecting shutdown.
/// Returns `false` if shutdown was signaled or the receiver was dropped.
async fn send_event_or_shutdown<T>(
    tx: &mpsc::Sender<T>,
    event: T,
    shutdown_rx: &mut watch::Receiver<bool>,
    label: &str,
) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        res = shutdown_rx.changed() => {
            !(res.is_ok() && *shutdown_rx.borrow())
        }
        send_res = tokio::time::timeout(DEFAULT_SEND_TIMEOUT, tx.send(event)) => {
            match send_res {
                Ok(Ok(())) => true,
                Ok(Err(_)) => false,
                Err(_) => {
                    eprintln!("WARNING: order-update WS timed out sending {label} event (receiver stalled)");
                    true
                }
            }
        }
    }
}

/// Sleeps for `delay` unless shutdown is signaled first. Returns `false` on shutdown.
async fn sleep_or_shutdown(delay: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        _ = sleep(delay) => true,
        res = shutdown_rx.changed() => {
            !(res.is_ok() && *shutdown_rx.borrow())
        }
    }
}

/// Spawns a background task that maintains a persistent WebSocket connection
/// to the live Dhan order update service, parses frames into NormalizedOrderUpdate,
/// and detects staleness/drops with exponential reconnect backoff.
pub fn spawn_order_update_ws(
    config: OrderUpdateWsConfig,
    update_tx: mpsc::Sender<NormalizedOrderUpdate>,
    conn_event_tx: mpsc::Sender<WsConnectionEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = config.initial_backoff;
        let mut is_reconnect = false;

        loop {
            if *shutdown_rx.borrow() || update_tx.is_closed() {
                break;
            }

            let active_token = match config.token_provider.as_ref() {
                Some(provider) => match provider.access_token() {
                    Ok(t) => t,
                    Err(e) => {
                        if !send_event_or_shutdown(
                            &conn_event_tx,
                            WsConnectionEvent::Disconnected(format!(
                                "failed refreshing token: {}",
                                redact_token_in_message(&e.to_string(), &config.token)
                            )),
                            &mut shutdown_rx,
                            "disconnect",
                        )
                        .await
                        {
                            return;
                        }
                        if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                            return;
                        }
                        backoff = (backoff * 2).min(config.max_backoff);
                        continue;
                    }
                },
                None => config.token.clone(),
            };

            // Attempt connection with timeout
            let connect_res = match tokio::time::timeout(
                DEFAULT_CONNECT_TIMEOUT,
                connect_async(&config.url),
            )
            .await
            {
                Ok(res) => res.map_err(|e| redact_token_in_message(&e.to_string(), &active_token)),
                Err(_) => Err(format!(
                    "connect timeout after {}s",
                    DEFAULT_CONNECT_TIMEOUT.as_secs()
                )),
            };
            match connect_res {
                Ok((mut ws_stream, _)) => {
                    // Send authentication handshake frame with timeout
                    let auth_msg = serde_json::json!({
                        "LoginReq": {
                            "MsgCode": 42,
                            "ClientId": config.client_id,
                            "Token": active_token,
                        },
                        "UserType": "SELF"
                    });

                    let auth_send_res = tokio::time::timeout(
                        DEFAULT_SEND_TIMEOUT,
                        ws_stream.send(Message::Text(auth_msg.to_string())),
                    )
                    .await;
                    let auth_err = match auth_send_res {
                        Ok(Ok(())) => None,
                        Ok(Err(e)) => Some(format!(
                            "failed sending auth frame: {}",
                            redact_token_in_message(&e.to_string(), &active_token)
                        )),
                        Err(_) => Some("timed out sending auth frame".to_string()),
                    };
                    if let Some(reason) = auth_err {
                        if !send_event_or_shutdown(
                            &conn_event_tx,
                            WsConnectionEvent::Disconnected(reason),
                            &mut shutdown_rx,
                            "disconnect",
                        )
                        .await
                        {
                            return;
                        }
                        if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                            return;
                        }
                        backoff = (backoff * 2).min(config.max_backoff);
                        continue;
                    }

                    // Do NOT reset backoff until the server confirms the session with a valid frame.
                    let mut auth_confirmed = false;

                    // Notify connection status
                    let ev = if is_reconnect {
                        WsConnectionEvent::Reconnected
                    } else {
                        is_reconnect = true;
                        WsConnectionEvent::Connected
                    };
                    if !send_event_or_shutdown(&conn_event_tx, ev, &mut shutdown_rx, "connect")
                        .await
                    {
                        return;
                    }

                    let ping_every = (config.staleness_timeout / 2)
                        .max(Duration::from_secs(1))
                        .min(DEFAULT_PING_INTERVAL);
                    let mut ping_interval = tokio::time::interval(ping_every);
                    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // Skip immediate first tick.
                    ping_interval.tick().await;
                    let mut last_recv = Instant::now();

                    // Message loop with proactive Ping heartbeat and real staleness watchdog
                    loop {
                        if update_tx.is_closed() {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(1),
                                ws_stream.close(None),
                            )
                            .await;
                            return;
                        }
                        tokio::select! {
                            res = shutdown_rx.changed() => {
                                if res.is_ok() && *shutdown_rx.borrow() {
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(1),
                                        ws_stream.close(None),
                                    )
                                    .await;
                                    return;
                                }
                            }
                            _ = ping_interval.tick() => {
                                if last_recv.elapsed() >= config.staleness_timeout {
                                    if !send_event_or_shutdown(
                                        &conn_event_tx,
                                        WsConnectionEvent::Disconnected("staleness watchdog fired".into()),
                                        &mut shutdown_rx,
                                        "disconnect",
                                    ).await {
                                        return;
                                    }
                                    break;
                                }
                                match tokio::time::timeout(
                                    DEFAULT_SEND_TIMEOUT,
                                    ws_stream.send(Message::Ping(Vec::new())),
                                ).await {
                                    Ok(Ok(())) => {}
                                    Ok(Err(e)) => {
                                        let msg = format!(
                                            "ping send failed: {}",
                                            redact_token_in_message(&e.to_string(), &active_token)
                                        );
                                        if !send_event_or_shutdown(
                                            &conn_event_tx,
                                            WsConnectionEvent::Disconnected(msg),
                                            &mut shutdown_rx,
                                            "disconnect",
                                        ).await {
                                            return;
                                        }
                                        break;
                                    }
                                    Err(_) => {
                                        if !send_event_or_shutdown(
                                            &conn_event_tx,
                                            WsConnectionEvent::Disconnected("ping send timed out".into()),
                                            &mut shutdown_rx,
                                            "disconnect",
                                        ).await {
                                            return;
                                        }
                                        break;
                                    }
                                }
                            }
                            msg_opt = ws_stream.next() => {
                                match msg_opt {
                                    Some(Ok(Message::Text(text))) => {
                                        last_recv = Instant::now();
                                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                            let is_auth_failure = json
                                                .get("status")
                                                .and_then(|v| v.as_str())
                                                .is_some_and(|s| s.eq_ignore_ascii_case("failure") || s.eq_ignore_ascii_case("error"));
                                            if !is_auth_failure && !auth_confirmed {
                                                auth_confirmed = true;
                                                backoff = config.initial_backoff;
                                            }
                                            if let Ok(norm) = parse_ws_order(&json) {
                                                if !send_event_or_shutdown(
                                                    &update_tx,
                                                    norm,
                                                    &mut shutdown_rx,
                                                    "order_update",
                                                ).await {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    Some(Ok(Message::Ping(p))) => {
                                        last_recv = Instant::now();
                                        match tokio::time::timeout(
                                            DEFAULT_SEND_TIMEOUT,
                                            ws_stream.send(Message::Pong(p)),
                                        ).await {
                                            Ok(Ok(())) => {}
                                            Ok(Err(e)) => {
                                                let msg = format!(
                                                    "pong send failed: {}",
                                                    redact_token_in_message(&e.to_string(), &active_token)
                                                );
                                                if !send_event_or_shutdown(
                                                    &conn_event_tx,
                                                    WsConnectionEvent::Disconnected(msg),
                                                    &mut shutdown_rx,
                                                    "disconnect",
                                                ).await {
                                                    return;
                                                }
                                                break;
                                            }
                                            Err(_) => {
                                                if !send_event_or_shutdown(
                                                    &conn_event_tx,
                                                    WsConnectionEvent::Disconnected("pong send timed out".into()),
                                                    &mut shutdown_rx,
                                                    "disconnect",
                                                ).await {
                                                    return;
                                                }
                                                break;
                                            }
                                        }
                                    }
                                    Some(Ok(Message::Pong(_))) => {
                                        last_recv = Instant::now();
                                    }
                                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                        if !send_event_or_shutdown(
                                            &conn_event_tx,
                                            WsConnectionEvent::Disconnected("stream closed".into()),
                                            &mut shutdown_rx,
                                            "disconnect",
                                        ).await {
                                            return;
                                        }
                                        break;
                                    }
                                    _ => {
                                        last_recv = Instant::now();
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    if !send_event_or_shutdown(
                        &conn_event_tx,
                        WsConnectionEvent::Disconnected(e),
                        &mut shutdown_rx,
                        "disconnect",
                    )
                    .await
                    {
                        return;
                    }
                }
            }

            // Exponential backoff before reconnect (interruptible by shutdown)
            if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                break;
            }
            backoff = (backoff * 2).min(config.max_backoff);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_sleep_or_shutdown_wakes_immediately() {
        let (tx, mut rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            sleep_or_shutdown(Duration::from_secs(60), &mut rx).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx.send(true).unwrap();
        let res = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("must wake on shutdown")
            .unwrap();
        assert!(!res);
    }

    #[tokio::test]
    async fn test_send_event_or_shutdown_returns_false_on_dropped_receiver() {
        let (tx, rx) = mpsc::channel::<u32>(1);
        drop(rx);
        let (_stx, mut srx) = watch::channel(false);
        assert!(!send_event_or_shutdown(&tx, 1, &mut srx, "test").await);
    }
}
