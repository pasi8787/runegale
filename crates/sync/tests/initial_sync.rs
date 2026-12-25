//! Integration tests for the resumable phased initial sync (#60).
//!
//! Uses a fake [`GmailApi`] and a temporary SQLite database. Failure injection
//! simulates a crash mid-phase; relaunching [`InitialSync`] must resume from the
//! persisted cursor rather than restarting.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{params, Connection};

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryPage, Label, Message, MessageBodyData, MessageFormat, MessageHeader,
    MessagePage, MessagePart, Profile, Thread, ThreadPage,
};
use runegale_store::{AccountRepo, SyncStateRepo, open_db};
use runegale_sync::{
    IncrementalSync, InitialCursor, InitialPhase, InitialSync, PollOutcome, ProgressEvent,
    ProgressSink, SyncPoller, SyncError,
};

const ACCOUNT_ID: &str = "acct-1";
const NOW: i64 = 1_700_000_000_000;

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
    fail_get_threads: HashMap<String, ()>,
    repeat_page_token: Option<String>,
    list_calls: usize,
    get_calls: Vec<String>,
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
            st.threads
                .insert(id.clone(), Thread { id: id.clone(), history_id: None, messages: vec![] });
            st.thread_ids.push(id);
        }
        self
    }

    fn fail_list_on_call(mut self, n: usize) -> Self {
        self.state.get_mut().unwrap().fail_list_on_call = Some(n);
        self
    }

    fn fail_get_thread(mut self, id: &str) -> Self {
        self.state.get_mut().unwrap().fail_get_threads.insert((*id).to_owned(), ());
        self
    }

    fn repeat_page_token(mut self, token: &str) -> Self {
        self.state.get_mut().unwrap().repeat_page_token = Some((*token).to_owned());
        self
    }

    fn clear_failures(&self) {
        let mut st = self.state.lock().unwrap();
        st.fail_list_on_call = None;
        st.fail_get_threads.clear();
    }

    fn list_call_count(&self) -> usize {
        self.state.lock().unwrap().list_calls
    }

    fn get_call_log(&self) -> Vec<String> {
        self.state.lock().unwrap().get_calls.clone()
    }

    fn history_call_count(&self) -> usize {
        self.state.lock().unwrap().history_calls
    }
}

impl GmailApi for FakeGmailApi {
    async fn profile(&self) -> Result<Profile, ApiError> {
        self.state.lock().unwrap().profile.clone().ok_or_else(network_error)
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
        let end = start.saturating_add(page_size as usize).min(st.thread_ids.len());
        let ids: Vec<String> = st.thread_ids[start..end].to_vec();
        // The Gmail API returns threads without message payloads in list responses;
        // phase C fetches full messages via get_thread.
        let threads: Vec<Thread> = ids
            .iter()
            .filter_map(|id| st.threads.get(id))
            .map(|t| Thread { messages: vec![], ..t.clone() })
            .collect();
        let mut next = if end < st.thread_ids.len() { Some(end.to_string()) } else { None };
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
        if st.fail_get_threads.contains_key(id) {
            return Err(network_error());
        }
        st.threads.get(id).cloned().ok_or_else(network_error)
    }

