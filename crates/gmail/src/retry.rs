//! Quota-aware retry machinery for Gmail API calls (issue #77).
//!
//! Gmail's 6,000-units/min/user ceiling (threads.get full = 120 units) makes
//! `Quota` errors a normal backpressure signal, not a fatal one. [`with_quota_retry`]
//! sleeps per the server's `Retry-After` hint when present (capped at
//! [`DEFAULT_RETRY_AFTER_CAP`]), otherwise falls back to exponential backoff
//! with full jitter via [`crate::backoff`]. Non-quota errors are returned
//! immediately. Clock, sleeper, and RNG are injectable so tests never sleep.

use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runegale_domain::{ApiError, ApiErrorCode};
use tokio::time::sleep;

use crate::backoff::{next_delay_with, Rng};

pub const DEFAULT_RETRY_AFTER_CAP: Duration = Duration::from_secs(60);

pub trait Clock {
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }
}

pub trait Sleeper {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
}

pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        sleep(duration)
    }
}

/// Server-supplied pacing hints extracted from a retryable `Quota` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaRetryHint {
    pub retry_after_secs: Option<u64>,
    pub retry_after_at_ms: Option<i64>,
}

pub trait QuotaRetryable {
    fn quota_retry(&self) -> Option<QuotaRetryHint>;
}

impl QuotaRetryable for ApiError {
    fn quota_retry(&self) -> Option<QuotaRetryHint> {
        if self.code() != ApiErrorCode::Quota {
            return None;
        }
        if self.params().get("retryable").map(String::as_str) != Some("true") {
            return None;
        }
        Some(QuotaRetryHint {
            retry_after_secs: self
                .params()
                .get("retry_after_secs")
                .and_then(|value| value.parse().ok()),
            retry_after_at_ms: self
                .params()
                .get("retry_after_at_ms")
                .and_then(|value| value.parse().ok()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct QuotaRetryPolicy {
    /// Total attempts including the first one.
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Upper bound on how long a server hint (`Retry-After`) may pause the loop.
    pub retry_after_cap: Duration,
}

impl Default for QuotaRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            retry_after_cap: DEFAULT_RETRY_AFTER_CAP,
        }
    }
}

pub async fn with_quota_retry<T, E, F, Fut>(policy: &QuotaRetryPolicy, op: F) -> Result<T, E>
where
    E: QuotaRetryable,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    with_quota_retry_env(policy, &SystemClock, &TokioSleeper, &mut rand::rng(), op).await
}

pub async fn with_quota_retry_env<T, E, F, Fut, C, S, R>(
    policy: &QuotaRetryPolicy,
    clock: &C,
    sleeper: &S,
    rng: &mut R,
    mut op: F,
) -> Result<T, E>
where
    C: Clock,
    S: Sleeper,
    R: Rng + ?Sized,
    E: QuotaRetryable,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut failures = 0u32;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let Some(hint) = error.quota_retry() else {
                    return Err(error);
                };
                failures += 1;
                if failures >= policy.max_attempts {
                    return Err(error);
                }
                let delay = match hint.retry_after_secs {
                    Some(secs) => Duration::from_secs(secs).min(policy.retry_after_cap),
                    None => match hint.retry_after_at_ms {
                        Some(at_ms) => Duration::from_millis(
                            (at_ms.saturating_sub(clock.now_ms())).max(0) as u64,
                        )
                        .min(policy.retry_after_cap),
                        None => next_delay_with(
                            failures - 1,
                            policy.base_delay,
                            policy.max_delay,
                            rng,
                        ),
                    },
                };
                sleeper.sleep(delay).await;
            }
        }
    }
}