use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runegale_domain::{ApiError, ApiErrorCode};
use serde::Deserialize;

use crate::oauth::{build_token_exchange_params, TOKEN_ENDPOINT};
use crate::redact;
use crate::vault::{StoredToken, TokenVault, VaultError};

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

const REFRESH_MARGIN_MS: u64 = 60_000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn system_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[derive(Debug)]
pub enum TokenError {
    Vault(VaultError),
    Transport(reqwest::Error),
    Rejected(String),
    InvalidGrant(ApiError),
}

impl From<VaultError> for TokenError {
    fn from(error: VaultError) -> Self {
        Self::Vault(error)
    }
}

impl TokenError {
    pub fn code(&self) -> Option<ApiErrorCode> {
        match self {
            Self::InvalidGrant(error) => Some(error.code()),
            _ => None,
        }
    }

    /// Machine-readable variant discriminator for log diagnostics; never user-facing text.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Vault(_) => "vault",
            Self::Transport(_) => "transport",
            Self::Rejected(_) => "rejected",
            Self::InvalidGrant(_) => "invalid_grant",
        }
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// Holds the access token in memory and the refresh token in a [`TokenVault`].
/// Refreshes proactively when fewer than 60 s of the access token remain, and
/// can be forced after an HTTP 401 via [`TokenStore::refresh`]. A rotated
/// refresh token replaces the vault entry.
pub struct TokenStore<V> {
    email: String,
    client_id: String,
    client_secret: String,
    vault: V,
    http: reqwest::Client,
    token_endpoint: String,
    clock: Clock,
    access_token: Option<String>,
    expires_at: Option<u64>,
    // Connect flow exchanges the code before the account email is known; the
    // refresh token waits here until set_email names its vault key.
    pending_refresh: Option<PendingRefresh>,
}

#[derive(Debug, Clone)]
struct PendingRefresh {
    refresh_token: String,
    scope: Option<String>,
}

impl<V: TokenVault> TokenStore<V> {
    pub fn new(email: impl Into<String>, client_id: impl Into<String>, vault: V) -> Self {
        // reqwest is compiled with rustls-no-provider, so a process-level
        // crypto provider must be installed before the TLS connector builds.
        // The ring provider is deprecated upstream (no post-quantum KEM);
        // aws-lc-rs is the recommended replacement but needs cmake, which is
        // unavailable in this build environment.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self {
            email: email.into(),
            client_id: client_id.into(),
            client_secret: String::new(),
            vault,
            http: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .connect_timeout(HTTP_CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client builder only fails on invalid configuration"),
            token_endpoint: TOKEN_ENDPOINT.to_owned(),
            clock: Arc::new(system_time_ms),
            access_token: None,
            expires_at: None,
            pending_refresh: None,
        }
    }

    /// Store for the connect flow, where the account email is unknown until
    /// after [`Self::exchange_code`]; [`Self::set_email`] finalizes the vault
    /// entry once the profile call reveals it.
    pub fn unkeyed(client_id: impl Into<String>, vault: V) -> Self {
        Self::new(String::new(), client_id, vault)
    }

    pub fn with_token_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.token_endpoint = endpoint.into();
        self
    }

    /// Google's token endpoint requires the client secret for both the
    /// authorization-code and refresh_token grants; empty means unset.
    pub fn with_client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = client_secret.into();
        self
    }

    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    /// Names the account this store manages and commits any refresh token
    /// deferred by an unkeyed exchange.
    pub fn set_email(&mut self, email: impl Into<String>) -> Result<(), VaultError> {
        self.email = email.into();
        if let Some(pending) = self.pending_refresh.take() {
            let stored = StoredToken {
                refresh_token: pending.refresh_token,
                scope: pending.scope,
                obtained_at: self.now(),
            };
            self.vault.store(&self.email, &stored)?;
        }
        Ok(())
    }

    pub async fn exchange_code(
        &mut self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
    ) -> Result<String, TokenError> {
        let params = build_token_exchange_params(
            &self.client_id,
            code,
            code_verifier,
            redirect_uri,
            self.client_secret_param(),
        );
        let response = self.request_token(&params).await?;
        self.apply(response, None).await
    }

    pub async fn access_token(&mut self) -> Result<String, TokenError> {
        if let Some(token) = self.access_token.clone() {
            let fresh = match self.expires_at {
                Some(expires_at) => expires_at.saturating_sub(self.now()) >= REFRESH_MARGIN_MS,
                None => true,
            };
            if fresh {
                return Ok(token);
            }
        }
        self.refresh().await
    }

    pub async fn refresh(&mut self) -> Result<String, TokenError> {
        let stored = self
            .vault
            .load(&self.email)?
            .ok_or(TokenError::Vault(VaultError::NoEntry))?;
        let current_scope = stored.scope.clone();
        let mut params = vec![
            ("client_id".to_owned(), self.client_id.clone()),
            ("refresh_token".to_owned(), stored.refresh_token),
            ("grant_type".to_owned(), "refresh_token".to_owned()),
        ];
        if let Some(client_secret) = self.client_secret_param() {
            params.push(("client_secret".to_owned(), client_secret.to_owned()));
        }
        let response = self.request_token(&params).await?;
        self.apply(response, current_scope).await
    }

    fn client_secret_param(&self) -> Option<&str> {
        (!self.client_secret.is_empty()).then_some(self.client_secret.as_str())
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    async fn request_token(
        &self,
        params: &[(String, String)],
    ) -> Result<TokenResponse, TokenError> {
        tracing::debug!(
            body = %redact::redact_form(params),
            "token endpoint request"
        );
        let response = self
            .http
            .post(&self.token_endpoint)
            .form(params)
            .send()
            .await
            .map_err(TokenError::Transport)?;
        let status = response.status();
        let body = response.text().await.map_err(TokenError::Transport)?;
        tracing::debug!(
            status = status.as_u16(),
            body = %redact::redact_json(&body),
            "token endpoint response"
        );
        if !status.is_success() {
            return Err(reject(status, &body));
        }
        serde_json::from_str(&body)
            .map_err(|_| TokenError::Rejected("malformed token response".to_owned()))
    }

    async fn apply(
        &mut self,
        response: TokenResponse,
        current_scope: Option<String>,
    ) -> Result<String, TokenError> {
        let access_token = response.access_token.clone();
        self.expires_at = response
            .expires_in
            .map(|seconds| self.now().saturating_add(seconds.saturating_mul(1_000)));
        self.access_token = Some(access_token.clone());
        if let Some(refresh_token) = response.refresh_token {
            let scope = response.scope.or(current_scope);
            if self.email.is_empty() {
                self.pending_refresh = Some(PendingRefresh {
                    refresh_token,
                    scope,
                });
            } else {
                let stored = StoredToken {
                    refresh_token,
                    scope,
                    obtained_at: self.now(),
                };
                self.vault.store(&self.email, &stored)?;
            }
        }
        Ok(access_token)
    }
}

fn reject(status: reqwest::StatusCode, body: &str) -> TokenError {
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(parsed) if parsed.error.as_deref() == Some("invalid_grant") => {
            let mut params = BTreeMap::new();
            if let Some(description) = parsed.error_description {
                params.insert(
                    "error_description".to_owned(),
                    redact::scrub_query_secrets(&description),
                );
            }
            TokenError::InvalidGrant(ApiError::new(ApiErrorCode::InvalidGrant, params))
        }
        Ok(parsed) => TokenError::Rejected(
            parsed
                .error
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16())),
        ),
        Err(_) => TokenError::Rejected(format!("HTTP {}", status.as_u16())),
    }
}
