use std::fmt;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use encoding_rs::Encoding;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer, Serialize};

use runegale_domain::{ApiError, ApiErrorCode};
use runegale_gmail::api::{
    GmailApi, Message, MessageFormat, MessageHeader, MessagePart, Thread, ThreadPage,
    DEFAULT_PAGE_SIZE,
};
use runegale_gmail::retry::{with_quota_retry, QuotaRetryPolicy};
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
    ThreadMetadata,
}

// ADR 0011: `threads.get(format=metadata)` is budgeted at ≤40 of the
// 6,000-units/min ceiling, and phase C is two-tier. C0 bursts the head of
// the list (first list page 50 + prefetch lookahead ~5) back-to-back at
// ~250 ms pacing: the burst alone is 55 × 40 = 2,200 units, leaving
// ≥3,600 units/min headroom for user actions. But C1 starts immediately
// after the burst and ~45 more calls land by t+60 s (~4,000 units in the
// first minute, headroom ~2,000), and the burst's instantaneous rate
// (~244 calls/min) exceeds the ceiling rate (6,000 units/min ÷ 40).
// Only the minute-total budget plus the quota-aware retry protect the
// window; the retry is the hard limiter.
const C0_BURST_SIZE: usize = 55;
const C0_PACE: Duration = Duration::from_millis(250);
// 1 s/thread keeps C1 combined with the C0 burst at ~4,040 units/min:
// ~2,000 units of headroom (~33% of the budget) remain on the burst
// minute; quota-aware retry is the hard limiter.
const C1_PACE: Duration = Duration::from_secs(1);
// Phase C can enrich thousands of threads at roughly one thread per second,
// so a progress line every 500 threads keeps long syncs observable without
// flooding the log.
const PHASE_C_PROGRESS_EVERY: u64 = 500;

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
    pub threads_total_estimate: u64,
    #[serde(default)]
    pub completed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize)]
#[serde(rename_all = "lowercase")]
enum Stage {
    #[default]
    A,
    B,
    C,
    Done,
}

// Legacy stage "c" was the removed full-body phase (ADR 0009): accounts that
// finished it hold a complete thread index without metadata, which is exactly
// the resumption point of the new metadata phase C.
impl<'de> Deserialize<'de> for Stage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match String::deserialize(deserializer)?.as_str() {
            "a" => Ok(Stage::A),
            "b" => Ok(Stage::B),
            "c" => Ok(Stage::C),
            "done" => Ok(Stage::Done),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["a", "b", "c", "done"],
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProgressState {
    #[serde(default = "default_phase")]
    phase: String,
    #[serde(default)]
    stage: Stage,
    // Set once phase C completed for the current thread index. Rows phase C
    // can never date (server-side deletions, threads without internalDate)
    // would otherwise re-trigger the heal on every start.
    #[serde(default)]
    metadata_done: bool,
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

#[derive(Debug)]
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
    background_pace: Duration,
    burst_pace: Duration,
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
            background_pace: C1_PACE,
            burst_pace: C0_PACE,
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

    /// Pace between C1 background metadata calls; the C0 burst has its own pace.
    pub fn with_background_pace(mut self, pace: Duration) -> Self {
        self.background_pace = pace;
        self
    }

    pub fn with_burst_pace(mut self, pace: Duration) -> Self {
        self.burst_pace = pace;
        self
    }

    pub async fn run(&mut self) -> Result<InitialSyncReport, SyncError> {
        let state = SyncStateRepo::ensure(self.conn, self.account_id)?;
        let progress: ProgressState =
            serde_json::from_str(&state.progress_json).unwrap_or_else(|_| ProgressState {
                phase: PHASE_INITIAL.to_string(),
                stage: Stage::A,
                metadata_done: false,
            });
        let mut stage = progress.stage;
        let mut history_id = state.history_id.clone();
        let mut cursor: InitialCursor = state
            .initial_cursor_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        // Once incremental sync takes over, the poller rewrites progress_json
        // with its own schema, so the stored stage cannot signal completion
        // anymore. A non-initial phase plus a persisted history id and a
        // completed cursor are the durable signal that the index is synced;
        // only the one-shot ADR-0010 metadata heal may remain.
        if progress.phase != PHASE_INITIAL && history_id.is_some() && cursor.completed {
            stage = Stage::Done;
        }

        let account_id = self.account_id;
        let api = self.api;
        let sink = self.sink;
        let query = self.query;
        let page_size = self.page_size;

        // Pre-ADR-0010 installs completed with every row at latest_date_ms = 0
        // (threads.list is index-only), so a "done" account whose rows stayed
        // undated must be downgraded to stage C; otherwise no writer is left
        // to ever fetch display metadata and the list stays date-less forever.
        // The marker keeps the heal one-shot: rows phase C cannot date stay
        // date-less instead of re-running the heal on every start.
        if stage == Stage::Done
            && !progress.metadata_done
            && has_undated_threads(self.conn, account_id)?
        {
            stage = Stage::C;
        }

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
                self.background_pace,
                self.burst_pace,
                history_id.as_deref(),
                &cursor,
            )
            .await?;
            stage = Stage::Done;
        }

