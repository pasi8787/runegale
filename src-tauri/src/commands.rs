use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use runegale_domain::Account;
use runegale_gmail::flow::FlowError;
use runegale_gmail::retry::QuotaRetryPolicy;
use runegale_mailcore::sanitize::sanitize;
use runegale_mailcore::{parse_message, ParseStatus, ParsedMessage};
use runegale_store::{
    AccountRepo, MessageRepo, PageCursor, RawState, StoreError, ThreadListItem, ThreadMessage,
    ThreadRepo,
};
use runegale_sync::{LazyFetchOutcome, PollOutcome};
use serde::ser::SerializeMap;
use serde::Serialize;
use std::collections::HashMap;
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

#[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize)]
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

fn threads_list_page(
    state: &AppState,
    account_id: &str,
    location: Option<&str>,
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
        account_id,
        location,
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
    threads_list_page(&state, &account_id, location.as_deref(), cursor, limit)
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
    // SyncPoller is not Send (it holds `&mut dyn Rng`) and quota retry holds
    // a `&mut rand::rng()` (thread-local, Rc-backed), so the body-fetch and
    // check-now commands drive their futures on a local runtime from a
    // blocking-pool thread instead of tauri's async worker.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sync runtime could not be built")
}

fn lazy_fetch_join_error(error: tokio::task::JoinError) -> LazyFetchError {
    // The task can fail by panicking or being cancelled inside block_on;
    // Store is the closest existing variant.
    tracing::error!(error = %error, "thread body fetch task failed");
    LazyFetchError::Store
}

fn sync_check_join_error(error: tokio::task::JoinError) -> SyncCheckError {
    // The task can fail by panicking or being cancelled inside block_on;
    // Internal is the only variant that does not blame a store or sync error.
    tracing::error!(error = %error, "sync check task failed");
    SyncCheckError::Internal
}

// Async off the UI thread on purpose: a sync command body would run inline
// on the app's main thread on Windows, freezing the window while check-now
// network I/O blocks out quota backoff sleeps (issue #102).
#[tauri::command]
pub async fn account_check_now(
    state: State<'_, AppState>,
    account_id: String,
) -> Result<CheckNowDto, SyncCheckError> {
    let engine = state.engine().clone();
    let outcome = tokio::task::spawn_blocking({
        let account_id = account_id.clone();
        move || sync_runtime().block_on(engine.check_now(&account_id))
    })
    .await
    .map_err(sync_check_join_error)??;
    Ok(CheckNowDto {
        account_id,
        outcome: outcome_str(&outcome),
    })
}

// Async off the UI thread on purpose, same as account_check_now (issue #102).
#[tauri::command]
pub async fn check_now_global(
    state: State<'_, AppState>,
) -> Result<Vec<CheckNowDto>, SyncCheckError> {
    let engine = state.engine().clone();
    let entries =
        tokio::task::spawn_blocking(move || sync_runtime().block_on(engine.check_now_all()))
            .await
            .map_err(sync_check_join_error)??;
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
pub async fn thread_fetch_bodies(
    state: State<'_, AppState>,
    account_id: String,
    provider_thread_id: String,
) -> Result<ThreadBodiesDto, LazyFetchError> {
    let engine = state.engine().clone();
    let outcome = tokio::task::spawn_blocking({
        let account_id = account_id.clone();
        let provider_thread_id = provider_thread_id.clone();
        move || {
            sync_runtime().block_on(
                engine.fetch_thread_bodies(&account_id, &provider_thread_id),
            )
        }
    })
    .await
    .map_err(lazy_fetch_join_error)??;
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

// Async off the UI thread on purpose: a sync command body would run inline
// on the app's main thread on Windows, freezing the window while quota
// backoff sleeps out seconds to minutes (issue #102).
#[tauri::command]
pub async fn thread_prefetch(
    state: State<'_, AppState>,
    account_id: String,
    provider_thread_ids: Vec<String>,
) -> Result<ThreadPrefetchDto, LazyFetchError> {
    let engine = state.engine().clone();
    let report = tokio::task::spawn_blocking(move || {
        sync_runtime().block_on(engine.prefetch_thread_bodies(
            &account_id,
            &provider_thread_ids,
            &QuotaRetryPolicy::default(),
        ))
    })
    .await
    .map_err(lazy_fetch_join_error)??;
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

/// Inline image resolved from a local MIME part (#69): the frame's CSP only
/// admits `data:`/`blob:` images, and the bytes never leave this process
/// (ADR-0004: no remote fetch by construction). The data URL is assembled
/// here so the frontend only substitutes tokens and never builds schemes.
#[derive(Serialize)]
pub struct InlineImageDto {
    pub token: String,
    pub data_url: String,
}

/// Attachment metadata for a chip in the reading pane; never the body.
#[derive(Serialize)]
pub struct AttachmentDto {
    pub file_name: Option<String>,
    pub mime_type: String,
    pub size_bytes: usize,
}

/// One thread message over IPC (#69), newest first within the thread.
/// `status`: `parsed` (body ready), `failed` (raw kept for the fallback
/// view), `pending` (body not fetched yet), `no_body` (nothing cacheable
/// exists for the message).
#[derive(Serialize)]
pub struct ThreadMessageDto {
    pub id: String,
    pub senders: Vec<String>,
    pub recipients: Vec<String>,
    pub subject: String,
    pub date_ms: i64,
    pub snippet: String,
    pub status: &'static str,
    pub body_html: Option<String>,
    pub body_plain: Option<String>,
    pub inline_images: Vec<InlineImageDto>,
    pub attachments: Vec<AttachmentDto>,
    pub raw_text: Option<String>,
}

#[derive(Debug)]
pub enum ThreadGetError {
    Store,
}

impl ThreadGetError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Store => "thread_get_store_failed",
        }
    }
}

