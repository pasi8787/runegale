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
    let mut response = [0u8; 128];
    let _ = stream.read(&mut response).await;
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
async fn listener_times_out_and_cancel_stops_it() {
    {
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

    let receiver = Arc::new(
        CallbackReceiver::bind(None, Duration::from_secs(60)).expect("bind on 127.0.0.1"),
    );
    let port = receiver.port();

    let waiter = Arc::clone(&receiver);
    let handle = tokio::spawn(async move { waiter.wait("expected-state").await });
    tokio::task::yield_now().await;

    receiver.cancel();
    assert!(receiver.is_cancelled());

    let outcome = handle.await.expect("waiter task must finish");
    assert!(matches!(outcome, Err(LoopbackError::Cancelled)));

    drop(receiver);
    std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("cancelled listener must release its port");
}