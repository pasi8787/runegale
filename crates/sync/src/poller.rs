use std::time::Duration;

use rusqlite::Connection;

use runegale_gmail::api::GmailApi;
use runegale_gmail::backoff::Rng;
use runegale_store::SyncStateRepo;

use crate::incremental::{IncrementalSync, PollOutcome, DEFAULT_BACKOFF_BASE, DEFAULT_BACKOFF_MAX};
use crate::initial::SyncError;

/// Scheduled poll cadence for issue #61.
pub const POLL_INTERVAL_MS: i64 = 30_000;
/// G3 requires new mail to become visible in under 60 s, so no configured
/// interval may push the effective cadence past this bound.
pub const MAX_POLL_INTERVAL_MS: i64 = 60_000;

pub struct SyncPoller<'a, A: GmailApi> {
    api: &'a A,
    conn: &'a mut Connection,
    account_id: &'a str,
    interval_ms: i64,
    base_delay: Duration,
    max_delay: Duration,
    rng: Option<&'a mut dyn Rng>,
}

impl<'a, A: GmailApi> SyncPoller<'a, A> {
    pub fn new(api: &'a A, conn: &'a mut Connection, account_id: &'a str) -> Self {
        Self {
            api,
            conn,
            account_id,
            interval_ms: POLL_INTERVAL_MS,
            base_delay: DEFAULT_BACKOFF_BASE,
            max_delay: DEFAULT_BACKOFF_MAX,
            rng: None,
        }
    }

    pub fn with_poll_interval(mut self, interval_ms: i64) -> Self {
        self.interval_ms = interval_ms.clamp(1, MAX_POLL_INTERVAL_MS);
        self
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

    pub async fn tick(&mut self, now_ms: i64) -> Result<PollOutcome, SyncError> {
        self.run(now_ms, false).await
    }

    /// Manual "check now": runs the incremental path immediately, bypassing
    /// both the schedule and any persisted backoff window.
    pub async fn check_now(&mut self, now_ms: i64) -> Result<PollOutcome, SyncError> {
        self.run(now_ms, true).await
    }

    async fn run(&mut self, now_ms: i64, bypass_backoff: bool) -> Result<PollOutcome, SyncError> {
        let state = SyncStateRepo::ensure(self.conn, self.account_id)?;
        if !bypass_backoff {
            if let Some(until) = state.backoff_until_ms {
                if until > now_ms {
                    tracing::info!(
                        account_id = self.account_id,
                        backoff_until_ms = until,
                        "incremental poll skipped; backoff window active"
                    );
                    return Ok(PollOutcome::BackingOff { until_ms: until });
                }
            }
            if let Some(next) = state.next_poll_at_ms {
                if next > now_ms {
                    tracing::info!(
                        account_id = self.account_id,
                        next_poll_at_ms = next,
                        "incremental poll skipped; not due yet"
                    );
                    return Ok(PollOutcome::NotDue {
                        next_poll_at_ms: next,
                    });
                }
            }
        }
        let outcome = {
            let mut sync = IncrementalSync::new(self.api, self.conn, self.account_id)
                .with_backoff(self.base_delay, self.max_delay);
            if let Some(rng) = self.rng.as_deref_mut() {
                sync = sync.with_rng(rng);
            }
            sync.run(now_ms, bypass_backoff).await?
        };
        match outcome {
            PollOutcome::Applied { .. } | PollOutcome::UpToDate => {
                SyncStateRepo::set_next_poll_at(
                    self.conn,
                    self.account_id,
                    Some(now_ms + self.interval_ms),
                )?;
            }
            PollOutcome::BackedOff {
                backoff_until_ms, ..
            } => {
                SyncStateRepo::set_next_poll_at(
                    self.conn,
                    self.account_id,
                    Some(backoff_until_ms),
                )?;
            }
            _ => {}
        }
        Ok(outcome)
    }
}

pub struct CheckNowEntry {
    pub account_id: String,
    pub outcome: Result<PollOutcome, SyncError>,
}

/// Global check-now across every connected account; one account's failure is
/// recorded per entry and never aborts the sweep.
pub async fn check_now_all<A: GmailApi>(
    conn: &mut Connection,
    targets: &[(&str, &A)],
    now_ms: i64,
) -> Vec<CheckNowEntry> {
    let mut entries = Vec::with_capacity(targets.len());
    for (account_id, api) in targets {
        let mut poller = SyncPoller::new(*api, conn, account_id);
        let outcome = poller.check_now(now_ms).await;
        entries.push(CheckNowEntry {
            account_id: (*account_id).to_owned(),
            outcome,
        });
    }
    entries
}