    async fn list_messages(
        &self,
        _query: &str,
        _page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        Ok(MessagePage { messages: vec![], next_page_token: None, result_size_estimate: None })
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
        Ok(HistoryPage { history: vec![], next_page_token: None, history_id: None })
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

fn header(name: &str, value: &str) -> MessageHeader {
    MessageHeader { name: (*name).to_owned(), value: (*value).to_owned() }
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

fn attachment_part(mime: &str, filename: &str, attachment_id: &str) -> MessagePart {
    MessagePart {
        part_id: None,
        mime_type: Some((*mime).to_owned()),
        filename: Some((*filename).to_owned()),
        headers: vec![],
        body: Some(MessageBodyData {
            attachment_id: Some((*attachment_id).to_owned()),
            size: Some(1234),
            data: None,
        }),
        parts: vec![],
    }
}

fn malformed_part(text: &str) -> MessagePart {
    MessagePart {
        part_id: None,
        mime_type: Some("text/plain".to_owned()),
        filename: None,
        headers: vec![],
        body: Some(MessageBodyData {
            attachment_id: None,
            size: Some(text.len() as u64),
            data: Some((*text).to_owned()),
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

fn thread_with(id: &str, messages: Vec<Message>) -> Thread {
    Thread { id: (*id).to_owned(), history_id: None, messages }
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
    AccountRepo::get(conn, ACCOUNT_ID).expect("account query").expect("account row").status
}

fn count_rows(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, params![ACCOUNT_ID], |r| r.get(0)).expect("count query")
}

fn count_threads(conn: &Connection) -> i64 {
    count_rows(conn, "SELECT COUNT(*) FROM threads WHERE account_id = ?1")
}

fn count_messages(conn: &Connection) -> i64 {
    count_rows(conn, "SELECT COUNT(*) FROM messages WHERE account_id = ?1")
}

fn count_parts(conn: &Connection) -> i64 {
    count_rows(
        conn,
        "SELECT COUNT(*) FROM message_parts mp \
         JOIN messages m ON mp.message_id = m.id WHERE m.account_id = ?1",
    )
}

fn count_labels(conn: &Connection) -> i64 {
    count_rows(conn, "SELECT COUNT(*) FROM labels WHERE account_id = ?1")
}

fn count_message_by_provider_id(conn: &Connection, provider_message_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE provider_message_id = ?1 AND account_id = ?2",
        params![provider_message_id, ACCOUNT_ID],
        |r| r.get(0),
    )
    .expect("count query")
}

fn parts_for(conn: &Connection, provider_message_id: &str) -> Vec<(i64, String, String, bool, Option<String>)> {
    conn.prepare(
        "SELECT mp.part_order, mp.mime_type, mp.body, mp.is_attachment, mp.file_name
         FROM message_parts mp JOIN messages m ON mp.message_id = m.id
         WHERE m.provider_message_id = ?1 AND m.account_id = ?2
         ORDER BY mp.part_order",
    )
    .expect("prepare")
    .query_map(params![provider_message_id, ACCOUNT_ID], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .expect("query")
    .map(|r| r.expect("row"))
    .collect()
}

fn read_raw(conn: &Connection, provider_message_id: &str) -> (Option<Vec<u8>>, String, String) {
    conn.query_row(
        "SELECT raw, raw_state, parse_status FROM messages \
         WHERE provider_message_id = ?1 AND account_id = ?2",
        params![provider_message_id, ACCOUNT_ID],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .expect("message row")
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
    assert_eq!(read_history_id(&db.conn, ACCOUNT_ID).as_deref(), Some("history-42"));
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
            ("lbl-inbox".to_owned(), "INBOX".to_owned(), "system".to_owned()),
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
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 5)
        .with_thread_ids(&id_refs)
        .fail_list_on_call(3);

    // Run 1: crash during page 3 of phase B (pages 1 and 2 already committed).
    let result = {
        let mut sync =
            InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(2);
        sync.run().await
    };
    assert!(result.is_err(), "run must fail when list_threads fails");

    // Pages 1 and 2 committed: 4 threads indexed, cursor persisted after page 2.
    assert_eq!(count_threads(&db.conn), 4);
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert_eq!(cursor.page_token.as_deref(), Some("4"));
    assert_eq!(cursor.threads_total_estimate, 5);

    // Progress reports fetched counts advancing one page at a time.
    assert_eq!(sink.thread_index_fetched(), vec![0, 2, 4]);

    // Relaunch: phase B resumes from the persisted page_token (only page 3 left).
    fake.clear_failures();
    let calls_before = fake.list_call_count();
    let report = {
        let mut sync =
            InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(2);
        sync.run().await.expect("resume should succeed")
    };
    assert_eq!(
        fake.list_call_count() - calls_before,
        1,
        "resume must fetch only the remaining page, not restart"
    );
    assert_eq!(count_threads(&db.conn), 5);
    assert_eq!(report.threads_indexed, 5);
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
        let mut sync =
            InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(2);
        sync.run().await.expect_err("a repeating page token must fail the sync")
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
    let fake =
        FakeGmailApi::new().with_profile("history-42", 3).with_thread_ids(&["t1", "t2", "t3"]);

    let error = {
        let mut sync =
            InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink).with_page_size(0);
        sync.run().await.expect_err("zero page size must fail the sync")
    };

    assert!(
        matches!(error, SyncError::Protocol(_)),
        "unexpected error: {error}"
    );
    assert_eq!(fake.list_call_count(), 0, "no listing call may run with page size 0");
}

#[tokio::test]
async fn phase_c_stores_raw_mime_and_inline_part_bodies() {
    let mut db = setup();
    let sink = NullSink;
    let headers = vec![header("Subject", "Hello there"), header("From", "alice@example.com")];
    let msg = make_msg("m1", "t1", text_part(headers, "text/plain", "Hello world"));
    let fake =
        FakeGmailApi::new().with_profile("history-42", 1).with_thread(thread_with("t1", vec![msg]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.messages_stored, 1);

    let (raw, raw_state, parse_status) = read_raw(&db.conn, "m1");
    assert_eq!(raw_state, "stored");
    assert_eq!(parse_status, "parsed");
    let raw_str = String::from_utf8(raw.expect("raw mime present")).expect("utf8");
    assert!(raw_str.contains("Hello world"), "raw must contain decoded inline body: {raw_str}");
    assert!(raw_str.contains("Subject: Hello there"));

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    let (part_order, mime, body, is_attachment, file_name) = &parts[0];
    assert_eq!(*part_order, 0);
    assert_eq!(mime, "text/plain");
    assert_eq!(body, "Hello world");
    assert!(!*is_attachment);
    assert_eq!(file_name.as_deref(), None);
}

#[tokio::test]
async fn attachments_stored_metadata_only() {
    let mut db = setup();
    let sink = NullSink;
    let root = MessagePart {
        part_id: None,
        mime_type: Some("multipart/mixed".to_owned()),
        filename: None,
        headers: vec![header("Subject", "Attachment test"), header("From", "alice@example.com")],
        body: None,
        parts: vec![
            text_part(vec![], "text/plain", "inline text"),
            attachment_part("application/pdf", "doc.pdf", "att-1"),
        ],
    };
    let msg = make_msg("m1", "t1", root);
    let fake =
        FakeGmailApi::new().with_profile("history-42", 1).with_thread(thread_with("t1", vec![msg]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.messages_stored, 1);

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 2);

    let attachment = parts.iter().find(|p| p.3).expect("attachment part present");
    assert_eq!(attachment.1, "application/pdf");
    assert_eq!(attachment.2, "", "attachment body must be empty (metadata only)");
    assert_eq!(attachment.4.as_deref(), Some("doc.pdf"));

    let inline = parts.iter().find(|p| !p.3).expect("inline part present");
    assert_eq!(inline.2, "inline text");
    assert_eq!(inline.4.as_deref(), None);

    let (raw, _, _) = read_raw(&db.conn, "m1");
    let raw_str = String::from_utf8(raw.expect("raw mime present")).expect("utf8");
    assert!(raw_str.contains("doc.pdf"), "attachment filename must appear in raw MIME");
}

#[tokio::test]
async fn resume_after_kill_continues_from_persisted_cursor() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 3)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]))
        .with_thread(thread_with("t2", vec![inline_msg("m2", "t2", "two")]))
        .with_thread(thread_with("t3", vec![inline_msg("m3", "t3", "three")]))
        .fail_get_thread("t2");

    // Run 1: crash while fetching thread t2 in phase C (t1 already committed).
    let result = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await
    };
    assert!(result.is_err(), "run must fail when get_thread fails");
    assert_eq!(count_messages(&db.conn), 1, "only t1's message should be committed");
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert_eq!(cursor.last_thread_id.as_deref(), Some("t1"));
    assert_eq!(cursor.messages_fetched, 1);

