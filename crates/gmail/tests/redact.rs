use std::io::Write;
use std::sync::{Arc, Mutex};

use runegale_gmail::redact::{is_sensitive_key, redact_form, RedactingSubscriber, REDACTED};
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