impl Serialize for ThreadGetError {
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

impl std::fmt::Display for ThreadGetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store => f.write_str("thread could not be read from local storage"),
        }
    }
}

impl std::error::Error for ThreadGetError {}

impl From<StoreError> for ThreadGetError {
    fn from(error: StoreError) -> Self {
        tracing::warn!(error = %error, "thread_get store error");
        Self::Store
    }
}

/// `cid:` references are rewritten to these sentinel tokens before
/// sanitization: the sanitizer strips raw `cid:` (and `data:`) src
/// attributes, so tokens are the only way an inline image survives to the
/// frame, where each token becomes its part's `data:` URL.
const CID_TOKEN_PREFIX: &str = "__runegale_cid_";

/// The thread for the reading pane (#69): every message newest first with
/// sanitized bodies, locally resolved inline images, and attachment
/// metadata. `thread_id` is the provider thread id, as the thread list
/// hands it to the UI. Unknown or foreign threads read as empty.
#[tauri::command]
pub fn thread_get(
    state: State<'_, AppState>,
    account_id: String,
    thread_id: String,
) -> Result<Vec<ThreadMessageDto>, ThreadGetError> {
    let conn = state.db().lock().expect("db lock");
    let messages = MessageRepo::list_full_by_thread(&conn, &account_id, &thread_id)?;
    Ok(messages.iter().map(thread_message_dto).collect())
}

fn thread_message_dto(message: &ThreadMessage) -> ThreadMessageDto {
    let summary = &message.summary;
    let Some(raw) = message.raw.as_deref() else {
        let status = match summary.raw_state {
            RawState::Absent => "pending",
            RawState::Stored | RawState::NoBody => "no_body",
        };
        return ThreadMessageDto {
            id: summary.provider_message_id.clone(),
            senders: summary.senders.clone(),
            recipients: Vec::new(),
            subject: summary.subject.clone(),
            date_ms: summary.date_ms,
            snippet: summary.snippet.clone(),
            status,
            body_html: None,
            body_plain: None,
            inline_images: Vec::new(),
            attachments: Vec::new(),
            raw_text: None,
        };
    };
    let parsed = parse_message(raw);
    let attachments = parsed
        .attachments
        .iter()
        .map(|attachment| AttachmentDto {
            file_name: attachment.file_name.clone(),
            mime_type: attachment.content_type.clone(),
            size_bytes: attachment.size,
        })
        .collect();
    if parsed.status != ParseStatus::Parsed {
        return ThreadMessageDto {
            id: summary.provider_message_id.clone(),
            senders: summary.senders.clone(),
            recipients: Vec::new(),
            subject: summary.subject.clone(),
            date_ms: summary.date_ms,
            snippet: summary.snippet.clone(),
            status: "failed",
            body_html: None,
            body_plain: None,
            inline_images: Vec::new(),
            attachments,
            raw_text: Some(String::from_utf8_lossy(raw).into_owned()),
        };
    }
    let (body_html, inline_images) = match &parsed.html {
        Some(html) => {
            let (marked, images) = mark_cid_images(html, &parsed);
            (Some(sanitize(&marked)), images)
        }
        None => (None, Vec::new()),
    };
    let body_plain = parsed
        .html
        .is_none()
        .then(|| parsed.plain.clone())
        .flatten();
    ThreadMessageDto {
        id: summary.provider_message_id.clone(),
        senders: summary.senders.clone(),
        recipients: header_values(&parsed, "To")
            .into_iter()
            .chain(header_values(&parsed, "Cc"))
            .collect(),
        subject: summary.subject.clone(),
        date_ms: summary.date_ms,
        snippet: summary.snippet.clone(),
        status: "parsed",
        body_html,
        body_plain,
        inline_images,
        attachments,
        raw_text: None,
    }
}