    // Relaunch: phase C resumes from the persisted last_thread_id (t2, t3 remain).
    fake.clear_failures();
    let calls_before = fake.get_call_log().len();
    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("resume should succeed")
    };

    // Resume re-fetches only t2 and t3 — t1 is not re-fetched.
    let log = fake.get_call_log();
    assert_eq!(&log[calls_before..], &["t2".to_owned(), "t3".to_owned()]);

    // Correct fetched counts and no duplicates.
    assert_eq!(count_messages(&db.conn), 3);
    assert_eq!(report.messages_stored, 3);
    let cursor = read_cursor(&db.conn, ACCOUNT_ID).expect("cursor persisted");
    assert_eq!(cursor.messages_fetched, 3);
    assert_eq!(cursor.last_thread_id.as_deref(), Some("t3"));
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
        .with_thread(thread_with(
            "t1",
            vec![inline_msg("m1", "t1", "one"), inline_msg("m2", "t1", "two")],
        ))
        .with_thread(thread_with("t2", vec![inline_msg("m3", "t2", "three")]));

    // First run: complete sync.
    let report1 = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("first run should succeed")
    };
    let threads_1 = count_threads(&db.conn);
    let messages_1 = count_messages(&db.conn);
    let parts_1 = count_parts(&db.conn);
    let labels_1 = count_labels(&db.conn);
    assert_eq!(report1.messages_stored, 3);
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
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("replay should succeed")
    };

    // Upsert replay must not create duplicates.
    assert_eq!(count_threads(&db.conn), threads_1);
    assert_eq!(count_messages(&db.conn), messages_1);
    assert_eq!(count_parts(&db.conn), parts_1);
    assert_eq!(count_labels(&db.conn), labels_1);
    assert_eq!(report2.messages_stored, report1.messages_stored);
    assert_eq!(report2.threads_indexed, report1.threads_indexed);
}

