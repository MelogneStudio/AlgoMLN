use crate::exec::{
    error::{classify_error, ErrorClass},
    normalize::{parse_rest_order, parse_rupees_to_paise, parse_u64_field, NormalizedOrderUpdate},
    types::{ExecutionMode, ModeConfig, OrderKind, OrderRequest, Side},
};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue},
    Client, StatusCode,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error, Clone)]
pub enum ExecRestError {
    #[error("auth error: {0}")]
    Auth(String),
    #[error("throttled (rate limit): {0}")]
    Throttle(String),
    #[error("rejected ({class:?}): {message}")]
    Rejected {
        class: ErrorClass,
        message: String,
        raw_body: Option<String>,
    },
    #[error("unknown outcome ({class:?}): {message}")]
    UnknownOutcome {
        class: ErrorClass,
        message: String,
        raw_body: Option<String>,
    },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("malformed response: {0}")]
    Malformed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaceOrderResponse {
    pub order_id: String,
    pub order_status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TradeRecord {
    pub exchange_trade_id: String,
    pub traded_quantity: u64,
    pub traded_price_paise: i64,
    pub trade_time: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PositionRecord {
    pub security_id: String,
    pub net_qty: i64,
    pub product_type: String,
    pub buy_qty: u64,
    pub sell_qty: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PnlExitRecord {
    pub profit: Option<f64>,
    pub loss: Option<f64>,
    pub product_type: String,
    pub kill_switch_active: bool,
}

#[derive(Clone)]
pub struct DhanTradingClient {
    mode_config: ModeConfig,
    client_id: String,
    http: Client,
}

const MAX_EXEC_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

impl DhanTradingClient {
    pub fn try_new(mode_config: ModeConfig, client_id: String) -> Result<Self, ExecRestError> {
        let http = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| {
                ExecRestError::Transport(format!(
                    "failed to build HTTP client with 10s timeout: {e}"
                ))
            })?;
        Ok(Self {
            mode_config,
            client_id,
            http,
        })
    }

    pub fn new(mode_config: ModeConfig, client_id: String) -> Self {
        Self::try_new(mode_config, client_id)
            .expect("failed to build DhanTradingClient HTTP client with 10s timeout")
    }

    pub fn mode_config(&self) -> &ModeConfig {
        &self.mode_config
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    fn headers(&self) -> Result<HeaderMap, ExecRestError> {
        let mut map = HeaderMap::new();
        if let Some(ref token) = self.mode_config.token {
            let v = HeaderValue::from_str(token).map_err(|_| {
                ExecRestError::Auth("invalid access-token header value".into())
            })?;
            map.insert(HeaderName::from_static("access-token"), v);
        }
        let cid = HeaderValue::from_str(&self.client_id).map_err(|_| {
            ExecRestError::Auth("invalid client-id header value".into())
        })?;
        map.insert(HeaderName::from_static("client-id"), cid);
        map.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
        Ok(map)
    }

    /// Startup check per Section 2:
    /// - Live: GET /profile
    /// - Sandbox: GET /orders
    /// - Dry: no-op
    /// A 401 means the token does not belong to that environment.
    pub async fn startup_check(&self) -> Result<(), ExecRestError> {
        match self.mode_config.mode {
            ExecutionMode::Dry => Ok(()),
            ExecutionMode::Sandbox => {
                let url = format!("{}/orders", self.mode_config.base_url);
                let resp = self
                    .http
                    .get(&url)
                    .headers(self.headers()?)
                    .send()
                    .await
                    .map_err(|e| ExecRestError::Transport(e.to_string()))?;

                if resp.status() == StatusCode::UNAUTHORIZED {
                    return Err(ExecRestError::Auth(
                        "sandbox startup check failed: token unauthorized (401)".into(),
                    ));
                }
                if !resp.status().is_success() {
                    let text = read_body_text(resp, "startup_check(sandbox)", false).await?;
                    return Err(ExecRestError::Auth(format!(
                        "sandbox startup check failed: {text}"
                    )));
                }
                Ok(())
            }
            ExecutionMode::Live => {
                let url = format!("{}/profile", self.mode_config.base_url);
                let resp = self
                    .http
                    .get(&url)
                    .headers(self.headers()?)
                    .send()
                    .await
                    .map_err(|e| ExecRestError::Transport(e.to_string()))?;

                if resp.status() == StatusCode::UNAUTHORIZED {
                    return Err(ExecRestError::Auth(
                        "live startup check failed: token unauthorized (401)".into(),
                    ));
                }
                if !resp.status().is_success() {
                    let text = read_body_text(resp, "startup_check(live)", false).await?;
                    return Err(ExecRestError::Auth(format!(
                        "live startup check failed: {text}"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Place order: POST /orders
    /// v1 body per Section 7:
    /// dhanClientId, correlationId, transactionType, exchangeSegment NSE_EQ,
    /// productType INTRADAY, orderType MARKET or LIMIT, validity DAY, securityId,
    /// quantity, disclosedQuantity 0, price, triggerPrice 0, afterMarketOrder false.
    pub async fn place_order(
        &self,
        req: &OrderRequest,
        correlation_id: &str,
        tick_size_paise: Option<i64>,
    ) -> Result<PlaceOrderResponse, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(PlaceOrderResponse {
                order_id: format!("DRY-{}", req.local_seq),
                order_status: "TRANSIT".to_string(),
            });
        }

        let order_type = match req.kind {
            OrderKind::Market => "MARKET",
            OrderKind::Limit { .. } => "LIMIT",
        };

        // Round limit price to instrument tick size without float noise (half-up)
        let price_rupees = match req.kind {
            OrderKind::Market => 0.0,
            OrderKind::Limit { price_paise } => {
                if price_paise <= 0 {
                    return Err(ExecRestError::Rejected {
                        class: ErrorClass::OurBug,
                        message: format!("invalid non-positive limit price_paise: {price_paise}"),
                        raw_body: None,
                    });
                }
                let tick = tick_size_paise.unwrap_or(5).max(1);
                let rounded_paise = round_to_nearest_tick(price_paise, tick);
                if rounded_paise <= 0 {
                    return Err(ExecRestError::Rejected {
                        class: ErrorClass::OurBug,
                        message: format!(
                            "limit price_paise {price_paise} rounded to non-positive {rounded_paise}"
                        ),
                        raw_body: None,
                    });
                }
                rounded_paise as f64 / 100.0
            }
        };

        let body = serde_json::json!({
            "dhanClientId": self.client_id,
            "correlationId": correlation_id,
            "transactionType": match req.side {
                Side::Buy => "BUY",
                Side::Sell => "SELL",
            },
            "exchangeSegment": "NSE_EQ",
            "productType": "INTRADAY",
            "orderType": order_type,
            "validity": "DAY",
            "securityId": req.security_id,
            "quantity": req.quantity,
            "disclosedQuantity": 0,
            "price": price_rupees,
            "triggerPrice": 0.0,
            "afterMarketOrder": false,
        });

        let url = format!("{}/orders", self.mode_config.base_url);
        let resp = self
            .http
            .post(&url)
            .headers(self.headers()?)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() || e.is_connect() {
                    ExecRestError::UnknownOutcome {
                        class: ErrorClass::UnknownOutcome,
                        message: e.to_string(),
                        raw_body: None,
                    }
                } else {
                    ExecRestError::Transport(e.to_string())
                }
            })?;

        let status = resp.status();
        let body_text = read_body_text(resp, "place_order", true).await?;
        let json_err: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
        let is_failure = json_err.as_ref().is_some_and(is_failure_status);

        if status.is_success() && !is_failure {
            let Some(json) = json_err else {
                return Err(ExecRestError::UnknownOutcome {
                    class: ErrorClass::UnknownOutcome,
                    message: "place_order returned 2xx with non-JSON body".into(),
                    raw_body: Some(body_text),
                });
            };
            let order_id = json
                .get("orderId")
                .and_then(|v| {
                    v.as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .ok_or_else(|| ExecRestError::UnknownOutcome {
                    class: ErrorClass::UnknownOutcome,
                    message: "place_order returned 2xx without orderId".into(),
                    raw_body: Some(body_text.clone()),
                })?;
            let order_status = json
                .get("orderStatus")
                .and_then(|v| v.as_str())
                .unwrap_or("TRANSIT")
                .to_string();

            return Ok(PlaceOrderResponse {
                order_id,
                order_status,
            });
        }

        // Handle error responses using error classification
        let err_code = json_err
            .as_ref()
            .and_then(|j| j.get("errorCode"))
            .and_then(|v| v.as_str());
        let err_type = json_err
            .as_ref()
            .and_then(|j| j.get("errorType"))
            .and_then(|v| v.as_str());
        let err_msg = json_err
            .as_ref()
            .and_then(|j| j.get("errorMessage").or_else(|| j.get("message")))
            .and_then(|v| v.as_str())
            .unwrap_or(&body_text);

        let class = classify_error(Some(status.as_u16()), err_code, err_type, Some(err_msg));

        match class {
            ErrorClass::FatalAuth => Err(ExecRestError::Auth(err_msg.to_string())),
            ErrorClass::Throttle => Err(ExecRestError::Throttle(err_msg.to_string())),
            ErrorClass::UnknownOutcome | ErrorClass::TransientServerError => {
                Err(ExecRestError::UnknownOutcome {
                    class,
                    message: err_msg.to_string(),
                    raw_body: Some(body_text),
                })
            }
            _ => Err(ExecRestError::Rejected {
                class,
                message: err_msg.to_string(),
                raw_body: Some(body_text),
            }),
        }
    }

    /// Cancel order: DELETE /orders/{orderId}
    /// Section 7: treat any 2xx as accepted.
    pub async fn cancel_order(&self, dhan_order_id: &str) -> Result<(), ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(());
        }

        let url = format!(
            "{}/orders/{}",
            self.mode_config.base_url,
            encode_path_segment(dhan_order_id)
        );
        let resp = self
            .http
            .delete(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() || e.is_connect() {
                    ExecRestError::UnknownOutcome {
                        class: ErrorClass::UnknownOutcome,
                        message: e.to_string(),
                        raw_body: None,
                    }
                } else {
                    ExecRestError::Transport(e.to_string())
                }
            })?;

        let status = resp.status();
        let body_text = read_body_text(resp, "cancel_order", true).await?;
        let json_opt: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
        let is_failure = json_opt.as_ref().is_some_and(is_failure_status);

        if status.is_success() && !is_failure {
            return Ok(());
        }

        let err_code = json_opt
            .as_ref()
            .and_then(|j| j.get("errorCode"))
            .and_then(|v| v.as_str());
        let err_type = json_opt
            .as_ref()
            .and_then(|j| j.get("errorType"))
            .and_then(|v| v.as_str());
        let err_msg = json_opt
            .as_ref()
            .and_then(|j| j.get("errorMessage").or_else(|| j.get("message")))
            .and_then(|v| v.as_str())
            .unwrap_or(&body_text);

        let class = classify_error(Some(status.as_u16()), err_code, err_type, Some(err_msg));

        match class {
            ErrorClass::FatalAuth => Err(ExecRestError::Auth(err_msg.to_string())),
            ErrorClass::Throttle => Err(ExecRestError::Throttle(err_msg.to_string())),
            ErrorClass::UnknownOutcome | ErrorClass::TransientServerError => {
                Err(ExecRestError::UnknownOutcome {
                    class,
                    message: err_msg.to_string(),
                    raw_body: Some(body_text),
                })
            }
            _ => Err(ExecRestError::Rejected {
                class,
                message: err_msg.to_string(),
                raw_body: Some(body_text),
            }),
        }
    }

    /// Read today's orders: GET /orders
    pub async fn get_orders(&self) -> Result<Vec<NormalizedOrderUpdate>, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(Vec::new());
        }

        let url = format!("{}/orders", self.mode_config.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_text = read_body_text(resp, "get_orders", false).await?;

        if !status.is_success() {
            return Err(classify_http_error(status, body_text, None));
        }

        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| ExecRestError::Malformed(e.to_string()))?;

        let arr = if let Some(a) = json.as_array() {
            a
        } else if let Some(data) = json.get("data").and_then(|d| d.as_array()) {
            data
        } else {
            return Ok(Vec::new());
        };

        let updates = arr
            .iter()
            .enumerate()
            .map(|(idx, v)| {
                parse_rest_order(v).map_err(|e| {
                    ExecRestError::Malformed(format!("get_orders malformed entry at index {idx}: {e}"))
                })
            })
            .collect::<Result<Vec<NormalizedOrderUpdate>, ExecRestError>>()?;
        Ok(updates)
    }

    /// Look up single order by correlation ID: GET /orders/external/{correlationId}
    pub async fn get_order_by_correlation(
        &self,
        correlation_id: &str,
    ) -> Result<Option<NormalizedOrderUpdate>, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(None);
        }

        let url = format!(
            "{}/orders/external/{}",
            self.mode_config.base_url,
            encode_path_segment(correlation_id)
        );
        let resp = self
            .http
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let body_text = read_body_text(resp, "get_order_by_correlation", false).await?;
        if !status.is_success() {
            return Err(classify_http_error(status, body_text, None));
        }

        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| ExecRestError::Malformed(format!("invalid JSON from get_order_by_correlation: {e}")))?;
        // Check for explicit error/failure payloads before treating response as "not found"
        let has_failure_status = is_failure_status(&json);
        let err_code_owned = json.get("errorCode").and_then(|v| {
            v.as_str()
                .map(|s| s.trim().to_string())
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        });
        let err_code = err_code_owned.as_deref().filter(|s| !s.is_empty());
        let err_type = json
            .get("errorType")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let err_msg = json
            .get("errorMessage")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let fallback_msg = json
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if has_failure_status || err_code.is_some() || err_msg.is_some() {
            let message = err_msg.or(fallback_msg).unwrap_or(body_text.as_str()).to_string();
            let class = classify_error(Some(status.as_u16()), err_code, err_type, Some(&message));
            return match class {
                ErrorClass::FatalAuth => Err(ExecRestError::Auth(message)),
                ErrorClass::Throttle => Err(ExecRestError::Throttle(message)),
                ErrorClass::UnknownOutcome | ErrorClass::TransientServerError => {
                    Err(ExecRestError::UnknownOutcome {
                        class,
                        message,
                        raw_body: Some(body_text),
                    })
                }
                ErrorClass::FatalConfig
                | ErrorClass::FatalConfigIp
                | ErrorClass::FatalAccount
                | ErrorClass::OurBug => Err(ExecRestError::Rejected {
                    class,
                    message,
                    raw_body: Some(body_text),
                }),
                _ => {
                    let msg_lower = message.to_ascii_lowercase();
                    if msg_lower.contains("not found") || msg_lower.contains("no order") {
                        Ok(None)
                    } else {
                        Err(ExecRestError::Rejected {
                            class,
                            message,
                            raw_body: Some(body_text),
                        })
                    }
                }
            };
        }
        let has_order_id = json
            .get("orderId")
            .is_some_and(|v| !v.is_null() && v.as_str().map_or(true, |s| !s.trim().is_empty()));
        if !has_order_id {
            return Err(ExecRestError::Malformed(
                "get_order_by_correlation returned 2xx without orderId".into(),
            ));
        }
        let norm = parse_rest_order(&json)
            .map_err(|e| ExecRestError::Malformed(format!("failed parsing order by correlation: {e}")))?;
        Ok(Some(norm))
    }

    /// Read fill details for order: GET /trades/{orderId}
    /// Extracts tradedPrice, tradedQuantity, exchangeTradeId.
    pub async fn get_trades_for_order(
        &self,
        dhan_order_id: &str,
    ) -> Result<Vec<TradeRecord>, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(Vec::new());
        }

        let url = format!(
            "{}/trades/{}",
            self.mode_config.base_url,
            encode_path_segment(dhan_order_id)
        );
        let resp = self
            .http
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_text = read_body_text(resp, "get_trades_for_order", false).await?;

        if !status.is_success() {
            return Err(classify_http_error(status, body_text, None));
        }

        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| ExecRestError::Malformed(e.to_string()))?;

        let arr = if let Some(a) = json.as_array() {
            a
        } else if let Some(data) = json.get("data").and_then(|d| d.as_array()) {
            data
        } else {
            return Ok(Vec::new());
        };

        let mut trades = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                ExecRestError::Malformed(format!(
                    "get_trades_for_order entry at index {idx} is not an object"
                ))
            })?;
            let trade_id = obj
                .get("exchangeTradeId")
                .or_else(|| obj.get("tradeId"))
                .and_then(json_id_to_string)
                .ok_or_else(|| {
                    ExecRestError::Malformed(format!(
                        "get_trades_for_order entry at index {idx} missing trade id"
                    ))
                })?;

            let qty = obj.get("tradedQuantity").map(parse_u64_field).unwrap_or(0);
            if qty == 0 {
                return Err(ExecRestError::Malformed(format!(
                    "get_trades_for_order entry at index {idx} has zero/missing tradedQuantity"
                )));
            }
            let price_paise = obj
                .get("tradedPrice")
                .and_then(parse_rupees_to_paise)
                .unwrap_or(0);

            let time = obj
                .get("tradeTime")
                .or_else(|| obj.get("createTime"))
                .and_then(|v| v.as_str())
                .map(String::from);

            trades.push(TradeRecord {
                exchange_trade_id: trade_id,
                traded_quantity: qty,
                traded_price_paise: price_paise,
                trade_time: time,
            });
        }
        Ok(trades)
    }

    /// Read positions: GET /positions
    pub async fn get_positions(&self) -> Result<Vec<PositionRecord>, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(Vec::new());
        }

        let url = format!("{}/positions", self.mode_config.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_text = read_body_text(resp, "get_positions", false).await?;

        if !status.is_success() {
            return Err(classify_http_error(status, body_text, None));
        }

        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| ExecRestError::Malformed(e.to_string()))?;

        let arr = if let Some(a) = json.as_array() {
            a
        } else if let Some(data) = json.get("data").and_then(|d| d.as_array()) {
            data
        } else {
            return Ok(Vec::new());
        };

        let mut positions = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                ExecRestError::Malformed(format!(
                    "get_positions entry at index {idx} is not an object"
                ))
            })?;
            let sec_id = obj
                .get("securityId")
                .and_then(json_id_to_string)
                .ok_or_else(|| {
                    ExecRestError::Malformed(format!(
                        "get_positions entry at index {idx} missing securityId"
                    ))
                })?;
            let product = obj
                .get("productType")
                .and_then(|v| v.as_str())
                .unwrap_or("INTRADAY")
                .to_string();

            let buy_qty = obj.get("buyQty").map(parse_u64_field).unwrap_or(0);
            let sell_qty = obj.get("sellQty").map(parse_u64_field).unwrap_or(0);
            let net_qty = match obj.get("netQty").filter(|v| !v.is_null()) {
                Some(v) => parse_i64_field(v).ok_or_else(|| {
                    ExecRestError::Malformed(format!(
                        "get_positions entry at index {idx} has invalid netQty"
                    ))
                })?,
                None => {
                    let b = i64::try_from(buy_qty).map_err(|_| {
                        ExecRestError::Malformed(format!(
                            "get_positions entry at index {idx} buyQty overflows i64"
                        ))
                    })?;
                    let s = i64::try_from(sell_qty).map_err(|_| {
                        ExecRestError::Malformed(format!(
                            "get_positions entry at index {idx} sellQty overflows i64"
                        ))
                    })?;
                    let cf_buy = i64::try_from(
                        obj.get("carryForwardBuyQty")
                            .map(parse_u64_field)
                            .unwrap_or(0),
                    )
                    .map_err(|_| {
                        ExecRestError::Malformed(format!(
                            "get_positions entry at index {idx} carryForwardBuyQty overflows i64"
                        ))
                    })?;
                    let cf_sell = i64::try_from(
                        obj.get("carryForwardSellQty")
                            .map(parse_u64_field)
                            .unwrap_or(0),
                    )
                    .map_err(|_| {
                        ExecRestError::Malformed(format!(
                            "get_positions entry at index {idx} carryForwardSellQty overflows i64"
                        ))
                    })?;
                    b.checked_add(cf_buy)
                        .and_then(|x| x.checked_sub(s))
                        .and_then(|x| x.checked_sub(cf_sell))
                        .ok_or_else(|| {
                            ExecRestError::Malformed(format!(
                                "get_positions entry at index {idx} netQty calculation overflowed"
                            ))
                        })?
                }
            };

            positions.push(PositionRecord {
                security_id: sec_id,
                net_qty,
                product_type: product,
                buy_qty,
                sell_qty,
            });
        }
        Ok(positions)
    }

    /// Read kill switch status: GET /killswitch
    pub async fn get_kill_switch_status(&self) -> Result<String, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok("INACTIVE".to_string());
        }

        let url = format!("{}/killswitch", self.mode_config.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status_code = resp.status();
        let body_text = read_body_text(resp, "get_kill_switch_status", false).await?;
        if !status_code.is_success() {
            return Err(classify_http_error(status_code, body_text, None));
        }
        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| ExecRestError::Malformed(e.to_string()))?;

        let status = json
            .get("killSwitchStatus")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ExecRestError::Malformed("missing killSwitchStatus field".into()))?
            .to_string();
        Ok(status)
    }

    /// Activate kill switch: POST /killswitch?killSwitchStatus=ACTIVATE
    pub async fn activate_kill_switch(&self) -> Result<(), ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(());
        }

        let url = format!(
            "{}/killswitch?killSwitchStatus=ACTIVATE",
            self.mode_config.base_url
        );
        let resp = self
            .http
            .post(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_text = read_body_text(resp, "activate_kill_switch", true).await?;
        let json_opt: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
        let is_failure = json_opt.as_ref().is_some_and(is_failure_status);
        if status.is_success() && !is_failure {
            Ok(())
        } else {
            Err(classify_http_error(
                status,
                body_text,
                Some(ErrorClass::FatalAccount),
            ))
        }
    }

    /// Configure broker P&L exit backstop: POST /pnlExit
    pub async fn configure_pnl_exit(
        &self,
        loss_rupees: f64,
        profit_rupees: Option<f64>,
        enable_kill_switch: bool,
    ) -> Result<(), ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(());
        }

        let mut body = serde_json::json!({
            "lossValue": loss_rupees,
            "productType": "INTRADAY",
            "enableKillSwitch": enable_kill_switch,
        });
        if let Some(prof) = profit_rupees {
            body["profitValue"] = serde_json::json!(prof);
        }

        let url = format!("{}/pnlExit", self.mode_config.base_url);
        let resp = self
            .http
            .post(&url)
            .headers(self.headers()?)
            .json(&body)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_text = read_body_text(resp, "configure_pnl_exit", true).await?;
        let json_opt: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
        let is_failure = json_opt.as_ref().is_some_and(is_failure_status);
        if status.is_success() && !is_failure {
            Ok(())
        } else {
            Err(classify_http_error(
                status,
                body_text,
                Some(ErrorClass::FatalConfig),
            ))
        }
    }

    /// Get broker P&L exit config: GET /pnlExit
    pub async fn get_pnl_exit(&self) -> Result<Option<PnlExitRecord>, ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(None);
        }

        let url = format!("{}/pnlExit", self.mode_config.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let status_code = resp.status();
        let body_text = read_body_text(resp, "get_pnl_exit", false).await?;
        if !status_code.is_success() {
            return Err(classify_http_error(status_code, body_text, None));
        }
        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| ExecRestError::Malformed(e.to_string()))?;
        let profit = json.get("profit").and_then(|v| v.as_f64());
        let loss = json.get("loss").and_then(|v| v.as_f64());
        let product_type = json
            .get("productType")
            .and_then(|v| v.as_str())
            .unwrap_or("INTRADAY")
            .to_string();
        let kill_switch_active = json
            .get("enableKillSwitch")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        Ok(Some(PnlExitRecord {
            profit,
            loss,
            product_type,
            kill_switch_active,
        }))
    }

    /// Emergency exit all positions: DELETE /positions
    /// Returns 202 accepted with no body.
    pub async fn delete_all_positions(&self) -> Result<(), ExecRestError> {
        if self.mode_config.mode == ExecutionMode::Dry {
            return Ok(());
        }

        let url = format!("{}/positions", self.mode_config.base_url);
        let resp = self
            .http
            .delete(&url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|e| ExecRestError::Transport(e.to_string()))?;

        let status = resp.status();
        let body_text = read_body_text(resp, "delete_all_positions", true).await?;
        let json_opt: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
        let is_failure = json_opt.as_ref().is_some_and(is_failure_status);
        if status.is_success() && !is_failure {
            Ok(())
        } else {
            Err(classify_http_error(
                status,
                body_text,
                Some(ErrorClass::FatalAccount),
            ))
        }
    }
}