/// Replaces every resolvable `cid:` reference with a sentinel token and
/// collects the referenced image parts once each. Unresolvable references
/// and non-image parts are left for the sanitizer to drop.
fn mark_cid_images(html: &str, parsed: &ParsedMessage) -> (String, Vec<InlineImageDto>) {
    let mut out = String::with_capacity(html.len());
    let mut images: Vec<InlineImageDto> = Vec::new();
    let mut tokens: HashMap<String, String> = HashMap::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    let mut copied = 0usize;
    while let Some(found) = lower[cursor..].find("cid:") {
        let start = cursor + found;
        let reference_start = start + "cid:".len();
        let mut reference_end = reference_start;
        while reference_end < html.len()
            && !matches!(
                html.as_bytes()[reference_end],
                b'"' | b'\'' | b'>' | b' ' | b'\t' | b'\n' | b'\r'
            )
        {
            reference_end += 1;
        }
        let reference = &html[reference_start..reference_end];
        let Some(mime_type) = parsed
            .part_by_content_id(reference)
            .and_then(|part| safe_image_mime(&part.content_type))
        else {
            cursor = reference_start;
            continue;
        };
        let token = tokens
            .entry(reference.to_owned())
            .or_insert_with(|| {
                let token = format!("{CID_TOKEN_PREFIX}{}__", images.len());
                let data_url = format!(
                    "data:{};base64;{}",
                    mime_type,
                    BASE64_STANDARD.encode(
                        &parsed
                            .part_by_content_id(reference)
                            .expect("checked above")
                            .body
                    )
                );
                images.push(InlineImageDto {
                    token: token.clone(),
                    data_url,
                });
                token
            })
            .clone();
        out.push_str(&html[copied..start]);
        out.push_str(&token);
        copied = reference_end;
        cursor = reference_end;
    }
    out.push_str(&html[copied..]);
    (out, images)
}

/// Only concrete image types become frame-resolvable data URLs; type
/// parameters never reach the token, so the data URL stays exact.
fn safe_image_mime(content_type: &str) -> Option<String> {
    let mime = content_type.split(';').next()?.trim().to_ascii_lowercase();
    let subtype = mime.strip_prefix("image/")?;
    let valid = !subtype.is_empty()
        && subtype
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then_some(mime)
}

fn header_values(parsed: &ParsedMessage, name: &str) -> Vec<String> {
    parsed
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name))
        .flat_map(|header| split_address_list(&header.value))
        .collect()
}

