#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RawState {
    Absent,
    Stored,
    /// A fetch was attempted but nothing cacheable exists (no payload or
    /// malformed MIME); marks the message terminal so lazy fetch never
    /// refetches it.
    NoBody,
}

impl RawState {
    pub const ALL: [RawState; 3] = [RawState::Absent, RawState::Stored, RawState::NoBody];

    pub fn as_str(self) -> &'static str {
        match self {
            RawState::Absent => "absent",
            RawState::Stored => "stored",
            RawState::NoBody => "no_body",
        }
    }
}

impl std::str::FromStr for RawState {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "absent" => Ok(RawState::Absent),
            "stored" => Ok(RawState::Stored),
            "no_body" => Ok(RawState::NoBody),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParseStatus {
    Pending,
    Parsed,
    Failed,
}

impl ParseStatus {
    pub const ALL: [ParseStatus; 3] = [
        ParseStatus::Pending,
        ParseStatus::Parsed,
        ParseStatus::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ParseStatus::Pending => "pending",
            ParseStatus::Parsed => "parsed",
            ParseStatus::Failed => "failed",
        }
    }
}

impl std::str::FromStr for ParseStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(ParseStatus::Pending),
            "parsed" => Ok(ParseStatus::Parsed),
            "failed" => Ok(ParseStatus::Failed),
            _ => Err(()),
        }
    }
}

#[derive(Debug)]
pub enum StoreError {
    Db(rusqlite::Error),
    Json(serde_json::Error),
    InvalidValue(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(error) => write!(f, "database error: {error}"),
            Self::Json(error) => write!(f, "malformed stored data: {error}"),
            Self::InvalidValue(value) => write!(f, "invalid stored value: {value}"),
        }
    }
}

impl std::error::Error for StoreError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRecord {
    pub id: String,
    pub account_id: String,
    pub provider_thread_id: String,
    pub subject: String,
    pub snippet: String,
    pub latest_date_ms: i64,
    pub sync_order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSummary {
    pub id: String,
    pub provider_thread_id: String,
    pub subject: String,
    pub snippet: String,
    pub latest_date_ms: i64,
    pub unread_count: u32,
    pub sync_order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadListItem {
    pub id: String,
    pub provider_thread_id: String,
    pub subject: String,
    pub snippet: String,
    pub senders: Vec<String>,
    pub latest_date_ms: i64,
    pub unread_count: u32,
    pub sync_order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageCursor {
    pub latest_date_ms: i64,
    pub sync_order: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRecord {
    pub account_id: String,
    pub thread_id: String,
    pub provider_message_id: String,
    pub subject: String,
    pub senders: Vec<String>,
    pub date_ms: i64,
    pub snippet: String,
    pub raw: Option<Vec<u8>>,
    pub raw_state: RawState,
    pub parse_status: ParseStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSummary {
    pub id: i64,
    pub thread_id: String,
    pub provider_message_id: String,
    pub subject: String,
    pub senders: Vec<String>,
    pub date_ms: i64,
    pub unread: bool,
    pub snippet: String,
    pub raw_state: RawState,
    pub parse_status: ParseStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRecord {
    pub id: String,
    pub message_id: String,
    pub mime_type: String,
    pub part_order: i64,
    pub body: String,
    pub is_attachment: bool,
    pub file_name: Option<String>,
}

/// One message of a thread with its stored raw MIME (#69): the reading pane
/// needs messages and bodies in a single store read, newest first. Bodies
/// and attachments are re-parsed from `raw`, so decoded part rows are not
/// part of this read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMessage {
    pub summary: MessageSummary,
    pub raw: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelRecord {
    pub id: String,
    pub account_id: String,
    pub provider_label_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncState {
    pub account_id: String,
    pub history_id: Option<String>,
    pub initial_cursor_json: Option<String>,
    pub progress_json: String,
    pub next_poll_at_ms: Option<i64>,
    pub backoff_until_ms: Option<i64>,
}
