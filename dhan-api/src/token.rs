use crate::error::ApiError;
use std::env;

pub trait TokenProvider: Send + Sync {
    fn access_token(&self) -> Result<String, ApiError>;
}

#[derive(Clone, Debug)]
pub struct EnvTokenProvider {
    pub variable: String,
}

impl Default for EnvTokenProvider {
    fn default() -> Self {
        Self {
            variable: "DHAN_ACCESS_TOKEN".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeychainEnvTokenProvider {
    pub service: String,
    pub account: String,
    pub variable: String,
}

impl Default for KeychainEnvTokenProvider {
    fn default() -> Self {
        Self {
            service: "algomln".into(),
            account: "dhan-access-token".into(),
            variable: "DHAN_ACCESS_TOKEN".into(),
        }
    }
}

impl TokenProvider for KeychainEnvTokenProvider {
    fn access_token(&self) -> Result<String, ApiError> {
        if let Ok(entry) = keyring::Entry::new(&self.service, &self.account) {
            if let Ok(token) = entry.get_password() {
                let trimmed = token.trim().to_string();
                if !trimmed.is_empty() {
                    return Ok(trimmed);
                }
            }
        }
        let token = env::var(&self.variable)
            .map(|s| s.trim().to_string())
            .map_err(|_| {
                ApiError::Auth("Dhan token missing from OS keychain and DHAN_ACCESS_TOKEN".into())
            })?;
        if token.is_empty() {
            return Err(ApiError::Auth(
                "Dhan token is empty/whitespace in DHAN_ACCESS_TOKEN".into(),
            ));
        }
        Ok(token)
    }
}

impl TokenProvider for EnvTokenProvider {
    fn access_token(&self) -> Result<String, ApiError> {
        let token = env::var(&self.variable)
            .map(|s| s.trim().to_string())
            .map_err(|_| {
                ApiError::Auth(
                    "missing access token; set DHAN_ACCESS_TOKEN or configure an OS keychain provider"
                        .into(),
                )
            })?;
        if token.is_empty() {
            return Err(ApiError::Auth(
                "access token is empty/whitespace; set DHAN_ACCESS_TOKEN or configure an OS keychain provider"
                    .into(),
            ));
        }
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_token_provider_rejects_whitespace_only() {
        let var = "ALGOMLN_TEST_EMPTY_DHAN_TOKEN";
        env::set_var(var, "   \r\n\t  ");
        let env_provider = EnvTokenProvider {
            variable: var.into(),
        };
        assert!(matches!(env_provider.access_token(), Err(ApiError::Auth(_))));

        let kc_provider = KeychainEnvTokenProvider {
            service: "algomln-nonexistent-test-service".into(),
            account: "nonexistent-account".into(),
            variable: var.into(),
        };
        assert!(matches!(kc_provider.access_token(), Err(ApiError::Auth(_))));
        env::remove_var(var);
    }
}
