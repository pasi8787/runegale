//! Integration tests for the resumable phased initial sync (#60).
//!
//! Uses a fake [`GmailApi`] and a temporary SQLite database. Failure injection
//! simulates a crash mid-phase; relaunching [`InitialSync`] must resume from the
//! persisted cursor rather than restarting.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection};

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryPage, Label, Message, MessageBodyData, MessageFormat, MessageHeader,
    MessagePage, MessagePart, Profile, Thread, ThreadPage,
};
use runegale_store::{open_db, AccountRepo, SyncStateRepo, ThreadRecord, ThreadRepo};
use runegale_sync::{
    cached_thread_bodies, store_thread_bodies, IncrementalSync, InitialCursor, InitialPhase,
    InitialSync, PollOutcome, ProgressEvent, ProgressSink, SyncError, SyncPoller,
};
use tracing_subscriber::fmt::MakeWriter;

const ACCOUNT_ID: &str = "acct-1";
const NOW: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------------------
// Log capture
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct SharedLog(std::sync::Arc<Mutex<Vec<u8>>>);

impl Write for SharedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct LogFactory(SharedLog);

impl<'a> MakeWriter<'a> for LogFactory {
    type Writer = SharedLog;

    fn make_writer(&'a self) -> SharedLog {
        self.0.clone()
    }
}

// tracing-core resolves a callsite's interest through the dispatcher current
// on the thread that first registers the callsite. With only a thread-local
// default, a concurrent test on another thread resolves to `Dispatch::none()`
// and its `Interest::never()` sticks to the shared callsite, dropping this
// thread's events. A global default keeps those lookups resolving to a real
// subscriber. Assertions read the thread-local buffer, which only receives
// events dispatched on this test's thread.
fn capture_tracing() -> (SharedLog, tracing::subscriber::DefaultGuard) {
    let log = SharedLog::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(LogFactory(log.clone()))
        .finish();
    let global_sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(LogFactory(SharedLog::default()))
        .finish();
    let _ = tracing::subscriber::set_global_default(global_sub);
    let guard = tracing::subscriber::set_default(subscriber);
    (log, guard)
}

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    profile: Option<Profile>,
    labels: Vec<Label>,
    threads: HashMap<String, Thread>,
    thread_ids: Vec<String>,
    fail_list_on_call: Option<usize>,
    fail_get_on_call: Option<usize>,
    repeat_page_token: Option<String>,
    not_found_gets: Vec<String>,
    list_calls: usize,
    get_calls: Vec<String>,
    get_call_stamps: Vec<std::time::Instant>,
    history_calls: usize,
}

#[derive(Default)]
struct FakeGmailApi {
    state: Mutex<FakeState>,
}

impl FakeGmailApi {
    fn new() -> Self {
        Self::default()
    }

    fn with_profile(mut self, history_id: &str, threads_total: u64) -> Self {
        self.state.get_mut().unwrap().profile = Some(Profile {
            email_address: "user@example.com".to_owned(),
            messages_total: threads_total.saturating_mul(2),
            threads_total,
            history_id: history_id.to_owned(),
        });
        self
    }

    fn with_labels(mut self, labels: Vec<Label>) -> Self {
        self.state.get_mut().unwrap().labels = labels;
        self
    }

    fn with_thread(mut self, thread: Thread) -> Self {
        let id = thread.id.clone();
        let st = self.state.get_mut().unwrap();
        st.threads.insert(id.clone(), thread);
        st.thread_ids.push(id);
        self
    }

    fn with_thread_ids(mut self, ids: &[&str]) -> Self {
        let st = self.state.get_mut().unwrap();
        for id in ids {
            let id = (*id).to_owned();
            st.threads.insert(
                id.clone(),
                Thread {
                    id: id.clone(),
                    history_id: None,
                    messages: vec![],
                },
            );
            st.thread_ids.push(id);
        }
        self
    }

    fn fail_list_on_call(mut self, n: usize) -> Self {
        self.state.get_mut().unwrap().fail_list_on_call = Some(n);
        self
    }

    fn fail_get_on_call(mut self, n: usize) -> Self {
        self.state.get_mut().unwrap().fail_get_on_call = Some(n);
        self
    }

    fn repeat_page_token(mut self, token: &str) -> Self {
        self.state.get_mut().unwrap().repeat_page_token = Some((*token).to_owned());
        self
    }

    fn with_get_not_found(mut self, id: &str) -> Self {
        self.state
            .get_mut()
            .unwrap()
            .not_found_gets
            .push((*id).to_owned());
        self
    }

    fn clear_failures(&self) {
        let mut st = self.state.lock().unwrap();
        st.fail_list_on_call = None;
        st.fail_get_on_call = None;
    }

    fn list_call_count(&self) -> usize {
        self.state.lock().unwrap().list_calls
    }

    fn get_call_log(&self) -> Vec<String> {
        self.state.lock().unwrap().get_calls.clone()
    }

    /// Gaps between successive get_thread calls, measured from the first call.
    fn get_call_gaps_ms(&self) -> Vec<u128> {
        let stamps = self.state.lock().unwrap().get_call_stamps.clone();
        stamps
            .windows(2)
            .map(|pair| pair[1].duration_since(pair[0]).as_millis())
            .collect()
    }

    /// Gaps between successive get_thread calls within the call window
    /// `[start, end)`, so a resumed run can be profiled without the gap that
    /// spans the relaunch.
    fn get_call_gaps_ms_in_range(&self, start: usize, end: usize) -> Vec<u128> {
        let stamps = self.state.lock().unwrap().get_call_stamps.clone();
        stamps[start..end]
            .windows(2)
            .map(|pair| pair[1].duration_since(pair[0]).as_millis())
            .collect()
    }

    fn history_call_count(&self) -> usize {
        self.state.lock().unwrap().history_calls
    }
}

impl GmailApi for FakeGmailApi {
    async fn profile(&self) -> Result<Profile, ApiError> {
        self.state
            .lock()
            .unwrap()
            .profile
            .clone()
            .ok_or_else(network_error)
    }

