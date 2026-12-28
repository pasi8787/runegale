use std::cell::RefCell;
use std::sync::Mutex;
use std::time::Duration;

use runegale_domain::{ApiError, ApiErrorCode};
use runegale_gmail::backoff::Rng;
use runegale_gmail::retry::{
    with_quota_retry_env, Clock, QuotaRetryPolicy, Sleeper, DEFAULT_RETRY_AFTER_CAP,
};

const NOW_MS: i64 = 1_798_243_200_000;

struct FixedRng(u64);

impl Rng for FixedRng {
    fn next_u64(&mut self) -> u64 {
        self.0
    }
}

struct FakeClock(i64);

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

#[derive(Default)]
struct FakeSleeper {
    sleeps: Mutex<Vec<Duration>>,
}

impl Sleeper for FakeSleeper {
    fn sleep(&self, duration: Duration) -> impl std::future::Future<Output = ()> + Send {
        self.sleeps.lock().unwrap().push(duration);
        std::future::ready(())
    }
}

fn quota_error(params: &[(&str, &str)]) -> ApiError {
    let mut map = std::collections::BTreeMap::new();
    map.insert("retryable".to_owned(), "true".to_owned());
    for (key, value) in params {
        map.insert((*key).to_owned(), (*value).to_owned());
    }
    ApiError::new(ApiErrorCode::Quota, map)
}

fn policy(max_attempts: u32) -> QuotaRetryPolicy {
    QuotaRetryPolicy {
        max_attempts,
        base_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(8),
        retry_after_cap: DEFAULT_RETRY_AFTER_CAP,
    }
}

#[tokio::test]
async fn retry_after_seconds_is_honored_over_exponential_backoff() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let calls = RefCell::new(0u32);
    let result: Result<&str, ApiError> =
        with_quota_retry_env(&policy(3), &FakeClock(NOW_MS), &sleeper, &mut rng, || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            async move {
                if *calls == 1 {
                    Err(quota_error(&[("retry_after_secs", "30")]))
                } else {
                    Ok("ok")
                }
            }
        })
        .await;

    assert_eq!(result.expect("quota must recover after Retry-After"), "ok");
    assert_eq!(*calls.borrow(), 2);
    assert_eq!(
        *sleeper.sleeps.lock().unwrap(),
        vec![Duration::from_secs(30)]
    );
}

#[tokio::test]
async fn retry_after_cap_bounds_server_hint() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let result: Result<&str, ApiError> = with_quota_retry_env(
        &policy(2),
        &FakeClock(NOW_MS),
        &sleeper,
        &mut rng,
        || async { Err(quota_error(&[("retry_after_secs", "3600")])) },
    )
    .await;

    assert_eq!(
        result
            .expect_err("attempt cap must surface the error")
            .code(),
        ApiErrorCode::Quota
    );
    assert_eq!(
        *sleeper.sleeps.lock().unwrap(),
        vec![Duration::from_secs(60)],
        "hints must never exceed the documented cap"
    );
}

#[tokio::test]
async fn retry_after_timestamp_absolute_is_converted_with_clock() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let calls = RefCell::new(0u32);
    let result: Result<&str, ApiError> =
        with_quota_retry_env(&policy(3), &FakeClock(NOW_MS), &sleeper, &mut rng, || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            async move {
                match *calls {
                    1 => Err(quota_error(&[(
                        "retry_after_at_ms",
                        &(NOW_MS + 20_000).to_string(),
                    )])),
                    2 => Err(quota_error(&[(
                        "retry_after_at_ms",
                        &(NOW_MS - 5_000).to_string(),
                    )])),
                    _ => Ok("ok"),
                }
            }
        })
        .await;

    assert_eq!(result.expect("quota must recover"), "ok");
    assert_eq!(
        *sleeper.sleeps.lock().unwrap(),
        vec![Duration::from_millis(20_000), Duration::from_millis(0)],
        "past timestamps must not sleep"
    );
}

