use std::collections::HashMap;
use std::time::Duration;

use rusqlite::{params, Connection};
use serde::Deserialize;

use runegale_domain::{AccountStatus, ApiError, ApiErrorCode};
use runegale_gmail::api::{
    GmailApi, HistoryLabelDelta, HistoryMessageDeleted, HistoryPage, HistoryRecord, Message,
    MessageFormat, Thread,
};
use runegale_gmail::backoff::{self, Rng};
use runegale_gmail::retry::{with_quota_retry, QuotaRetryPolicy};
use runegale_store::{
    delete_and_resync, AccountRepo, LabelRecord, LabelRepo, MessageLabelRepo, SyncStateRepo,
    ThreadRepo,
};

use crate::initial::{store_message, thread_record, InitialCursor, MessageStoreOutcome, SyncError};

pub const DEFAULT_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Consecutive persistent (non-transient) API failures after which an
/// incremental poll escalates to a full resync instead of backing off
/// forever (#79). Transient errors (Quota/Network) never escalate here and
/// never count toward the threshold; they keep backing off until the next
/// success or a persistent error.
const PERSISTENT_FAILURE_RESYNC_THRESHOLD: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollOutcome {
    Applied {
        history_id: String,
        records_applied: u64,
    },
    UpToDate,
    NotDue {
        next_poll_at_ms: i64,
    },
    BackingOff {
        until_ms: i64,
    },
    BackedOff {
        backoff_until_ms: i64,
        delay_ms: u64,
    },
    NeedsInitialSync,
    ResyncRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncHealth {
    UpToDate,
    SyncingSlowly,
}

impl SyncHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "up-to-date",
            Self::SyncingSlowly => "syncing-slowly",
        }
    }
}

pub fn sync_health(backoff_until_ms: Option<i64>, now_ms: i64) -> SyncHealth {
    match backoff_until_ms {
        Some(until) if until > now_ms => SyncHealth::SyncingSlowly,
        _ => SyncHealth::UpToDate,
    }
}

// The poller rewrites progress_json on every tick, so it must merge into the
// stored object instead of replacing it: the initial sync keeps phase, stage,
// and metadata_done there, and clobbering them would erase the one-shot
// ADR-0010 heal state and misread the account as un-synced.
fn incremental_progress_json(existing: &str, attempts: u32, persistent_attempts: u32) -> String {
    let mut value = serde_json::from_str::<serde_json::Value>(existing)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let map = value.as_object_mut().expect("object value");
    map.insert("phase".to_owned(), serde_json::json!("incremental"));
    map.insert("attempts".to_owned(), serde_json::json!(attempts));
    map.insert(
        "persistent_attempts".to_owned(),
        serde_json::json!(persistent_attempts),
    );
    serde_json::to_string(&value).expect("progress json is always serializable")
}

#[derive(Debug, Default, Deserialize)]
struct StoredProgress {
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    persistent_attempts: u32,
}

fn load_progress(conn: &Connection, account_id: &str) -> Result<StoredProgress, SyncError> {
    let state = SyncStateRepo::ensure(conn, account_id)?;
    Ok(serde_json::from_str::<StoredProgress>(&state.progress_json).unwrap_or_default())
}

struct PreparedRecord {
    messages: Vec<Message>,
    labels_added: Vec<HistoryLabelDelta>,
    labels_removed: Vec<HistoryLabelDelta>,
    messages_deleted: Vec<HistoryMessageDeleted>,
}

enum FetchOutcome {
    Pages(Vec<PreparedRecord>, String),
    Resync,
    BackedOff {
        backoff_until_ms: i64,
        delay_ms: u64,
    },
}

pub struct IncrementalSync<'a, A: GmailApi> {
    api: &'a A,
    conn: &'a mut Connection,
    account_id: &'a str,
    base_delay: Duration,
    max_delay: Duration,
    rng: Option<&'a mut dyn Rng>,
}