    async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
        Ok(self.state.lock().unwrap().labels.clone())
    }

    async fn list_threads(
        &self,
        _query: &str,
        page_token: Option<&str>,
        page_size: u32,
    ) -> Result<ThreadPage, ApiError> {
        let mut st = self.state.lock().unwrap();
        st.list_calls += 1;
        if st.fail_list_on_call == Some(st.list_calls) {
            return Err(network_error());
        }
        let start = page_token
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0)
            .min(st.thread_ids.len());
        let end = start
            .saturating_add(page_size as usize)
            .min(st.thread_ids.len());
        let ids: Vec<String> = st.thread_ids[start..end].to_vec();
        // The Gmail API returns threads without message payloads in list responses;
        // bodies are fetched lazily by incremental sync (ADR 0009).
        let threads: Vec<Thread> = ids
            .iter()
            .filter_map(|id| st.threads.get(id))
            .map(|t| Thread {
                messages: vec![],
                ..t.clone()
            })
            .collect();
        let mut next = if end < st.thread_ids.len() {
            Some(end.to_string())
        } else {
            None
        };
        if let Some(token) = &st.repeat_page_token {
            next = Some(token.clone());
        }
        Ok(ThreadPage {
            threads,
            next_page_token: next,
            result_size_estimate: Some(st.thread_ids.len() as u64),
        })
    }

    async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
        let mut st = self.state.lock().unwrap();
        st.get_calls.push((*id).to_owned());
        st.get_call_stamps.push(std::time::Instant::now());
        if st.fail_get_on_call == Some(st.get_calls.len()) {
            return Err(network_error());
        }
        if st.not_found_gets.iter().any(|gone| gone == id) {
            let mut params = BTreeMap::new();
            params.insert("resource".to_owned(), "thread".to_owned());
            return Err(ApiError::new(ApiErrorCode::NotFound, params));
        }
        st.threads.get(id).cloned().ok_or_else(network_error)
    }

    async fn list_messages(
        &self,
        _query: &str,
        _page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        Ok(MessagePage {
            messages: vec![],
            next_page_token: None,
            result_size_estimate: None,
        })
    }

    async fn get_message(&self, _id: &str, _format: MessageFormat) -> Result<Message, ApiError> {
        Err(network_error())
    }

    async fn list_history(
        &self,
        _start_history_id: &str,
        _page_token: Option<&str>,
    ) -> Result<HistoryPage, ApiError> {
        self.state.lock().unwrap().history_calls += 1;
        Ok(HistoryPage {
            history: vec![],
            next_page_token: None,
            history_id: None,
        })
    }
}

fn network_error() -> ApiError {
    ApiError::new(ApiErrorCode::Network, BTreeMap::new())
}

// ---------------------------------------------------------------------------
// Progress sinks
// ---------------------------------------------------------------------------

struct NullSink;

impl ProgressSink for NullSink {
    fn on_progress(&self, _event: ProgressEvent) {}
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<ProgressEvent>>,
}

impl ProgressSink for RecordingSink {
    fn on_progress(&self, event: ProgressEvent) {
        self.events.lock().unwrap().push(event);
    }
}

impl RecordingSink {
    fn thread_index_fetched(&self) -> Vec<u64> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.phase == InitialPhase::ThreadIndex)
            .map(|e| e.fetched)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct TempDb {
    #[expect(dead_code, reason = "keeps the temporary database directory alive")]
    dir: tempfile::TempDir,
    conn: Connection,
}

fn setup() -> TempDb {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sync.sqlite3");
    let conn = open_db(&path).expect("open db");
    AccountRepo::upsert(
        &conn,
        &Account {
            id: ACCOUNT_ID.to_owned(),
            provider: Provider::Gmail,
            email: "user@example.com".to_owned(),
            display_name: "Test User".to_owned(),
            status: AccountStatus::Connected,
        },
    )
    .expect("seed account");
    TempDb { dir, conn }
}

fn text_part(headers: Vec<MessageHeader>, mime: &str, text: &str) -> MessagePart {
    MessagePart {
        part_id: None,
        mime_type: Some((*mime).to_owned()),
        filename: None,
        headers,
        body: Some(MessageBodyData {
            attachment_id: None,
            size: Some(text.len() as u64),
            data: Some(STANDARD.encode(text)),
        }),
        parts: vec![],
    }
}

fn make_msg(id: &str, thread_id: &str, payload: MessagePart) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*thread_id).to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: Some(payload),
    }
}

fn inline_msg(id: &str, thread_id: &str, text: &str) -> Message {
    make_msg(id, thread_id, text_part(vec![], "text/plain", text))
}

fn headered_msg(
    id: &str,
    thread_id: &str,
    subject: &str,
    snippet: &str,
    internal_date: &str,
) -> Message {
    let mut message = inline_msg(id, thread_id, "body");
    message.snippet = Some((*snippet).to_owned());
    message.internal_date = Some((*internal_date).to_owned());
    message.payload = Some(text_part(
        vec![
            MessageHeader {
                name: "Subject".to_owned(),
                value: (*subject).to_owned(),
            },
            MessageHeader {
                name: "From".to_owned(),
                value: "sender@example.com".to_owned(),
            },
        ],
        "text/plain",
        "body",
    ));
    message
}

fn thread_with(id: &str, messages: Vec<Message>) -> Thread {
    Thread {
        id: (*id).to_owned(),
        history_id: None,
        messages,
    }
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

fn read_cursor(conn: &Connection, account_id: &str) -> Option<InitialCursor> {
    let json: Option<String> = conn
        .query_row(
            "SELECT initial_cursor_json FROM sync_state WHERE account_id = ?1",
            params![account_id],
            |r| r.get(0),
        )
        .ok()?;
    serde_json::from_str(&json?).ok()
}

fn read_history_id(conn: &Connection, account_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT history_id FROM sync_state WHERE account_id = ?1",
        params![account_id],
        |r| r.get(0),
    )
    .ok()
}

fn account_status(conn: &Connection) -> AccountStatus {
    AccountRepo::get(conn, ACCOUNT_ID)
        .expect("account query")
        .expect("account row")
        .status
}

fn count_rows(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, params![ACCOUNT_ID], |r| r.get(0))
        .expect("count query")
}

fn count_threads(conn: &Connection) -> i64 {
    count_rows(conn, "SELECT COUNT(*) FROM threads WHERE account_id = ?1")
}

fn count_messages(conn: &Connection) -> i64 {
    count_rows(conn, "SELECT COUNT(*) FROM messages WHERE account_id = ?1")
}

