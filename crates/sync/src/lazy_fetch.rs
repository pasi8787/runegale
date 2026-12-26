use rusqlite::{params, Connection};
use runegale_gmail::api::{GmailApi, MessageFormat, Thread};
use runegale_gmail::retry::{QuotaRetryPolicy, with_quota_retry};

use crate::initial::{MessageStoreOutcome, SyncError, store_message};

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
        if let Some(messages) = self.cached_body_count(provider_thread_id)? {
            return Ok(LazyFetchOutcome::Cached { messages });
        }
        let policy = self.policy.clone();
        let thread: Thread = with_quota_retry(&policy, || {
            self.api
                .get_thread(provider_thread_id, MessageFormat::Full)
        })
        .await?;
        let mut stored = 0;
        for message in &thread.messages {
            match store_message(self.conn, self.account_id, provider_thread_id, message)? {
                MessageStoreOutcome::Stored => stored += 1,
                MessageStoreOutcome::SkippedMalformed => {
                    tracing::warn!(
                        account_id = self.account_id,
                        provider_message_id = %message.id,
                        "skipping malformed message during lazy body fetch"
                    );
                }
            }
        }
        Ok(LazyFetchOutcome::Fetched { messages: stored })
    }

    /// `Some(count)` when every cached message of the thread carries a body;
    /// `None` when the thread is uncached or only partially cached.
    fn cached_body_count(&self, provider_thread_id: &str) -> Result<Option<usize>, SyncError> {
        let account_id = self.account_id;
        let thread_row_id = format!("{account_id}:{provider_thread_id}");
        let (total, stored): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(raw_state = ?3), 0)
             FROM messages
             WHERE account_id = ?1 AND thread_id = ?2",
            params![self.account_id, thread_row_id, "stored"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if total > 0 && total == stored {
            Ok(usize::try_from(total).ok())
        } else {
            Ok(None)
        }
    }
}