impl<'a, A: GmailApi> IncrementalSync<'a, A> {
    pub fn new(api: &'a A, conn: &'a mut Connection, account_id: &'a str) -> Self {
        Self {
            api,
            conn,
            account_id,
            base_delay: DEFAULT_BACKOFF_BASE,
            max_delay: DEFAULT_BACKOFF_MAX,
            rng: None,
        }
    }

    pub fn with_backoff(mut self, base: Duration, max: Duration) -> Self {
        self.base_delay = base;
        self.max_delay = max;
        self
    }

    pub fn with_rng(mut self, rng: &'a mut dyn Rng) -> Self {
        self.rng = Some(rng);
        self
    }

    /// One poll: fetch the next history batch from `state.history_id` and
    /// commit it together with the new cursor in a single transaction, so a
    /// crash replays at most the last batch.
    pub async fn run(
        &mut self,
        now_ms: i64,
        bypass_backoff: bool,
    ) -> Result<PollOutcome, SyncError> {
        let state = SyncStateRepo::ensure(self.conn, self.account_id)?;
        if !bypass_backoff {
            if let Some(until) = state.backoff_until_ms {
                if until > now_ms {
                    return Ok(PollOutcome::BackingOff { until_ms: until });
                }
            }
        }
        let Some(start_history_id) = state.history_id.clone() else {
            tracing::info!(
                account_id = self.account_id,
                reason = "missing-history-cursor",
                "incremental poll skipped; initial sync required"
            );
            return Ok(PollOutcome::NeedsInitialSync);
        };
        // A phase-C abort leaves history_id persisted; without the completion
        // flag the poller would commit empty batches and report UpToDate (#78).
        if !initial_sync_completed(state.initial_cursor_json.as_deref()) {
            tracing::info!(
                account_id = self.account_id,
                reason = "initial-sync-incomplete",
                "incremental poll skipped; initial sync required"
            );
            return Ok(PollOutcome::NeedsInitialSync);
        }

        let (records, new_history_id) = match self.fetch_history(&start_history_id, now_ms).await? {
            FetchOutcome::Pages(records, new_history_id) => (records, new_history_id),
            FetchOutcome::Resync => return Ok(PollOutcome::ResyncRequested),
            FetchOutcome::BackedOff {
                backoff_until_ms,
                delay_ms,
            } => {
                return Ok(PollOutcome::BackedOff {
                    backoff_until_ms,
                    delay_ms,
                });
            }
        };

        let records_applied = records.len() as u64;
        let tx = self.conn.transaction()?;
        for record in &records {
            apply_record(&tx, self.account_id, record)?;
        }
        SyncStateRepo::save_cursor(
            &tx,
            self.account_id,
            Some(&new_history_id),
            state.initial_cursor_json.as_deref(),
            &incremental_progress_json(&state.progress_json, 0, 0),
        )?;
        SyncStateRepo::set_backoff_until(&tx, self.account_id, None)?;
        tx.commit()?;
        AccountRepo::set_status(self.conn, self.account_id, AccountStatus::UpToDate)?;

        tracing::info!(
            account_id = self.account_id,
            records_applied,
            history_id = %new_history_id,
            "incremental history batch committed"
        );

        if records.is_empty() {
            tracing::info!(
                account_id = self.account_id,
                history_id = %new_history_id,
                "incremental poll found no new changes"
            );
            Ok(PollOutcome::UpToDate)
        } else {
            Ok(PollOutcome::Applied {
                history_id: new_history_id,
                records_applied,
            })
        }
    }