fn count_labels(conn: &Connection) -> i64 {
    count_rows(conn, "SELECT COUNT(*) FROM labels WHERE account_id = ?1")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn phase_a_stores_history_id_and_labels() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_labels(vec![
            Label {
                id: "lbl-inbox".to_owned(),
                name: "INBOX".to_owned(),
                kind: Some("system".to_owned()),
                message_list_visibility: None,
                label_list_visibility: None,
            },
            Label {
                id: "lbl-work".to_owned(),
                name: "Work".to_owned(),
                kind: Some("user".to_owned()),
                message_list_visibility: None,
                label_list_visibility: None,
            },
        ]);

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };

    assert_eq!(report.history_id.as_deref(), Some("history-42"));
    assert_eq!(
        read_history_id(&db.conn, ACCOUNT_ID).as_deref(),
        Some("history-42")
    );
    assert_eq!(count_labels(&db.conn), 2);

    let labels: Vec<(String, String, String)> = db
        .conn
        .prepare(
            "SELECT provider_label_id, name, kind FROM labels \
             WHERE account_id = ?1 ORDER BY provider_label_id",
        )
        .expect("prepare")
        .query_map(params![ACCOUNT_ID], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(
        labels,
        vec![
            (
                "lbl-inbox".to_owned(),
                "INBOX".to_owned(),
                "system".to_owned()
            ),
            ("lbl-work".to_owned(), "Work".to_owned(), "user".to_owned()),
        ]
    );
}

#[tokio::test]
async fn phase_b_persists_cursor_after_each_page() {
    let mut db = setup();
    let sink = RecordingSink::default();
    let thread_ids: Vec<String> = (1..=5).map(|i| format!("t{i}")).collect();
    let id_refs: Vec<&str> = thread_ids.iter().map(String::as_str).collect();
    // The profile total deliberately disagrees with the list pages: the
    // accurate profile.threadsTotal estimate must survive phase B's listing
    // (bug #84: list resultSizeEstimate overwrote it with 201).
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 100)
        .with_thread_ids(&id_refs)
        .fail_list_on_call(3);

    // Run 1: crash during page 3 of phase B (pages 1 and 2 already committed).
    let result = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(2);
        sync.run().await
    };
    assert!(result.is_err(), "run must fail when list_threads fails");

    // Pages 1 and 2 committed: 4 threads indexed, cursor persisted after page 2.
    assert_eq!(count_threads(&db.conn), 4);
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert_eq!(cursor.page_token.as_deref(), Some("4"));
    assert_eq!(cursor.threads_total_estimate, 100);

    // Progress reports fetched counts advancing one page at a time.
    assert_eq!(sink.thread_index_fetched(), vec![0, 2, 4]);

    // Relaunch: phase B resumes from the persisted page_token (only page 3 left).
    fake.clear_failures();
    let calls_before = fake.list_call_count();
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_page_size(2)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("resume should succeed")
    };
    assert_eq!(
        fake.list_call_count() - calls_before,
        1,
        "resume must fetch only the remaining page, not restart"
    );
    assert_eq!(count_threads(&db.conn), 5);
    assert_eq!(report.threads_indexed, 5);
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(
        cursor.completed,
        "the final page must commit the completion flag"
    );
}

#[tokio::test]
async fn phase_b_errors_when_page_token_does_not_advance() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 3)
        .with_thread_ids(&["t1", "t2", "t3"])
        .repeat_page_token("1");

    let error = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(2);
        sync.run()
            .await
            .expect_err("a repeating page token must fail the sync")
    };

    assert!(
        matches!(error, SyncError::Protocol(_)),
        "unexpected error: {error}"
    );
    assert_eq!(
        fake.list_call_count(),
        2,
        "the loop must stop instead of spinning forever"
    );
}

#[tokio::test]
async fn phase_b_rejects_zero_page_size() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 3)
        .with_thread_ids(&["t1", "t2", "t3"]);

    let error = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(0);
        sync.run()
            .await
            .expect_err("zero page size must fail the sync")
    };

    assert!(
        matches!(error, SyncError::Protocol(_)),
        "unexpected error: {error}"
    );
    assert_eq!(
        fake.list_call_count(),
        0,
        "no listing call may run with page size 0"
    );
}

#[tokio::test]
async fn initial_sync_fetches_thread_metadata_but_never_stores_bodies() {
    let mut db = setup();
    let sink = NullSink;
    // threads.list carries no display metadata (ADR 0010); initial sync must
    // enrich every thread with threads.get(format=metadata) while still never
    // caching bodies (ADR 0009).
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 2)
        .with_thread(thread_with(
            "t1",
            vec![headered_msg(
                "m1",
                "t1",
                "Subject One",
                "snippet one",
                "1700000001000",
            )],
        ))
        .with_thread(thread_with(
            "t2",
            vec![headered_msg(
                "m2",
                "t2",
                "Subject Two",
                "snippet two",
                "1700000002000",
            )],
        ));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("sync should succeed")
    };

    assert_eq!(
        fake.get_call_log(),
        vec!["t1".to_owned(), "t2".to_owned()],
        "phase C must fetch metadata for every indexed thread in list order"
    );
    assert_eq!(report.threads_indexed, 2);
    assert_eq!(count_threads(&db.conn), 2);
    assert_eq!(report.messages_stored, 2);
    assert_eq!(
        count_rows(
            &db.conn,
            "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND raw IS NULL"
        ),
        2,
        "metadata rows must never cache bodies"
    );

    let (subject, snippet, latest): (String, String, i64) = db
        .conn
        .query_row(
            "SELECT subject, snippet, latest_date_ms FROM threads
             WHERE account_id = ?1 AND provider_thread_id = 't2'",
            params![ACCOUNT_ID],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("thread row");
    assert_eq!(subject, "Subject Two");
    assert_eq!(snippet, "snippet two");
    assert_eq!(
        latest, 1_700_000_002_000,
        "the thread date must drive newest-first sorting"
    );

    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(
        cursor.completed,
        "the final page must commit the completion flag"
    );
    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    assert_eq!(
        progress, r#"{"phase":"initial","stage":"done","metadata_done":true}"#,
        "a completed metadata pass must be marked done"
    );
}

#[tokio::test]
async fn undated_threads_keep_list_order_until_metadata_arrives() {
    let mut db = setup();
    let sink = NullSink;
    // Threads whose metadata fetch yields no date (empty threads) must keep
    // their list position via sync_order instead of collapsing to ties (#84).
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 3)
        .with_thread_ids(&["t1", "t2", "t3"]);

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.threads_indexed, 3);

    let items = ThreadRepo::list_items(&db.conn, ACCOUNT_ID, None, 10, None).expect("list items");
    let order: Vec<&str> = items
        .iter()
        .map(|item| item.provider_thread_id.as_str())
        .collect();
    assert_eq!(
        order,
        vec!["t1", "t2", "t3"],
        "undated threads keep newest-first list order"
    );
    assert!(items.iter().all(|item| item.latest_date_ms == 0));
}

