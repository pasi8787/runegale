use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::RngCore;
use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_store::{AccountRepo, StoreError};
use rusqlite::Connection;

use crate::api::{token_provider, GmailApi, TokenProvider};
use crate::loopback::{CallbackReceiver, LoopbackError};
use crate::oauth;
use crate::tokens::{Clock, TokenError, TokenStore};
use crate::vault::{TokenVault, VaultError};

/// Opens the consent URL in the system browser; injected so tests can capture
/// the URL instead of leaving a browser behind.
pub type OpenUrl = Arc<dyn Fn(&str) -> Result<(), OpenUrlError> + Send + Sync>;

/// Error from the injected browser opener; carries the platform opener's
/// message so a failed browser launch surfaces immediately instead of the
/// flow waiting out the consent timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenUrlError(String);

impl OpenUrlError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for OpenUrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OpenUrlError {}

/// Builds the API client for a freshly exchanged token store; production
/// passes a `GmailClient` factory, flow tests pass a fake.
pub type ApiFactory<G> = Arc<dyn Fn(Arc<dyn TokenProvider>) -> G + Send + Sync>;

const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

// Only these ApiError params are safe to log; the rest (reason/detail/...) carry provider free text.
const LOG_SAFE_PARAM_KEYS: [&str; 2] = ["code", "status"];

/// Orchestrates the Gmail connect/reconnect OAuth flow end to end: loopback
/// listener, state/PKCE, code exchange, vault persistence, and the account
/// row. Never returns token material to callers.
pub struct ConnectFlow<G: GmailApi> {
    client_id: String,
    client_secret: String,
    vault: Arc<dyn TokenVault>,
    api_factory: ApiFactory<G>,
    db: Arc<Mutex<Connection>>,
    open_url: OpenUrl,
    now: Clock,
    token_endpoint: Option<String>,
    callback_timeout: Duration,
    callback_port: Option<u16>,
}