#[tokio::test]
async fn malformed_message_does_not_abort_sync() {
    let mut db = setup();
    let sink = NullSink;
    // t1 holds a valid message (m1) and a malformed one (m2); t2 holds a valid m3.
    let m1 = inline_msg("m1", "t1", "valid body");
    let m2 = make_msg("m2", "t1", malformed_part("@@@not-base64@@@"));
    let m3 = inline_msg("m3", "t2", "other body");
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 2)
        .with_thread(thread_with("t1", vec![m1, m2]))
        .with_thread(thread_with("t2", vec![m3]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync must not abort on a malformed message")
    };

    // m1 and m3 stored; m2 skipped without aborting the sync.
    assert_eq!(report.messages_stored, 2);
    assert_eq!(count_messages(&db.conn), 2);
    assert_eq!(count_message_by_provider_id(&db.conn, "m1"), 1);
    assert_eq!(count_message_by_provider_id(&db.conn, "m2"), 0, "malformed message must be skipped");
    assert_eq!(count_message_by_provider_id(&db.conn, "m3"), 1, "later threads must still be processed");
}

#[tokio::test]
async fn phase_c_fills_metadata_for_threads_indexed_without_messages() {
    let mut db = setup();
    let sink = NullSink;
    // list_threads returns threads without messages, so phase B indexes t1
    // with empty metadata; phase C must fill it from the full thread.
    let first = {
        let mut m = make_msg("m1", "t1", text_part(vec![], "text/plain", "first body"));
        m.snippet = Some(String::new());
        m
    };
    let second = {
        let mut m = make_msg(
            "m2",
            "t1",
            text_part(vec![header("Subject", "Thread subject")], "text/plain", "second body"),
        );
        m.snippet = Some("second snippet".to_owned());
        m.internal_date = Some("1700000009000".to_owned());
        m
    };
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 1)
        .with_thread(thread_with("t1", vec![first, second]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.messages_stored, 2);

    let (subject, snippet, latest_date_ms): (String, String, i64) = db
        .conn
        .query_row(
            "SELECT subject, snippet, latest_date_ms FROM threads \
             WHERE account_id = ?1 AND provider_thread_id = 't1'",
            params![ACCOUNT_ID],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("thread row");
    assert_eq!(subject, "Thread subject", "subject must come from the full thread, not messages.first()");
    assert_eq!(snippet, "second snippet", "snippet must skip empty snippets of earlier messages");
    assert_eq!(latest_date_ms, 1700000009000);
}

#[tokio::test]
async fn inline_cid_image_is_decoded_not_treated_as_attachment() {
    let mut db = setup();
    let sink = NullSink;
    let image_bytes: [u8; 10] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0xFF, 0xFE];
    let cid_part = MessagePart {
        part_id: None,
        mime_type: Some("image/png".to_owned()),
        filename: None,
        headers: vec![
            header("Content-Disposition", "inline"),
            header("Content-Type", "image/png"),
        ],
        body: Some(MessageBodyData {
            attachment_id: Some("cid-image-1".to_owned()),
            size: Some(image_bytes.len() as u64),
            data: Some(STANDARD.encode(image_bytes)),
        }),
        parts: vec![],
    };
    let root = MessagePart {
        part_id: None,
        mime_type: Some("multipart/mixed".to_owned()),
        filename: None,
        headers: vec![header("Subject", "CID image")],
        body: None,
        parts: vec![cid_part],
    };
    let msg = make_msg("m1", "t1", root);
    let fake =
        FakeGmailApi::new().with_profile("history-42", 1).with_thread(thread_with("t1", vec![msg]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.messages_stored, 1);

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    let (part_order, mime, body, is_attachment, file_name) = &parts[0];
    assert_eq!(*part_order, 0);
    assert_eq!(mime, "image/png");
    assert!(!*is_attachment, "inline CID part must not be classified as an attachment");
    assert_eq!(file_name.as_deref(), None);
    // Non-UTF-8 inline binary is kept losslessly as base64.
    assert_eq!(body, &STANDARD.encode(image_bytes));
}

#[tokio::test]
async fn text_part_uses_declared_charset() {
    let mut db = setup();
    let sink = NullSink;
    // "café" in ISO-8859-1; 0xE9 alone is not valid UTF-8.
    let latin1_body: [u8; 4] = [0x63, 0x61, 0x66, 0xE9];
    let part = MessagePart {
        part_id: None,
        mime_type: Some("text/plain".to_owned()),
        filename: None,
        headers: vec![header("Content-Type", "text/plain; charset=iso-8859-1")],
        body: Some(MessageBodyData {
            attachment_id: None,
            size: Some(latin1_body.len() as u64),
            data: Some(STANDARD.encode(latin1_body)),
        }),
        parts: vec![],
    };
    let msg = make_msg("m1", "t1", part);
    let fake =
        FakeGmailApi::new().with_profile("history-42", 1).with_thread(thread_with("t1", vec![msg]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.messages_stored, 1);

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].2, "café", "body must be decoded with the declared charset");
}