#[tokio::test]
async fn replaying_a_completed_batch_is_idempotent() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 2)
        .with_labels(vec![Label {
            id: "lbl-inbox".to_owned(),
            name: "INBOX".to_owned(),
            kind: Some("system".to_owned()),
            message_list_visibility: None,
            label_list_visibility: None,
        }])
        .with_thread_ids(&["t1", "t2"]);

    // First run: complete sync.
    let report1 = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("first run should succeed")
    };
    let threads_1 = count_threads(&db.conn);
    let messages_1 = count_messages(&db.conn);
    let labels_1 = count_labels(&db.conn);
    assert_eq!(report1.messages_stored, 0);
    assert_eq!(report1.threads_indexed, 2);

    // Force a full replay: reset progress to stage 'a' (phase A recreates a fresh cursor).
    db.conn
        .execute(
            "UPDATE sync_state SET progress_json = ?1 WHERE account_id = ?2",
            params![r#"{"phase":"initial","stage":"a"}"#, ACCOUNT_ID],
        )
        .expect("reset progress");

    // Second run replays every phase over already-stored data.
    let report2 = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("replay should succeed")
    };

    // Upsert replay must not create duplicates.
    assert_eq!(count_threads(&db.conn), threads_1);
    assert_eq!(count_messages(&db.conn), messages_1);
    assert_eq!(count_labels(&db.conn), labels_1);
    assert_eq!(report2.messages_stored, report1.messages_stored);
    assert_eq!(report2.threads_indexed, report1.threads_indexed);
}

#[tokio::test]
async fn phase_logs_record_elapsed_ms() {
    let (log, guard) = capture_tracing();

    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "body")]));
    let report = async {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    }
    .await;
    assert_eq!(report.threads_indexed, 1);
    drop(guard);

    let captured = String::from_utf8(log.0.lock().unwrap().clone()).expect("utf8 log");
    for marker in [
        "initial sync phase A complete",
        "initial sync phase B complete",
        "initial sync phase C complete",
    ] {
        let line = captured
            .lines()
            .find(|line| line.contains(marker))
            .unwrap_or_else(|| panic!("missing log line for '{marker}', captured: {captured}"));
        assert!(
            line.contains("elapsed_ms="),
            "log line for '{marker}' must include elapsed_ms: {line}"
        );
    }
}

/// Runs a full initial sync over `threads` synthetic threads and returns the
/// phase-C progress log lines captured for that run.
async fn phase_c_progress_lines(threads: u64) -> Vec<String> {
    let (log, guard) = capture_tracing();

    let mut db = setup();
    // The phase-C commits dominate these runs' runtime. Fastest journal + no
    // fsync keeps them from holding a core long enough to skew the wall-clock
    // gap assertions in
    // phase_c_bursts_the_head_of_the_list_and_paces_the_rest when tests run
    // concurrently. Durability is irrelevant for log-only assertions.
    db.conn
        .pragma_update(None, "journal_mode", "MEMORY")
        .expect("test db journal_mode pragma");
    db.conn
        .pragma_update(None, "synchronous", "OFF")
        .expect("test db synchronous pragma");
    let sink = NullSink;
    let ids: Vec<String> = (0..threads).map(|index| format!("t{index}")).collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let fake = FakeGmailApi::new()
        .with_profile("history-42", threads)
        .with_thread_ids(&id_refs);

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO)
            .with_burst_pace(std::time::Duration::ZERO);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.threads_indexed, threads);
    drop(guard);

    let captured = String::from_utf8(log.0.lock().unwrap().clone()).expect("utf8 log");
    captured
        .lines()
        .filter(|line| line.contains("initial sync phase C progress"))
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn phase_c_progress_logs_are_throttled() {
    // Below the 500-thread interval: a run that finishes before the first
    // boundary must not log any progress line.
    let below = phase_c_progress_lines(499).await;
    assert!(
        below.is_empty(),
        "expected no progress line for a 499-thread run, got {below:#?}"
    );

    // At the interval: exactly one line, and the run is reported complete.
    let at = phase_c_progress_lines(500).await;
    assert_eq!(
        at.len(),
        1,
        "expected exactly one throttled progress line, got {at:#?}"
    );
    let line = &at[0];
    for field in [
        "phase=\"thread_metadata\"",
        "threads_enriched=500",
        "threads_remaining=0",
        "elapsed_ms=",
    ] {
        assert!(
            line.contains(field),
            "progress line must include {field}: {line}"
        );
    }

    // Past the interval: one line per multiple of the interval, with the
    // remaining count decreasing at each boundary.
    let beyond = phase_c_progress_lines(1000).await;
    assert_eq!(
        beyond.len(),
        2,
        "expected two throttled progress lines for a 1000-thread run, got {beyond:#?}"
    );
    for (line, enriched, remaining) in [(&beyond[0], 500, 500), (&beyond[1], 1000, 0)] {
        let expected = [
            "phase=\"thread_metadata\"".to_string(),
            format!("threads_enriched={enriched}"),
            format!("threads_remaining={remaining}"),
            "elapsed_ms=".to_string(),
        ];
        for field in &expected {
            assert!(
                line.contains(field.as_str()),
                "progress line must include {field}: {line}"
            );
        }
    }
}

#[tokio::test]
async fn incremental_polling_is_blocked_while_initial_sync_is_incomplete() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 2)
        .with_thread_ids(&["t1", "t2"])
        .fail_list_on_call(2);

    // Phase A persists history_id; phase B aborts while listing page 2.
    let result = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(1);
        sync.run().await
    };
    assert!(result.is_err(), "initial sync must fail mid phase B");
    assert_eq!(
        read_history_id(&db.conn, ACCOUNT_ID).as_deref(),
        Some("history-42")
    );

    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(
        outcome.expect("tick must not error"),
        PollOutcome::NeedsInitialSync,
        "an incomplete initial sync must never fall through to incremental polling"
    );

    // A refused tick must leave nothing behind that unblocks the next one.
    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(
        outcome.expect("second tick must not error"),
        PollOutcome::NeedsInitialSync
    );
    assert_eq!(
        fake.history_call_count(),
        0,
        "a refused poll must not call history.list"
    );
    assert_eq!(
        account_status(&db.conn),
        AccountStatus::Connected,
        "a refused poll must not advance the account status"
    );
}

#[tokio::test]
async fn incremental_polling_runs_after_initial_sync_completes() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed");
    }

    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(outcome.expect("tick should succeed"), PollOutcome::UpToDate);
}

#[tokio::test]
async fn legacy_cursor_without_completion_flag_blocks_incremental_polling() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2 WHERE account_id = ?3",
            params!["history-42", r#"{"messages_fetched":3}"#, ACCOUNT_ID],
        )
        .expect("write legacy cursor");

    let fake = FakeGmailApi::new().with_profile("history-42", 0);
    let outcome = {
        let mut sync = IncrementalSync::new(&fake, &mut db.conn, ACCOUNT_ID);
        sync.run(NOW, false).await
    };
    assert_eq!(
        outcome.expect("poll must not error"),
        PollOutcome::NeedsInitialSync,
        "a cursor written before the completion flag existed must count as incomplete"
    );
    assert_eq!(fake.history_call_count(), 0);
}