#[tokio::test]
async fn seconds_hint_takes_precedence_over_timestamp_hint() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let result: Result<&str, ApiError> = with_quota_retry_env(
        &policy(2),
        &FakeClock(NOW_MS),
        &sleeper,
        &mut rng,
        || async {
            Err(quota_error(&[
                ("retry_after_secs", "5"),
                ("retry_after_at_ms", &(NOW_MS + 3_600_000).to_string()),
            ]))
        },
    )
    .await;

    assert_eq!(
        result
            .expect_err("attempt cap must surface the error")
            .code(),
        ApiErrorCode::Quota
    );
    assert_eq!(
        *sleeper.sleeps.lock().unwrap(),
        vec![Duration::from_secs(5)],
        "seconds hint must win over the absolute timestamp"
    );
}

#[tokio::test]
async fn timestamp_hint_is_capped_like_seconds_hint() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let result: Result<&str, ApiError> = with_quota_retry_env(
        &policy(2),
        &FakeClock(NOW_MS),
        &sleeper,
        &mut rng,
        || async {
            Err(quota_error(&[(
                "retry_after_at_ms",
                &(NOW_MS + 3_600_000).to_string(),
            )]))
        },
    )
    .await;

    assert_eq!(
        result
            .expect_err("attempt cap must surface the error")
            .code(),
        ApiErrorCode::Quota
    );
    assert_eq!(
        *sleeper.sleeps.lock().unwrap(),
        vec![Duration::from_secs(60)],
        "absolute timestamp hints must respect the cap too"
    );
}

#[tokio::test]
async fn absent_hint_uses_growing_jittered_backoff() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let calls = RefCell::new(0u32);
    let result: Result<&str, ApiError> =
        with_quota_retry_env(&policy(4), &FakeClock(NOW_MS), &sleeper, &mut rng, || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            async move {
                let _ = *calls;
                Err(quota_error(&[])) as Result<&str, ApiError>
            }
        })
        .await;

    assert_eq!(
        result
            .expect_err("attempt cap must surface the error")
            .code(),
        ApiErrorCode::Quota
    );
    assert_eq!(*calls.borrow(), 4);
    let expected: Vec<Duration> = [1_000u64, 2_000, 4_000]
        .into_iter()
        .map(|window| Duration::from_millis(u64::MAX % (window + 1)))
        .collect();
    assert_eq!(*sleeper.sleeps.lock().unwrap(), expected);
}

#[tokio::test]
async fn non_quota_error_is_returned_immediately() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let calls = RefCell::new(0u32);
    let result: Result<&str, ApiError> =
        with_quota_retry_env(&policy(5), &FakeClock(NOW_MS), &sleeper, &mut rng, || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            let mut params = std::collections::BTreeMap::new();
            params.insert("detail".to_owned(), "invalid_grant".to_owned());
            async move { Err(ApiError::new(ApiErrorCode::InvalidGrant, params)) }
        })
        .await;

    assert_eq!(
        result
            .expect_err("invalid_grant must surface immediately")
            .code(),
        ApiErrorCode::InvalidGrant
    );
    assert_eq!(*calls.borrow(), 1);
    assert!(sleeper.sleeps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn quota_without_retryable_flag_is_not_retried() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let result: Result<&str, ApiError> = with_quota_retry_env(
        &policy(5),
        &FakeClock(NOW_MS),
        &sleeper,
        &mut rng,
        || async {
            let mut params = std::collections::BTreeMap::new();
            params.insert("status".to_owned(), "429".to_owned());
            Err(ApiError::new(ApiErrorCode::Quota, params))
        },
    )
    .await;

    assert_eq!(
        result
            .expect_err("quota without retryable must surface")
            .code(),
        ApiErrorCode::Quota
    );
    assert!(sleeper.sleeps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn attempt_cap_bounds_retries_and_returns_last_error() {
    let sleeper = FakeSleeper::default();
    let mut rng = FixedRng(u64::MAX);
    let calls = RefCell::new(0u32);
    let result: Result<&str, ApiError> =
        with_quota_retry_env(&policy(3), &FakeClock(NOW_MS), &sleeper, &mut rng, || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            async move {
                let _ = *calls;
                Err(quota_error(&[("retry_after_secs", "1")]))
            }
        })
        .await;

    assert_eq!(
        result.expect_err("exhausted quota must surface").code(),
        ApiErrorCode::Quota
    );
    assert_eq!(*calls.borrow(), 3);
    assert_eq!(
        *sleeper.sleeps.lock().unwrap(),
        vec![Duration::from_secs(1), Duration::from_secs(1)]
    );
}
