use std::fmt;
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use encoding_rs::Encoding;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use runegale_domain::ApiError;
use runegale_gmail::api::{
    GmailApi, Message, MessageFormat, MessageHeader, MessagePart, Thread, ThreadPage,
    DEFAULT_PAGE_SIZE,
};
use runegale_store::{
    LabelRecord, LabelRepo, MessageRecord, MessageRepo, ParseStatus, PartRecord, PartRepo,
    RawState, StoreError, SyncStateRepo, ThreadRecord, ThreadRepo,
};

const PHASE_INITIAL: &str = "initial";

#[derive(Debug)]
pub enum SyncError {
    Api(ApiError),
    Store(StoreError),
    Json(serde_json::Error),
    Sql(rusqlite::Error),
    Protocol(&'static str),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Api(e) => {
                // Params carry the diagnosable cause (status/reason/detail);
                // raw response bodies never reach them (#73 redaction).
                write!(f, "gmail api error: {}", e.code().as_str())?;
                for (key, value) in e.params() {
                    write!(f, " {key}={value}")?;
                }
                Ok(())
            }
            SyncError::Store(e) => write!(f, "store error: {e}"),
            SyncError::Json(e) => write!(f, "json error: {e}"),
            SyncError::Sql(e) => write!(f, "sql error: {e}"),
            SyncError::Protocol(e) => write!(f, "thread listing protocol error: {e}"),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<ApiError> for SyncError {
    fn from(e: ApiError) -> Self {
        SyncError::Api(e)
    }
}

impl From<StoreError> for SyncError {
    fn from(e: StoreError) -> Self {
        SyncError::Store(e)
    }
}

impl From<serde_json::Error> for SyncError {
    fn from(e: serde_json::Error) -> Self {
        SyncError::Json(e)
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(e: rusqlite::Error) -> Self {
        SyncError::Sql(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialPhase {
    ProfileLabels,
    ThreadIndex,
    MessageBodies,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    pub phase: InitialPhase,
    pub fetched: u64,
    pub total_estimate: u64,
}

pub trait ProgressSink: Send + Sync {
    fn on_progress(&self, event: ProgressEvent);
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialCursor {
    #[serde(default)]
    pub page_token: Option<String>,
    #[serde(default)]
    pub last_thread_id: Option<String>,
    #[serde(default)]
    pub messages_fetched: u64,
    #[serde(default)]
    pub threads_total_estimate: u64,
    #[serde(default)]
    pub completed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Stage {
    #[default]
    A,
    B,
    C,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProgressState {
    #[serde(default = "default_phase")]
    phase: String,
    #[serde(default)]
    stage: Stage,
}

fn default_phase() -> String {
    PHASE_INITIAL.to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitialSyncReport {
    pub history_id: Option<String>,
    pub threads_indexed: u64,
    pub messages_stored: u64,
}

struct DecodedPart {
    mime_type: String,
    part_order: i64,
    body: String,
    is_attachment: bool,
    file_name: Option<String>,
}

struct MalformedMessage;

pub(crate) enum MessageStoreOutcome {
    Stored,
    SkippedMalformed,
}

pub struct InitialSync<'a, A: GmailApi> {
    api: &'a A,
    conn: &'a mut Connection,
    account_id: &'a str,
    query: &'a str,
    page_size: u32,
    sink: &'a dyn ProgressSink,
}

impl<'a, A: GmailApi> InitialSync<'a, A> {
    pub fn new(
        api: &'a A,
        conn: &'a mut Connection,
        account_id: &'a str,
        sink: &'a dyn ProgressSink,
    ) -> Self {
        Self {
            api,
            conn,
            account_id,
            query: "",
            page_size: DEFAULT_PAGE_SIZE,
            sink,
        }
    }

    pub fn with_query(mut self, query: &'a str) -> Self {
        self.query = query;
        self
    }

    pub fn with_page_size(mut self, page_size: u32) -> Self {
        self.page_size = page_size;
        self
    }

    pub async fn run(&mut self) -> Result<InitialSyncReport, SyncError> {
        let state = SyncStateRepo::ensure(self.conn, self.account_id)?;
        let progress: ProgressState =
            serde_json::from_str(&state.progress_json).unwrap_or_else(|_| ProgressState {
                phase: PHASE_INITIAL.to_string(),
                stage: Stage::A,
            });
        let mut stage = progress.stage;
        let mut history_id = state.history_id.clone();
        let mut cursor: InitialCursor = state
            .initial_cursor_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        let account_id = self.account_id;
        let api = self.api;
        let sink = self.sink;
        let query = self.query;
        let page_size = self.page_size;

        if stage < Stage::B {
            let (hid, cur) = run_phase_a(api, sink, account_id, self.conn).await?;
            history_id = Some(hid);
            cursor = cur;
            stage = Stage::B;
        }

        if stage < Stage::C {
            run_phase_b(
                api,
                sink,
                account_id,
                query,
                page_size,
                self.conn,
                &mut cursor,
                history_id.as_deref(),
            )
            .await?;
            stage = Stage::C;
        }

        if stage < Stage::Done {
            run_phase_c(
                api,
                sink,
                account_id,
                self.conn,
                &mut cursor,
                history_id.as_deref(),
            )
            .await?;
        }

        // Accounts that completed before the completion flag existed carry
        // stage 'done' with a flag-less cursor; without this heal no writer
        // is left to ever set the flag, so the incremental gate would block
        // polling forever (#78 review).
        if stage == Stage::Done && !cursor.completed {
            let tx = self.conn.transaction()?;
            cursor.completed = true;
            SyncStateRepo::save_cursor(
                &tx,
                account_id,
                history_id.as_deref(),
                Some(&serde_json::to_string(&cursor)?),
                &state.progress_json,
            )?;
            tx.commit()?;
        }

        let threads_indexed: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )?;
        let messages_stored: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )?;

        tracing::info!(
            phase = PHASE_INITIAL,
            stage = "done",
            threads_indexed,
            messages_stored,
            "initial sync complete"
        );

        Ok(InitialSyncReport {
            history_id,
            threads_indexed: threads_indexed as u64,
            messages_stored: messages_stored as u64,
        })
    }
}

async fn run_phase_a<A: GmailApi>(
    api: &A,
    sink: &dyn ProgressSink,
    account_id: &str,
    conn: &mut Connection,
) -> Result<(String, InitialCursor), SyncError> {
    let start = Instant::now();
    sink.on_progress(ProgressEvent {
        phase: InitialPhase::ProfileLabels,
        fetched: 0,
        total_estimate: 0,
    });

    let profile = api.profile().await?;
    let labels = api.list_labels().await?;

    let tx = conn.transaction()?;
    for label in &labels {
        LabelRepo::upsert(
            &tx,
            &LabelRecord {
                id: format!("{account_id}:{}", label.id),
                account_id: account_id.to_string(),
                provider_label_id: label.id.clone(),
                name: label.name.clone(),
                kind: label.kind.clone().unwrap_or_else(|| "user".to_string()),
            },
        )?;
    }

    let cursor = InitialCursor {
        threads_total_estimate: profile.threads_total,
        ..Default::default()
    };
    let progress = ProgressState {
        phase: PHASE_INITIAL.to_string(),
        stage: Stage::B,
    };
    SyncStateRepo::save_cursor(
        &tx,
        account_id,
        Some(&profile.history_id),
        Some(&serde_json::to_string(&cursor)?),
        &serde_json::to_string(&progress)?,
    )?;
    tx.commit()?;

    let elapsed = start.elapsed();
    tracing::info!(
        phase = "profile_labels",
        elapsed_ms = elapsed.as_millis(),
        history_id = %profile.history_id,
        "initial sync phase A complete"
    );

    Ok((profile.history_id, cursor))
}

#[allow(clippy::too_many_arguments)]
async fn run_phase_b<A: GmailApi>(
    api: &A,
    sink: &dyn ProgressSink,
    account_id: &str,
    query: &str,
    page_size: u32,
    conn: &mut Connection,
    cursor: &mut InitialCursor,
    history_id: Option<&str>,
) -> Result<(), SyncError> {
    if page_size == 0 {
        return Err(SyncError::Protocol("page size must be positive"));
    }
    let start = Instant::now();
    sink.on_progress(ProgressEvent {
        phase: InitialPhase::ThreadIndex,
        fetched: 0,
        total_estimate: cursor.threads_total_estimate,
    });

    let mut indexed_total = 0u64;
    loop {
        let page: ThreadPage = api
            .list_threads(query, cursor.page_token.as_deref(), page_size)
            .await?;

        let tx = conn.transaction()?;
        for thread in &page.threads {
            ThreadRepo::upsert(
                &tx,
                &thread_record(account_id, thread),
            )?;
        }
        indexed_total += page.threads.len() as u64;
        let previous_token = cursor.page_token.take();
        cursor.page_token = page.next_page_token.clone();
        if cursor.page_token.is_some() && cursor.page_token == previous_token {
            return Err(SyncError::Protocol("page token did not advance"));
        }
        if let Some(estimate) = page.result_size_estimate {
            cursor.threads_total_estimate = estimate;
        }
        let next_stage = if cursor.page_token.is_none() {
            Stage::C
        } else {
            Stage::B
        };
        let progress = ProgressState {
            phase: PHASE_INITIAL.to_string(),
            stage: next_stage,
        };
        SyncStateRepo::save_cursor(
            &tx,
            account_id,
            history_id,
            Some(&serde_json::to_string(cursor)?),
            &serde_json::to_string(&progress)?,
        )?;
        tx.commit()?;

        sink.on_progress(ProgressEvent {
            phase: InitialPhase::ThreadIndex,
            fetched: indexed_total,
            total_estimate: cursor.threads_total_estimate,
        });

        if cursor.page_token.is_none() {
            break;
        }
    }

    let elapsed = start.elapsed();
    tracing::info!(
        phase = "thread_index",
        elapsed_ms = elapsed.as_millis(),
        threads_indexed = indexed_total,
        "initial sync phase B complete"
    );

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_phase_c<A: GmailApi>(
    api: &A,
    sink: &dyn ProgressSink,
    account_id: &str,
    conn: &mut Connection,
    cursor: &mut InitialCursor,
    history_id: Option<&str>,
) -> Result<(), SyncError> {
    let start = Instant::now();
    sink.on_progress(ProgressEvent {
        phase: InitialPhase::MessageBodies,
        fetched: cursor.messages_fetched,
        total_estimate: cursor.threads_total_estimate,
    });

    let thread_ids = ordered_thread_ids(conn, account_id)?;
    let start_index = match &cursor.last_thread_id {
        Some(last) => thread_ids
            .iter()
            .position(|t| t == last)
            .map(|i| i + 1)
            .unwrap_or(0),
        None => 0,
    };

    let mut stored_total = 0u64;
    for provider_thread_id in thread_ids.iter().skip(start_index) {
        let thread: Thread = api
            .get_thread(provider_thread_id, MessageFormat::Full)
            .await?;

        let tx = conn.transaction()?;
        ThreadRepo::upsert(&tx, &thread_record(account_id, &thread))?;
        let mut stored_in_thread = 0u64;
        for message in &thread.messages {
            match store_message(&tx, account_id, provider_thread_id, message)? {
                MessageStoreOutcome::Stored => stored_in_thread += 1,
                MessageStoreOutcome::SkippedMalformed => {
                    tracing::warn!(
                        provider_thread_id = %provider_thread_id,
                        provider_message_id = %message.id,
                        "skipping malformed message during initial sync"
                    );
                }
            }
        }
        cursor.last_thread_id = Some(provider_thread_id.clone());
        cursor.messages_fetched += stored_in_thread;
        stored_total += stored_in_thread;
        let progress = ProgressState {
            phase: PHASE_INITIAL.to_string(),
            stage: Stage::C,
        };
        SyncStateRepo::save_cursor(
            &tx,
            account_id,
            history_id,
            Some(&serde_json::to_string(cursor)?),
            &serde_json::to_string(&progress)?,
        )?;
        tx.commit()?;

        sink.on_progress(ProgressEvent {
            phase: InitialPhase::MessageBodies,
            fetched: cursor.messages_fetched,
            total_estimate: cursor.threads_total_estimate,
        });
    }

    let tx = conn.transaction()?;
    cursor.completed = true;
    let progress = ProgressState {
        phase: PHASE_INITIAL.to_string(),
        stage: Stage::Done,
    };
    SyncStateRepo::save_cursor(
        &tx,
        account_id,
        history_id,
        Some(&serde_json::to_string(cursor)?),
        &serde_json::to_string(&progress)?,
    )?;
    tx.commit()?;

    let elapsed = start.elapsed();
    tracing::info!(
        phase = "message_bodies",
        elapsed_ms = elapsed.as_millis(),
        threads = thread_ids.len() as u64,
        messages_stored = stored_total,
        "initial sync phase C complete"
    );

    Ok(())
}

pub(crate) fn thread_record(account_id: &str, thread: &Thread) -> ThreadRecord {
    ThreadRecord {
        id: format!("{account_id}:{}", thread.id),
        account_id: account_id.to_string(),
        provider_thread_id: thread.id.clone(),
        subject: thread_subject(thread),
        snippet: thread_snippet(thread),
        latest_date_ms: thread_latest_date(thread),
    }
}

fn thread_subject(thread: &Thread) -> String {
    thread
        .messages
        .iter()
        .filter_map(|message| message.payload.as_ref())
        .filter_map(|payload| find_header(&payload.headers, "Subject"))
        .find(|subject| !subject.is_empty())
        .unwrap_or_default()
}

fn thread_snippet(thread: &Thread) -> String {
    thread
        .messages
        .iter()
        .filter_map(|message| message.snippet.as_deref())
        .find(|snippet| !snippet.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn thread_latest_date(thread: &Thread) -> i64 {
    thread
        .messages
        .iter()
        .filter_map(|m| m.internal_date.as_deref()?.parse::<i64>().ok())
        .max()
        .unwrap_or(0)
}

fn ordered_thread_ids(conn: &Connection, account_id: &str) -> Result<Vec<String>, SyncError> {
    let mut stmt =
        conn.prepare("SELECT provider_thread_id FROM threads WHERE account_id = ?1 ORDER BY id ASC")?;
    let rows = stmt
        .query_map([account_id], |row| row.get::<_, String>(0))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub(crate) fn store_message(
    conn: &Connection,
    account_id: &str,
    provider_thread_id: &str,
    message: &Message,
) -> Result<MessageStoreOutcome, SyncError> {
    let thread_row_id = format!("{account_id}:{provider_thread_id}");
    let headers: Vec<MessageHeader> = message
        .payload
        .as_ref()
        .map(|p| p.headers.clone())
        .unwrap_or_default();
    let subject = find_header(&headers, "Subject").unwrap_or_default();
    let senders = find_header(&headers, "From").map(|v| vec![v]).unwrap_or_default();
    let date_ms = message
        .internal_date
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let snippet = message.snippet.clone().unwrap_or_default();

    let root = match &message.payload {
        Some(p) => p,
        None => {
            MessageRepo::upsert(
                conn,
                &MessageRecord {
                    account_id: account_id.to_string(),
                    thread_id: thread_row_id,
                    provider_message_id: message.id.clone(),
                    subject,
                    senders,
                    date_ms,
                    snippet,
                    raw: None,
                    raw_state: RawState::Absent,
                    parse_status: ParseStatus::Parsed,
                },
            )?;
            return Ok(MessageStoreOutcome::Stored);
        }
    };

    let (mime, parts) = match build_mime_and_parts(&headers, root) {
        Ok(v) => v,
        Err(_) => return Ok(MessageStoreOutcome::SkippedMalformed),
    };

    let row_id = MessageRepo::upsert(
        conn,
        &MessageRecord {
            account_id: account_id.to_string(),
            thread_id: thread_row_id,
            provider_message_id: message.id.clone(),
            subject,
            senders,
            date_ms,
            snippet,
            raw: Some(mime.into_bytes()),
            raw_state: RawState::Stored,
            parse_status: ParseStatus::Parsed,
        },
    )?;

    for part in &parts {
        PartRepo::upsert(
            conn,
            &PartRecord {
                id: format!("{row_id}:{}", part.part_order),
                message_id: row_id.to_string(),
                mime_type: part.mime_type.clone(),
                part_order: part.part_order,
                body: part.body.clone(),
                is_attachment: part.is_attachment,
                file_name: part.file_name.clone(),
            },
        )?;
    }

    Ok(MessageStoreOutcome::Stored)
}

fn build_mime_and_parts(
    headers: &[MessageHeader],
    root: &MessagePart,
) -> Result<(String, Vec<DecodedPart>), MalformedMessage> {
    let mut out = String::new();
    for h in headers {
        let lower = h.name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-type" | "content-transfer-encoding" | "mime-version"
        ) {
            continue;
        }
        out.push_str(&format!("{}: {}\n", h.name, h.value));
    }
    out.push_str("MIME-Version: 1.0\n");

    let mut builder = MimeBuilder {
        parts: Vec::new(),
        next_order: 0,
        boundary_seq: 0,
    };
    builder.render_part(&mut out, root, 0)?;
    Ok((out, builder.parts))
}

struct MimeBuilder {
    parts: Vec<DecodedPart>,
    next_order: i64,
    boundary_seq: u32,
}

impl MimeBuilder {
    fn render_part(
        &mut self,
        out: &mut String,
        part: &MessagePart,
        depth: usize,
    ) -> Result<(), MalformedMessage> {
        let is_container = !part.parts.is_empty();
        let mime = part
            .mime_type
            .clone()
            .unwrap_or_else(|| {
                if is_container {
                    "multipart/mixed".to_string()
                } else {
                    "text/plain".to_string()
                }
            });

        if is_container {
            self.boundary_seq += 1;
            let boundary = format!("----=_Part_{}_{}", self.boundary_seq, depth);
            out.push_str(&format!("Content-Type: {mime}; boundary=\"{boundary}\"\n\n"));
            for (i, child) in part.parts.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                out.push_str(&format!("--{boundary}\n"));
                self.render_part(out, child, depth + 1)?;
            }
            out.push_str(&format!("--{boundary}--\n"));
        } else {
            out.push_str(&format!("Content-Type: {mime}\n"));
            if is_attachment_part(part) {
                match &part.filename {
                    Some(fname) => out
                        .push_str(&format!("Content-Disposition: attachment; filename=\"{fname}\"\n")),
                    None => out.push_str("Content-Disposition: attachment\n"),
                }
                out.push('\n');
                self.parts.push(DecodedPart {
                    mime_type: mime,
                    part_order: self.next_order,
                    body: String::new(),
                    is_attachment: true,
                    file_name: part.filename.clone(),
                });
                self.next_order += 1;
            } else {
                let data = part
                    .body
                    .as_ref()
                    .and_then(|b| b.data.as_deref())
                    .unwrap_or("");
                let bytes = decode_base64_body(data).ok_or(MalformedMessage)?;
                let (decoded, transfer_encoding) = decode_inline_body(&bytes, part)?;
                out.push_str(&format!("Content-Transfer-Encoding: {transfer_encoding}\n\n"));
                out.push_str(&decoded);
                out.push('\n');
                self.parts.push(DecodedPart {
                    mime_type: mime,
                    part_order: self.next_order,
                    body: decoded,
                    is_attachment: false,
                    file_name: None,
                });
                self.next_order += 1;
            }
        }
        Ok(())
    }
}

fn is_attachment_part(part: &MessagePart) -> bool {
    match find_header(&part.headers, "Content-Disposition") {
        Some(value) => value.to_ascii_lowercase().starts_with("attachment"),
        None => part.filename.is_some(),
    }
}

fn content_type_param(value: &str, name: &str) -> Option<String> {
    value.split(';').skip(1).find_map(|param| {
        let (key, val) = param.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| val.trim().trim_matches('"').to_owned())
    })
}

fn decode_base64_body(data: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
    let cleaned: Vec<u8> = data
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    for engine in [URL_SAFE_NO_PAD, URL_SAFE, STANDARD] {
        if let Ok(bytes) = engine.decode(&cleaned) {
            return Some(bytes);
        }
    }
    None
}

fn decode_inline_body(
    bytes: &[u8],
    part: &MessagePart,
) -> Result<(String, &'static str), MalformedMessage> {
    if is_text_mime(part) {
        let charset = find_header(&part.headers, "Content-Type")
            .as_deref()
            .and_then(|content_type| content_type_param(content_type, "charset"));
        return match charset.and_then(|label| Encoding::for_label(label.as_bytes())) {
            Some(encoding) => {
                let (text, _, had_errors) = encoding.decode(bytes);
                if had_errors {
                    Err(MalformedMessage)
                } else {
                    Ok((text.into_owned(), "8bit"))
                }
            }
            None => std::str::from_utf8(bytes)
                .map(|text| (text.to_owned(), "8bit"))
                .map_err(|_| MalformedMessage),
        };
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok((text.to_owned(), "8bit")),
        // Inline binary that is not valid UTF-8 (e.g. a CID image): keep it losslessly.
        Err(_) => Ok((STANDARD.encode(bytes), "base64")),
    }
}

fn is_text_mime(part: &MessagePart) -> bool {
    part.mime_type
        .as_deref()
        .unwrap_or("text/plain")
        .to_ascii_lowercase()
        .starts_with("text/")
}

fn find_header(headers: &[MessageHeader], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.clone())
}