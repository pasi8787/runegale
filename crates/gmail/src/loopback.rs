use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const LOOPBACK_HOST: &str = "127.0.0.1";
const MAX_REQUEST_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationCode {
    code: String,
    state: String,
}

impl AuthorizationCode {
    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn state(&self) -> &str {
        &self.state
    }
}

#[derive(Debug)]
pub enum LoopbackError {
    StateMismatch,
    AccessDenied,
    ProviderError(String),
    MalformedRequest,
    TimedOut,
    Cancelled,
    Io(io::Error),
}

pub struct CallbackReceiver {
    listener: TcpListener,
    port: u16,
    timeout: Duration,
    cancelled: AtomicBool,
    cancel_tx: watch::Sender<bool>,
    // Keeps a receiver alive so cancel() before wait() still updates the watch value.
    _cancel_keepalive: watch::Receiver<bool>,
}

impl CallbackReceiver {
    pub fn bind(port: Option<u16>, timeout: Duration) -> io::Result<Self> {
        let std_listener = std::net::TcpListener::bind((LOOPBACK_HOST, port.unwrap_or(0)))?;
        let bound_port = std_listener.local_addr()?.port();
        std_listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(std_listener)?;
        let (cancel_tx, cancel_keepalive) = watch::channel(false);
        Ok(Self {
            listener,
            port: bound_port,
            timeout,
            cancelled: AtomicBool::new(false),
            cancel_tx,
            _cancel_keepalive: cancel_keepalive,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://{LOOPBACK_HOST}:{port}/", port = self.port)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let _ = self.cancel_tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn wait(&self, expected_state: &str) -> Result<AuthorizationCode, LoopbackError> {
        let mut cancel_rx = self.cancel_tx.subscribe();
        let deadline = tokio::time::sleep(self.timeout);
        tokio::pin!(deadline);
        let (mut stream, _peer) = tokio::select! {
            accepted = self.listener.accept() => accepted.map_err(LoopbackError::Io)?,
            _ = &mut deadline => return Err(LoopbackError::TimedOut),
            _ = wait_for_cancel(&mut cancel_rx) => return Err(LoopbackError::Cancelled),
        };
        let result = tokio::select! {
            result = handle_connection(&mut stream, expected_state) => result,
            _ = &mut deadline => return Err(LoopbackError::TimedOut),
            _ = wait_for_cancel(&mut cancel_rx) => return Err(LoopbackError::Cancelled),
        };
        respond(&mut stream, result.as_ref().err()).await;
        result
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow_and_update() {
            return;
        }
    }
}

async fn handle_connection(
    stream: &mut tokio::net::TcpStream,
    expected_state: &str,
) -> Result<AuthorizationCode, LoopbackError> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => return Err(LoopbackError::MalformedRequest),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(2).any(|w| w == b"\r\n") {
                    return parse_request(&buf, expected_state);
                }
                if buf.len() > MAX_REQUEST_BYTES {
                    return Err(LoopbackError::MalformedRequest);
                }
            }
            Err(e) => return Err(LoopbackError::Io(e)),
        }
    }
}

fn parse_request(raw: &[u8], expected_state: &str) -> Result<AuthorizationCode, LoopbackError> {
    let text = String::from_utf8_lossy(raw);
    let mut parts = text.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        return Err(LoopbackError::MalformedRequest);
    }

    let target = target.split('#').next().unwrap_or_default();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => return Err(LoopbackError::MalformedRequest),
    };
    if path != "/" {
        return Err(LoopbackError::MalformedRequest);
    }

    let mut params: Vec<(String, String)> = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.push((percent_decode(key), percent_decode(value)));
    }
    let get = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };

    let state = match get("state") {
        Some(state) if state == expected_state => state,
        _ => return Err(LoopbackError::StateMismatch),
    };

    if let Some(error) = get("error") {
        return if error == "access_denied" {
            Err(LoopbackError::AccessDenied)
        } else {
            Err(LoopbackError::ProviderError(error))
        };
    }

    match get("code") {
        Some(code) if !code.is_empty() => Ok(AuthorizationCode { code, state }),
        _ => Err(LoopbackError::MalformedRequest),
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const SUCCESS_PAGE: &str = "<!DOCTYPE html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>Runegale</title></head>\n<body><p>Signed in to Runegale. You can close this tab.</p></body>\n</html>\n";

fn failure_page(reason: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>Runegale</title></head>\n<body><p>{reason}</p></body>\n</html>\n",
        reason = html_escape(reason)
    )
}

fn failure_reason(error: &LoopbackError) -> String {
    match error {
        LoopbackError::StateMismatch => {
            "Sign-in failed: unexpected request. Please try again.".to_owned()
        }
        LoopbackError::AccessDenied => "Sign-in was cancelled. Please try again.".to_owned(),
        LoopbackError::ProviderError(code) => {
            format!("The provider reported an error ({code}). Please try again.")
        }
        LoopbackError::MalformedRequest => {
            "Sign-in failed: malformed request. Please try again.".to_owned()
        }
        LoopbackError::TimedOut => "Sign-in timed out. Please try again.".to_owned(),
        LoopbackError::Cancelled => "Sign-in was cancelled.".to_owned(),
        LoopbackError::Io(_) => "Sign-in failed: network error. Please try again.".to_owned(),
    }
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Always answers with HTTP 200 and a small self-contained HTML page: browsers
/// must never render their own error page (or a white screen) for a failed
/// OAuth callback. The only provider-supplied text (the OAuth error code) is
/// echoed HTML-escaped, never raw.
async fn respond(stream: &mut tokio::net::TcpStream, failure: Option<&LoopbackError>) {
    let body = match failure {
        None => SUCCESS_PAGE.to_owned(),
        Some(error) => failure_page(&failure_reason(error)),
    };
    let _ = stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
    let _ = stream.shutdown().await;
}