    async fn fetch_history(&mut self, start: &str, now_ms: i64) -> Result<FetchOutcome, SyncError> {
        let mut records: Vec<HistoryRecord> = Vec::new();
        let mut page_token: Option<String> = None;
        let mut new_history_id: Option<String> = None;
        loop {
            let page: HistoryPage = match self.api.list_history(start, page_token.as_deref()).await
            {
                Ok(page) => page,
                Err(error) => return self.handle_api_error(error, now_ms),
            };
            records.extend(page.history);
            if let Some(history_id) = page.history_id {
                new_history_id = Some(history_id);
            }
            page_token = page.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        let last_record_id = records.last().map(|record| record.id.clone());
        let new_history_id = new_history_id
            .or(last_record_id)
            .unwrap_or_else(|| start.to_owned());

        let mut prepared = Vec::with_capacity(records.len());
        let quota_policy = QuotaRetryPolicy::default();
        for record in records {
            let mut messages = Vec::with_capacity(record.messages_added.len());
            for added in &record.messages_added {
                let full = match &added.message.payload {
                    Some(_) => added.message.clone(),
                    None => {
                        let api = self.api;
                        match with_quota_retry(&quota_policy, || {
                            api.get_message(&added.message.id, MessageFormat::Full)
                        })
                        .await
                        {
                            Ok(message) => message,
                            Err(error) => return self.handle_api_error(error, now_ms),
                        }
                    }
                };
                messages.push(full);
            }
            prepared.push(PreparedRecord {
                messages,
                labels_added: record.labels_added,
                labels_removed: record.labels_removed,
                messages_deleted: record.messages_deleted,
            });
        }
        Ok(FetchOutcome::Pages(prepared, new_history_id))
    }

    fn handle_api_error(
        &mut self,
        error: ApiError,
        now_ms: i64,
    ) -> Result<FetchOutcome, SyncError> {
        // InvalidGrant is returned as Err(SyncError::Api) rather than backed
        // off or escalated: SyncPoller::tick relays it unchanged to the
        // account worker, where src-tauri/src/state.rs maps it to
        // ReauthRequired and exits the poll loop (#79 review).
        if error.code() == ApiErrorCode::InvalidGrant {
            return Err(SyncError::Api(error));
        }
        if error.code() == ApiErrorCode::NotFound
            && error.params().get("resource").map(String::as_str) == Some("history")
        {
            delete_and_resync(self.conn, self.account_id)?;
            tracing::warn!(
                account_id = self.account_id,
                "history id no longer valid; cache wiped for full resync"
            );
            return Ok(FetchOutcome::Resync);
        }
        let progress = load_progress(self.conn, self.account_id)?;
        let attempts = progress.attempts + 1;
        if matches!(error.code(), ApiErrorCode::Quota | ApiErrorCode::Network) {
            return self.back_off(
                &error,
                now_ms,
                "rate limited or server error; backing off",
                attempts,
                progress.persistent_attempts,
            );
        }
        let persistent_attempts = progress.persistent_attempts + 1;
        if persistent_attempts >= PERSISTENT_FAILURE_RESYNC_THRESHOLD {
            delete_and_resync(self.conn, self.account_id)?;
            tracing::warn!(
                account_id = self.account_id,
                persistent_attempts,
                code = error.code().as_str(),
                "persistent api error; cache wiped for full resync"
            );
            return Ok(FetchOutcome::Resync);
        }
        self.back_off(
            &error,
            now_ms,
            "persistent api error; backing off before resync escalation",
            attempts,
            persistent_attempts,
        )
    }

    fn back_off(
        &mut self,
        error: &ApiError,
        now_ms: i64,
        reason: &'static str,
        attempts: u32,
        persistent_attempts: u32,
    ) -> Result<FetchOutcome, SyncError> {
        let delay = self.next_delay(attempts);
        let backoff_until_ms = now_ms + i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        SyncStateRepo::set_backoff_until(self.conn, self.account_id, Some(backoff_until_ms))?;
        let state = SyncStateRepo::ensure(self.conn, self.account_id)?;
        SyncStateRepo::save_cursor(
            self.conn,
            self.account_id,
            state.history_id.as_deref(),
            state.initial_cursor_json.as_deref(),
            &incremental_progress_json(&state.progress_json, attempts, persistent_attempts),
        )?;
        AccountRepo::set_status(self.conn, self.account_id, AccountStatus::Syncing)?;
        tracing::warn!(
            account_id = self.account_id,
            attempt = attempts,
            backoff_until_ms,
            code = error.code().as_str(),
            reason,
            "incremental poll backed off after api error"
        );
        let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        Ok(FetchOutcome::BackedOff {
            backoff_until_ms,
            delay_ms,
        })
    }

    fn next_delay(&mut self, attempts: u32) -> Duration {
        let exponent = attempts.saturating_sub(1);
        match self.rng.as_deref_mut() {
            Some(rng) => backoff::next_delay_with(exponent, self.base_delay, self.max_delay, rng),
            None => backoff::next_delay(exponent, self.base_delay, self.max_delay),
        }
    }
}

fn initial_sync_completed(cursor_json: Option<&str>) -> bool {
    cursor_json
        .and_then(|json| serde_json::from_str::<InitialCursor>(json).ok())
        .is_some_and(|cursor| cursor.completed)
}

fn apply_record(
    conn: &Connection,
    account_id: &str,
    record: &PreparedRecord,
) -> Result<(), SyncError> {
    let mut messages_by_thread: HashMap<&str, Vec<&Message>> = HashMap::new();
    for message in &record.messages {
        messages_by_thread
            .entry(message.thread_id.as_str())
            .or_default()
            .push(message);
    }
    for (provider_thread_id, messages) in &messages_by_thread {
        refresh_thread(conn, account_id, provider_thread_id, messages)?;
    }
    for message in &record.messages {
        match store_message(conn, account_id, &message.thread_id, message)? {
            MessageStoreOutcome::Stored => {}
            MessageStoreOutcome::SkippedMalformed => {
                tracing::warn!(
                    account_id,
                    provider_message_id = %message.id,
                    "skipping malformed message from history batch"
                );
            }
        }
        for label_id in &message.label_ids {
            ensure_label(conn, account_id, label_id)?;
            MessageLabelRepo::add(
                conn,
                account_id,
                &message.id,
                &label_row_id(account_id, label_id),
            )?;
        }
    }
    for delta in &record.labels_added {
        ensure_label(conn, account_id, &delta.id)?;
        let row_id = label_row_id(account_id, &delta.id);
        for message_id in &delta.message_ids {
            MessageLabelRepo::add(conn, account_id, message_id, &row_id)?;
        }
    }
    for delta in &record.labels_removed {
        let row_id = label_row_id(account_id, &delta.id);
        for message_id in &delta.message_ids {
            MessageLabelRepo::remove(conn, account_id, message_id, &row_id)?;
        }
    }
    for deleted in &record.messages_deleted {
        delete_message(conn, account_id, &deleted.message_id)?;
    }
    Ok(())
}

fn refresh_thread(
    conn: &Connection,
    account_id: &str,
    provider_thread_id: &str,
    messages: &[&Message],
) -> Result<(), SyncError> {
    // History can reference threads this account never listed; inserting a
    // synthetic record keeps the messages FK valid until a full sync replaces
    // the metadata, while an existing thread gets its stale subject/snippet/
    // latest_date_ms refreshed so the newest-first list reorders.
    let thread = Thread {
        id: (*provider_thread_id).to_owned(),
        history_id: None,
        messages: messages.iter().map(|message| (*message).clone()).collect(),
    };
    let mut record = thread_record(account_id, &thread);
    let current_latest: Option<i64> = conn
        .query_row(
            "SELECT latest_date_ms FROM threads WHERE id = ?1",
            params![record.id],
            |row| row.get(0),
        )
        .ok();
    // The store upsert overwrites unconditionally and a batch may carry a
    // message older than the thread's newest one.
    if let Some(current_latest) = current_latest {
        record.latest_date_ms = record.latest_date_ms.max(current_latest);
    } else {
        // A synthetic record must not reuse phase B's 0..n-1 numbering: a
        // (latest_date_ms, sync_order) collision would make the list cursor
        // skip rows. Unique negative orders keep paging deterministic for
        // dated and undated synthetics alike.
        record.sync_order = conn.query_row(
            "SELECT COALESCE(MIN(sync_order), 0) - 1 FROM threads WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )?;
    }
    ThreadRepo::upsert(conn, &record)?;
    Ok(())
}

fn delete_message(
    conn: &Connection,
    account_id: &str,
    provider_message_id: &str,
) -> Result<(), SyncError> {
    let thread_row_id: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
            params![account_id, provider_message_id],
            |row| row.get(0),
        )
        .ok();
    // The schema declares no foreign keys, so child rows are removed by hand.
    conn.execute(
        "DELETE FROM message_labels
         WHERE message_id IN (SELECT id FROM messages
                              WHERE account_id = ?1 AND provider_message_id = ?2)",
        params![account_id, provider_message_id],
    )?;
    conn.execute(
        "DELETE FROM message_parts
         WHERE message_id IN (SELECT id FROM messages
                              WHERE account_id = ?1 AND provider_message_id = ?2)",
        params![account_id, provider_message_id],
    )?;
    conn.execute(
        "DELETE FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
        params![account_id, provider_message_id],
    )?;
    if let Some(thread_row_id) = thread_row_id {
        conn.execute(
            "UPDATE threads SET unread_count = (
                SELECT COUNT(*) FROM messages m
                WHERE m.thread_id = threads.id AND m.unread = 1
             )
             WHERE id = ?1",
            params![thread_row_id],
        )?;
    }
    Ok(())
}

