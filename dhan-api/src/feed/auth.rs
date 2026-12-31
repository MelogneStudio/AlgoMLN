use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenClaims {
    pub client_id: String,
    pub exp: i64,
}

impl TokenClaims {
    pub fn is_expired(&self, now: i64) -> bool {
        self.exp <= now
    }

    pub fn time_to_expiry(&self, now: i64) -> i64 {
        self.exp - now
    }
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum AuthError {
    #[error("token is not a valid JWT (expected 3 parts separated by '.')")]
    InvalidFormat,
    #[error("failed to decode JWT payload base64: {0}")]
    Base64(String),
    #[error("failed to parse JWT payload JSON: {0}")]
    Json(String),
    #[error("JWT payload missing 'exp' claim")]
    MissingExp,
    #[error("JWT payload missing 'dhanClientId' claim")]
    MissingClientId,
    #[error("Dhan access token expired at {exp} (current time: {now})")]
    Expired { exp: i64, now: i64 },
}

/// Parses the payload of a Dhan JWT token without verifying its signature.
/// Validates that `dhanClientId` (non-empty) and integer in-range `exp` exist, and that `exp > now`.
/// Aligned with `dhan-token` validation rules.
pub fn parse_and_validate_token(token: &str, now: i64) -> Result<TokenClaims, AuthError> {
    let trimmed = token.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 3 {
        return Err(AuthError::InvalidFormat);
    }

    let payload_str = parts[1].trim().trim_end_matches('=');
    if payload_str.is_empty() {
        return Err(AuthError::Base64("empty payload segment".into()));
    }
    let decoded_bytes = URL_SAFE_NO_PAD
        .decode(payload_str.as_bytes())
        .map_err(|e| AuthError::Base64(e.to_string()))?;

    let json_val: Value = serde_json::from_slice(&decoded_bytes)
        .map_err(|e| AuthError::Json(e.to_string()))?;
    if !json_val.is_object() {
        return Err(AuthError::Json("payload is not a JSON object".into()));
    }

    let exp = match json_val.get("exp") {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= i64::MIN as f64
                    && f < -(i64::MIN as f64)
                {
                    f as i64
                } else {
                    return Err(AuthError::MissingExp);
                }
            } else {
                return Err(AuthError::MissingExp);
            }
        }
        _ => return Err(AuthError::MissingExp),
    };
    if chrono::DateTime::from_timestamp(exp, 0).is_none() {
        return Err(AuthError::MissingExp);
    }

    let client_id = match json_val.get("dhanClientId") {
        Some(Value::String(s)) => {
            let cid = s.trim();
            if cid.is_empty() {
                return Err(AuthError::MissingClientId);
            }
            cid.to_string()
        }
        Some(Value::Number(n)) => n.to_string(),
        _ => return Err(AuthError::MissingClientId),
    };

    let claims = TokenClaims { client_id, exp };

    if claims.is_expired(now) {
        return Err(AuthError::Expired { exp, now });
    }

    Ok(claims)
}

/// Constructs the WebSocket URL from token and client ID.
/// NOTE: The URL contains the token and must never be logged.
pub fn build_feed_url(base_ws_url: &str, token: &str, client_id: &str) -> String {
    let base = base_ws_url.trim_end_matches('/');
    format!(
        "{base}/?version=2&token={token}&clientId={client_id}&authType=2"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_jwt(client_id: &str, exp: i64) -> String {
        let header = r#"{"alg":"HS256","typ":"JWT"}"#;
        let payload = format!(r#"{{"dhanClientId":"{}","exp":{}}}"#, client_id, exp);
        let h_b64 = URL_SAFE_NO_PAD.encode(header.as_bytes());
        let p_b64 = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("{h_b64}.{p_b64}.fakesignature")
    }

    #[test]
    fn test_valid_token() {
        let token = create_test_jwt("1000000001", 1750000000);
        let claims = parse_and_validate_token(&token, 1700000000).expect("valid token");
        assert_eq!(claims.client_id, "1000000001");
        assert_eq!(claims.exp, 1750000000);
        assert_eq!(claims.time_to_expiry(1700000000), 50000000);
    }

    #[test]
    fn test_expired_token() {
        let token = create_test_jwt("1000000001", 1690000000);
        let err = parse_and_validate_token(&token, 1700000000).unwrap_err();
        assert_eq!(
            err,
            AuthError::Expired {
                exp: 1690000000,
                now: 1700000000
            }
        );
    }

    #[test]
    fn test_numeric_client_id() {
        let header = r#"{"alg":"HS256","typ":"JWT"}"#;
        let payload = r#"{"dhanClientId":1000000002,"exp":1750000000}"#;
        let token = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(header.as_bytes()),
            URL_SAFE_NO_PAD.encode(payload.as_bytes())
        );
        let claims = parse_and_validate_token(&token, 1700000000).expect("valid numeric id");
        assert_eq!(claims.client_id, "1000000002");
    }

    #[test]
    fn test_malformed_tokens() {
        assert_eq!(
            parse_and_validate_token("not-a-jwt", 1000).unwrap_err(),
            AuthError::InvalidFormat
        );

        let bad_base64 = "aaa.!!!.bbb";
        assert!(matches!(
            parse_and_validate_token(bad_base64, 1000).unwrap_err(),
            AuthError::Base64(_)
        ));

        let bad_json = format!(
            "aaa.{}.bbb",
            URL_SAFE_NO_PAD.encode("not valid json".as_bytes())
        );
        assert!(matches!(
            parse_and_validate_token(&bad_json, 1000).unwrap_err(),
            AuthError::Json(_)
        ));
    }

    #[test]
    fn test_padded_base64_jwt_payload() {
        use base64::engine::general_purpose::URL_SAFE;
        let header = r#"{"alg":"HS256","typ":"JWT"}"#;
        // Payload length chosen so base64 requires padding
        let payload = r#"{"dhanClientId":"1000000003","exp":1750000000}"#;
        let token = format!(
            "{}.{}.sig",
            URL_SAFE.encode(header.as_bytes()),
            URL_SAFE.encode(payload.as_bytes())
        );
        assert!(token.contains('='));
        let claims = parse_and_validate_token(&token, 1700000000).expect("padded token must validate");
        assert_eq!(claims.client_id, "1000000003");
    }

    #[test]
    fn test_rejects_empty_client_id_and_trims_whitespace() {
        let header = r#"{"alg":"HS256","typ":"JWT"}"#;
        let payload = r#"{"dhanClientId":"   ","exp":1750000000}"#;
        let empty_cid_tok = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(header.as_bytes()),
            URL_SAFE_NO_PAD.encode(payload.as_bytes())
        );
        assert_eq!(
            parse_and_validate_token(&empty_cid_tok, 1700000000).unwrap_err(),
            AuthError::MissingClientId
        );

        let valid_padded = format!("  {}\r\n", create_test_jwt("1000000009", 1750000000));
        let claims = parse_and_validate_token(&valid_padded, 1700000000).unwrap();
        assert_eq!(claims.client_id, "1000000009");
    }
}