#[tokio::test]
async fn pre_upgrade_completed_account_heals_missing_completion_flag() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"messages_fetched":3}"#,
                r#"{"phase":"initial","stage":"done"}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed pre-upgrade state");

    let sink = NullSink;
    let fake = FakeGmailApi::new().with_profile("history-42", 0);
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("resume must succeed")
    };
    assert_eq!(report.history_id.as_deref(), Some("history-42"));
    assert_eq!(
        fake.list_call_count() + fake.get_call_log().len(),
        0,
        "healing must not re-run any phase"
    );
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(
        cursor.completed,
        "the first run must persist the completion flag"
    );
    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    assert_eq!(progress, r#"{"phase":"initial","stage":"done"}"#);

    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(outcome.expect("tick must succeed"), PollOutcome::UpToDate);
    assert_eq!(
        fake.history_call_count(),
        1,
        "polling must proceed once the flag is healed"
    );
}

#[tokio::test]
async fn legacy_stage_c_resumes_at_metadata_phase_without_relisting() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"messages_fetched":3}"#,
                r#"{"phase":"initial","stage":"c"}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed pre-upgrade state");
    // A legacy "c" account holds a complete thread index without metadata
    // (ADR 0009's removed body phase); phases A/B must not re-run, and the
    // new phase C enriches exactly those rows.
    for (provider_id, sync_order) in [("t1", 0), ("t2", 1)] {
        ThreadRepo::upsert(
            &db.conn,
            &ThreadRecord {
                id: format!("{ACCOUNT_ID}:{provider_id}"),
                account_id: ACCOUNT_ID.to_owned(),
                provider_thread_id: provider_id.to_owned(),
                subject: String::new(),
                snippet: String::new(),
                latest_date_ms: 0,
                sync_order,
            },
        )
        .expect("seed thread");
    }

    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_thread(thread_with(
            "t1",
            vec![headered_msg(
                "m1",
                "t1",
                "One",
                "snippet one",
                "1700000001000",
            )],
        ))
        .with_thread(thread_with(
            "t2",
            vec![headered_msg(
                "m2",
                "t2",
                "Two",
                "snippet two",
                "1700000002000",
            )],
        ));
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("resume must succeed")
    };
    assert_eq!(report.history_id.as_deref(), Some("history-42"));
    assert_eq!(
        fake.list_call_count(),
        0,
        "stage 'c' must not restart thread listing"
    );
    assert_eq!(
        fake.get_call_log(),
        vec!["t1".to_owned(), "t2".to_owned()],
        "phase C must enrich the legacy index exactly once"
    );
    let dated: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE account_id = ?1 AND latest_date_ms > 0",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(dated, 2, "legacy threads must gain their display metadata");
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(
        cursor.completed,
        "stage 'c' accounts carry a complete thread index and must be flagged completed"
    );

    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(outcome.expect("tick must succeed"), PollOutcome::UpToDate);
    assert_eq!(
        fake.history_call_count(),
        1,
        "polling must proceed for stage 'c' accounts"
    );
}

#[tokio::test]
async fn flagless_cursor_heal_preserves_phase_c_metadata_marker() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    // A legacy "c" account with a flag-less cursor: phase C runs, then the
    // completion-flag heal fires (cursor.completed == false). The heal must
    // persist the progress phase C just wrote, not the stale entry snapshot,
    // or metadata_done is erased and the heal re-fetches every thread forever.
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"messages_fetched":3}"#,
                r#"{"phase":"initial","stage":"c"}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed pre-upgrade state");
    ThreadRepo::upsert(
        &db.conn,
        &ThreadRecord {
            id: format!("{ACCOUNT_ID}:t1"),
            account_id: ACCOUNT_ID.to_owned(),
            provider_thread_id: "t1".to_owned(),
            subject: String::new(),
            snippet: String::new(),
            latest_date_ms: 0,
            sync_order: 0,
        },
    )
    .expect("seed thread");

    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_thread(thread_with(
            "t1",
            vec![headered_msg(
                "m1",
                "t1",
                "One",
                "snippet one",
                "1700000001000",
            )],
        ));
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("heal run must succeed");
    }

    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    let parsed: serde_json::Value = serde_json::from_str(&progress).expect("progress json");
    assert_eq!(
        parsed["metadata_done"],
        serde_json::json!(true),
        "the flag heal must not clobber the marker phase C wrote"
    );
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(cursor.completed, "the flag heal must still set the flag");

    // The marker makes the heal one-shot: a second run must fetch nothing.
    let calls_after_first_run = fake.get_call_log().len();
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("second run must succeed");
    }
    assert_eq!(
        fake.get_call_log().len(),
        calls_after_first_run,
        "the heal must not re-trigger once the marker survives"
    );
}

#[tokio::test]
async fn pre_upgrade_done_account_enriches_undated_threads() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    // A pre-ADR-0010 build finished with stage 'done' and a completed cursor
    // but left every thread at latest_date_ms = 0 (threads.list is
    // index-only). The runtime repair must downgrade to stage C; otherwise
    // no writer is left to fetch display metadata.
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"completed":true}"#,
                r#"{"phase":"initial","stage":"done"}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed pre-upgrade state");
    for (provider_id, sync_order) in [("t1", 0), ("t2", 1)] {
        ThreadRepo::upsert(
            &db.conn,
            &ThreadRecord {
                id: format!("{ACCOUNT_ID}:{provider_id}"),
                account_id: ACCOUNT_ID.to_owned(),
                provider_thread_id: provider_id.to_owned(),
                subject: String::new(),
                snippet: String::new(),
                latest_date_ms: 0,
                sync_order,
            },
        )
        .expect("seed thread");
    }

    let sink = RecordingSink::default();
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_thread(thread_with(
            "t1",
            vec![headered_msg(
                "m1",
                "t1",
                "One",
                "snippet one",
                "1700000001000",
            )],
        ))
        .with_thread(thread_with(
            "t2",
            vec![headered_msg(
                "m2",
                "t2",
                "Two",
                "snippet two",
                "1700000002000",
            )],
        ));
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("heal run must succeed")
    };
    assert_eq!(report.history_id.as_deref(), Some("history-42"));
    assert_eq!(
        fake.list_call_count(),
        0,
        "a completed index must not be re-listed"
    );
    assert_eq!(
        fake.get_call_log(),
        vec!["t1".to_owned(), "t2".to_owned()],
        "stage 'done' accounts with undated rows must be downgraded to phase C"
    );
    let dated: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE account_id = ?1 AND latest_date_ms > 0",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(dated, 2, "upgraded rows must gain their display metadata");

    // Phase C progress must report the undated backlog as its total and
    // count up as threads are enriched, so the UI shows real progress.
    let metadata_events: Vec<(u64, u64)> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.phase == InitialPhase::ThreadMetadata)
        .map(|e| (e.fetched, e.total_estimate))
        .collect();
    assert_eq!(metadata_events, vec![(0, 2), (1, 2), (2, 2)]);

    // The heal must not disturb the completion flag: the stage returns to
    // 'done' and polling proceeds.
    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    assert_eq!(
        progress, r#"{"phase":"initial","stage":"done","metadata_done":true}"#,
        "the heal must mark the metadata pass done so it runs once"
    );
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(
        cursor.completed,
        "the completion flag must survive the heal"
    );

    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(outcome.expect("tick must succeed"), PollOutcome::UpToDate);
    assert_eq!(fake.history_call_count(), 1);

    // The marker makes the heal one-shot: a second run sees a done account
    // whose metadata pass completed and must not re-fetch anything.
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("second run must succeed");
    }
    assert_eq!(
        fake.get_call_log(),
        vec!["t1".to_owned(), "t2".to_owned()],
        "the heal must not re-trigger once the metadata pass is marked done"
    );
}

