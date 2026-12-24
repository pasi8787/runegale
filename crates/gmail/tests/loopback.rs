use std::sync::Arc;
use std::time::Duration;

use runegale_gmail::loopback::{CallbackReceiver, LoopbackError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn send_callback(port: u16, target: &str) {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("loopback listener must accept connection");
    stream
        .write_all(
            format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("callback request must be writable");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
}

async fn send_callback_response(port: u16, target: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("loopback listener must accept connection");
    stream
        .write_all(
            format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("callback request must be writable");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("response must be readable");
    String::from_utf8(response).expect("response must be valid UTF-8")
}

#[tokio::test]
async fn listener_returns_code_on_valid_state() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();
    assert!(receiver.redirect_uri().starts_with("http://127.0.0.1:"));

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    send_callback(port, "/?code=auth-code-42&state=expected-state").await;

    let outcome = handle.await.expect("waiter task must finish");
    let callback = outcome.expect("valid callback must yield a code");
    assert_eq!(callback.code(), "auth-code-42");
    assert_eq!(callback.state(), "expected-state");
}

#[tokio::test]
async fn listener_rejects_mismatched_state() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    send_callback(port, "/?code=auth-code-99&state=wrong-state").await;

    let outcome = handle.await.expect("waiter task must finish");
    assert!(matches!(outcome, Err(LoopbackError::StateMismatch)));
}

#[tokio::test]
async fn listener_extracts_error_param() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    send_callback(port, "/?error=access_denied&state=expected-state").await;

    let outcome = handle.await.expect("waiter task must finish");
    assert!(matches!(outcome, Err(LoopbackError::AccessDenied)));
}

#[tokio::test]
async fn listener_surfaces_other_provider_errors() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    send_callback(port, "/?error=invalid_scope&state=expected-state").await;

    let outcome = handle.await.expect("waiter task must finish");
    assert!(matches!(
        outcome,
        Err(LoopbackError::ProviderError(ref code)) if code == "invalid_scope"
    ));
}

#[tokio::test]
async fn callback_response_is_200_html_page_for_success() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    let response = send_callback_response(
        port,
        "/?code=auth-code-42&state=expected-state",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("Content-Type: text/html"));
    assert!(response.contains("Signed in to Runegale. You can close this tab."));

    handle
        .await
        .expect("waiter task must finish")
        .expect("valid callback must yield a code");
}

#[tokio::test]
async fn callback_response_is_200_html_page_for_failure() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    let response = send_callback_response(port, "/?state=wrong-state").await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("Content-Type: text/html"));
    assert!(response.contains("Sign-in failed"));
    assert!(!response.contains("wrong-state"));

    handle
        .await
        .expect("waiter task must finish")
        .expect_err("mismatched state must fail");
}

#[tokio::test]
async fn callback_response_escapes_provider_error_text() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(5)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    let response = send_callback_response(
        port,
        "/?error=%3Cscript%3Ealert(1)%3C%2Fscript%3E&state=expected-state",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("&lt;script&gt;"));
    assert!(!response.contains("<script"));

    let outcome = handle.await.expect("waiter task must finish");
    assert!(matches!(
        outcome,
        Err(LoopbackError::ProviderError(ref code)) if code == "<script>alert(1)</script>"
    ));
}

#[tokio::test]
async fn listener_times_out_when_no_callback_arrives() {
    let receiver =
        CallbackReceiver::bind(None, Duration::from_millis(50)).expect("bind on 127.0.0.1");
    let port = receiver.port();
    let outcome = receiver.wait("expected-state").await;
    drop(receiver);
    assert!(matches!(outcome, Err(LoopbackError::TimedOut)));
    // The deadline elapsing must release the socket so the port is free again.
    std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("timed-out listener must release its port");
}

#[tokio::test]
async fn cancel_before_wait_is_not_missed() {
    let receiver =
        CallbackReceiver::bind(None, Duration::from_secs(60)).expect("bind on 127.0.0.1");
    receiver.cancel();
    assert!(receiver.is_cancelled());

    let outcome = receiver.wait("expected-state").await;
    assert!(matches!(outcome, Err(LoopbackError::Cancelled)));

    let port = receiver.port();
    drop(receiver);
    std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("cancelled listener must release its port");
}

#[tokio::test]
async fn post_accept_stall_times_out() {
    let receiver =
        CallbackReceiver::bind(None, Duration::from_millis(50)).expect("bind on 127.0.0.1");
    let port = receiver.port();

    // Connect but never send a request: the deadline must still fire after accept.
    let stall = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect must succeed");
    let outcome = receiver.wait("expected-state").await;
    assert!(matches!(outcome, Err(LoopbackError::TimedOut)));
    drop(stall);

    let port = receiver.port();
    drop(receiver);
    std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("timed-out listener must release its port");
}

#[tokio::test]
async fn post_accept_cancel_returns_cancelled() {
    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(60)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });

    // Connect and stay silent, then cancel: cancel must win over the stalled request.
    let stall = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect must succeed");
    tokio::time::sleep(Duration::from_millis(50)).await;
    receiver.cancel();

    let outcome = handle.await.expect("waiter task must finish");
    assert!(matches!(outcome, Err(LoopbackError::Cancelled)));
    drop(stall);

    drop(receiver);
    std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("cancelled listener must release its port");
}