use runegale_gmail::api::{GmailApi, MessageFormat, Thread};
use runegale_gmail::retry::{with_quota_retry, QuotaRetryPolicy};
use runegale_store::StoreError;
use rusqlite::{params, Connection};

use crate::initial::{store_message, MessageStoreOutcome, SyncError};

/// Result of ensuring a thread's bodies are cached (ADR 0009 step 3, #77).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LazyFetchOutcome {
    Cached { messages: usize },
    Fetched { messages: usize },
}

/// Fetches message bodies on open and caches them permanently: a fully cached
/// thread costs zero network calls, an uncached one costs exactly one
/// `threads.get(full)` behind quota-aware retry.
pub struct LazyBodyFetch<'a, A: GmailApi> {
    api: &'a A,
    conn: &'a mut Connection,
    account_id: &'a str,
    policy: QuotaRetryPolicy,
}

impl<'a, A: GmailApi> LazyBodyFetch<'a, A> {
    pub fn new(api: &'a A, conn: &'a mut Connection, account_id: &'a str) -> Self {
        Self {
            api,
            conn,
            account_id,
            policy: QuotaRetryPolicy::default(),
        }
    }

    pub fn with_policy(mut self, policy: QuotaRetryPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Ensures every message of the thread has a cached body.
    pub async fn ensure_thread_bodies(
        &mut self,
        provider_thread_id: &str,
    ) -> Result<LazyFetchOutcome, SyncError> {
        if let Some(messages) =
            cached_thread_bodies(self.conn, self.account_id, provider_thread_id)?
        {
            return Ok(LazyFetchOutcome::Cached { messages });
        }
        let policy = self.policy.clone();
        let thread: Thread = with_quota_retry(&policy, || {
            self.api.get_thread(provider_thread_id, MessageFormat::Full)
        })
        .await?;
        let messages =
            store_thread_bodies(self.conn, self.account_id, provider_thread_id, &thread)?;
        Ok(LazyFetchOutcome::Fetched { messages })
    }
}

/// `Some(count)` when every message of the thread is resolved: a cached body
/// (`stored`) or the `no_body` terminal marker. `None` while any known
/// message still needs a fetch. Empty threads resolve only through the
/// `bodies_empty` marker set after a fetch, so an index-only thread fetches
/// exactly once.
pub fn cached_thread_bodies(
    conn: &Connection,
    account_id: &str,
    provider_thread_id: &str,
) -> Result<Option<usize>, SyncError> {
    let thread_row_id = format!("{account_id}:{provider_thread_id}");
    let (total, resolved): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(raw_state IN ('stored', 'no_body')), 0)
         FROM messages
         WHERE account_id = ?1 AND thread_id = ?2",
        params![account_id, thread_row_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if total > 0 {
        if total == resolved {
            return Ok(usize::try_from(total).ok());
        }
        return Ok(None);
    }
    let marker: i64 = conn.query_row(
        "SELECT COALESCE(MAX(bodies_empty), 0) FROM threads WHERE id = ?1",
        params![thread_row_id],
        |row| row.get(0),
    )?;
    Ok((marker == 1).then_some(0))
}

/// Persists every message of a fetched thread and marks the thread terminal:
/// messages without a cacheable body become `no_body` rows and empty threads
/// get the `bodies_empty` marker, so later opens never refetch this thread.
pub fn store_thread_bodies(
    conn: &Connection,
    account_id: &str,
    provider_thread_id: &str,
    thread: &Thread,
) -> Result<usize, SyncError> {
    for message in &thread.messages {
        match store_message(conn, account_id, provider_thread_id, message)? {
            MessageStoreOutcome::Stored => {}
            MessageStoreOutcome::SkippedMalformed => {
                tracing::warn!(
                    account_id,
                    provider_message_id = %message.id,
                    "skipping malformed message during lazy body fetch"
                );
            }
        }
    }
    if thread.messages.is_empty() {
        let changed = conn.execute(
            "UPDATE threads SET bodies_empty = 1 WHERE id = ?1",
            params![format!("{account_id}:{provider_thread_id}")],
        )?;
        if changed == 0 {
            // No indexed row exists to hold the marker, and silently
            // succeeding would refetch this thread on every open; the
            // non-empty path already fails via the messages foreign key.
            return Err(SyncError::Store(StoreError::InvalidValue(format!(
                "thread {account_id}:{provider_thread_id} is not indexed"
            ))));
        }
    }
    Ok(thread.messages.len())
}