#[tokio::test]
async fn pre_fix_ticked_account_heals_undated_threads_without_resync() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    // An install whose poller already ticked before the progress-merge fix:
    // progress_json carries the incremental schema while threads stayed
    // undated. The durable completion signal (history id + completed cursor)
    // must route the account to the one-shot heal instead of a full re-sync.
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"completed":true}"#,
                r#"{"phase":"incremental","attempts":0,"persistent_attempts":0}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed pre-fix state");
    ThreadRepo::upsert(
        &db.conn,
        &ThreadRecord {
            id: format!("{ACCOUNT_ID}:t1"),
            account_id: ACCOUNT_ID.to_owned(),
            provider_thread_id: "t1".to_owned(),
            subject: String::new(),
            snippet: String::new(),
            latest_date_ms: 0,
            sync_order: 0,
        },
    )
    .expect("seed thread");

    let sink = RecordingSink::default();
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_thread(thread_with(
            "t1",
            vec![headered_msg(
                "m1",
                "t1",
                "One",
                "snippet one",
                "1700000001000",
            )],
        ));
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("heal run must succeed")
    };
    assert_eq!(report.history_id.as_deref(), Some("history-42"));
    assert_eq!(
        fake.list_call_count(),
        0,
        "a ticked account must not re-list its threads"
    );
    assert_eq!(
        fake.history_call_count(),
        0,
        "the heal must not re-run phase A"
    );
    assert_eq!(fake.get_call_log(), vec!["t1".to_owned()]);
    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    let parsed: serde_json::Value = serde_json::from_str(&progress).expect("progress json");
    assert_eq!(parsed["metadata_done"], serde_json::json!(true));
}

#[tokio::test]
async fn phase_c_resume_enriches_only_still_undated_threads() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"completed":true}"#,
                r#"{"phase":"initial","stage":"c"}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed interrupted phase C");
    // t1 was enriched before the interruption, t2 was not.
    ThreadRepo::upsert(
        &db.conn,
        &ThreadRecord {
            id: format!("{ACCOUNT_ID}:t1"),
            account_id: ACCOUNT_ID.to_owned(),
            provider_thread_id: "t1".to_owned(),
            subject: "One".to_owned(),
            snippet: "snippet one".to_owned(),
            latest_date_ms: 1700000001000,
            sync_order: 0,
        },
    )
    .expect("seed enriched thread");
    ThreadRepo::upsert(
        &db.conn,
        &ThreadRecord {
            id: format!("{ACCOUNT_ID}:t2"),
            account_id: ACCOUNT_ID.to_owned(),
            provider_thread_id: "t2".to_owned(),
            subject: String::new(),
            snippet: String::new(),
            latest_date_ms: 0,
            sync_order: 1,
        },
    )
    .expect("seed undated thread");

    let sink = RecordingSink::default();
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_thread(thread_with(
            "t2",
            vec![headered_msg(
                "m2",
                "t2",
                "Two",
                "snippet two",
                "1700000002000",
            )],
        ));
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("resume must succeed");
    }
    assert_eq!(
        fake.get_call_log(),
        vec!["t2".to_owned()],
        "an interrupted phase C must not re-fetch threads that already gained dates"
    );
    let metadata_events: Vec<(u64, u64)> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.phase == InitialPhase::ThreadMetadata)
        .map(|e| (e.fetched, e.total_estimate))
        .collect();
    assert_eq!(
        metadata_events,
        vec![(0, 1), (1, 1)],
        "phase C totals must reflect the still-undated backlog, not the full index"
    );
}

#[tokio::test]
async fn phase_c_tolerates_threads_deleted_server_side() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2, progress_json = ?3 WHERE account_id = ?4",
            params![
                "history-42",
                r#"{"completed":true}"#,
                r#"{"phase":"initial","stage":"done"}"#,
                ACCOUNT_ID,
            ],
        )
        .expect("seed pre-upgrade state");
    for (provider_id, sync_order) in [("t1", 0), ("t2", 1)] {
        ThreadRepo::upsert(
            &db.conn,
            &ThreadRecord {
                id: format!("{ACCOUNT_ID}:{provider_id}"),
                account_id: ACCOUNT_ID.to_owned(),
                provider_thread_id: provider_id.to_owned(),
                subject: String::new(),
                snippet: String::new(),
                latest_date_ms: 0,
                sync_order,
            },
        )
        .expect("seed thread");
    }

    // t1 was deleted server-side after the index was built; t2 still exists.
    let sink = RecordingSink::default();
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 0)
        .with_thread(thread_with(
            "t2",
            vec![headered_msg(
                "m2",
                "t2",
                "Two",
                "snippet two",
                "1700000002000",
            )],
        ))
        .with_get_not_found("t1");
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run()
            .await
            .expect("a server-side deletion must not fail the run");
    }
    assert_eq!(
        fake.get_call_log(),
        vec!["t1".to_owned(), "t2".to_owned()],
        "the deleted thread must be attempted, not fail the run"
    );
    let dates: HashMap<String, i64> = {
        let mut stmt = db
            .conn
            .prepare("SELECT provider_thread_id, latest_date_ms FROM threads WHERE account_id = ?1")
            .expect("prepare");
        stmt.query_map(params![ACCOUNT_ID], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .expect("query threads")
        .filter_map(Result::ok)
        .collect()
    };
    assert_eq!(
        dates.get("t1").copied(),
        Some(0),
        "the deleted thread stays date-less until a full resync prunes it"
    );
    assert_eq!(
        dates.get("t2").copied(),
        Some(1700000002000),
        "the surviving thread must still be enriched"
    );
    let metadata_events: Vec<(u64, u64)> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.phase == InitialPhase::ThreadMetadata)
        .map(|e| (e.fetched, e.total_estimate))
        .collect();
    assert_eq!(
        metadata_events,
        vec![(0, 2), (1, 2)],
        "a skipped thread counts toward the estimate but not toward fetched"
    );
    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    assert_eq!(
        progress, r#"{"phase":"initial","stage":"done","metadata_done":true}"#,
        "the marker must be written even when threads were skipped"
    );

    // The phantom must not re-trigger the heal: a second run fetches nothing.
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("second run must succeed");
    }
    assert_eq!(
        fake.get_call_log(),
        vec!["t1".to_owned(), "t2".to_owned()],
        "a server-side deletion must converge, not re-fetch on every start"
    );
}

