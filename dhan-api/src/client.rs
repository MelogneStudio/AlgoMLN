use crate::{
    error::{ApiError, ApiErrorBody},
    limiter::Limiter,
    token::TokenProvider,
};
use chrono::NaiveDate;
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue},
    Client, StatusCode,
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

pub const BASE: &str = "https://api.dhan.co/v2";
/// Offset from midnight IST to regular NSE market open (09:15:00 = 33,300s).
const NSE_OPEN_IST_OFFSET_SECS: i64 = 9 * 3600 + 15 * 60;
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
pub(crate) const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn cap_retry_after(raw: Option<&str>) -> Option<Duration> {
    raw.and_then(|x| x.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

async fn read_body_capped(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ApiError> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(ApiError::Malformed(format!(
                "response body {len} bytes exceeds limit of {max_bytes} bytes"
            )));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ApiError::Transport(e.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ApiError::Malformed(format!(
                "response body exceeds limit of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[derive(Clone, Debug, Serialize)]
pub struct IntradayRequest<'a> {
    #[serde(rename = "securityId")]
    pub security_id: &'a str,
    #[serde(rename = "exchangeSegment")]
    pub exchange_segment: &'a str,
    pub instrument: &'a str,
    pub interval: &'a str,
    #[serde(rename = "fromDate")]
    pub from_date: String,
    #[serde(rename = "toDate")]
    pub to_date: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DailyRequest<'a> {
    #[serde(rename = "securityId")]
    pub security_id: &'a str,
    #[serde(rename = "exchangeSegment")]
    pub exchange_segment: &'a str,
    pub instrument: &'a str,
    #[serde(rename = "fromDate")]
    pub from_date: String,
    #[serde(rename = "toDate")]
    pub to_date: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candle {
    pub ts: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

#[derive(Deserialize)]
struct Columns {
    #[serde(default)]
    open: Vec<f64>,
    #[serde(default)]
    high: Vec<f64>,
    #[serde(default)]
    low: Vec<f64>,
    #[serde(default)]
    close: Vec<f64>,
    #[serde(default)]
    volume: Vec<f64>,
    #[serde(default)]
    timestamp: Option<Vec<serde_json::Number>>,
}

impl Columns {
    fn candles(self) -> Result<Vec<Candle>, ApiError> {
        let Some(timestamp) = self.timestamp else {
            return Err(ApiError::Malformed(
                "response missing timestamp column".into(),
            ));
        };
        let n = timestamp.len();
        if [
            self.open.len(),
            self.high.len(),
            self.low.len(),
            self.close.len(),
            self.volume.len(),
        ]
        .iter()
        .any(|&x| x != n)
        {
            return Err(ApiError::Malformed(
                "column arrays have different lengths".into(),
            ));
        }
        (0..n)
            .map(|i| {
                Ok(Candle {
                    ts: timestamp[i]
                        .as_i64()
                        .or_else(|| {
                            timestamp[i]
                                .as_f64()
                                .filter(|x| {
                                    x.is_finite()
                                        && x.fract() == 0.0
                                        && *x >= i64::MIN as f64
                                        && *x < -(i64::MIN as f64)
                                })
                                .map(|x| x as i64)
                        })
                        .ok_or_else(|| {
                            ApiError::Malformed("timestamp is not a whole integer".into())
                        })?,
                    open: self.open[i],
                    high: self.high[i],
                    low: self.low[i],
                    close: self.close[i],
                    volume: self.volume[i],
                })
            })
            .collect()
    }
}

pub struct DhanClient {
    token: Arc<dyn TokenProvider>,
    pub limiter: Limiter,
    base: String,
    http: Client,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
}

impl DhanClient {
    pub fn new(token: Arc<dyn TokenProvider>) -> Result<Self, ApiError> {
        Self::with_base(token, BASE)
    }

    pub fn with_base(
        token: Arc<dyn TokenProvider>,
        base: impl Into<String>,
    ) -> Result<Self, ApiError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| ApiError::Transport(e.to_string()))?;
        Ok(Self {
            token,
            limiter: Limiter::provisional(),
            base: base.into(),
            http,
            runtime: Arc::new(runtime),
        })
    }

    pub fn clone_with_base(&self, base: &str) -> Result<Self, ApiError> {
        Ok(Self {
            token: self.token.clone(),
            limiter: self.limiter.clone(),
            base: base.into(),
            http: self.http.clone(),
            runtime: self.runtime.clone(),
        })
    }

    pub fn intraday(
        &self,
        security_id: &str,
        instrument: &str,
        interval: &str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<Vec<Candle>, ApiError> {
        let body = IntradayRequest {
            security_id,
            exchange_segment: "NSE_EQ",
            instrument,
            interval,
            from_date: from.format("%Y-%m-%d").to_string(),
            to_date: to.format("%Y-%m-%d").to_string(),
        };
        let url = format!("{}/charts/intraday", self.base);
        self.post_columns(&url, &body)
    }

    pub fn daily(
        &self,
        security_id: &str,
        instrument: &str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<Vec<Candle>, ApiError> {
        let next = to
            .succ_opt()
            .ok_or_else(|| ApiError::Malformed("daily end date overflow".into()))?;
        let body = DailyRequest {
            security_id,
            exchange_segment: "NSE_EQ",
            instrument,
            from_date: from.format("%Y-%m-%d").to_string(),
            to_date: next.format("%Y-%m-%d").to_string(),
        };
        let url = format!("{}/charts/historical", self.base);
        self.post_columns(&url, &body).map(|mut rows| {
            for row in &mut rows {
                row.ts = row.ts.saturating_add(NSE_OPEN_IST_OFFSET_SECS);
            }
            rows
        })
    }

    fn post_columns<T: Serialize>(&self, url: &str, body: &T) -> Result<Vec<Candle>, ApiError> {
        let mut attempts = 0;
        loop {
            let token = self.token.access_token()?;
            let mut headers = HeaderMap::new();
            headers.insert(
                HeaderName::from_static("access-token"),
                HeaderValue::from_str(token.trim()).map_err(|e| ApiError::Auth(e.to_string()))?,
            );
            self.limiter.wait();
            let response = self.runtime.block_on(async {
                let response = self
                    .http
                    .post(url)
                    .headers(headers)
                    .json(body)
                    .send()
                    .await
                    .map_err(|e| ApiError::Transport(e.to_string()))?;
                let status = response.status();
                let retry = cap_retry_after(
                    response
                        .headers()
                        .get("Retry-After")
                        .and_then(|x| x.to_str().ok()),
                );
                let bytes = read_body_capped(response, MAX_RESPONSE_BYTES).await?;
                Ok::<_, ApiError>((status, retry, bytes))
            });
            match response {
                Err(e @ ApiError::Malformed(_)) => return Err(e),
                Err(e) => {
                    attempts += 1;
                    if attempts >= 3 {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(100 * 2u64.pow(attempts)));
                }
                Ok((status, retry, bytes)) => {
                    let err: ApiErrorBody =
                        serde_json::from_slice(&bytes).unwrap_or(ApiErrorBody {
                            error_code: String::new(),
                            error_message: String::new(),
                            status: None,
                            remarks: None,
                        });
                    let has_explicit_error = !err.error_code.is_empty()
                        || err
                            .status
                            .as_deref()
                            .map(|s| {
                                s.eq_ignore_ascii_case("failure") || s.eq_ignore_ascii_case("error")
                            })
                            .unwrap_or(false);

                    if err.error_code == "DH-805" {
                        return Err(ApiError::SevereRateLimit(err.error_message));
                    }
                    if err.error_code == "DH-907" {
                        return Err(ApiError::DataUnavailable(err.error_message));
                    }
                    if err.error_code == "DH-904" || status == StatusCode::TOO_MANY_REQUESTS {
                        self.limiter.rate_limit();
                        if attempts >= 5 {
                            return Err(ApiError::RateLimit {
                                code: err.error_code,
                                message: err.error_message,
                                retry_after: retry,
                            });
                        }
                        attempts += 1;
                        std::thread::sleep(
                            retry
                                .map(|d| d.min(MAX_RETRY_AFTER))
                                .unwrap_or(Duration::from_millis(250 * 2u64.pow(attempts.min(5)))),
                        );
                        continue;
                    }
                    if err.error_code == "DH-905" {
                        return Err(ApiError::DataApi {
                            code: err.error_code,
                            message: err.error_message,
                        });
                    }
                    if status == StatusCode::UNAUTHORIZED
                        || err.error_code == "DH-901"
                        || err.error_code.starts_with("DH-10")
                    {
                        return Err(ApiError::Auth(format!(
                            "{} {}",
                            status, err.error_message
                        )));
                    }
                    if status == StatusCode::FORBIDDEN {
                        return Err(ApiError::Access(format!(
                            "HTTP {status} {}",
                            err.error_message
                        )));
                    }
                    if status == StatusCode::BAD_REQUEST {
                        return Err(ApiError::BadRequest {
                            code: err.error_code,
                            message: err.error_message,
                        });
                    }
                    if !status.is_success() {
                        if status.is_server_error() && attempts < 3 {
                            attempts += 1;
                            std::thread::sleep(Duration::from_millis(100 * 2u64.pow(attempts)));
                            continue;
                        }
                        if !err.error_code.is_empty() {
                            return Err(ApiError::DataApi {
                                code: err.error_code,
                                message: err.error_message,
                            });
                        }
                        return Err(ApiError::Server(format!("HTTP {status}")));
                    }
                    if has_explicit_error {
                        let code = if !err.error_code.is_empty() {
                            err.error_code
                        } else {
                            err.status.unwrap_or_else(|| "FAILURE".into())
                        };
                        let message = if !err.error_message.is_empty() {
                            err.error_message
                        } else {
                            match err.remarks {
                                Some(serde_json::Value::String(s)) => s,
                                Some(other) => other.to_string(),
                                None => String::new(),
                            }
                        };
                        return Err(ApiError::DataApi { code, message });
                    }
                    if bytes.is_empty() {
                        return Ok(Vec::new());
                    }
                    let columns: Columns = serde_json::from_slice(&bytes)
                        .map_err(|e| ApiError::Malformed(e.to_string()))?;
                    return columns.candles();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RotatingToken(AtomicUsize);
    impl TokenProvider for RotatingToken {
        fn access_token(&self) -> Result<String, ApiError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(format!("tok-{n}"))
        }
    }

    #[test]
    fn cap_retry_after_clamps_extreme_values() {
        assert_eq!(cap_retry_after(Some("5")), Some(Duration::from_secs(5)));
        assert_eq!(cap_retry_after(Some("999999")), Some(MAX_RETRY_AFTER));
        assert_eq!(cap_retry_after(Some("invalid")), None);
        assert_eq!(cap_retry_after(None), None);
    }

    #[test]
    fn post_columns_refreshes_token_on_retry_and_caps_body_size() {
        // 1. Oversized Content-Length rejected with Malformed.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(3).flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_RESPONSE_BYTES as u64 + 10
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let client =
            DhanClient::with_base(Arc::new(RotatingToken(AtomicUsize::new(0))), format!("http://{addr}"))
                .unwrap();
        let err = client
            .daily(
                "1",
                "EQUITY",
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            )
            .unwrap_err();
        assert!(matches!(err, ApiError::Malformed(_)), "expected Malformed, got {err:?}");

        // 2. Token refreshed on 500 retry.
        let seen_tokens = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_tokens);
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        std::thread::spawn(move || {
            for (idx, stream) in listener2.incoming().take(2).flatten().enumerate() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if let Some(line) = req.lines().find(|l| l.to_ascii_lowercase().starts_with("access-token:")) {
                    seen_clone.lock().unwrap().push(line.split(':').nth(1).unwrap_or("").trim().to_string());
                }
                let (status, body) = if idx == 0 {
                    (500, "{}")
                } else {
                    (200, r#"{"open":[],"high":[],"low":[],"close":[],"volume":[],"timestamp":[]}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        let client2 =
            DhanClient::with_base(Arc::new(RotatingToken(AtomicUsize::new(0))), format!("http://{addr2}"))
                .unwrap();
        assert!(client2
            .daily(
                "1",
                "EQUITY",
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            )
            .unwrap()
            .is_empty());
        assert_eq!(*seen_tokens.lock().unwrap(), vec!["tok-1", "tok-2"]);
    }
}
