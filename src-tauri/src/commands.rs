use runegale_domain::Account;
use runegale_gmail::flow::FlowError;
use runegale_store::{AccountRepo, StoreError};
use serde::Serialize;
use serde::ser::SerializeMap;
use tauri::State;

use crate::state::AppState;

/// Account shape over IPC; mirrors the domain type and never carries tokens.
#[derive(Serialize)]
pub struct AccountDto {
    pub id: String,
    pub provider: &'static str,
    pub email: String,
    pub display_name: String,
    pub status: &'static str,
}

impl From<&Account> for AccountDto {
    fn from(account: &Account) -> Self {
        Self {
            id: account.id.clone(),
            provider: account.provider.as_str(),
            email: account.email.clone(),
            display_name: account.display_name.clone(),
            status: account.status.as_str(),
        }
    }
}

/// Error payload for account commands: a stable machine code plus a
/// non-sensitive message; raw provider errors never cross IPC.
#[derive(Debug)]
pub enum AccountError {
    Flow(FlowError),
    Store,
}

impl AccountError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Flow(error) => error.code(),
            Self::Store => "store",
        }
    }
}

impl Serialize for AccountError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("code", self.code())?;
        map.serialize_entry("message", &self.to_string())?;
        map.end()
    }
}

impl std::fmt::Display for AccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flow(error) => write!(f, "Gmail account flow failed: {}", error.code()),
            Self::Store => f.write_str("local account storage failed"),
        }
    }
}

impl std::error::Error for AccountError {}

impl From<FlowError> for AccountError {
    fn from(error: FlowError) -> Self {
        Self::Flow(error)
    }
}

impl From<StoreError> for AccountError {
    fn from(error: StoreError) -> Self {
        tracing::warn!(error = %error, "account store error");
        Self::Store
    }
}

#[tauri::command]
pub async fn account_add_gmail(state: State<'_, AppState>) -> Result<AccountDto, AccountError> {
    let account = state.flow().connect().await?;
    Ok(AccountDto::from(&account))
}

#[tauri::command]
pub async fn account_list(state: State<'_, AppState>) -> Result<Vec<AccountDto>, AccountError> {
    let accounts = AccountRepo::list(&state.db().lock().expect("db lock"))?;
    Ok(accounts.iter().map(AccountDto::from).collect())
}

#[tauri::command]
pub async fn account_reconnect(
    state: State<'_, AppState>,
    account_id: String,
) -> Result<AccountDto, AccountError> {
    let account = state.flow().reconnect(&account_id).await?;
    Ok(AccountDto::from(&account))
}