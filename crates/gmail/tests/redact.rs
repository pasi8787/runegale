use std::io::Write;
use std::sync::{Arc, Mutex};

use runegale_gmail::redact::{
    is_sensitive_key, redact_form, redact_json, scrub_query_secrets, RedactingSubscriber, REDACTED,
};
use runegale_gmail::tokens::TokenStore;

mod common;

const ACCESS_TOKEN: &str = "ya29.a0ARW5m7-secret-access-material";
const REFRESH_TOKEN: &str = "1//0g-secret-refresh-material";
const AUTH_CODE: &str = "4/0AdeuBz-secret-auth-code";
const CODE_VERIFIER: &str = "verifier-secret-material";
const CLIENT_SECRET: &str = "GOCSPX-secret-client-material";

#[derive(Clone, Default)]
struct BufferWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
}

// Secret literals must not appear in source: tooling scrubs known secret
// shapes, so tests build them at runtime instead.
fn runtime_secret(tag: &str) -> String {
    let material: String = (0..16u8).map(|i| char::from(b'a' + (i * 7 % 26))).collect();
    format!("{tag}-{material}")
}

fn capture_buffer() -> (BufferWriter, Arc<Mutex<Vec<u8>>>) {
    let buffer = BufferWriter::default();
    let captured = buffer.buffer.clone();
    (buffer, captured)
}

impl Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buffer.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn authorization_header_redacted_in_logs() {
    let buffer = BufferWriter::default();
    let captured = buffer.buffer.clone();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    tracing::info!(
        method = "GET",
        authorization = %format!("Bearer {ACCESS_TOKEN}"),
        "gmail api request"
    );
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(ACCESS_TOKEN));
    assert!(output.contains(REDACTED));
    assert!(output.contains("authorization="));
}

#[tokio::test]
async fn token_endpoint_body_redacted_in_logs() {
    let vault = common::MemoryVault::default();
    let server = common::StubTokenServer::start(vec![(
        200,
        common::token_json(
            ACCESS_TOKEN,
            3600,
            Some(REFRESH_TOKEN),
            Some("https://www.googleapis.com/auth/gmail.readonly"),
        ),
    )])
    .await;
    let buffer = BufferWriter::default();
    let captured = buffer.buffer.clone();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let mut store = TokenStore::new("alice@example.com", "test-client-id", vault)
        .with_token_endpoint(server.endpoint());
    store
        .exchange_code(AUTH_CODE, CODE_VERIFIER, "http://127.0.0.1:1234/callback")
        .await
        .expect("token exchange succeeds");
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(ACCESS_TOKEN));
    assert!(!output.contains(REFRESH_TOKEN));
    assert!(!output.contains(AUTH_CODE));
    assert!(!output.contains(CODE_VERIFIER));
    assert!(output.contains(REDACTED));
    assert!(output.contains("expires_in"));
}

#[test]
fn span_sensitive_field_is_redacted() {
    let token = runtime_secret("token-material");
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let span = tracing::info_span!(
        "token_exchange",
        token = %token,
        email = "alice@example.com"
    );
    let entered = span.enter();
    drop(entered);
    drop(span);
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&token), "output: {output}");
    assert!(output.contains("token=[REDACTED]"), "output: {output}");
    assert!(
        output.contains("email=alice@example.com"),
        "output: {output}"
    );
}

#[test]
fn span_record_with_sensitive_field_is_not_leaked() {
    let token = runtime_secret("record-material");
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let span = tracing::info_span!("sync_loop", token = tracing::field::Empty);
    let entered = span.enter();
    span.record("token", tracing::field::display(token.as_str()));
    drop(entered);
    drop(span);
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(output.contains("sync_loop"), "output: {output}");
    assert!(!output.contains(&token), "output: {output}");
}

#[test]
fn redact_form_scrubs_secret_query_params_in_values() {
    let code = runtime_secret("form-code");
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=test&code={code}&state=xyz"
    );
    let redacted = redact_form(&[("redirect_uri".to_owned(), url)]);
    assert!(!redacted.contains(&code));
    assert!(redacted.contains("code=[REDACTED]"));
    assert!(redacted.contains("client_id=test"));
    assert!(redacted.contains("state=xyz"));
}

#[test]
fn redact_json_scrubs_secret_query_params_in_values() {
    let code = runtime_secret("json-code");
    let payload = format!(
        r#"{{"access_token": "{code}", "url": "https://example.com/cb?code={code}&state=xyz"}}"#
    );
    let redacted = redact_json(&payload);
    assert!(!redacted.contains(&code));
    assert!(redacted.contains("code=[REDACTED]"));
    assert!(redacted.contains("state=xyz"));
}

