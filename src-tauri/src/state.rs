use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use runegale_gmail::api::TokenProvider;
use runegale_gmail::client::GmailClient;
use runegale_gmail::flow::{ConnectFlow, OpenUrlError};
use runegale_gmail::oauth::{google_client_id, google_client_secret};
use runegale_gmail::tokens::system_time_ms;
use runegale_gmail::vault::CredentialManagerVault;
use runegale_store::open_db;

const DB_FILE_NAME: &str = "runegale.sqlite3";

/// Everything the account commands need; built once at startup and shared
/// across all IPC calls.
pub struct AppState {
    db: Arc<Mutex<Connection>>,
    flow: Arc<ConnectFlow<GmailClient>>,
}

impl AppState {
    pub fn new(data_dir: &Path) -> Result<Self, AppStateError> {
        std::fs::create_dir_all(data_dir)?;
        let conn = open_db(&data_dir.join(DB_FILE_NAME))?;
        let db = Arc::new(Mutex::new(conn));
        // An absent client id or secret stays empty; the flow rejects them
        // with `missing_client_id`/`missing_client_secret` instead of failing
        // at startup.
        let client_id = google_client_id().unwrap_or_default().to_owned();
        let client_secret = google_client_secret().unwrap_or_default().to_owned();
        let flow = ConnectFlow::new(
            client_id,
            client_secret,
            Arc::new(CredentialManagerVault),
            Arc::new(|provider: Arc<dyn TokenProvider>| GmailClient::new(provider)),
            db.clone(),
            Arc::new(open_in_browser),
            Arc::new(system_time_ms),
        );
        Ok(Self {
            db,
            flow: Arc::new(flow),
        })
    }

    pub fn db(&self) -> &Arc<Mutex<Connection>> {
        &self.db
    }

    pub fn flow(&self) -> &Arc<ConnectFlow<GmailClient>> {
        &self.flow
    }
}

fn open_in_browser(url: &str) -> Result<(), OpenUrlError> {
    // Consent URLs are always https; the opener plugin enforces no scope here.
    tauri_plugin_opener::open_url(url, None::<&str>)
        .map_err(|error| OpenUrlError::new(error.to_string()))
}

#[derive(Debug)]
pub enum AppStateError {
    Io(std::io::Error),
    Db(rusqlite::Error),
}

impl From<std::io::Error> for AppStateError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for AppStateError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

impl std::fmt::Display for AppStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "data directory preparation failed: {error}"),
            Self::Db(error) => write!(f, "account database could not be opened: {error}"),
        }
    }
}