#[tokio::test]
async fn invalid_utf8_text_part_is_skipped_without_lossy_mangling() {
    let mut db = setup();
    let sink = NullSink;
    // 0xFF is not valid UTF-8 and no charset is declared, so the message must
    // be skipped instead of stored with lossy replacement characters.
    let bad_body: [u8; 3] = [0x68, 0x69, 0xFF];
    let part = MessagePart {
        part_id: None,
        mime_type: Some("text/plain".to_owned()),
        filename: None,
        headers: vec![],
        body: Some(MessageBodyData {
            attachment_id: None,
            size: Some(bad_body.len() as u64),
            data: Some(STANDARD.encode(bad_body)),
        }),
        parts: vec![],
    };
    let msg = make_msg("m1", "t1", part);
    let fake =
        FakeGmailApi::new().with_profile("history-42", 1).with_thread(thread_with("t1", vec![msg]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync must not abort on a malformed message")
    };
    assert_eq!(report.messages_stored, 0);
    assert_eq!(
        count_message_by_provider_id(&db.conn, "m1"),
        0,
        "invalid UTF-8 must not be stored with lossy replacements"
    );
}

#[tokio::test]
async fn base64_inline_body_tolerates_whitespace() {
    let mut db = setup();
    let sink = NullSink;
    let encoded = STANDARD.encode("hello world");
    let wrapped: String = encoded
        .as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ascii").to_owned())
        .collect::<Vec<String>>()
        .join("\r\n");
    let part = MessagePart {
        part_id: None,
        mime_type: Some("text/plain".to_owned()),
        filename: None,
        headers: vec![],
        body: Some(MessageBodyData {
            attachment_id: None,
            size: Some(11),
            data: Some(wrapped),
        }),
        parts: vec![],
    };
    let msg = make_msg("m1", "t1", part);
    let fake =
        FakeGmailApi::new().with_profile("history-42", 1).with_thread(thread_with("t1", vec![msg]));

    let report = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await.expect("sync should succeed")
    };
    assert_eq!(report.messages_stored, 1);

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].2, "hello world", "base64 line breaks must be tolerated");
}