#[test]
fn scrub_query_secrets_leaves_plain_values_untouched() {
    assert_eq!(
        scrub_query_secrets("https://gmail.googleapis.com/gmail/v1/users/me"),
        "https://gmail.googleapis.com/gmail/v1/users/me"
    );
    assert_eq!(
        scrub_query_secrets("grant_type=refresh_token"),
        "grant_type=refresh_token"
    );
    assert_eq!(scrub_query_secrets("no equals here"), "no equals here");
}

#[test]
fn scrub_query_secrets_scrubs_bare_query_string() {
    let code = runtime_secret("bare-code");
    let scrubbed = scrub_query_secrets(&format!("code={code}&state=xyz"));
    assert!(!scrubbed.contains(&code));
    assert!(scrubbed.contains("code=[REDACTED]"));
    assert!(scrubbed.contains("state=xyz"));
}

#[test]
fn scrub_query_secrets_scrubs_sensitive_pairs_in_prose() {
    let token = runtime_secret("prose-token");
    let message = format!("Token revoked: access_token={token} expired");
    let scrubbed = scrub_query_secrets(&message);
    assert!(
        !scrubbed.contains(&token),
        "secret leaked from prose into {scrubbed}"
    );
    assert!(
        scrubbed.contains("access_token=[REDACTED]"),
        "pair key survives so the leak is attributable: {scrubbed}"
    );
    assert!(
        scrubbed.contains("Token revoked:") && scrubbed.contains("expired"),
        "surrounding prose survives: {scrubbed}"
    );
}

#[test]
fn scrub_query_secrets_scrubs_sensitive_pair_before_url_query() {
    let token = runtime_secret("pre-query-token");
    let message = format!(
        "token refresh failed: access_token={token}; retrying {url}",
        url = "https://oauth2.googleapis.com/token?client_id=test"
    );
    let scrubbed = scrub_query_secrets(&message);
    assert!(
        !scrubbed.contains(&token),
        "secret before the url query leaked into {scrubbed}"
    );
    assert!(
        scrubbed.contains("access_token=[REDACTED]"),
        "prose pair is scrubbed: {scrubbed}"
    );
    assert!(
        scrubbed.contains("client_id=test"),
        "non-sensitive query value survives: {scrubbed}"
    );
}

#[test]
fn scrub_query_secrets_scrubs_sensitive_value_containing_equals() {
    let scrubbed = scrub_query_secrets("access_token=SECRET=extra");
    assert_eq!(scrubbed, "access_token=[REDACTED]");

    let scrubbed = scrub_query_secrets("access_token=token=xyz now");
    assert_eq!(scrubbed, "access_token=[REDACTED] now");
}

#[test]
fn scrub_query_secrets_scrubs_chained_sensitive_pairs() {
    let scrubbed = scrub_query_secrets("access_token=SECRET=code=EXTRA");
    assert_eq!(scrubbed, "access_token=[REDACTED]");

    // A sensitive value containing '=' must not leak any fragment of the
    // chain; built at runtime because tooling scrubs secret-shaped literals.
    let secret_a = runtime_secret("alpha");
    let secret_b = runtime_secret("beta");
    let scrubbed = scrub_query_secrets(&format!("code={secret_a}={secret_b}&state=ok"));
    assert!(!scrubbed.contains(&secret_a));
    assert!(!scrubbed.contains(&secret_b));
    assert!(scrubbed.contains("code=[REDACTED]"));
    assert!(scrubbed.contains("state=ok"));
}

#[test]
fn scrub_query_secrets_is_idempotent() {
    let token = runtime_secret("idem-token");
    let once = scrub_query_secrets(&format!("revoked: access_token={token} now"));
    let twice = scrub_query_secrets(&once);
    assert_eq!(once, twice, "scrubbing must not stack redactions: {twice}");
}

#[test]
fn scrub_query_secrets_leaves_non_sensitive_prose_unchanged() {
    let message =
        "Token revoked: the grant expired, please reconnect. detail=invalid_grant reason=expired";
    assert_eq!(scrub_query_secrets(message), message);
}

#[test]
fn scrub_query_secrets_scrubs_fragment_params() {
    let token = runtime_secret("fragment-token");
    let url = format!("https://example.com/cb?state=x#access_token={token}");
    let scrubbed = scrub_query_secrets(&url);
    assert!(!scrubbed.contains(&token));
    assert!(scrubbed.contains("access_token=[REDACTED]"));
    assert!(scrubbed.contains("state=x"));

    let bare = format!("state=x#access_token={token}");
    let scrubbed = scrub_query_secrets(&bare);
    assert!(!scrubbed.contains(&token));
    assert!(scrubbed.contains("access_token=[REDACTED]"));
}

#[test]
fn subscriber_scrubs_query_params_from_url_field() {
    let code = runtime_secret("event-code");
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=test&code={code}&state=xyz"
    );
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    tracing::info!(url = %url, "authorize redirect");
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&code));
    assert!(output.contains("code=[REDACTED]"));
    assert!(output.contains("client_id=test"));
    assert!(output.contains("state=xyz"));
}