        // Accounts that completed before the completion flag existed carry
        // stage 'done' with a flag-less cursor; without this heal no writer
        // is left to ever set the flag, so the incremental gate would block
        // polling forever (#78 review).
        if stage == Stage::Done && !cursor.completed {
            let tx = self.conn.transaction()?;
            cursor.completed = true;
            // Re-read instead of reusing the entry snapshot: phases A–C of
            // this run may have rewritten progress_json (notably phase C's
            // metadata_done marker), and the stale snapshot would clobber it.
            let progress_json = SyncStateRepo::ensure(&tx, account_id)?.progress_json;
            SyncStateRepo::save_cursor(
                &tx,
                account_id,
                history_id.as_deref(),
                Some(&serde_json::to_string(&cursor)?),
                &progress_json,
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
        metadata_done: false,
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

    // Resume safety: sync_order of already-persisted rows survives the
    // upsert conflict, so a resumed run must continue numbering after them
    // instead of re-issuing 0..n.
    let mut indexed_total: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE account_id = ?1",
            params![account_id],
            |row| row.get::<_, i64>(0),
        )?
        .try_into()
        .map_err(|_| SyncError::Protocol("thread count overflowed u64"))?;
    loop {
        let page: ThreadPage = api
            .list_threads(query, cursor.page_token.as_deref(), page_size)
            .await?;

        let tx = conn.transaction()?;
        for thread in &page.threads {
            // ADR 0010: threads.list carries no display metadata; the row is
            // indexed with its list position so undated threads keep the
            // newest-first fallback order until phase C dates them.
            let mut record = thread_record(account_id, thread);
            record.sync_order = indexed_total as i64;
            indexed_total += 1;
            ThreadRepo::upsert(&tx, &record)?;
        }
        let previous_token = cursor.page_token.take();
        cursor.page_token = page.next_page_token.clone();
        if cursor.page_token.is_some() && cursor.page_token == previous_token {
            return Err(SyncError::Protocol("page token did not advance"));
        }
        // The final page commits the completion flag atomically with the
        // cursor and the stage transition: no run can observe a finished
        // thread index with an incomplete cursor (#78 review).
        let finalizing = cursor.page_token.is_none();
        if finalizing {
            cursor.completed = true;
        }
        let progress = ProgressState {
            phase: PHASE_INITIAL.to_string(),
            stage: if finalizing { Stage::C } else { Stage::B },
            // Phase B completing implies phase C has not run for this index.
            metadata_done: false,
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

pub(crate) fn thread_record(account_id: &str, thread: &Thread) -> ThreadRecord {
    ThreadRecord {
        id: format!("{account_id}:{}", thread.id),
        account_id: account_id.to_string(),
        provider_thread_id: thread.id.clone(),
        subject: thread_subject(thread),
        snippet: thread_snippet(thread),
        latest_date_ms: thread_latest_date(thread),
        sync_order: 0,
    }
}

fn has_undated_threads(conn: &Connection, account_id: &str) -> Result<bool, SyncError> {
    let undated: i64 = conn.query_row(
        "SELECT COUNT(*) FROM threads WHERE account_id = ?1 AND latest_date_ms = 0",
        params![account_id],
        |row| row.get(0),
    )?;
    Ok(undated > 0)
}

/// ADR 0011 phase C: `threads.get(format=metadata)` per undated thread in
/// list order. Rows gain their date immediately, so the list fills
/// top-down and an interrupted run resumes by simply re-querying the
/// undated set. Metadata upserts never touch cached bodies. The C0 burst
/// tier is keyed to the absolute list position (`sync_order <
/// C0_BURST_SIZE`), so a resume after a crash mid-burst bursts only the
/// remaining head of the list instead of the next 55 undated threads; the
/// remainder runs at the C1 background pace, with the quota-aware retry as
/// the hard limiter.
#[allow(clippy::too_many_arguments)]
async fn run_phase_c<A: GmailApi>(
    api: &A,
    sink: &dyn ProgressSink,
    account_id: &str,
    conn: &mut Connection,
    background_pace: Duration,
    burst_pace: Duration,
    history_id: Option<&str>,
    cursor: &InitialCursor,
) -> Result<u64, SyncError> {
    let start = Instant::now();
    // Snapshot the undated set once: iterating a fixed list terminates even
    // when a fetch yields no date (empty thread, message without
    // internalDate), which a re-queried undated set would loop on forever.
    let undated: Vec<(String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT provider_thread_id, sync_order FROM threads
             WHERE account_id = ?1 AND latest_date_ms = 0
             ORDER BY sync_order ASC",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut undated = Vec::new();
        for row in rows {
            match row {
                Ok(entry) => undated.push(entry),
                // Silently dropping a row would strand a thread with no date
                // and no order until the next full resync, so surface it.
                Err(err) => tracing::warn!(
                    account_id,
                    %err,
                    "phase C snapshot: unreadable thread row skipped",
                ),
            }
        }
        undated
    };
    let total_estimate = undated.len() as u64;
    sink.on_progress(ProgressEvent {
        phase: InitialPhase::ThreadMetadata,
        fetched: 0,
        total_estimate,
    });
    let policy = QuotaRetryPolicy::default();
    let mut fetched = 0u64;
    for (index, (provider_thread_id, sync_order)) in undated.iter().enumerate() {
        if index > 0 {
            // Tier by absolute list position, not by position in the
            // re-queried snapshot: after a mid-burst crash the snapshot
            // starts mid-list, and indexing it would burst the next 55
            // undated threads (deep-tail included) at the burst rate.
            let pace = if *sync_order < C0_BURST_SIZE as i64 {
                burst_pace
            } else {
                background_pace
            };
            tokio::time::sleep(pace).await;
        }
        let thread = match with_quota_retry(&policy, || {
            api.get_thread(provider_thread_id, MessageFormat::Metadata)
        })
        .await
        {
            Ok(thread) => thread,
            Err(error) if error.code() == ApiErrorCode::NotFound => {
                // The thread was deleted server-side after the index was
                // built. Failing the run would block polling forever and the
                // heal would retry it on every start; leave the row date-less
                // and let the next full resync prune it.
                tracing::warn!(
                    account_id,
                    provider_thread_id = %provider_thread_id,
                    code = error.code().as_str(),
                    "phase C: thread is gone from the server; left date-less",
                );
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let tx = conn.transaction()?;
        ThreadRepo::upsert(&tx, &thread_record(account_id, &thread))?;
        for message in &thread.messages {
            store_message_metadata(&tx, account_id, &thread.id, message)?;
        }
        tx.commit()?;
        fetched += 1;
        sink.on_progress(ProgressEvent {
            phase: InitialPhase::ThreadMetadata,
            fetched,
            total_estimate,
        });
        if fetched.is_multiple_of(PHASE_C_PROGRESS_EVERY) {
            tracing::info!(
                account_id,
                phase = "thread_metadata",
                elapsed_ms = start.elapsed().as_millis(),
                threads_enriched = fetched,
                threads_remaining = total_estimate.saturating_sub(fetched),
                "initial sync phase C progress"
            );
        }
    }
    let tx = conn.transaction()?;
    let progress = ProgressState {
        phase: PHASE_INITIAL.to_string(),
        stage: Stage::Done,
        metadata_done: true,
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
        phase = "thread_metadata",
        elapsed_ms = elapsed.as_millis(),
        threads_enriched = fetched,
        "initial sync phase C complete"
    );
    Ok(fetched)
}

pub(crate) fn store_message_metadata(
    conn: &Connection,
    account_id: &str,
    provider_thread_id: &str,
    message: &Message,
) -> Result<(), SyncError> {
    let thread_row_id = format!("{account_id}:{provider_thread_id}");
    let headers: Vec<MessageHeader> = message
        .payload
        .as_ref()
        .map(|p| p.headers.clone())
        .unwrap_or_default();
    let subject = find_header(&headers, "Subject").unwrap_or_default();
    let senders = find_header(&headers, "From")
        .map(|v| vec![v])
        .unwrap_or_default();
    let date_ms = message
        .internal_date
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    MessageRepo::upsert_metadata(
        conn,
        &MessageRecord {
            account_id: account_id.to_string(),
            thread_id: thread_row_id,
            provider_message_id: message.id.clone(),
            subject,
            senders,
            date_ms,
            snippet: message.snippet.clone().unwrap_or_default(),
            raw: None,
            raw_state: RawState::Absent,
            parse_status: ParseStatus::Pending,
        },
    )?;
    Ok(())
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
    let senders = find_header(&headers, "From")
        .map(|v| vec![v])
        .unwrap_or_default();
    let date_ms = message
        .internal_date
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let snippet = message.snippet.clone().unwrap_or_default();

    let root = match &message.payload {
        Some(p) => p,
        None => {
            if already_stored(conn, account_id, &message.id)? {
                return Ok(MessageStoreOutcome::SkippedMalformed);
            }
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
                    raw_state: RawState::NoBody,
                    parse_status: ParseStatus::Parsed,
                },
            )?;
            return Ok(MessageStoreOutcome::Stored);
        }
    };

    let (mime, parts) = match build_mime_and_parts(&headers, root) {
        Ok(v) => v,
        Err(_) => {
            // Malformed bodies are never cacheable; persist the message with
            // the no_body terminal state so lazy fetch cannot refetch it
            // forever.
            if already_stored(conn, account_id, &message.id)? {
                return Ok(MessageStoreOutcome::SkippedMalformed);
            }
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
                    raw_state: RawState::NoBody,
                    parse_status: ParseStatus::Failed,
                },
            )?;
            return Ok(MessageStoreOutcome::SkippedMalformed);
        }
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

/// A replayed batch must not downgrade a cached body: `stored` is terminal
/// (ADR 0009), so payload-less or malformed replay data keeps the row.
fn already_stored(
    conn: &Connection,
    account_id: &str,
    provider_message_id: &str,
) -> Result<bool, SyncError> {
    let state: Option<String> = conn
        .query_row(
            "SELECT raw_state FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
            params![account_id, provider_message_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| SyncError::Store(error.into()))?;
    Ok(state.as_deref() == Some(RawState::Stored.as_str()))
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
        let mime = part.mime_type.clone().unwrap_or_else(|| {
            if is_container {
                "multipart/mixed".to_string()
            } else {
                "text/plain".to_string()
            }
        });

        if is_container {
            self.boundary_seq += 1;
            let boundary = format!("----=_Part_{}_{}", self.boundary_seq, depth);
            out.push_str(&format!(
                "Content-Type: {mime}; boundary=\"{boundary}\"\n\n"
            ));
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
                    Some(fname) => out.push_str(&format!(
                        "Content-Disposition: attachment; filename=\"{fname}\"\n"
                    )),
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
                // #69: keep the Content-Id header so `cid:` references in the
                // HTML body can be resolved against the stored parts later.
                // The value lands verbatim in the rebuilt MIME header block,
                // so folds must be stripped or a crafted value could inject
                // extra header lines.
                if let Some(content_id) = find_header(&part.headers, "Content-Id") {
                    let content_id = content_id.replace(['\r', '\n'], "");
                    out.push_str(&format!("Content-Id: {content_id}\n"));
                }
                out.push_str(&format!(
                    "Content-Transfer-Encoding: {transfer_encoding}\n\n"
                ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use runegale_gmail::api::MessageBodyData;

    #[test]
    fn pace_constants_match_adr_0011() {
        assert_eq!(C0_BURST_SIZE, 55);
        assert_eq!(C0_PACE, Duration::from_millis(250));
        assert_eq!(C1_PACE, Duration::from_secs(1));
    }

    fn inline_cid_root(content_id: &str) -> MessagePart {
        MessagePart {
            part_id: None,
            mime_type: Some("multipart/mixed".to_string()),
            filename: None,
            headers: Vec::new(),
            body: None,
            parts: vec![
                MessagePart {
                    part_id: None,
                    mime_type: Some("text/html".to_string()),
                    filename: None,
                    headers: Vec::new(),
                    body: Some(MessageBodyData {
                        attachment_id: None,
                        size: None,
                        data: Some(STANDARD.encode("<img src=\"cid:logo\">")),
                    }),
                    parts: Vec::new(),
                },
                MessagePart {
                    part_id: None,
                    mime_type: Some("image/png".to_string()),
                    filename: None,
                    headers: vec![MessageHeader {
                        name: "Content-Id".to_string(),
                        value: content_id.to_string(),
                    }],
                    body: Some(MessageBodyData {
                        attachment_id: None,
                        size: None,
                        data: Some(STANDARD.encode([0x89u8, 0x50, 0x4e, 0x47])),
                    }),
                    parts: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn inline_parts_keep_their_content_id_header() {
        let root = inline_cid_root("<logo@example.com>");
        let (mime, parts) = build_mime_and_parts(&[], &root).expect("build mime");
        assert!(
            mime.contains("Content-Id: <logo@example.com>"),
            "the stored MIME must keep the cid so #69 can resolve it: {mime}"
        );
        assert_eq!(parts.len(), 2);
        assert!(!parts[1].is_attachment);
    }

    #[test]
    fn content_id_folds_cannot_inject_headers() {
        // Gmail hands header values back verbatim; a crafted Content-Id
        // carrying a fold must stay inside its own header line of the
        // rebuilt MIME instead of adding lines.
        let root = inline_cid_root("<logo@example.com>\r\nX-Injected: evil");
        let (mime, _) = build_mime_and_parts(&[], &root).expect("build mime");
        assert!(
            mime.contains("Content-Id: <logo@example.com>X-Injected: evil\n"),
            "folds are stripped so the value stays on one line: {mime}"
        );
        assert!(
            !mime.contains("\r"),
            "no carriage returns in stored MIME: {mime}"
        );
        assert!(
            !mime.contains("\nX-Injected"),
            "no injected header line: {mime}"
        );
    }
}
