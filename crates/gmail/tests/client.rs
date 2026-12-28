mod common;

use std::time::Duration;

use common::{StubResponse, StubTokenServer};
use runegale_domain::ApiErrorCode;
use runegale_gmail::api::{token_provider, GmailApi, MessageFormat, DEFAULT_PAGE_SIZE};
use runegale_gmail::backoff::{next_delay_with, Rng};
use runegale_gmail::client::GmailClient;

fn profile_json(email: &str, history_id: &str) -> String {
    serde_json::json!({
        "emailAddress": email,
        "messagesTotal": 10,
        "threadsTotal": 5,
        "historyId": history_id,
    })
    .to_string()
}

fn client_for(server: &StubTokenServer, token: &str) -> GmailClient {
    let token = token.to_owned();
    GmailClient::with_base_url(
        token_provider(move || {
            let token = token.clone();
            async move { Ok(token) }
        }),
        server.endpoint(),
    )
}

#[tokio::test]
async fn client_sends_bearer_token_without_logging_it() {
    let server = StubTokenServer::start(vec![(200, profile_json("me@example.com", "42"))]).await;
    let client = client_for(&server, "secret-access-token");

    let logs = common::log_capture_buffer();
    let profile = client.profile().await.expect("profile fetch");
    assert_eq!(profile.email_address, "me@example.com");
    assert_eq!(profile.history_id, "42");

    let logged = String::from_utf8(logs.lock().unwrap().clone()).expect("utf-8 logs");
    assert!(
        !logged.contains("secret-access-token"),
        "access token leaked into logs: {logged}"
    );
    assert!(
        logged.contains("[REDACTED]"),
        "authorization header not redacted in logs: {logged}"
    );

    let request = &server.requests()[0];
    let authorization = request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.as_str())
        .expect("authorization header sent");
    assert_eq!(authorization, "Bearer secret-access-token");
}

#[tokio::test]
async fn parse_failure_detail_does_not_embed_response_text() {
    let body = serde_json::json!({
        "emailAddress": "me@example.com",
        "messagesTotal": "not-a-number",
        "threadsTotal": 5,
        "historyId": "42",
    })
    .to_string();
    let server = StubTokenServer::start(vec![(200, body)]).await;
    let client = client_for(&server, "token");

    let error = client
        .profile()
        .await
        .expect_err("malformed profile must fail");
    assert_eq!(error.code(), ApiErrorCode::ParseFailed);
    let detail = error
        .params()
        .get("detail")
        .map(String::as_str)
        .expect("detail param");
    assert_eq!(detail, "response deserialization failed");
    assert!(
        !detail.contains("not-a-number"),
        "response text leaked into detail: {detail}"
    );
}

#[tokio::test]
async fn error_reason_scrubs_embedded_secrets() {
    let body = serde_json::json!({
        "error": {
            "code": 400,
            "message": "redirect_uri_mismatch https://example.com/cb?code=ya29.secret-material&state=xyz",
            "status": "INVALID_ARGUMENT",
        },
    })
    .to_string();
    let server = StubTokenServer::start(vec![(400, body)]).await;
    let client = client_for(&server, "token");

    let error = client.profile().await.expect_err("400 must fail");
    assert_eq!(error.code(), ApiErrorCode::ParseFailed);
    let reason = error
        .params()
        .get("reason")
        .map(String::as_str)
        .expect("reason param");
    assert!(
        !reason.contains("ya29.secret-material"),
        "secret query value leaked into reason: {reason}"
    );
    assert!(
        reason.contains("state=xyz"),
        "non-secret values survive: {reason}"
    );
    assert!(
        reason.contains("[REDACTED]"),
        "secret slot is redacted: {reason}"
    );
}

#[tokio::test]
async fn list_threads_builds_expected_url_and_parses_page() {
    let page = serde_json::json!({
        "threads": [
            {"id": "thread-1", "messages": [{"id": "msg-1", "threadId": "thread-1"}]},
            {"id": "thread-2", "messages": []},
        ],
        "nextPageToken": "page-2",
        "resultSizeEstimate": 2,
    })
    .to_string();
    let empty = serde_json::json!({"threads": []}).to_string();
    let server = StubTokenServer::start(vec![(200, page), (200, empty)]).await;
    let client = client_for(&server, "token");

    let page = client
        .list_threads("in:inbox", None, DEFAULT_PAGE_SIZE)
        .await
        .expect("first page");
    assert_eq!(
        server.requests()[0].target,
        "/gmail/v1/users/me/threads?q=in%3Ainbox&maxResults=100"
    );
    let ids: Vec<&str> = page
        .threads
        .iter()
        .map(|thread| thread.id.as_str())
        .collect();
    assert_eq!(ids, ["thread-1", "thread-2"]);
    assert_eq!(page.threads[0].messages[0].id, "msg-1");
    assert_eq!(page.next_page_token.as_deref(), Some("page-2"));

    let page = client
        .list_threads(
            "in:inbox",
            page.next_page_token.as_deref(),
            DEFAULT_PAGE_SIZE,
        )
        .await
        .expect("second page");
    assert_eq!(
        server.requests()[1].target,
        "/gmail/v1/users/me/threads?q=in%3Ainbox&pageToken=page-2&maxResults=100"
    );
    assert!(page.threads.is_empty());
    assert_eq!(page.next_page_token, None);
}