/// Read response body text with a hard byte cap, without swallowing transport/decode errors.
async fn read_body_text(
    mut resp: reqwest::Response,
    endpoint: &str,
    mutating: bool,
) -> Result<String, ExecRestError> {
    let status = resp.status();
    if let Some(len) = resp.content_length() {
        if len > MAX_EXEC_RESPONSE_BYTES as u64 {
            return Err(ExecRestError::Malformed(format!(
                "{endpoint} response body {len} bytes exceeds limit of {MAX_EXEC_RESPONSE_BYTES} bytes"
            )));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        if mutating && (status.is_success() || e.is_timeout() || e.is_connect()) {
            ExecRestError::UnknownOutcome {
                class: ErrorClass::UnknownOutcome,
                message: format!("{endpoint} failed reading response body (HTTP {status}): {e}"),
                raw_body: None,
            }
        } else {
            ExecRestError::Transport(format!(
                "{endpoint} failed reading response body (HTTP {status}): {e}"
            ))
        }
    })? {
        if buf.len().saturating_add(chunk.len()) > MAX_EXEC_RESPONSE_BYTES {
            return Err(ExecRestError::Malformed(format!(
                "{endpoint} response body exceeds limit of {MAX_EXEC_RESPONSE_BYTES} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| {
        if mutating && status.is_success() {
            ExecRestError::UnknownOutcome {
                class: ErrorClass::UnknownOutcome,
                message: format!("{endpoint} returned invalid UTF-8 body (HTTP {status}): {e}"),
                raw_body: None,
            }
        } else {
            ExecRestError::Malformed(format!(
                "{endpoint} returned invalid UTF-8 body (HTTP {status}): {e}"
            ))
        }
    })
}

/// Classify an HTTP error or 200-with-failure JSON body using structured Dhan error fields.
fn classify_http_error(
    status: StatusCode,
    body_text: String,
    fallback_class: Option<ErrorClass>,
) -> ExecRestError {
    let json_opt: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
    let err_code_owned = json_opt
        .as_ref()
        .and_then(|j| j.get("errorCode"))
        .and_then(|v| {
            v.as_str()
                .map(|s| s.trim().to_string())
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        });
    let err_code = err_code_owned.as_deref().filter(|s| !s.is_empty());
    let err_type = json_opt
        .as_ref()
        .and_then(|j| j.get("errorType"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let err_msg = json_opt
        .as_ref()
        .and_then(|j| j.get("errorMessage").or_else(|| j.get("message")))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let message = err_msg.unwrap_or(body_text.as_str()).to_string();
    let class = classify_error(Some(status.as_u16()), err_code, err_type, Some(&message));
    match class {
        ErrorClass::FatalAuth => ExecRestError::Auth(message),
        ErrorClass::Throttle => ExecRestError::Throttle(message),
        ErrorClass::UnknownOutcome | ErrorClass::TransientServerError => {
            ExecRestError::UnknownOutcome {
                class,
                message,
                raw_body: Some(body_text),
            }
        }
        ErrorClass::Unclassified => match fallback_class {
            Some(fc) => ExecRestError::Rejected {
                class: fc,
                message,
                raw_body: Some(body_text),
            },
            None => ExecRestError::Transport(format!("HTTP {status}: {message}")),
        },
        _ => ExecRestError::Rejected {
            class,
            message,
            raw_body: Some(body_text),
        },
    }
}

fn json_id_to_string(v: &serde_json::Value) -> Option<String> {
    v.as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| v.as_i64().map(|n| n.to_string()))
        .or_else(|| v.as_u64().map(|n| n.to_string()))
}

fn parse_i64_field(v: &serde_json::Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        Some(i)
    } else if let Some(u) = v.as_u64() {
        i64::try_from(u).ok()
    } else if let Some(f) = v.as_f64() {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < -(i64::MIN as f64) {
            Some(f as i64)
        } else {
            None
        }
    } else if let Some(s) = v.as_str() {
        let s = s.trim();
        if let Ok(i) = s.parse::<i64>() {
            Some(i)
        } else {
            let f = s.parse::<f64>().ok()?;
            if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < -(i64::MIN as f64)
            {
                Some(f as i64)
            } else {
                None
            }
        }
    } else {
        None
    }
}

/// Returns `true` if a JSON payload reports a failure/error status (case-insensitive).
fn is_failure_status(json: &serde_json::Value) -> bool {
    json.get("status")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("failure") || s.eq_ignore_ascii_case("error"))
}

/// Round a positive price in paise to the nearest instrument tick size (half-up).
/// Returns `0` for non-positive prices and uses `i128` math to prevent overflow.
pub fn round_to_nearest_tick(price_paise: i64, tick_paise: i64) -> i64 {
    if price_paise <= 0 {
        return 0;
    }
    let tick = (tick_paise.max(1)) as i128;
    let p = price_paise as i128;
    let rounded = ((p + tick / 2) / tick) * tick;
    rounded.clamp(0, i64::MAX as i128) as i64
}

/// Percent-encode a URL path segment (RFC 3986 unreserved characters kept verbatim).
fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            let hex = b"0123456789ABCDEF";
            out.push(hex[(b >> 4) as usize] as char);
            out.push(hex[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tick_rounding_half_up() {
        assert_eq!(round_to_nearest_tick(25050, 5), 25050);
        assert_eq!(round_to_nearest_tick(25052, 5), 25050);
        assert_eq!(round_to_nearest_tick(25053, 5), 25055); // 25053 rounds up to 25055
        assert_eq!(round_to_nearest_tick(25054, 5), 25055);
        assert_eq!(round_to_nearest_tick(25055, 5), 25055);
        assert_eq!(round_to_nearest_tick(0, 5), 0);
        assert_eq!(round_to_nearest_tick(-100, 5), 0);
        assert_eq!(round_to_nearest_tick(i64::MAX, 5), i64::MAX - 2);
    }

    fn spawn_one_shot(status: u16, body: &'static str) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status} TEST\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        format!("http://{addr}/v2")
    }

    #[tokio::test]
    async fn test_rest_error_and_malformed_responses_not_swallowed() {
        let make_client = |base: String| {
            DhanTradingClient::new(
                ModeConfig {
                    mode: ExecutionMode::Sandbox,
                    base_url: base,
                    token: Some("tok".into()),
                    live_trading_acknowledged: false,
                },
                "1000".into(),
            )
        };
        let req = OrderRequest {
            local_id: "L1".into(),
            security_id: "1333".into(),
            side: Side::Buy,
            quantity: 1,
            kind: OrderKind::Market,
            intent: crate::exec::types::OrderIntent::Entry,
            local_seq: 1,
        };

        let c_html = make_client(spawn_one_shot(200, "<html>proxy error</html>"));
        assert!(matches!(
            c_html.place_order(&req, "AMLN-1", None).await,
            Err(ExecRestError::UnknownOutcome { .. })
        ));
        assert!(matches!(
            c_html.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Malformed(_))
        ));

        let c_no_id = make_client(spawn_one_shot(200, r#"{"orderStatus":"TRANSIT"}"#));
        assert!(matches!(
            c_no_id.place_order(&req, "AMLN-1", None).await,
            Err(ExecRestError::UnknownOutcome { .. })
        ));

        let c_500 = make_client(spawn_one_shot(500, r#"{"errorMessage":"down"}"#));
        assert!(c_500.get_kill_switch_status().await.is_err());
        assert!(c_500.get_pnl_exit().await.is_err());
    }

    #[tokio::test]
    async fn test_headers_reject_invalid_values_and_urls_encode_path_segments() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let bad_tok_client = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: "http://127.0.0.1:9/v2".into(),
                token: Some("bad\r\ntoken".into()),
                live_trading_acknowledged: false,
            },
            "1000".into(),
        );
        assert!(matches!(
            bad_tok_client.get_orders().await,
            Err(ExecRestError::Auth(_))
        ));

        let bad_cid_client = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: "http://127.0.0.1:9/v2".into(),
                token: Some("goodtok".into()),
                live_trading_acknowledged: false,
            },
            "1000\nBAD".into(),
        );
        assert!(matches!(
            bad_cid_client.get_orders().await,
            Err(ExecRestError::Auth(_))
        ));

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(3).flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let first_line = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                seen_clone.lock().unwrap().push(first_line);
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let c = DhanTradingClient::new(
            ModeConfig {
                mode: ExecutionMode::Sandbox,
                base_url: format!("http://{addr}/v2"),
                token: Some("goodtok".into()),
                live_trading_acknowledged: false,
            },
            "1000".into(),
        );
        let _ = c.cancel_order("12/34?x#y").await;
        let _ = c.get_order_by_correlation("AMLN/../x").await;
        let _ = c.get_trades_for_order("56/78").await;

        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].contains("/v2/orders/12%2F34%3Fx%23y "), "got {}", reqs[0]);
        assert!(reqs[1].contains("/v2/orders/external/AMLN%2F..%2Fx "), "got {}", reqs[1]);
        assert!(reqs[2].contains("/v2/trades/56%2F78 "), "got {}", reqs[2]);
    }

    #[tokio::test]
    async fn test_get_order_by_correlation_rejects_200_error_payloads() {
        let make_client = |body: &'static str| {
            DhanTradingClient::new(
                ModeConfig {
                    mode: ExecutionMode::Sandbox,
                    base_url: spawn_one_shot(200, body),
                    token: Some("tok".into()),
                    live_trading_acknowledged: false,
                },
                "1000".into(),
            )
        };

        // HTTP 200 with DH-904 must surface as Throttle, never Ok(None).
        let c_904 = make_client(r#"{"errorCode":"DH-904","errorMessage":"Too many requests"}"#);
        assert!(matches!(
            c_904.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Throttle(_))
        ));

        // HTTP 200 with DH-901 must surface as Auth, never Ok(None).
        let c_901 = make_client(r#"{"errorCode":"DH-901","errorMessage":"Invalid token"}"#);
        assert!(matches!(
            c_901.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Auth(_))
        ));

        // HTTP 200 with uppercase FAILURE status must surface as error, never Ok(None).
        let c_fail = make_client(r#"{"status":"FAILURE","errorMessage":"backend failure"}"#);
        assert!(matches!(
            c_fail.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Rejected { .. })
        ));

        // HTTP 200 with uppercase ERROR status must surface as error, never Ok(None).
        let c_err = make_client(r#"{"status":"ERROR","message":"unexpected error"}"#);
        assert!(matches!(
            c_err.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Rejected { .. })
        ));

        // HTTP 200 without orderId must surface as Malformed, never Ok(None).
        let c_no_id = make_client(r#"{"status":"success"}"#);
        assert!(matches!(
            c_no_id.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Malformed(_))
        ));

        // HTTP 200 explicit DH-904 even if message mentions "no order" must stay Throttle.
        let c_904_msg = make_client(r#"{"errorCode":"DH-904","errorMessage":"no order quota"}"#);
        assert!(matches!(
            c_904_msg.get_order_by_correlation("AMLN-1").await,
            Err(ExecRestError::Throttle(_))
        ));

        // HTTP 200 explicit not-found business response maps to Ok(None).
        let c_not_found = make_client(r#"{"status":"FAILURE","errorMessage":"Order not found"}"#);
        assert!(matches!(
            c_not_found.get_order_by_correlation("AMLN-1").await,
            Ok(None)
        ));
    }

    #[tokio::test]
    async fn test_get_and_mutating_endpoints_classify_error_codes_and_200_failure() {
        let make_client = |status: u16, body: &'static str| {
            DhanTradingClient::new(
                ModeConfig {
                    mode: ExecutionMode::Sandbox,
                    base_url: spawn_one_shot(status, body),
                    token: Some("tok".into()),
                    live_trading_acknowledged: false,
                },
                "1000".into(),
            )
        };

        let c_get_904 = make_client(400, r#"{"errorCode":"DH-904","errorMessage":"throttled"}"#);
        assert!(matches!(
            c_get_904.get_orders().await,
            Err(ExecRestError::Throttle(_))
        ));
        let c_get_901 = make_client(400, r#"{"errorCode":"DH-901","errorMessage":"bad token"}"#);
        assert!(matches!(
            c_get_901.get_positions().await,
            Err(ExecRestError::Auth(_))
        ));
        let c_ks_fail = make_client(200, r#"{"status":"FAILURE","errorCode":"DH-901","errorMessage":"expired"}"#);
        assert!(matches!(
            c_ks_fail.activate_kill_switch().await,
            Err(ExecRestError::Auth(_))
        ));
        let c_pnl_500 = make_client(500, r#"{"errorMessage":"internal"}"#);
        assert!(matches!(
            c_pnl_500.configure_pnl_exit(1000.0, None, true).await,
            Err(ExecRestError::UnknownOutcome { .. })
        ));
        let c_del_429 = make_client(429, r#"{"errorCode":"DH-904","errorMessage":"slow down"}"#);
        assert!(matches!(
            c_del_429.delete_all_positions().await,
            Err(ExecRestError::Throttle(_))
        ));
    }

    #[tokio::test]
    async fn test_orders_trades_positions_handle_numeric_ids_cf_qty_and_reject_malformed() {
        let make_client = |body: &'static str| {
            DhanTradingClient::new(
                ModeConfig {
                    mode: ExecutionMode::Sandbox,
                    base_url: spawn_one_shot(200, body),
                    token: Some("tok".into()),
                    live_trading_acknowledged: false,
                },
                "1000".into(),
            )
        };

        // Malformed order object must fail loudly instead of being silently dropped.
        let c_bad_order = make_client(r#"["not_an_object"]"#);
        assert!(matches!(
            c_bad_order.get_orders().await,
            Err(ExecRestError::Malformed(_))
        ));

        // Numeric trade id accepted.
        let c_trade_num = make_client(r#"[{"exchangeTradeId":123456,"tradedQuantity":5,"tradedPrice":100.5}]"#);
        let trades = c_trade_num.get_trades_for_order("DH-1").await.unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].exchange_trade_id, "123456");

        // Numeric securityId and string/float netQty accepted; carry-forward included when netQty absent.
        let c_pos_num = make_client(r#"[{"securityId":1333,"productType":"INTRADAY","buyQty":10,"sellQty":4,"carryForwardBuyQty":5,"carryForwardSellQty":2}]"#);
        let pos = c_pos_num.get_positions().await.unwrap();
        assert_eq!(pos.len(), 1);
        assert_eq!(pos[0].security_id, "1333");
        assert_eq!(pos[0].net_qty, 9);

        let c_pos_str_net = make_client(r#"[{"securityId":2885,"productType":"INTRADAY","netQty":"-15"}]"#);
        let pos2 = c_pos_str_net.get_positions().await.unwrap();
        assert_eq!(pos2[0].net_qty, -15);
    }
}