/// Splits a comma-separated address list without breaking inside quoted
/// display names or parenthesized comments: both may legally contain commas
/// (RFC 5322 phrase and comment syntax), so a plain `split(',')` would tear
/// `"Doe, John" <john@example.com>` into fragments. RFC 5322 quoted-pairs
/// (`\X`) apply inside comments too, so an escaped `)` must not close a
/// comment and expose a comma that would split the list.
fn split_address_list(value: &str) -> Vec<String> {
    let mut recipients = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut paren_depth = 0usize;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            escaped = false;
            current.push(ch);
            continue;
        }
        match ch {
            '\\' if in_quotes || paren_depth > 0 => {
                escaped = true;
                current.push(ch);
            }
            '"' if paren_depth == 0 => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '(' if !in_quotes => {
                paren_depth += 1;
                current.push(ch);
            }
            ')' if !in_quotes && paren_depth > 0 => {
                paren_depth -= 1;
                current.push(ch);
            }
            ',' if !in_quotes && paren_depth == 0 => {
                recipients.push(current.trim().to_owned());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    recipients.push(current.trim().to_owned());
    recipients
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use runegale_domain::{Account, AccountStatus, Provider};
    use runegale_gmail::api::{Message, MessageBodyData, MessageHeader, MessagePart, Thread};
    use runegale_store::{AccountRepo, ThreadRecord, ThreadRepo};
    use runegale_sync::store_thread_bodies;
    use tempfile::TempDir;

    /// Command-level harness: the real `AppState` over a temp data dir, so
    /// these tests drive the same page derivation the IPC command uses.
    fn harness() -> (TempDir, AppState) {
        let dir = TempDir::new().expect("temp dir");
        let state = AppState::new(dir.path()).expect("app state");
        (dir, state)
    }

    fn seed_threads(state: &AppState, account_id: &str, count: usize) {
        let conn = state.db().lock().expect("db lock");
        AccountRepo::upsert(
            &conn,
            &Account {
                id: account_id.to_owned(),
                provider: Provider::Gmail,
                email: format!("{account_id}@example.com"),
                display_name: account_id.to_uppercase(),
                status: AccountStatus::UpToDate,
            },
        )
        .expect("seed account");
        for index in 0..count {
            ThreadRepo::upsert(
                &conn,
                &ThreadRecord {
                    id: format!("thread-{index}"),
                    account_id: account_id.to_owned(),
                    provider_thread_id: format!("prov-thread-{index}"),
                    subject: format!("Subject {index}"),
                    snippet: format!("Snippet {index}"),
                    // Distinct dates keep the keyset cursor unambiguous.
                    latest_date_ms: 1_700_000_000_000 - i64::try_from(index).expect("fits"),
                    sync_order: i64::try_from(index).expect("fits"),
                },
            )
            .expect("seed thread");
        }
    }

    #[test]
    fn threads_list_exactly_at_page_limit_advertises_no_cursor() {
        let (_dir, state) = harness();
        seed_threads(&state, "acc-1", THREADS_LIST_PAGE_SIZE as usize);

        let page = threads_list_page(&state, "acc-1", None, None, None).expect("page");

        assert_eq!(page.items.len(), THREADS_LIST_PAGE_SIZE as usize);
        // The boundary #81 pins: total == page_limit, so the probe row does
        // not exist and no cursor may be advertised.
        assert_eq!(page.next_cursor, None);
    }

    #[test]
    fn threads_list_one_row_past_page_limit_advertises_cursor_that_drains() {
        let (_dir, state) = harness();
        seed_threads(&state, "acc-1", THREADS_LIST_PAGE_SIZE as usize + 1);

        let first = threads_list_page(&state, "acc-1", None, None, None).expect("first page");
        assert_eq!(first.items.len(), THREADS_LIST_PAGE_SIZE as usize);
        let last = first.items.last().expect("last item");
        let cursor = first
            .next_cursor
            .expect("cursor when a row remains past the page");
        assert_eq!(cursor.latest_date_ms, last.latest_date_ms);
        // Seeded sync_order equals the thread index, so the cursor must
        // carry the last row's ordering key, not the first.
        assert_eq!(cursor.sync_order, THREADS_LIST_PAGE_SIZE as i64 - 1);

        let second =
            threads_list_page(&state, "acc-1", None, Some(cursor), None).expect("second page");
        assert_eq!(second.items.len(), 1);
        assert_eq!(
            second.items[0].id,
            format!("thread-{}", THREADS_LIST_PAGE_SIZE)
        );
        assert_eq!(second.next_cursor, None);
    }

    #[test]
    fn threads_list_short_final_page_stops_advertising_a_cursor() {
        let (_dir, state) = harness();
        seed_threads(&state, "acc-1", 12);

        let first = threads_list_page(&state, "acc-1", None, None, Some(10)).expect("first page");
        assert_eq!(first.items.len(), 10);
        let cursor = first
            .next_cursor
            .expect("cursor while rows remain past the page");

        let second =
            threads_list_page(&state, "acc-1", None, Some(cursor), Some(10)).expect("second page");
        assert_eq!(second.items.len(), 2);
        assert_eq!(second.next_cursor, None);
    }

    #[test]
    fn recipient_split_keeps_commas_inside_display_names_and_comments() {
        let parsed = parse_message(
            b"From: alice@example.com\r\n\
              To: \"Doe, John\" <john@example.com>, \"Smith, Jane\" <jane@example.com>, \
              Bob (bobby, jr) <bob@example.com>\r\nSubject: hi\r\n\r\nhello",
        );
        assert_eq!(parsed.status, ParseStatus::Parsed);
        assert_eq!(
            header_values(&parsed, "To"),
            vec![
                "\"Doe, John\" <john@example.com>".to_owned(),
                "\"Smith, Jane\" <jane@example.com>".to_owned(),
                "Bob (bobby, jr) <bob@example.com>".to_owned(),
            ]
        );
        assert!(header_values(&parsed, "Cc").is_empty());
    }

    #[test]
    fn recipient_split_keeps_escaped_paren_inside_comment() {
        // RFC 5322 quoted-pairs apply inside comments too, so the `\)` in the
        // display name must not close the comment and split the address list.
        let recipients = split_address_list("Bob (a\\) , b) <bob@example.com>, carol@example.com");
        assert_eq!(
            recipients,
            vec![
                "Bob (a\\) , b) <bob@example.com>".to_owned(),
                "carol@example.com".to_owned(),
            ]
        );
    }

    #[test]
    fn cid_images_round_trip_from_gmail_payload_through_sync_to_frame() {
        // #69 end to end: a Gmail-style payload with an inline image must
        // survive sync's MIME rebuild, mailcore's parse, and the IPC
        // `cid:` token pass, ending as a frame-resolvable data URL.
        let (_dir, state) = harness();
        let conn = state.db().lock().expect("db lock");
        AccountRepo::upsert(
            &conn,
            &Account {
                id: "acc-1".to_owned(),
                provider: Provider::Gmail,
                email: "acc-1@example.com".to_owned(),
                display_name: "ACC-1".to_owned(),
                status: AccountStatus::UpToDate,
            },
        )
        .expect("seed account");
        ThreadRepo::upsert(
            &conn,
            &ThreadRecord {
                id: "acc-1:prov-thr-1".to_owned(),
                account_id: "acc-1".to_owned(),
                provider_thread_id: "prov-thr-1".to_owned(),
                subject: "cid".to_owned(),
                snippet: "snippet".to_owned(),
                latest_date_ms: 1_700_000_000_000,
                sync_order: 0,
            },
        )
        .expect("seed thread");

        let png: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let thread = Thread {
            id: "prov-thr-1".to_owned(),
            history_id: None,
            messages: vec![Message {
                id: "gmsg-1".to_owned(),
                thread_id: "prov-thr-1".to_owned(),
                snippet: Some("look".to_owned()),
                history_id: None,
                label_ids: Vec::new(),
                internal_date: Some("1700000000000".to_owned()),
                payload: Some(MessagePart {
                    part_id: None,
                    mime_type: Some("multipart/mixed".to_owned()),
                    filename: None,
                    headers: vec![
                        MessageHeader {
                            name: "From".to_owned(),
                            value: "alice@example.com".to_owned(),
                        },
                        MessageHeader {
                            name: "To".to_owned(),
                            value: "bob@example.com".to_owned(),
                        },
                        MessageHeader {
                            name: "Subject".to_owned(),
                            value: "cid test".to_owned(),
                        },
                        MessageHeader {
                            name: "Date".to_owned(),
                            value: "Mon, 01 Jan 2024 00:00:00 +0000".to_owned(),
                        },
                    ],
                    body: None,
                    parts: vec![
                        MessagePart {
                            part_id: None,
                            mime_type: Some("text/html".to_owned()),
                            filename: None,
                            headers: Vec::new(),
                            body: Some(MessageBodyData {
                                attachment_id: None,
                                size: None,
                                data: Some(
                                    BASE64_STANDARD
                                        .encode("<p>hi <img src=\"cid:logo@example.com\"></p>"),
                                ),
                            }),
                            parts: Vec::new(),
                        },
                        MessagePart {
                            part_id: None,
                            mime_type: Some("image/png".to_owned()),
                            filename: None,
                            headers: vec![MessageHeader {
                                name: "Content-Id".to_owned(),
                                value: "<logo@example.com>".to_owned(),
                            }],
                            body: Some(MessageBodyData {
                                attachment_id: None,
                                size: None,
                                data: Some(BASE64_STANDARD.encode(png)),
                            }),
                            parts: Vec::new(),
                        },
                    ],
                }),
            }],
        };
        store_thread_bodies(&conn, "acc-1", "prov-thr-1", &thread).expect("store bodies");

        let messages = MessageRepo::list_full_by_thread(&conn, "acc-1", "prov-thr-1")
            .expect("read stored thread");
        assert_eq!(messages.len(), 1);
        let raw = messages[0].raw.as_deref().expect("raw MIME stored");
        let parsed = parse_message(raw);
        assert_eq!(parsed.status, ParseStatus::Parsed);
        let html = parsed.html.as_deref().expect("html body");
        assert!(html.contains("cid:logo@example.com"), "{html}");

        let (marked, images) = mark_cid_images(html, &parsed);
        assert!(!marked.contains("cid:"), "{marked}");
        assert_eq!(images.len(), 1);
        assert!(marked.contains(&images[0].token), "{marked}");
        assert_eq!(
            images[0].data_url,
            format!("data:image/png;base64;{}", BASE64_STANDARD.encode(png))
        );
    }
}