impl<G: GmailApi> ConnectFlow<G> {
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        vault: Arc<dyn TokenVault>,
        api_factory: ApiFactory<G>,
        db: Arc<Mutex<Connection>>,
        open_url: OpenUrl,
        now: Clock,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            vault,
            api_factory,
            db,
            open_url,
            now,
            token_endpoint: None,
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            callback_port: None,
        }
    }

    #[must_use]
    pub fn with_token_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.token_endpoint = Some(endpoint.into());
        self
    }

    #[must_use]
    pub fn with_callback_timeout(mut self, timeout: Duration) -> Self {
        self.callback_timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_callback_port(mut self, port: Option<u16>) -> Self {
        self.callback_port = port;
        self
    }

    /// Runs the full connect flow for a new account and persists it.
    pub async fn connect(&self) -> Result<Account, FlowError> {
        self.run(None).await
    }

    /// Re-runs the consent flow for an existing account (reauth after a
    /// revoked grant), replacing its stored refresh token.
    pub async fn reconnect(&self, account_id: &str) -> Result<Account, FlowError> {
        let account = self.get_account(account_id)?;
        self.run(Some(&account)).await
    }

    /// Proactive refresh for one account. An `invalid_grant` response flips
    /// only that account to `reauth_required` and returns it as a success;
    /// every other failure surfaces as an error so the app keeps running.
    pub async fn refresh(&self, account_id: &str) -> Result<Account, FlowError> {
        let account = self.get_account(account_id)?;
        let mut tokens = self.new_store(&account.email);
        match tokens.refresh().await {
            Ok(_) => Ok(account),
            Err(TokenError::InvalidGrant(_)) => {
                self.set_status(account_id, AccountStatus::ReauthRequired)?;
                Ok(Account {
                    status: AccountStatus::ReauthRequired,
                    ..account
                })
            }
            Err(error) => Err(FlowError::Token(error)),
        }
    }

    async fn run(&self, existing: Option<&Account>) -> Result<Account, FlowError> {
        if self.client_id.is_empty() {
            return Err(FlowError::MissingClientId);
        }
        if self.client_secret.is_empty() {
            return Err(FlowError::MissingClientSecret);
        }
        let state = oauth::generate_state();
        let pkce = oauth::PkcePair::generate();
        let receiver = CallbackReceiver::bind(self.callback_port, self.callback_timeout)
            .map_err(|error| FlowError::Loopback(LoopbackError::Io(error)))?;
        let redirect_uri = receiver.redirect_uri();
        let auth_url =
            oauth::build_auth_url(&self.client_id, &redirect_uri, &state, pkce.challenge());
        (self.open_url)(&auth_url).map_err(FlowError::BrowserOpen)?;
        let authorization = receiver.wait(&state).await.map_err(FlowError::Loopback)?;

        // The consented account's email is unknown until the profile call; the
        // unkeyed store defers the vault write so the refresh token lands under
        // the final email even when reconnect consents a different account.
        let mut store = TokenStore::unkeyed(self.client_id.clone(), self.vault.clone())
            .with_client_secret(self.client_secret.clone());
        if let Some(endpoint) = &self.token_endpoint {
            store = store.with_token_endpoint(endpoint.clone());
        }
        store.set_clock(self.now.clone());
        let tokens = Arc::new(tokio::sync::Mutex::new(store));
        let provider = token_provider({
            let tokens = tokens.clone();
            move || {
                let tokens = tokens.clone();
                async move {
                    tokens
                        .lock()
                        .await
                        .access_token()
                        .await
                        .map_err(token_error_to_api_error)
                }
            }
        });
        let api = (self.api_factory)(provider);
        let exchange = tokens
            .lock()
            .await
            .exchange_code(authorization.code(), pkce.verifier(), &redirect_uri)
            .await;
        match exchange {
            Ok(_) => {}
            Err(error) => {
                let mode = if existing.is_some() {
                    "reconnect"
                } else {
                    "connect"
                };
                tracing::error!(
                    mode,
                    error_kind = error.kind(),
                    "token exchange failed during gmail flow"
                );
                return Err(FlowError::Token(error));
            }
        };
        let profile = match api.profile().await {
            Ok(profile) => profile,
            Err(error) => {
                let params: BTreeMap<&str, &str> = LOG_SAFE_PARAM_KEYS
                    .iter()
                    .filter_map(|key| {
                        error
                            .params()
                            .get_key_value(*key)
                            .map(|(name, value)| (name.as_str(), value.as_str()))
                    })
                    .collect();
                tracing::warn!(
                    code = %error.code().as_str(),
                    params = ?params,
                    "gmail profile call failed after successful token exchange"
                );
                return Err(FlowError::Profile(error));
            }
        };

        let account = Account {
            id: existing.map_or_else(new_account_id, |account| account.id.clone()),
            provider: Provider::Gmail,
            // The profile endpoint exposes no display name; fall back to the address.
            display_name: profile.email_address.clone(),
            email: profile.email_address,
            status: AccountStatus::Connected,
        };
        // Reconnect under a different Google account must not leave the old
        // account's refresh token behind under its email key.
        if let Some(existing) = existing {
            if existing.email != account.email {
                self.vault
                    .delete(&existing.email)
                    .map_err(FlowError::Vault)?;
            }
        }
        tokens
            .lock()
            .await
            .set_email(&account.email)
            .map_err(FlowError::Vault)?;
        AccountRepo::upsert(&self.db.lock().expect("db lock"), &account)
            .map_err(FlowError::Store)?;
        Ok(account)
    }

    fn new_store(&self, email: &str) -> TokenStore<Arc<dyn TokenVault>> {
        let mut store = TokenStore::new(email, &self.client_id, self.vault.clone())
            .with_client_secret(self.client_secret.clone());
        if let Some(endpoint) = &self.token_endpoint {
            store = store.with_token_endpoint(endpoint.clone());
        }
        store.set_clock(self.now.clone());
        store
    }

    fn get_account(&self, account_id: &str) -> Result<Account, FlowError> {
        AccountRepo::get(&self.db.lock().expect("db lock"), account_id)
            .map_err(FlowError::Store)?
            .ok_or(FlowError::AccountNotFound)
    }

    fn set_status(&self, account_id: &str, status: AccountStatus) -> Result<(), FlowError> {
        AccountRepo::set_status(&self.db.lock().expect("db lock"), account_id, status)
            .map_err(FlowError::Store)
    }
}

fn token_error_to_api_error(error: TokenError) -> ApiError {
    match error {
        TokenError::InvalidGrant(error) => error,
        TokenError::Transport(_) | TokenError::Vault(_) | TokenError::Rejected(_) => {
            ApiError::new(ApiErrorCode::Network, BTreeMap::new())
        }
    }
}

fn new_account_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug)]
pub enum FlowError {
    MissingClientId,
    MissingClientSecret,
    Loopback(LoopbackError),
    Token(TokenError),
    Profile(ApiError),
    Store(StoreError),
    Vault(VaultError),
    AccountNotFound,
    BrowserOpen(OpenUrlError),
}

impl FlowError {
    /// Machine-readable code for IPC error payloads; never user-facing text.
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingClientId => "missing_client_id",
            Self::MissingClientSecret => "missing_client_secret",
            Self::Loopback(
                LoopbackError::Cancelled
                | LoopbackError::AccessDenied
                | LoopbackError::StateMismatch,
            ) => "cancelled",
            Self::Loopback(LoopbackError::TimedOut) => "timeout",
            Self::Loopback(_) => "loopback",
            Self::Token(TokenError::InvalidGrant(_)) => "invalid_grant",
            Self::Token(_) => "token",
            Self::Profile(error) => error.code().as_str(),
            Self::Store(_) => "store",
            Self::Vault(_) => "vault",
            Self::AccountNotFound => "account_not_found",
            Self::BrowserOpen(_) => "browser_open",
        }
    }
}