fn seed_dated_threads(fake: FakeGmailApi, count: usize) -> (FakeGmailApi, Vec<String>) {
    let ids: Vec<String> = (1..=count).map(|i| format!("t{i:03}")).collect();
    let mut fake = fake;
    for (index, id) in ids.iter().enumerate() {
        let message = headered_msg(
            &format!("m{index}"),
            id,
            "Subject",
            "snippet",
            "1700000001000",
        );
        fake = fake.with_thread(thread_with(id, vec![message]));
    }
    (fake, ids)
}

#[tokio::test]
async fn phase_c_bursts_the_head_of_the_list_and_paces_the_rest() {
    // ADR 0011: C0 bursts the ~55 head threads at the fast pace; C1 paces
    // the remainder at the budgeted background rate. With 60 threads and
    // distinct paces the gap profile must show exactly 60 - 55 slow gaps.
    let mut db = setup();
    let sink = NullSink;
    let (fake, _ids) = seed_dated_threads(FakeGmailApi::new().with_profile("history-42", 60), 60);
    let burst_pace = std::time::Duration::from_millis(15);
    let background_pace = std::time::Duration::from_millis(300);

    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_burst_pace(burst_pace)
            .with_background_pace(background_pace);
        sync.run().await.expect("sync should succeed");
    }

    let log = fake.get_call_log();
    assert_eq!(log.len(), 60, "both tiers must enrich every thread");
    assert!(
        log.windows(2).all(|pair| pair[0] < pair[1]),
        "the burst must fill top-down before the background tier"
    );
    let gaps = fake.get_call_gaps_ms();
    let slow_gaps = gaps.iter().filter(|gap| **gap >= 150).count();
    assert_eq!(
        slow_gaps,
        60 - 55,
        "exactly the tail beyond the 55-thread burst must run at the background pace; gaps: {gaps:?}"
    );
    let fast_gaps = gaps.iter().filter(|gap| **gap < 150).count();
    assert_eq!(
        fast_gaps, 54,
        "burst-internal gaps must stay at the burst pace"
    );
}

#[tokio::test]
async fn phase_c_crash_mid_burst_resumes_from_the_undated_set() {
    let mut db = setup();
    let sink = NullSink;
    let (fake, ids) = seed_dated_threads(FakeGmailApi::new().with_profile("history-42", 60), 60);

    // Distinct paces so the resume's gap profile exposes which threads run
    // at the burst rate versus the background rate.
    let burst_pace = std::time::Duration::from_millis(15);
    let background_pace = std::time::Duration::from_millis(300);

    // Crash on the 30th get call, mid-burst: threads 0..=28 are dated.
    let fake = fake.fail_get_on_call(30);
    let result = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_burst_pace(burst_pace)
            .with_background_pace(background_pace);
        sync.run().await
    };
    assert!(result.is_err(), "a mid-burst failure must fail the run");
    let log_after_crash = fake.get_call_log();
    assert_eq!(
        log_after_crash.len(),
        30,
        "the failing 30th call is logged too"
    );
    assert_eq!(
        &log_after_crash[..],
        &ids[..30],
        "the crash prefix must be exactly the first 30 threads in sync_order"
    );
    let dated = count_rows(
        &db.conn,
        "SELECT COUNT(*) FROM threads WHERE account_id = ?1 AND latest_date_ms > 0",
    );
    assert_eq!(
        dated, 29,
        "threads fetched before the crash keep their dates"
    );

    let calls_before_resume = log_after_crash.len();
    fake.clear_failures();
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_burst_pace(burst_pace)
            .with_background_pace(background_pace);
        sync.run().await.expect("resume should succeed")
    };
    assert_eq!(report.threads_indexed, 60);
    let log = fake.get_call_log();
    assert_eq!(
        log.len() - calls_before_resume,
        31,
        "the resume must fetch only the still-undated set"
    );
    assert_eq!(
        &log[calls_before_resume..],
        &ids[29..],
        "the resume must continue head-first from the persisted sync_order, never re-fetching the dated prefix"
    );
    // The C0 tier keys to the absolute list position, so the resume bursts
    // only the remaining head (sync_order 29..=54) at the burst pace and
    // paces the tail (sync_order 55..=59) at the background rate — not the
    // next 55 of the re-queried undated set.
    let gaps = fake.get_call_gaps_ms_in_range(calls_before_resume, log.len());
    let fast_gaps = gaps.iter().filter(|gap| **gap < 150).count();
    let slow_gaps = gaps.iter().filter(|gap| **gap >= 150).count();
    assert_eq!(
        fast_gaps, 25,
        "only the remaining head gaps (sync_order 29..=54) may run at burst pace; gaps: {gaps:?}"
    );
    assert_eq!(
        slow_gaps, 5,
        "the tail beyond the 55-thread burst head must run at background pace; gaps: {gaps:?}"
    );
    let dated = count_rows(
        &db.conn,
        "SELECT COUNT(*) FROM threads WHERE account_id = ?1 AND latest_date_ms > 0",
    );
    assert_eq!(dated, 60, "the resumed run must complete the enrichment");
}

