use runegale_domain::Account;
use runegale_gmail::flow::FlowError;
use runegale_gmail::retry::QuotaRetryPolicy;
use runegale_store::{AccountRepo, PageCursor, StoreError, ThreadListItem, ThreadRepo};
use runegale_sync::{LazyFetchOutcome, PollOutcome};
use serde::ser::SerializeMap;
use serde::Serialize;
use tauri::{AppHandle, State};

use crate::state::{AppState, LazyFetchError, SyncCheckError};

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
pub async fn account_add_gmail(
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<AccountDto, AccountError> {
    let account = state.flow().connect().await?;
    state.engine().start_account(&app, account.clone());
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
    app: AppHandle,
    account_id: String,
) -> Result<AccountDto, AccountError> {
    let account = state.flow().reconnect(&account_id).await?;
    // A reauth-required account stops its sync task; reconnect restarts it.
    state.engine().start_account(&app, account.clone());
    Ok(AccountDto::from(&account))
}

#[derive(Debug)]
pub enum ThreadsListError {
    Store,
}

impl ThreadsListError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Store => "threads_list_store_failed",
        }
    }
}

impl Serialize for ThreadsListError {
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

impl std::fmt::Display for ThreadsListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store => f.write_str("thread list could not be read from local storage"),
        }
    }
}

impl std::error::Error for ThreadsListError {}