#[tokio::test]
async fn get_thread_requests_full_format() {
    let thread = serde_json::json!({
        "id": "thread-9",
        "historyId": "777",
        "messages": [{"id": "msg-9", "threadId": "thread-9", "snippet": "hi"}],
    })
    .to_string();
    let server = StubTokenServer::start(vec![(200, thread)]).await;
    let client = client_for(&server, "token");

    let thread = client
        .get_thread("thread-9", MessageFormat::Full)
        .await
        .expect("thread fetch");
    assert_eq!(
        server.requests()[0].target,
        "/gmail/v1/users/me/threads/thread-9?format=full"
    );
    assert_eq!(thread.id, "thread-9");
    assert_eq!(thread.history_id.as_deref(), Some("777"));
    assert_eq!(thread.messages[0].snippet.as_deref(), Some("hi"));
}

#[tokio::test]
async fn rate_limit_response_maps_to_retryable_code() {
    let quota = serde_json::json!({
        "error": {
            "code": 429,
            "message": "User rate limit exceeded",
            "status": "RESOURCE_EXHAUSTED",
        },
    })
    .to_string();
    let rate_limited = serde_json::json!({
        "error": {
            "code": 403,
            "message": "Resource has been exhausted (e.g. check quota): rateLimitExceeded",
            "status": "PERMISSION_DENIED",
        },
    })
    .to_string();
    let user_rate_limited = serde_json::json!({
        "error": {
            "code": 403,
            "message": "User rate limit exceeded",
            "status": "PERMISSION_DENIED",
            "errors": [
                {
                    "domain": "global",
                    "reason": "userRateLimitExceeded",
                    "message": "User rate limit exceeded",
                },
            ],
        },
    })
    .to_string();
    let resource_exhausted = serde_json::json!({
        "error": {
            "code": 403,
            "message": "Quota exceeded for the current user",
            "status": "RESOURCE_EXHAUSTED",
        },
    })
    .to_string();
    let server = StubTokenServer::start(vec![
        (429, quota),
        (500, "boom".to_owned()),
        (403, rate_limited),
        (403, user_rate_limited),
        (403, resource_exhausted),
        (200, profile_json("me@example.com", "43")),
    ])
    .await;
    let client = client_for(&server, "token");

    let error = client.profile().await.expect_err("429 must fail");
    assert_eq!(error.code(), ApiErrorCode::Quota);
    assert_eq!(
        error.params().get("status").map(String::as_str),
        Some("429")
    );
    assert_eq!(
        error.params().get("retryable").map(String::as_str),
        Some("true")
    );

    let error = client.profile().await.expect_err("500 must fail");
    assert_eq!(error.code(), ApiErrorCode::Network);
    assert_eq!(
        error.params().get("retryable").map(String::as_str),
        Some("true")
    );

    let error = client
        .profile()
        .await
        .expect_err("403 rate limit must fail");
    assert_eq!(error.code(), ApiErrorCode::Quota);

    let error = client
        .profile()
        .await
        .expect_err("403 userRateLimitExceeded must fail");
    assert_eq!(error.code(), ApiErrorCode::Quota);
    assert_eq!(
        error.params().get("retryable").map(String::as_str),
        Some("true")
    );

    let error = client
        .profile()
        .await
        .expect_err("403 RESOURCE_EXHAUSTED must fail");
    assert_eq!(error.code(), ApiErrorCode::Quota);
    assert_eq!(
        error.params().get("retryable").map(String::as_str),
        Some("true")
    );

    let profile = client.profile().await.expect("recovery after errors");
    assert_eq!(profile.history_id, "43");
}