#[tokio::test]
async fn phase_logs_record_elapsed_ms() {
    use std::io::Write;

    use tracing::subscriber::set_default;
    use tracing_subscriber::fmt::MakeWriter;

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

    let log = SharedLog::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(LogFactory(log.clone()))
        .finish();
    // tracing-core resolves a callsite's interest through the dispatcher current
    // on the thread that first registers the callsite. With only a thread-local
    // default, a concurrent test on another thread resolves to `Dispatch::none()`
    // and its `Interest::never()` sticks to the shared callsite, dropping this
    // thread's events. A global default keeps those lookups resolving to a real
    // subscriber. Assertions read the thread-local buffer, which only receives
    // events dispatched on this test's thread.
    let global_log = SharedLog::default();
    let global_sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(LogFactory(global_log.clone()))
        .finish();
    let _ = tracing::subscriber::set_global_default(global_sub);
    let _guard = set_default(subscriber);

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
    assert_eq!(report.messages_stored, 1);
    drop(_guard);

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

#[tokio::test]
async fn incremental_polling_is_blocked_while_initial_sync_is_incomplete() {
    let mut db = setup();
    let sink = NullSink;
    let fake = FakeGmailApi::new()
        .with_profile("history-42", 2)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]))
        .with_thread(thread_with("t2", vec![inline_msg("m2", "t2", "two")]))
        .fail_get_thread("t2");

    // Phase A persists history_id; phase C aborts while fetching t2.
    let result = {
        let mut sync = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink);
        sync.run().await
    };
    assert!(result.is_err(), "initial sync must fail mid phase C");
    assert_eq!(read_history_id(&db.conn, ACCOUNT_ID).as_deref(), Some("history-42"));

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
    assert_eq!(fake.history_call_count(), 0, "a refused poll must not call history.list");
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
    assert!(cursor.completed, "the first run must persist the completion flag");

    let outcome = {
        let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID);
        poller.tick(NOW).await
    };
    assert_eq!(outcome.expect("tick must succeed"), PollOutcome::UpToDate);
    assert_eq!(fake.history_call_count(), 1, "polling must proceed once the flag is healed");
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