fn ensure_label(
    conn: &Connection,
    account_id: &str,
    provider_label_id: &str,
) -> Result<(), SyncError> {
    if LabelRepo::get_by_provider_id(conn, account_id, provider_label_id)?.is_none() {
        LabelRepo::upsert(
            conn,
            &LabelRecord {
                id: label_row_id(account_id, provider_label_id),
                account_id: account_id.to_owned(),
                provider_label_id: provider_label_id.to_owned(),
                name: provider_label_id.to_owned(),
                kind: "system".to_owned(),
            },
        )?;
    }
    Ok(())
}

fn label_row_id(account_id: &str, provider_label_id: &str) -> String {
    format!("{account_id}:{provider_label_id}")
}

#[cfg(test)]
mod tests {
    use runegale_domain::{Account, AccountStatus, Provider};
    use runegale_store::{open_db, AccountRepo, SyncStateRepo};

    use super::{incremental_progress_json, load_progress};

    #[test]
    fn incremental_progress_merge_preserves_initial_sync_fields() {
        let merged = incremental_progress_json(
            r#"{"phase":"initial","stage":"done","metadata_done":true}"#,
            2,
            1,
        );
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid json");
        assert_eq!(parsed["phase"], serde_json::json!("incremental"));
        assert_eq!(parsed["stage"], serde_json::json!("done"));
        assert_eq!(parsed["metadata_done"], serde_json::json!(true));
        assert_eq!(parsed["attempts"], serde_json::json!(2));
        assert_eq!(parsed["persistent_attempts"], serde_json::json!(1));
    }