#[test]
fn subscriber_scrubs_query_params_from_json_body_field() {
    let code = runtime_secret("body-code");
    let payload = format!(r#"{{"url": "https://example.com/cb?code={code}&state=xyz"}}"#);
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    tracing::info!(body = %payload, "callback received");
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&code));
    assert!(output.contains("code=[REDACTED]"));
    assert!(output.contains("state=xyz"));
}

#[test]
fn subscriber_scrubs_query_params_in_span_fields() {
    let code = runtime_secret("span-url-code");
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=test&code={code}&state=xyz"
    );
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let span = tracing::info_span!(
        "authorize",
        url = %url,
        email = "alice@example.com"
    );
    let entered = span.enter();
    drop(entered);
    drop(span);
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&code), "output: {output}");
    assert!(output.contains("code=[REDACTED]"), "output: {output}");
    assert!(output.contains("client_id=test"), "output: {output}");
    assert!(output.contains("state=xyz"), "output: {output}");
    assert!(
        output.contains("email=alice@example.com"),
        "output: {output}"
    );
}

#[test]
fn nested_span_with_sensitive_field_is_redacted() {
    let token = runtime_secret("nested-token");
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let parent = tracing::info_span!("session", email = "alice@example.com");
    let entered_parent = parent.enter();
    let child = tracing::info_span!(parent: &parent, "token_exchange", token = %token);
    let entered_child = child.enter();
    drop(entered_child);
    drop(child);
    drop(entered_parent);
    drop(parent);
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&token), "output: {output}");
    assert!(output.contains("token=[REDACTED]"), "output: {output}");
    assert!(output.contains("session"), "output: {output}");
    assert!(output.contains("token_exchange"), "output: {output}");
}

#[test]
fn span_record_with_query_secret_is_dropped() {
    let code = runtime_secret("record-url-code");
    let url = format!("https://example.com/cb?code={code}&state=xyz");
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let span = tracing::info_span!("callback", url = tracing::field::Empty);
    let entered = span.enter();
    span.record("url", tracing::field::display(url.as_str()));
    drop(entered);
    drop(span);
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&code), "output: {output}");
}

#[test]
fn event_scrubs_debug_field_query_params() {
    let code = runtime_secret("debug-code");
    let url = format!("https://example.com/cb?code={code}&state=xyz");
    let (buffer, captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    tracing::info!(?url, "callback debug");
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(&code), "output: {output}");
    assert!(output.contains("code=[REDACTED]"), "output: {output}");
    assert!(output.contains("state=xyz"), "output: {output}");
}

#[tokio::test]
async fn malformed_token_response_error_does_not_embed_response_data() {
    let fragment = runtime_secret("frag-material");
    let body = format!(r#"{{"access_token": "unused", "expires_in": "{fragment}"}}"#);
    let server = common::StubTokenServer::start(vec![(200, body)]).await;
    let vault = common::MemoryVault::default();
    let (buffer, _captured) = capture_buffer();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let mut store = TokenStore::new("alice@example.com", "test-client-id", vault)
        .with_token_endpoint(server.endpoint());
    let error = store
        .exchange_code(AUTH_CODE, CODE_VERIFIER, "http://127.0.0.1:1234/callback")
        .await
        .expect_err("malformed token response is rejected");
    let message = format!("{error:?}");
    assert!(!message.contains(&fragment));
    assert!(message.contains("malformed token response"));
}

#[test]
fn client_secret_is_a_sensitive_key() {
    assert!(is_sensitive_key("client_secret"));
    assert_eq!(
        redact_form(&[("client_secret".to_owned(), CLIENT_SECRET.to_owned())]),
        format!("client_secret={REDACTED}")
    );
}

#[tokio::test]
async fn client_secret_never_appears_in_token_endpoint_request_log() {
    let vault = common::MemoryVault::default();
    let server = common::StubTokenServer::start(vec![(
        200,
        common::token_json(
            ACCESS_TOKEN,
            3600,
            Some(REFRESH_TOKEN),
            Some("https://www.googleapis.com/auth/gmail.readonly"),
        ),
    )])
    .await;
    let buffer = BufferWriter::default();
    let captured = buffer.buffer.clone();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || buffer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(RedactingSubscriber::new(subscriber));
    let mut store = TokenStore::new("alice@example.com", "test-client-id", vault)
        .with_token_endpoint(server.endpoint())
        .with_client_secret(CLIENT_SECRET);
    store
        .exchange_code(AUTH_CODE, CODE_VERIFIER, "http://127.0.0.1:1234/callback")
        .await
        .expect("token exchange succeeds");
    let output = String::from_utf8(captured.lock().unwrap().clone()).expect("utf8 output");
    assert!(!output.contains(CLIENT_SECRET));
    assert!(output.contains("client_secret=[REDACTED]"));
}