#[tokio::test]
async fn quota_error_carries_retry_after_hints() {
    let quota = serde_json::json!({
        "error": {
            "code": 429,
            "message": "User rate limit exceeded",
            "status": "RESOURCE_EXHAUSTED",
        },
    })
    .to_string();
    let hint_body = r#"{"error":{"code":403,"message":"User rate limit exceeded. Retry after 2026-12-26T12:00:00.5Z","status":"RESOURCE_EXHAUSTED"}}"#;
    let legacy_hint_body = r#"{"error":{"code":429,"message":"User rate limit exceeded. Retry after 2026-12-26 12:00:00.5 UTC","status":"RESOURCE_EXHAUSTED"}}"#;
    let garbage_header = serde_json::json!({
        "error": {
            "code": 429,
            "message": "User rate limit exceeded",
            "status": "RESOURCE_EXHAUSTED",
        },
    })
    .to_string();
    let server = StubTokenServer::start_responses(vec![
        StubResponse::new(429, quota.clone()).with_header("Retry-After", "30"),
        StubResponse::new(403, hint_body),
        StubResponse::new(429, legacy_hint_body),
        StubResponse::new(429, garbage_header).with_header("Retry-After", "later, please"),
        StubResponse::new(429, quota),
    ])
    .await;
    let client = client_for(&server, "token");

    let error = client.profile().await.expect_err("429 must fail");
    assert_eq!(error.code(), ApiErrorCode::Quota);
    assert_eq!(
        error.params().get("retry_after_secs").map(String::as_str),
        Some("30")
    );
    assert_eq!(error.params().get("retry_after_at_ms"), None);

    let error = client.profile().await.expect_err("403 with hint must fail");
    assert_eq!(error.code(), ApiErrorCode::Quota);
    assert_eq!(
        error.params().get("retry_after_at_ms").map(String::as_str),
        Some("1798286400500")
    );
    assert_eq!(error.params().get("retry_after_secs"), None);

    let error = client
        .profile()
        .await
        .expect_err("legacy timestamp hint must fail");
    assert_eq!(
        error.params().get("retry_after_at_ms").map(String::as_str),
        Some("1798286400500")
    );

    let error = client
        .profile()
        .await
        .expect_err("garbage header must fail");
    assert_eq!(
        error.params().get("retry_after_secs"),
        None,
        "unparseable Retry-After must not propagate"
    );

    let error = client
        .profile()
        .await
        .expect_err("plain quota error must fail");
    assert_eq!(error.params().get("retry_after_secs"), None);
    assert_eq!(error.params().get("retry_after_at_ms"), None);
}

struct MaxRng;

impl Rng for MaxRng {
    fn next_u64(&mut self) -> u64 {
        u64::MAX
    }
}

struct Lcg(u64);

impl Rng for Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }
}

fn independent_cap(base_ms: u128, attempt: u32, max_ms: u128) -> u128 {
    let factor = 2u128.checked_pow(attempt).unwrap_or(u128::MAX);
    base_ms.saturating_mul(factor).min(max_ms)
}

#[test]
fn backoff_delay_is_exponential_and_capped() {
    let base = Duration::from_millis(500);
    let max = Duration::from_secs(8);
    let mut rng = MaxRng;

    for attempt in 0..=16u32 {
        let cap_ms = independent_cap(500, attempt, 8_000);
        let expected = Duration::from_millis(u64::MAX % ((cap_ms as u64) + 1));
        assert_eq!(
            next_delay_with(attempt, base, max, &mut rng),
            expected,
            "attempt {attempt} must draw within the exponentially capped window"
        );
        assert!(
            expected <= Duration::from_millis(cap_ms as u64),
            "attempt {attempt} window must never exceed the cap"
        );
    }

    let huge = next_delay_with(u32::MAX, base, max, &mut rng);
    assert!(huge <= max, "huge attempt counts must saturate at the cap");
    assert!(
        huge == Duration::from_millis(u64::MAX % 8_001),
        "saturated draw must respect the max window"
    );
}

#[test]
fn backoff_jitter_stays_within_bounds() {
    let mut rng = Lcg(0x5eed);
    let cases = [
        (0u32, 100u64, 500u64),
        (3, 250, 1_000),
        (10, 1, 60_000),
        (20, 1_000, 2_000),
        (31, 5, 30_000),
        (64, 1_000, 1_000),
    ];
    let mut saw_jitter = false;

    for (attempt, base_ms, max_ms) in cases {
        let base = Duration::from_millis(base_ms);
        let max = Duration::from_millis(max_ms);
        let cap =
            Duration::from_millis(independent_cap(base_ms as u128, attempt, max_ms as u128) as u64);
        for _ in 0..500 {
            let delay = next_delay_with(attempt, base, max, &mut rng);
            assert!(
                delay <= cap,
                "attempt {attempt}: jittered delay {delay:?} exceeds cap {cap:?}"
            );
            if delay < cap {
                saw_jitter = true;
            }
        }
    }

    assert!(saw_jitter, "jitter must actually vary the delay");
}
