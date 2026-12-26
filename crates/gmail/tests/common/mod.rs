#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use runegale_gmail::vault::{StoredToken, TokenVault, VaultError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing_subscriber::fmt::MakeWriter;

static LOG_CAPTURE: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

fn install_global_log_capture() {
    let _ = LOG_CAPTURE.get_or_init(|| {
        // tracing caches each callsite's interest once per process; a callsite
        // first touched by a thread without a subscriber stays disabled for
        // the whole binary, so the capture must be the global default before
        // any test drives the client.
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(LogBuffer(buffer.clone()))
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("log capture installs exactly once per test binary");
        buffer
    });
}

pub fn log_capture_buffer() -> Arc<Mutex<Vec<u8>>> {
    install_global_log_capture();
    LOG_CAPTURE.get().expect("log capture installed").clone()
}

struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = VecWriter;

    fn make_writer(&'a self) -> VecWriter {
        VecWriter(self.0.clone())
    }
}

struct VecWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct MemoryVault {
    entries: Arc<Mutex<HashMap<String, String>>>,
}

impl MemoryVault {
    pub fn seed(&self, email: &str, token: &StoredToken) {
        let secret = serde_json::to_string(token).expect("seed token serializes");
        self.entries
            .lock()
            .unwrap()
            .insert(email.to_owned(), secret);
    }

    pub fn secret(&self, email: &str) -> String {
        self.entries
            .lock()
            .unwrap()
            .get(email)
            .cloned()
            .expect("vault entry exists")
    }
}

impl TokenVault for MemoryVault {
    fn store(&self, email: &str, token: &StoredToken) -> Result<(), VaultError> {
        let secret = serde_json::to_string(token)
            .map_err(|error| VaultError::Unexpected(error.to_string()))?;
        self.entries
            .lock()
            .unwrap()
            .insert(email.to_owned(), secret);
        Ok(())
    }

    fn load(&self, email: &str) -> Result<Option<StoredToken>, VaultError> {
        let Some(secret) = self.entries.lock().unwrap().get(email).cloned() else {
            return Ok(None);
        };
        serde_json::from_str(&secret)
            .map(Some)
            .map_err(|error| VaultError::Unexpected(error.to_string()))
    }

    fn delete(&self, email: &str) -> Result<(), VaultError> {
        self.entries.lock().unwrap().remove(email);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct StubResponse {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl StubResponse {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

pub struct StubTokenServer {
    endpoint: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl StubTokenServer {
    pub async fn start(responses: Vec<(u16, String)>) -> Self {
        Self::start_responses(
            responses
                .into_iter()
                .map(|(status, body)| StubResponse::new(status, body))
                .collect(),
        )
        .await
    }

    pub async fn start_responses(responses: Vec<StubResponse>) -> Self {
        install_global_log_capture();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub token server");
        let endpoint = format!("http://{}", listener.local_addr().expect("stub local addr"));
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let queue: Arc<Mutex<VecDeque<StubResponse>>> = Arc::new(Mutex::new(
            responses
                .into_iter()
                .collect(),
        ));
        let accept_requests = requests.clone();
        let accept_queue = queue.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = accept_requests.clone();
                let queue = accept_queue.clone();
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    requests.lock().unwrap().push(request);
                    let response = queue.lock().unwrap().pop_front();
                    if let Some(response) = response {
                        write_response(stream, response).await;
                    }
                });
            }
        });
        Self { endpoint, requests }
    }

    pub fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.lines().next()?.split_whitespace().nth(1)?.to_owned();
    let headers: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let content_length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())?
    });
    let mut body = vec![0u8; content_length.unwrap_or(0)];
    if !body.is_empty() {
        stream.read_exact(&mut body).await.ok()?;
    }
    Some(RecordedRequest {
        target,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

async fn write_response(mut stream: TcpStream, response: StubResponse) {
    let reason = if response.status < 400 { "OK" } else { "Error" };
    let extra_headers: String = response
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let head = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
        response.status,
        reason,
        response.body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(response.body.as_bytes()).await;
    let _ = stream.flush().await;
}

pub fn token_json(
    access_token: &str,
    expires_in: u64,
    refresh_token: Option<&str>,
    scope: Option<&str>,
) -> String {
    let mut object = serde_json::Map::new();
    object.insert("access_token".into(), serde_json::json!(access_token));
    object.insert("expires_in".into(), serde_json::json!(expires_in));
    if let Some(refresh_token) = refresh_token {
        object.insert("refresh_token".into(), serde_json::json!(refresh_token));
    }
    if let Some(scope) = scope {
        object.insert("scope".into(), serde_json::json!(scope));
    }
    serde_json::to_string(&serde_json::Value::Object(object)).expect("stub json serializes")
}