#[tokio::test]
async fn phase_c_two_tier_completion_keeps_the_metadata_done_marker() {
    let mut db = setup();
    let sink = NullSink;
    let (fake, _ids) = seed_dated_threads(FakeGmailApi::new().with_profile("history-42", 60), 60);

    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_burst_pace(std::time::Duration::ZERO)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("sync should succeed");
    }
    let progress: String = db
        .conn
        .query_row(
            "SELECT progress_json FROM sync_state WHERE account_id = ?1",
            params![ACCOUNT_ID],
            |r| r.get(0),
        )
        .expect("progress row");
    assert_eq!(
        progress, r#"{"phase":"initial","stage":"done","metadata_done":true}"#,
        "a completed two-tier phase C must mark the metadata pass done"
    );
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert!(cursor.completed);

    // The marker keeps the heal one-shot: a later run must fetch nothing.
    let calls_after_first_run = fake.get_call_log().len();
    {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
            .with_burst_pace(std::time::Duration::ZERO)
            .with_background_pace(std::time::Duration::ZERO);
        sync.run().await.expect("second run must succeed");
    }
    assert_eq!(
        fake.get_call_log().len(),
        calls_after_first_run,
        "the marker must survive completion so the heal never re-triggers"
    );
}

#[tokio::test]
async fn null_initial_cursor_blocks_incremental_polling() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = NULL WHERE account_id = ?2",
            params!["history-42", ACCOUNT_ID],
        )
        .expect("write null cursor");

    let fake = FakeGmailApi::new().with_profile("history-42", 0);
    let outcome = {
        let mut sync = IncrementalSync::new(&fake, &mut db.conn, ACCOUNT_ID);
        sync.run(NOW, false).await
    };
    assert_eq!(
        outcome.expect("poll must not error"),
        PollOutcome::NeedsInitialSync,
        "a missing initial cursor must count as an incomplete initial sync"
    );
    assert_eq!(fake.history_call_count(), 0);
}

#[tokio::test]
async fn malformed_initial_cursor_blocks_incremental_polling() {
    let mut db = setup();
    SyncStateRepo::ensure(&db.conn, ACCOUNT_ID).expect("sync state row");
    db.conn
        .execute(
            "UPDATE sync_state SET history_id = ?1, initial_cursor_json = ?2 WHERE account_id = ?3",
            params!["history-42", "{not valid json", ACCOUNT_ID],
        )
        .expect("write malformed cursor");

    let fake = FakeGmailApi::new().with_profile("history-42", 0);
    let outcome = {
        let mut sync = IncrementalSync::new(&fake, &mut db.conn, ACCOUNT_ID);
        sync.run(NOW, false).await
    };
    assert_eq!(
        outcome.expect("poll must not error"),
        PollOutcome::NeedsInitialSync,
        "an unparseable initial cursor must count as an incomplete initial sync"
    );
    assert_eq!(fake.history_call_count(), 0);
}

#[tokio::test]
async fn phase_c_writes_concurrent_with_body_store_writes_without_sqlite_busy() {
    // Production contention (#69 follow-up): phase C commits one metadata
    // transaction per thread on the sync connection while on-open body
    // fetches store message bodies on their own short-lived connection.
    // Both writers must complete through WAL + the busy_timeout set inside
    // open_db instead of failing with SQLITE_BUSY.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sync.sqlite3");
    let mut conn = open_db(&path).expect("open db");
    AccountRepo::upsert(
        &conn,
        &Account {
            id: ACCOUNT_ID.to_owned(),
            provider: Provider::Gmail,
            email: "user@example.com".to_owned(),
            display_name: "Test User".to_owned(),
            status: AccountStatus::Connected,
        },
    )
    .expect("seed account");

    const THREADS: usize = 12;
    let thread_id = |index: usize| format!("t{index}");
    // Pre-index every thread so the body writer's messages foreign key
    // resolves regardless of phase B progress on the sync connection.
    for index in 0..THREADS {
        ThreadRepo::upsert(
            &conn,
            &ThreadRecord {
                id: format!("{ACCOUNT_ID}:{}", thread_id(index)),
                account_id: ACCOUNT_ID.to_owned(),
                provider_thread_id: thread_id(index),
                subject: String::new(),
                snippet: String::new(),
                latest_date_ms: 0,
                sync_order: index as i64,
            },
        )
        .expect("seed thread");
    }

    let mut fake = FakeGmailApi::new().with_profile("history-42", THREADS as u64);
    for index in 0..THREADS {
        let id = thread_id(index);
        fake = fake.with_thread(Thread {
            id: id.clone(),
            history_id: None,
            messages: vec![inline_msg(&format!("m-{id}"), &id, "body")],
        });
    }

    // A dedicated writer thread keeps body-store writes in flight for the
    // whole phase C run, so the two connections genuinely contend.
    let stop = Arc::new(AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop);
    let writer_path = path.clone();
    let writer_passes = Arc::new(AtomicUsize::new(0));
    let passes = Arc::clone(&writer_passes);
    let writer = std::thread::spawn(move || {
        let writer_conn = open_db(&writer_path).expect("body writer open_db");
        while !writer_stop.load(Ordering::Relaxed) {
            for index in 0..THREADS {
                let id = thread_id(index);
                let thread = Thread {
                    id: id.clone(),
                    history_id: None,
                    messages: vec![inline_msg(&format!("m-{id}"), &id, "body")],
                };
                store_thread_bodies(&writer_conn, ACCOUNT_ID, &id, &thread)
                    .expect("body store write must not hit SQLITE_BUSY");
            }
            passes.fetch_add(1, Ordering::Relaxed);
            // Yield the write lock between passes: a hot loop would starve
            // phase C's transactions and stretch the test to tens of seconds.
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });

    let report = {
        let mut sync = InitialSync::new(&fake, &mut conn, ACCOUNT_ID, &NullSink)
            .with_background_pace(std::time::Duration::ZERO)
            // A short burst pace keeps phase C overlapping the writer long
            // enough to exercise real lock contention without slowing the test.
            .with_burst_pace(std::time::Duration::from_millis(25));
        sync.run().await.expect("phase C must not hit SQLITE_BUSY")
    };
    stop.store(true, Ordering::Relaxed);
    writer.join().expect("body writer thread");

    assert!(
        writer_passes.load(Ordering::Relaxed) > 0,
        "body writer must complete at least one pass so the contention is real"
    );
    assert_eq!(report.threads_indexed, THREADS as u64);
    for index in 0..THREADS {
        let id = thread_id(index);
        let dated: i64 = conn
            .query_row(
                "SELECT latest_date_ms FROM threads WHERE id = ?1",
                params![format!("{ACCOUNT_ID}:{id}")],
                |row| row.get(0),
            )
            .expect("thread row");
        assert!(dated > 0, "thread {id} must be dated by phase C");
        let cached = cached_thread_bodies(&conn, ACCOUNT_ID, &id).expect("cached bodies");
        assert_eq!(
            cached,
            Some(1),
            "thread {id} must keep its cached body through the metadata upserts"
        );
    }
}