    #[test]
    fn incremental_progress_merge_tolerates_missing_or_invalid_existing() {
        for existing in ["", "not json", "null", "[]", "{}"] {
            let merged = incremental_progress_json(existing, 0, 0);
            let parsed: serde_json::Value = serde_json::from_str(&merged).expect("valid json");
            assert_eq!(parsed["phase"], serde_json::json!("incremental"));
            assert_eq!(parsed["attempts"], serde_json::json!(0));
            assert_eq!(parsed["persistent_attempts"], serde_json::json!(0));
        }
    }

    #[test]
    fn legacy_progress_json_loads_with_defaults() {
        // Rows written before persistent_attempts existed carry only this
        // shape; they must deserialize instead of silently resetting to zero.
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_db(&dir.path().join("sync.sqlite3")).expect("open db");
        AccountRepo::upsert(
            &conn,
            &Account {
                id: "acct-1".to_owned(),
                provider: Provider::Gmail,
                email: "user@example.com".to_owned(),
                display_name: "Test User".to_owned(),
                status: AccountStatus::Connected,
            },
        )
        .expect("seed account");
        SyncStateRepo::ensure(&conn, "acct-1").expect("ensure sync state");
        SyncStateRepo::save_cursor(
            &conn,
            "acct-1",
            None,
            None,
            r#"{"phase":"incremental","attempts":2}"#,
        )
        .expect("seed legacy progress");

        let progress = load_progress(&conn, "acct-1").expect("load progress");
        assert_eq!(progress.attempts, 2);
        assert_eq!(progress.persistent_attempts, 0);
    }
}