impl From<StoreError> for ThreadsListError {
    fn from(error: StoreError) -> Self {
        tracing::warn!(error = %error, "thread list store error");
        Self::Store
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct ThreadsListCursorArg {
    pub latest_date_ms: i64,
    pub sync_order: i64,
}

#[derive(Serialize)]
pub struct ThreadListItemDto {
    pub id: String,
    pub provider_thread_id: String,
    pub subject: String,
    pub snippet: String,
    pub senders: Vec<String>,
    pub latest_date_ms: i64,
    pub unread_count: u32,
}

impl From<&ThreadListItem> for ThreadListItemDto {
    fn from(item: &ThreadListItem) -> Self {
        Self {
            id: item.id.clone(),
            provider_thread_id: item.provider_thread_id.clone(),
            subject: item.subject.clone(),
            snippet: item.snippet.clone(),
            senders: item.senders.clone(),
            latest_date_ms: item.latest_date_ms,
            unread_count: item.unread_count,
        }
    }
}

#[derive(Serialize)]
pub struct ThreadsListPageDto {
    pub items: Vec<ThreadListItemDto>,
    pub next_cursor: Option<ThreadsListCursorArg>,
}

const THREADS_LIST_PAGE_SIZE: u32 = 50;
// Caller-supplied limits are clamped so a huge or zero page can never turn
// into an unbounded store query.
const THREADS_LIST_MAX_PAGE_SIZE: u32 = 200;

/// One virtualized-list page of threads for an account (#64): newest first,
/// keyset-paginated through `idx_threads_order`.
#[tauri::command]
pub fn threads_list(
    state: State<'_, AppState>,
    account_id: String,
    location: Option<String>,
    cursor: Option<ThreadsListCursorArg>,
    limit: Option<u32>,
) -> Result<ThreadsListPageDto, ThreadsListError> {
    let page_limit = i64::from(
        limit
            .unwrap_or(THREADS_LIST_PAGE_SIZE)
            .clamp(1, THREADS_LIST_MAX_PAGE_SIZE),
    );
    let page_cursor = cursor.map(|cursor| PageCursor {
        latest_date_ms: cursor.latest_date_ms,
        sync_order: cursor.sync_order,
    });
    // Probe one row past the page: an extra row proves another page follows,
    // so a full or short final page stops advertising a cursor that would
    // only ever return an empty page.
    let mut items = ThreadRepo::list_items(
        &state.db().lock().expect("db lock"),
        &account_id,
        location.as_deref(),
        page_limit + 1,
        page_cursor.as_ref(),
    )?;
    let has_more = items.len() as i64 > page_limit;
    items.truncate(page_limit as usize);
    let next_cursor = if has_more {
        items.last().map(|item| ThreadsListCursorArg {
            latest_date_ms: item.latest_date_ms,
            sync_order: item.sync_order,
        })
    } else {
        None
    };
    Ok(ThreadsListPageDto {
        items: items.iter().map(ThreadListItemDto::from).collect(),
        next_cursor,
    })
}

/// One account's result of an immediate incremental check (#62).
#[derive(Serialize)]
pub struct CheckNowDto {
    pub account_id: String,
    pub outcome: &'static str,
}

impl CheckNowDto {
    fn from_entry(
        account_id: &str,
        outcome: &Result<PollOutcome, runegale_sync::SyncError>,
    ) -> Self {
        Self {
            account_id: account_id.to_owned(),
            outcome: outcome.as_ref().map_or("error", outcome_str),
        }
    }
}

fn outcome_str(outcome: &PollOutcome) -> &'static str {
    match outcome {
        PollOutcome::Applied { .. } => "applied",
        PollOutcome::UpToDate => "up_to_date",
        PollOutcome::NotDue { .. } => "not_due",
        PollOutcome::BackingOff { .. } => "backing_off",
        PollOutcome::BackedOff { .. } => "backed_off",
        PollOutcome::NeedsInitialSync => "needs_initial_sync",
        PollOutcome::ResyncRequested => "resync_requested",
    }
}

impl Serialize for SyncCheckError {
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

fn sync_runtime() -> tokio::runtime::Runtime {
    // SyncPoller is not Send (it holds `&mut dyn Rng`), so the check-now
    // commands run synchronously on tauri's worker pool and drive the
    // futures on a local runtime.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime could not be built")
}

#[tauri::command]
pub fn account_check_now(
    state: State<'_, AppState>,
    account_id: String,
) -> Result<CheckNowDto, SyncCheckError> {
    let outcome = sync_runtime().block_on(state.engine().check_now(&account_id))?;
    Ok(CheckNowDto {
        account_id,
        outcome: outcome_str(&outcome),
    })
}

#[tauri::command]
pub fn check_now_global(state: State<'_, AppState>) -> Result<Vec<CheckNowDto>, SyncCheckError> {
    let entries = sync_runtime().block_on(state.engine().check_now_all())?;
    Ok(entries
        .iter()
        .map(|entry| CheckNowDto::from_entry(&entry.account_id, &entry.outcome))
        .collect())
}

impl Serialize for LazyFetchError {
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

/// One thread's lazy body-fetch result (ADR 0009 step 3, #77).
#[derive(Serialize)]
pub struct ThreadBodiesDto {
    pub account_id: String,
    pub provider_thread_id: String,
    pub outcome: &'static str,
    pub messages: usize,
}

#[tauri::command]
pub fn thread_fetch_bodies(
    state: State<'_, AppState>,
    account_id: String,
    provider_thread_id: String,
) -> Result<ThreadBodiesDto, LazyFetchError> {
    let outcome = sync_runtime().block_on(
        state
            .engine()
            .fetch_thread_bodies(&account_id, &provider_thread_id),
    )?;
    let (outcome_str, messages) = match outcome {
        LazyFetchOutcome::Cached { messages } => ("cached", messages),
        LazyFetchOutcome::Fetched { messages } => ("fetched", messages),
    };
    Ok(ThreadBodiesDto {
        account_id,
        provider_thread_id,
        outcome: outcome_str,
        messages,
    })
}

/// One prefetched thread's result (ADR 0009 final step, #77).
#[derive(Serialize)]
pub struct PrefetchEntryDto {
    pub provider_thread_id: String,
    pub outcome: &'static str,
    pub messages: usize,
}

/// Partial-success prefetch result: `error` carries the batch-abort reason
/// (code `quota` when retryable backpressure exhausted) without failing the
/// threads that were fetched before the abort.
#[derive(Serialize)]
pub struct ThreadPrefetchDto {
    pub entries: Vec<PrefetchEntryDto>,
    pub error: Option<PrefetchAbortDto>,
}

#[derive(Serialize)]
pub struct PrefetchAbortDto {
    code: String,
    message: String,
}

#[tauri::command]
pub fn thread_prefetch(
    state: State<'_, AppState>,
    account_id: String,
    provider_thread_ids: Vec<String>,
) -> Result<ThreadPrefetchDto, LazyFetchError> {
    let report = sync_runtime().block_on(state.engine().prefetch_thread_bodies(
        &account_id,
        &provider_thread_ids,
        &QuotaRetryPolicy::default(),
    ))?;
    let entries = report
        .entries
        .into_iter()
        .map(|entry| {
            let (outcome, messages) = match entry.outcome {
                LazyFetchOutcome::Cached { messages } => ("cached", messages),
                LazyFetchOutcome::Fetched { messages } => ("fetched", messages),
            };
            PrefetchEntryDto {
                provider_thread_id: entry.provider_thread_id,
                outcome,
                messages,
            }
        })
        .collect();
    let error = report.error.map(|error| PrefetchAbortDto {
        code: error.code().to_owned(),
        message: error.to_string(),
    });
    Ok(ThreadPrefetchDto { entries, error })
}
