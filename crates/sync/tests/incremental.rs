//! Integration tests for incremental history sync (#61).
//!
//! A scripted fake [`GmailApi`] drives `users.history.list`; a temporary
//! SQLite database verifies batch commits, unread badges, deletes,
//! stale-history resync, backoff persistence, and check-now scheduling.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection};

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryLabelDelta, HistoryMessageAdded, HistoryMessageDeleted, HistoryPage,
    HistoryRecord, Label, Message, MessageBodyData, MessageFormat, MessageHeader, MessagePage,
    MessagePart, Profile, Thread, ThreadPage,
};
use runegale_gmail::backoff::Rng;
use runegale_store::{open_db, AccountRepo, LabelRepo, PageCursor, SyncStateRepo, ThreadRepo};
use runegale_sync::{
    check_now_all, sync_health, InitialSync, PollOutcome, ProgressEvent, ProgressSink, SyncError,
    SyncHealth, SyncPoller, MAX_POLL_INTERVAL_MS, POLL_INTERVAL_MS,
};

const ACCOUNT_ID: &str = "acct-1";
const NOW: i64 = 1_766_000_000_000;
const UNREAD: &str = "UNREAD";

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    profile: Option<Profile>,
    labels: Vec<Label>,
    threads: HashMap<String, Thread>,
    thread_ids: Vec<String>,
    messages: HashMap<String, Message>,
    history_script: VecDeque<Result<HistoryPage, ApiError>>,
    history_calls: Vec<(String, Option<String>)>,
    get_message_calls: Vec<String>,
    get_message_script: VecDeque<Result<Message, ApiError>>,
}

#[derive(Default)]
struct FakeGmailApi {
    state: Mutex<FakeState>,
}

impl FakeGmailApi {
    fn new() -> Self {
        Self::default()
    }

    fn with_profile(&self, history_id: &str, threads_total: u64) -> &Self {
        self.state.lock().unwrap().profile = Some(Profile {
            email_address: "user@example.com".to_owned(),
            messages_total: threads_total.saturating_mul(2),
            threads_total,
            history_id: history_id.to_owned(),
        });
        self
    }

    fn with_thread(&self, thread: Thread) -> &Self {
        let id = thread.id.clone();
        let mut st = self.state.lock().unwrap();
        st.threads.insert(id.clone(), thread);
        st.thread_ids.push(id);
        self
    }

    fn with_message(&self, message: Message) -> &Self {
        self.state
            .lock()
            .unwrap()
            .messages
            .insert(message.id.clone(), message);
        self
    }

    fn queue_history(&self, page: Result<HistoryPage, ApiError>) -> &Self {
        self.state.lock().unwrap().history_script.push_back(page);
        self
    }

    fn queue_get_message(&self, result: Result<Message, ApiError>) -> &Self {
        self.state
            .lock()
            .unwrap()
            .get_message_script
            .push_back(result);
        self
    }

    fn history_call_count(&self) -> usize {
        self.state.lock().unwrap().history_calls.len()
    }

    fn get_message_call_count(&self) -> usize {
        self.state.lock().unwrap().get_message_calls.len()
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
        let st = self.state.lock().unwrap();
        let start = page_token
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0)
            .min(st.thread_ids.len());
        let end = start
            .saturating_add(page_size as usize)
            .min(st.thread_ids.len());
        let ids: Vec<String> = st.thread_ids[start..end].to_vec();
        let threads: Vec<Thread> = ids
            .iter()
            .filter_map(|id| st.threads.get(id))
            .map(|t| Thread {
                messages: vec![],
                ..t.clone()
            })
            .collect();
        let next = if end < st.thread_ids.len() {
            Some(end.to_string())
        } else {
            None
        };
        Ok(ThreadPage {
            threads,
            next_page_token: next,
            result_size_estimate: Some(st.thread_ids.len() as u64),
        })
    }

    async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
        self.state
            .lock()
            .unwrap()
            .threads
            .get(id)
            .cloned()
            .ok_or_else(network_error)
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

    async fn get_message(&self, id: &str, _format: MessageFormat) -> Result<Message, ApiError> {
        let mut st = self.state.lock().unwrap();
        st.get_message_calls.push((*id).to_owned());
        if let Some(result) = st.get_message_script.pop_front() {
            return result;
        }
        st.messages.get(id).cloned().ok_or_else(network_error)
    }

    async fn list_history(
        &self,
        start_history_id: &str,
        page_token: Option<&str>,
    ) -> Result<HistoryPage, ApiError> {
        let mut st = self.state.lock().unwrap();
        st.history_calls
            .push((start_history_id.to_owned(), page_token.map(str::to_owned)));
        st.history_script.pop_front().unwrap_or_else(|| {
            Ok(HistoryPage {
                history: vec![],
                next_page_token: None,
                history_id: None,
            })
        })
    }
}

fn network_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("retryable".to_owned(), "true".to_owned());
    ApiError::new(ApiErrorCode::Network, params_map)
}

fn quota_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("status".to_owned(), "429".to_owned());
    ApiError::new(ApiErrorCode::Quota, params_map)
}

// retry_after_secs=0 keeps the quota retry loop instant in tests.
fn retryable_quota_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("retryable".to_owned(), "true".to_owned());
    params_map.insert("retry_after_secs".to_owned(), "0".to_owned());
    params_map.insert("status".to_owned(), "429".to_owned());
    ApiError::new(ApiErrorCode::Quota, params_map)
}

fn parse_failed_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("status".to_owned(), "400".to_owned());
    params_map.insert("reason".to_owned(), "Bad Request".to_owned());
    ApiError::new(ApiErrorCode::ParseFailed, params_map)
}

fn invalid_grant_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("status".to_owned(), "401".to_owned());
    ApiError::new(ApiErrorCode::InvalidGrant, params_map)
}

fn stale_history_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("resource".to_owned(), "history".to_owned());
    params_map.insert("status".to_owned(), "404".to_owned());
    ApiError::new(ApiErrorCode::NotFound, params_map)
}

// A multiple of every jitter span the tests reach, so delays stay exact.
struct FixedRng(u64);

impl Rng for FixedRng {
    fn next_u64(&mut self) -> u64 {
        self.0
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct NullSink;

impl ProgressSink for NullSink {
    fn on_progress(&self, _event: ProgressEvent) {}
}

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
    MessageHeader {
        name: (*name).to_owned(),
        value: (*value).to_owned(),
    }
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

fn dated_msg(
    id: &str,
    thread_id: &str,
    subject: &str,
    snippet: &str,
    date_ms: &str,
    text: &str,
) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*thread_id).to_owned(),
        snippet: Some((*snippet).to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some((*date_ms).to_owned()),
        payload: Some(text_part(
            vec![header("Subject", subject)],
            "text/plain",
            text,
        )),
    }
}

fn inline_msg(id: &str, thread_id: &str, text: &str) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*thread_id).to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: Some(text_part(vec![], "text/plain", text)),
    }
}

fn payload_less_msg(id: &str, thread_id: &str) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*thread_id).to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: None,
    }
}

fn thread_with(id: &str, messages: Vec<Message>) -> Thread {
    Thread {
        id: (*id).to_owned(),
        history_id: None,
        messages,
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

fn history_record(id: &str) -> HistoryRecord {
    HistoryRecord {
        id: (*id).to_owned(),
        messages: vec![],
        messages_added: vec![],
        messages_deleted: vec![],
        labels_added: vec![],
        labels_removed: vec![],
    }
}

fn added(message: Message) -> HistoryMessageAdded {
    HistoryMessageAdded { message }
}

fn deleted(message_id: &str) -> HistoryMessageDeleted {
    HistoryMessageDeleted {
        message_id: (*message_id).to_owned(),
    }
}

fn label_delta(id: &str, message_ids: &[&str]) -> HistoryLabelDelta {
    HistoryLabelDelta {
        id: (*id).to_owned(),
        message_ids: message_ids.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn page(history: Vec<HistoryRecord>, history_id: &str) -> Result<HistoryPage, ApiError> {
    Ok(HistoryPage {
        history,
        next_page_token: None,
        history_id: Some((*history_id).to_owned()),
    })
}

async fn seed_initial(db: &mut TempDb, fake: &FakeGmailApi) -> String {
    let sink = NullSink;
    let report = InitialSync::new(fake, &mut db.conn, ACCOUNT_ID, &sink)
        .run()
        .await
        .expect("initial sync");
    report
        .history_id
        .expect("initial sync records a history id")
}

// Initial sync is metadata-only (ADR 0009), so tests that need stored
// messages seed them through a history batch and clear the poll schedule.
async fn seed_message(
    db: &mut TempDb,
    fake: &FakeGmailApi,
    messages: Vec<Message>,
    history_id: &str,
) {
    let mut record = history_record(history_id);
    record
        .messages_added
        .extend(messages.into_iter().map(added));
    fake.queue_history(page(vec![record], history_id));
    let outcome = tick(fake, db, NOW).await;
    assert!(
        matches!(outcome, PollOutcome::Applied { .. }),
        "seed failed: {outcome:?}"
    );
    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, None).expect("clear schedule");
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

fn read_state(conn: &Connection) -> runegale_store::SyncState {
    SyncStateRepo::get(conn, ACCOUNT_ID)
        .expect("state query")
        .expect("state row exists")
}

fn read_history_id(conn: &Connection) -> Option<String> {
    conn.query_row(
        "SELECT history_id FROM sync_state WHERE account_id = ?1",
        params![ACCOUNT_ID],
        |row| row.get(0),
    )
    .ok()
    .flatten()
}

fn count_messages(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE account_id = ?1",
        params![ACCOUNT_ID],
        |row| row.get(0),
    )
    .expect("count messages")
}

fn count_threads(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM threads WHERE account_id = ?1",
        params![ACCOUNT_ID],
        |row| row.get(0),
    )
    .expect("count threads")
}

fn count_rows(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, params![ACCOUNT_ID], |row| row.get(0))
        .expect("count rows")
}

fn count_labels(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM labels WHERE account_id = ?1",
        params![ACCOUNT_ID],
        |row| row.get(0),
    )
    .expect("count labels")
}

// Intentionally unqualified (resync.rs pattern): joining through messages
// would hide orphaned child rows.
fn count_parts(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM message_parts", [], |row| row.get(0))
        .expect("count parts")
}

fn count_message_by_provider_id(conn: &Connection, provider_message_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE provider_message_id = ?1 AND account_id = ?2",
        params![provider_message_id, ACCOUNT_ID],
        |r| r.get(0),
    )
    .expect("count query")
}

fn parts_for(
    conn: &Connection,
    provider_message_id: &str,
) -> Vec<(i64, String, String, bool, Option<String>)> {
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

fn message_unread(conn: &Connection, provider_message_id: &str) -> i64 {
    conn.query_row(
        "SELECT unread FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
        params![ACCOUNT_ID, provider_message_id],
        |row| row.get(0),
    )
    .expect("message row exists")
}

fn thread_unread_count(conn: &Connection, provider_thread_id: &str) -> i64 {
    conn.query_row(
        "SELECT unread_count FROM threads WHERE account_id = ?1 AND provider_thread_id = ?2",
        params![ACCOUNT_ID, provider_thread_id],
        |row| row.get(0),
    )
    .expect("thread row exists")
}

fn thread_metadata(conn: &Connection, provider_thread_id: &str) -> (String, String, i64) {
    conn.query_row(
        "SELECT subject, snippet, latest_date_ms FROM threads \
         WHERE account_id = ?1 AND provider_thread_id = ?2",
        params![ACCOUNT_ID, provider_thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("thread row")
}

fn persisted_attempts(conn: &Connection) -> u32 {
    #[derive(serde::Deserialize)]
    struct Stored {
        #[serde(default)]
        attempts: u32,
    }
    serde_json::from_str::<Stored>(&read_state(conn).progress_json)
        .expect("progress json")
        .attempts
}

fn persisted_persistent_attempts(conn: &Connection) -> u32 {
    #[derive(serde::Deserialize)]
    struct Stored {
        #[serde(default)]
        persistent_attempts: u32,
    }
    serde_json::from_str::<Stored>(&read_state(conn).progress_json)
        .expect("progress json")
        .persistent_attempts
}

fn account_status(conn: &Connection) -> AccountStatus {
    AccountRepo::get(conn, ACCOUNT_ID)
        .expect("account query")
        .expect("account row")
        .status
}

// Pollers borrow the connection mutably, so each poll runs through a helper
// that scopes the borrow and returns the outcome.

async fn tick(fake: &FakeGmailApi, db: &mut TempDb, now: i64) -> PollOutcome {
    let mut poller = SyncPoller::new(fake, &mut db.conn, ACCOUNT_ID);
    poller.tick(now).await.expect("tick")
}

async fn check_now(fake: &FakeGmailApi, db: &mut TempDb, now: i64) -> PollOutcome {
    let mut poller = SyncPoller::new(fake, &mut db.conn, ACCOUNT_ID);
    poller.check_now(now).await.expect("check_now")
}

async fn tick_backed(fake: &FakeGmailApi, db: &mut TempDb, now: i64) -> PollOutcome {
    let mut rng = FixedRng(1_000);
    let mut poller = SyncPoller::new(fake, &mut db.conn, ACCOUNT_ID)
        .with_backoff(Duration::from_millis(1_000), Duration::from_millis(60_000))
        .with_rng(&mut rng);
    poller.tick(now).await.expect("tick with backoff")
}

async fn tick_clamped(
    fake: &FakeGmailApi,
    db: &mut TempDb,
    now: i64,
    interval_ms: i64,
) -> PollOutcome {
    let mut poller =
        SyncPoller::new(fake, &mut db.conn, ACCOUNT_ID).with_poll_interval(interval_ms);
    poller.tick(now).await.expect("tick with clamped interval")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn history_batch_and_new_history_id_commit_together() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    assert_eq!(seed_initial(&mut db, &fake).await, "h1");
    seed_message(&mut db, &fake, vec![inline_msg("m1", "t1", "one")], "h1b").await;

    // Page 1 carries a batch but page 2 fails: the poll must commit nothing,
    // so a crash here replays at most the last batch.
    let mut record = history_record("h2a");
    record
        .messages_added
        .push(added(inline_msg("m2", "t1", "two")));
    let page_one = HistoryPage {
        history: vec![record],
        next_page_token: Some("p2".to_owned()),
        history_id: Some("h2a".to_owned()),
    };
    fake.queue_history(Ok(page_one))
        .queue_history(Err(network_error()));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(
        count_messages(&db.conn),
        1,
        "failed fetch must not apply page 1"
    );
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h1b"));

    // After the backoff window, a clean retry commits batch + cursor together.
    let until = read_state(&db.conn)
        .backoff_until_ms
        .expect("backoff persisted");
    let mut retry = history_record("h2");
    retry
        .messages_added
        .push(added(inline_msg("m2", "t1", "two")));
    fake.queue_history(page(vec![retry], "h2"));

    let outcome = tick(&fake, &mut db, until).await;
    let PollOutcome::Applied {
        history_id,
        records_applied,
    } = outcome
    else {
        panic!("expected Applied, got {outcome:?}");
    };
    assert_eq!(history_id, "h2");
    assert_eq!(records_applied, 1);
    assert_eq!(count_messages(&db.conn), 2);
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h2"));
    assert_eq!(read_state(&db.conn).backoff_until_ms, None);
}

#[tokio::test]
async fn unread_label_change_updates_badge_source() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;
    seed_message(&mut db, &fake, vec![inline_msg("m1", "t1", "one")], "h1b").await;
    assert_eq!(message_unread(&db.conn, "m1"), 0);
    assert_eq!(thread_unread_count(&db.conn, "t1"), 0);

    let mut added_record = history_record("h2");
    added_record.labels_added.push(label_delta(UNREAD, &["m1"]));
    fake.queue_history(page(vec![added_record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert!(LabelRepo::get_by_provider_id(&db.conn, ACCOUNT_ID, UNREAD)
        .expect("label query")
        .is_some());
    assert_eq!(message_unread(&db.conn, "m1"), 1);
    assert_eq!(thread_unread_count(&db.conn, "t1"), 1);

    let mut removed_record = history_record("h3");
    removed_record
        .labels_removed
        .push(label_delta(UNREAD, &["m1"]));
    fake.queue_history(page(vec![removed_record], "h3"));

    let outcome = tick(&fake, &mut db, NOW + 60_000).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(message_unread(&db.conn, "m1"), 0);
    assert_eq!(thread_unread_count(&db.conn, "t1"), 0);
}

#[tokio::test]
async fn deleted_message_removed_from_cache() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with(
        "t1",
        vec![inline_msg("m1", "t1", "one"), inline_msg("m2", "t1", "two")],
    ));
    seed_initial(&mut db, &fake).await;
    seed_message(
        &mut db,
        &fake,
        vec![inline_msg("m1", "t1", "one"), inline_msg("m2", "t1", "two")],
        "h1b",
    )
    .await;

    let mut unread_record = history_record("h2");
    unread_record
        .labels_added
        .push(label_delta(UNREAD, &["m1"]));
    fake.queue_history(page(vec![unread_record], "h2"));

    tick(&fake, &mut db, NOW).await;
    assert_eq!(message_unread(&db.conn, "m1"), 1);
    assert_eq!(count_parts(&db.conn), 2);

    let mut delete_record = history_record("h3");
    delete_record.messages_deleted.push(deleted("m1"));
    fake.queue_history(page(vec![delete_record], "h3"));

    let outcome = tick(&fake, &mut db, NOW + 60_000).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(count_messages(&db.conn), 1);
    assert_eq!(
        count_messages(&db.conn)
            + db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND provider_message_id = 'm1'",
                    params![ACCOUNT_ID],
                    |row| row.get::<_, i64>(0),
                )
                .expect("m1 gone"),
        1
    );
    assert_eq!(
        count_parts(&db.conn),
        1,
        "message parts are removed with the message"
    );
    assert_eq!(
        thread_unread_count(&db.conn, "t1"),
        0,
        "deleting the unread message recomputes the thread badge"
    );
    // Unqualified (resync.rs pattern): a join through messages would hide
    // orphaned message_labels rows; the only label row in this db belongs
    // to m1, so the table must be empty.
    assert_eq!(
        db.conn
            .query_row("SELECT COUNT(*) FROM message_labels", [], |row| row
                .get::<_, i64>(0))
            .expect("labels gone"),
        0
    );
}

#[tokio::test]
async fn existing_thread_metadata_refreshed_on_messages_added() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with(
        "t1",
        vec![dated_msg(
            "m1",
            "t1",
            "First",
            "first snippet",
            "1700000000000",
            "one",
        )],
    ));
    seed_initial(&mut db, &fake).await;
    seed_message(
        &mut db,
        &fake,
        vec![dated_msg(
            "m1",
            "t1",
            "First",
            "first snippet",
            "1700000000000",
            "one",
        )],
        "h1b",
    )
    .await;
    assert_eq!(
        thread_metadata(&db.conn, "t1"),
        (
            "First".to_owned(),
            "first snippet".to_owned(),
            1_700_000_000_000
        )
    );

    let mut batch = history_record("h2");
    batch.messages_added.push(added(dated_msg(
        "m2",
        "t1",
        "Second",
        "second snippet",
        "1700000009000",
        "two",
    )));
    fake.queue_history(page(vec![batch], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(
        thread_metadata(&db.conn, "t1"),
        (
            "Second".to_owned(),
            "second snippet".to_owned(),
            1_700_000_009_000
        ),
        "added messages must refresh thread subject/snippet/latest_date_ms"
    );

    // A batch carrying an older message must not regress latest_date_ms.
    let mut stale_batch = history_record("h3");
    stale_batch.messages_added.push(added(dated_msg(
        "m3",
        "t1",
        "Old",
        "old snippet",
        "1699999999000",
        "old",
    )));
    fake.queue_history(page(vec![stale_batch], "h3"));

    let outcome = tick(&fake, &mut db, NOW + 60_000).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(
        thread_metadata(&db.conn, "t1").2,
        1_700_000_009_000,
        "an older message must not regress the thread date"
    );
}

#[tokio::test]
async fn stale_history_id_triggers_full_resync_via_delete_and_resync() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;
    seed_message(&mut db, &fake, vec![inline_msg("m1", "t1", "one")], "h1b").await;
    assert_eq!(count_messages(&db.conn), 1);

    fake.queue_history(Err(stale_history_error()));
    let outcome = tick(&fake, &mut db, NOW).await;
    assert_eq!(outcome, PollOutcome::ResyncRequested);

    assert_eq!(count_messages(&db.conn), 0);
    assert_eq!(count_threads(&db.conn), 0);
    assert_eq!(count_labels(&db.conn), 0);
    assert_eq!(read_history_id(&db.conn), None);
    let state = read_state(&db.conn);
    assert_eq!(state.next_poll_at_ms, None);
    assert_eq!(state.backoff_until_ms, None);
    assert_eq!(state.progress_json, "{}");

    // The #55 resync path rebuilds the cache from a fresh initial sync.
    let sink = NullSink;
    let report = InitialSync::new(&fake, &mut db.conn, ACCOUNT_ID, &sink)
        .run()
        .await
        .expect("resync after stale history");
    assert_eq!(report.history_id.as_deref(), Some("h1"));
    // Resync re-indexes threads and fetches per-thread display metadata
    // (ADR 0010) but never caches message bodies (ADR 0009).
    assert_eq!(count_messages(&db.conn), 1);
    assert_eq!(
        count_rows(
            &db.conn,
            "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND raw IS NULL"
        ),
        1,
        "resynced metadata rows must never cache bodies"
    );
    assert_eq!(count_threads(&db.conn), 1);
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h1"));
}

#[tokio::test]
async fn rate_limit_persists_backoff_and_sets_syncing_slowly() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(quota_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    let PollOutcome::BackedOff {
        backoff_until_ms,
        delay_ms,
    } = outcome
    else {
        panic!("expected BackedOff, got {outcome:?}");
    };
    assert_eq!(delay_ms, 1_000);
    assert_eq!(backoff_until_ms, NOW + 1_000);
    assert_eq!(read_state(&db.conn).backoff_until_ms, Some(NOW + 1_000));
    assert_eq!(
        sync_health(read_state(&db.conn).backoff_until_ms, NOW),
        SyncHealth::SyncingSlowly
    );
    assert_eq!(SyncHealth::SyncingSlowly.as_str(), "syncing-slowly");
    assert_eq!(account_status(&db.conn), AccountStatus::Syncing);

    // Inside the backoff window no API call is made.
    let outcome = tick_backed(&fake, &mut db, NOW + 500).await;
    assert_eq!(
        outcome,
        PollOutcome::BackingOff {
            until_ms: NOW + 1_000
        }
    );
    assert_eq!(fake.history_call_count(), 1);

    // The next failure escalates: the cap doubles (2s), so a draw within the
    // new cap still extends the window past the previous one.
    fake.queue_history(Err(quota_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 1_000).await;
    let PollOutcome::BackedOff {
        backoff_until_ms: until2,
        delay_ms: delay2,
    } = outcome
    else {
        panic!("expected BackedOff, got {outcome:?}");
    };
    assert!(
        delay2 <= 2_000,
        "second-attempt cap is base * 2^1 = 2000ms, got {delay2}"
    );
    assert_eq!(
        until2,
        NOW + 1_000 + i64::try_from(delay2).expect("delay fits")
    );
    assert!(until2 > backoff_until_ms);
    assert_eq!(fake.history_call_count(), 2);

    // A successful batch clears the backoff and restores up-to-date health.
    let mut recovery = history_record("h2");
    recovery
        .messages_added
        .push(added(inline_msg("m2", "t1", "two")));
    fake.queue_history(page(vec![recovery], "h2"));
    let outcome = tick_backed(&fake, &mut db, until2).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    let state = read_state(&db.conn);
    assert_eq!(state.backoff_until_ms, None);
    assert_eq!(
        sync_health(state.backoff_until_ms, until2),
        SyncHealth::UpToDate
    );
    assert_eq!(SyncHealth::UpToDate.as_str(), "up-to-date");
    assert_eq!(account_status(&db.conn), AccountStatus::UpToDate);
    assert_eq!(fake.get_message_call_count(), 0);
}

#[test]
fn sync_error_api_display_includes_params_sorted_after_code() {
    assert_eq!(
        SyncError::Api(parse_failed_error()).to_string(),
        "gmail api error: parse_failed reason=Bad Request status=400"
    );
}

#[tokio::test]
async fn persistent_parse_failed_backs_off_and_escalates_to_resync() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    let PollOutcome::BackedOff {
        backoff_until_ms,
        delay_ms,
    } = outcome
    else {
        panic!("expected BackedOff for persistent error, got {outcome:?}");
    };
    assert_eq!(delay_ms, 1_000);
    assert_eq!(backoff_until_ms, NOW + 1_000);
    assert_eq!(read_state(&db.conn).backoff_until_ms, Some(NOW + 1_000));
    assert_eq!(persisted_attempts(&db.conn), 1);

    // Inside the backoff window no API call is made.
    let outcome = tick_backed(&fake, &mut db, NOW + 500).await;
    assert_eq!(
        outcome,
        PollOutcome::BackingOff {
            until_ms: NOW + 1_000
        }
    );
    assert_eq!(fake.history_call_count(), 1);

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 1_000).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_attempts(&db.conn), 2);

    // The threshold escalates instead of backing off forever (#79).
    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 2_000).await;
    assert_eq!(outcome, PollOutcome::ResyncRequested);
    assert_eq!(fake.history_call_count(), 3);
    assert_eq!(count_messages(&db.conn), 0);
    assert_eq!(count_threads(&db.conn), 0);
    assert_eq!(count_labels(&db.conn), 0);
    assert_eq!(read_history_id(&db.conn), None);
    let state = read_state(&db.conn);
    assert_eq!(state.backoff_until_ms, None);
    assert_eq!(state.next_poll_at_ms, None);
}

#[tokio::test]
async fn successful_poll_resets_persistent_failure_attempts() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_attempts(&db.conn), 1);

    fake.queue_history(page(vec![], "h2"));
    let outcome = tick_backed(&fake, &mut db, NOW + 1_000).await;
    assert!(matches!(outcome, PollOutcome::UpToDate));
    assert_eq!(
        persisted_attempts(&db.conn),
        0,
        "success resets the attempt counter"
    );

    // Two more failures must not escalate: the counter started over.
    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 60_000).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_attempts(&db.conn), 1);
    assert_eq!(persisted_persistent_attempts(&db.conn), 1);

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 120_000).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(
        persisted_persistent_attempts(&db.conn),
        2,
        "below the escalation threshold"
    );
}

#[tokio::test]
async fn invalid_grant_surfaces_immediately_without_backoff() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(invalid_grant_error()));
    let mut rng = FixedRng(1_000);
    let mut poller = SyncPoller::new(&fake, &mut db.conn, ACCOUNT_ID)
        .with_backoff(Duration::from_millis(1_000), Duration::from_millis(60_000))
        .with_rng(&mut rng);
    match poller.tick(NOW).await {
        Ok(outcome) => panic!("invalid_grant must surface as Err, got {outcome:?}"),
        Err(SyncError::Api(api_error)) => {
            assert_eq!(api_error.code(), ApiErrorCode::InvalidGrant);
        }
        Err(other) => panic!("expected SyncError::Api(InvalidGrant), got {other:?}"),
    }
    assert_eq!(
        read_state(&db.conn).backoff_until_ms,
        None,
        "invalid_grant must not back off"
    );
    assert_eq!(
        persisted_attempts(&db.conn),
        0,
        "invalid_grant must not consume attempts"
    );
}

#[tokio::test]
async fn transient_failures_do_not_count_toward_resync_escalation() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(quota_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));

    fake.queue_history(Err(quota_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 1_000).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_attempts(&db.conn), 2);
    assert_eq!(persisted_persistent_attempts(&db.conn), 0);

    // Two transient failures plus one persistent one must not escalate:
    // only persistent attempts count toward the threshold.
    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 3_000).await;
    assert!(
        matches!(outcome, PollOutcome::BackedOff { .. }),
        "3 total but 1 persistent: no escalation"
    );
    assert_eq!(persisted_attempts(&db.conn), 3);
    assert_eq!(persisted_persistent_attempts(&db.conn), 1);

    // Persistent failures then escalate on their own threshold (3).
    fake.queue_history(Err(parse_failed_error()));
    let until = read_state(&db.conn)
        .backoff_until_ms
        .expect("backoff persisted");
    let outcome = tick_backed(&fake, &mut db, until).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_persistent_attempts(&db.conn), 2);

    let until = read_state(&db.conn)
        .backoff_until_ms
        .expect("backoff persisted");
    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, until).await;
    assert_eq!(outcome, PollOutcome::ResyncRequested);
    assert_eq!(
        persisted_persistent_attempts(&db.conn),
        0,
        "resync wipes the progress row"
    );
}

#[tokio::test]
async fn check_now_runs_off_schedule_and_bypasses_backoff() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;
    seed_message(&mut db, &fake, vec![inline_msg("m1", "t1", "one")], "h1b").await;

    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000))
        .expect("set schedule");
    SyncStateRepo::set_backoff_until(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000))
        .expect("set backoff");

    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(inline_msg("m2", "t1", "two")));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = check_now(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    // The seed_message batch already consumed one history call.
    assert_eq!(fake.history_call_count(), 2);
    assert_eq!(count_messages(&db.conn), 2);
    let state = read_state(&db.conn);
    assert_eq!(
        state.backoff_until_ms, None,
        "success clears the backoff window"
    );
    assert_eq!(
        state.next_poll_at_ms,
        Some(NOW + POLL_INTERVAL_MS),
        "success resumes the schedule"
    );

    // A scheduled tick inside the (re-armed) window is still skipped.
    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000))
        .expect("set schedule");
    SyncStateRepo::set_backoff_until(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000))
        .expect("set backoff");
    fake.queue_history(page(vec![], "h3"));
    let outcome = tick(&fake, &mut db, NOW + 60_000).await;
    assert_eq!(
        outcome,
        PollOutcome::BackingOff {
            until_ms: NOW + 3_600_000
        }
    );
    assert_eq!(fake.history_call_count(), 2);

    // Check-now runs again despite the window.
    let outcome = check_now(&fake, &mut db, NOW + 60_000).await;
    assert_eq!(outcome, PollOutcome::UpToDate);
    assert_eq!(fake.history_call_count(), 3);
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h3"));
}

#[tokio::test]
async fn poll_lifecycle_outcomes_are_logged() {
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
    // A global default keeps callsite interest resolution alive for
    // concurrent tests on other threads; the thread-local default captures
    // this thread's events only.
    let global_sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(LogFactory(SharedLog::default()))
        .finish();
    let _ = tracing::subscriber::set_global_default(global_sub);
    let guard = set_default(subscriber);

    // No history cursor yet: the poll must defer to the initial sync.
    let mut db = setup();
    let fake = FakeGmailApi::new();
    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::NeedsInitialSync));

    // Empty history batch: healthy, nothing to apply.
    fake.with_profile("history-42", 0);
    seed_initial(&mut db, &fake).await;
    fake.queue_history(page(vec![], "history-43"));
    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::UpToDate));

    // Next tick lands inside the schedule window.
    let outcome = tick(&fake, &mut db, NOW + 29_999).await;
    assert!(matches!(outcome, PollOutcome::NotDue { .. }));

    // Persisted backoff window is still active.
    SyncStateRepo::set_backoff_until(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000))
        .expect("set backoff window");
    let outcome = tick(&fake, &mut db, NOW + 60_000).await;
    assert!(matches!(outcome, PollOutcome::BackingOff { .. }));

    drop(guard);
    let captured = String::from_utf8(log.0.lock().unwrap().clone()).expect("utf8 log");
    for (marker, field) in [
        ("initial sync required", "reason=\"missing-history-cursor\""),
        (
            "incremental poll found no new changes",
            "history_id=history-43",
        ),
        ("not due yet", "next_poll_at_ms="),
        ("backoff window active", "backoff_until_ms="),
    ] {
        let line = captured
            .lines()
            .find(|line| line.contains(marker))
            .unwrap_or_else(|| panic!("missing log line for '{marker}', captured: {captured}"));
        assert!(
            line.contains(field),
            "log line for '{marker}' must include {field}: {line}"
        );
    }
}

#[tokio::test]
async fn poll_interval_respects_60s_bound() {
    assert_eq!(POLL_INTERVAL_MS, 30_000);
    const { assert!(POLL_INTERVAL_MS <= MAX_POLL_INTERVAL_MS) };
    const { assert!(MAX_POLL_INTERVAL_MS <= 60_000) };

    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(page(vec![], "h2"));
    let outcome = tick(&fake, &mut db, NOW).await;
    assert_eq!(outcome, PollOutcome::UpToDate);
    assert_eq!(
        read_history_id(&db.conn).as_deref(),
        Some("h2"),
        "cursor advances even on empty batches"
    );
    assert_eq!(read_state(&db.conn).next_poll_at_ms, Some(NOW + 30_000));

    let outcome = tick(&fake, &mut db, NOW + 29_999).await;
    assert_eq!(
        outcome,
        PollOutcome::NotDue {
            next_poll_at_ms: NOW + 30_000
        }
    );
    assert_eq!(fake.history_call_count(), 1);

    let outcome = tick(&fake, &mut db, NOW + 30_000).await;
    assert_eq!(outcome, PollOutcome::UpToDate);
    assert_eq!(fake.history_call_count(), 2);

    // An interval above the G3 bound is clamped, never stretched past 60s.
    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, None).expect("reset schedule");
    tick_clamped(&fake, &mut db, NOW + 120_000, 120_000).await;
    assert_eq!(
        read_state(&db.conn).next_poll_at_ms,
        Some(NOW + 120_000 + 60_000)
    );
}

#[tokio::test]
async fn payload_less_history_message_is_fetched_in_full() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    // History entries may omit the payload; the full message must come from
    // get_message before it is stored.
    let full = Message {
        id: "m9".to_owned(),
        thread_id: "t9".to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: Some(text_part(
            vec![header("Subject", "Fetched in full")],
            "text/plain",
            "body",
        )),
    };
    fake.with_message(full.clone());

    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(payload_less_msg("m9", "t9")));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(fake.get_message_call_count(), 1);
    assert_eq!(count_messages(&db.conn), 1);
    assert_eq!(
        count_threads(&db.conn),
        1,
        "history-created threads get a synthetic record"
    );
    assert_eq!(
        db.conn
            .query_row(
                "SELECT subject FROM threads WHERE account_id = ?1 AND provider_thread_id = 't9'",
                params![ACCOUNT_ID],
                |row| row.get::<_, String>(0),
            )
            .expect("thread row"),
        "Fetched in full"
    );
}

#[tokio::test]
async fn undated_synthetic_threads_get_unique_negative_sync_orders() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    let undated = |id: &str, thread_id: &str| Message {
        id: (*id).to_owned(),
        thread_id: (*thread_id).to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: None,
        payload: Some(text_part(
            vec![header("Subject", "No date")],
            "text/plain",
            "body",
        )),
    };
    let mut record = history_record("h2");
    record.messages_added.push(added(undated("m9", "t9")));
    record.messages_added.push(added(undated("m10", "t10")));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    // Both synthetic threads are undated. They must receive unique negative
    // orders (never colliding with the phase-B fallback numbering, which
    // starts at 0) so the list cursor pages deterministically among undated
    // rows. Batch grouping uses a HashMap, so which thread draws which
    // negative order is not deterministic; assert the set instead.
    let mut stmt = db
        .conn
        .prepare(
            "SELECT provider_thread_id, sync_order FROM threads
             WHERE account_id = ?1",
        )
        .expect("prepare");
    let by_thread: std::collections::HashMap<String, i64> = stmt
        .query_map(params![ACCOUNT_ID], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query sync orders")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(by_thread.get("t1").copied(), Some(0));
    let mut synthetic: Vec<i64> = ["t9", "t10"]
        .iter()
        .filter_map(|thread_id| by_thread.get(*thread_id).copied())
        .collect();
    synthetic.sort();
    assert_eq!(
        synthetic,
        vec![-2, -1],
        "undated synthetic threads must get unique negative sync orders"
    );
}

#[tokio::test]
async fn synthetic_threads_across_two_batches_keep_unique_orders() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    let undated = |id: &str, thread_id: &str| Message {
        id: (*id).to_owned(),
        thread_id: (*thread_id).to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: None,
        payload: Some(text_part(
            vec![header("Subject", "No date")],
            "text/plain",
            "body",
        )),
    };

    let mut record1 = history_record("h2");
    record1.messages_added.push(added(undated("m9", "t9")));
    fake.queue_history(page(vec![record1], "h2"));
    assert!(matches!(
        tick(&fake, &mut db, NOW).await,
        PollOutcome::Applied { .. }
    ));

    // Batch 2 mixes a dated synthetic thread, a message for the existing
    // synthetic t9, and a second new synthetic t11. HashMap order is
    // arbitrary, but t9 already owns -1, so t10 and t11 must land on -2
    // and -3 in either order and t9 must keep its order.
    let mut record2 = history_record("h3");
    record2.messages_added.push(added(dated_msg(
        "m10",
        "t10",
        "Dated",
        "snippet ten",
        "1700000003000",
        "body ten",
    )));
    record2.messages_added.push(added(undated("m11", "t9")));
    record2.messages_added.push(added(undated("m12", "t11")));
    fake.queue_history(page(vec![record2], "h3"));
    assert!(matches!(
        tick(&fake, &mut db, NOW + 60_000).await,
        PollOutcome::Applied { .. }
    ));

    let mut stmt = db
        .conn
        .prepare(
            "SELECT provider_thread_id, latest_date_ms, sync_order FROM threads
             WHERE account_id = ?1",
        )
        .expect("prepare");
    let by_thread: HashMap<String, (i64, i64)> = stmt
        .query_map(params![ACCOUNT_ID], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
            ))
        })
        .expect("query threads")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(by_thread.get("t1").copied(), Some((1700000000000, 0)));
    assert_eq!(
        by_thread.get("t9").copied(),
        Some((0, -1)),
        "the undated synthetic thread must keep its order across batches"
    );
    assert_eq!(
        by_thread.get("t10").expect("t10 row").0,
        1700000003000,
        "a dated synthetic thread must keep its date"
    );
    assert_eq!(by_thread.get("t11").expect("t11 row").0, 0);
    let mut new_synth_orders: Vec<i64> = ["t10", "t11"]
        .iter()
        .map(|id| by_thread.get(*id).expect("synthetic row").1)
        .collect();
    new_synth_orders.sort_unstable();
    assert_eq!(
        new_synth_orders,
        vec![-3, -2],
        "two new synthetics in one batch must get distinct negative orders that never collide with phase B's 0..n-1 numbering"
    );

    // The unique (date, order) keys must page without skipping rows.
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let items =
            ThreadRepo::list_items(&db.conn, ACCOUNT_ID, None, 1, cursor.as_ref()).expect("page");
        if items.is_empty() {
            break;
        }
        let last = items.last().expect("non-empty page");
        seen.push(last.provider_thread_id.clone());
        cursor = Some(PageCursor {
            latest_date_ms: last.latest_date_ms,
            sync_order: last.sync_order,
        });
    }
    // t11 holds the lower of the two new negative orders, so it pages ahead
    // of t9 within the undated group.
    assert_eq!(
        seen,
        vec!["t10", "t1", "t11", "t9"],
        "date DESC, then order ASC"
    );
}

#[tokio::test]
async fn payload_less_replay_over_stored_message_keeps_raw() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    let msg = make_msg(
        "m1",
        "t1",
        text_part(vec![header("Subject", "Hi")], "text/plain", "body"),
    );
    seed_message(&mut db, &fake, vec![msg], "h2").await;
    let (raw_before, state_before, parse_before) = read_raw(&db.conn, "m1");
    assert_eq!(state_before, "stored");

    // The history batch replays m1 without a payload and the replay fetch
    // also comes back payload-less; the stored row must survive untouched.
    let mut record = history_record("h3");
    record
        .messages_added
        .push(added(payload_less_msg("m1", "t1")));
    fake.queue_history(page(vec![record], "h3"));
    fake.queue_get_message(Ok(payload_less_msg("m1", "t1")));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let (raw_after, state_after, parse_after) = read_raw(&db.conn, "m1");
    assert_eq!(raw_after, raw_before, "replay must not wipe the cached raw");
    assert_eq!(
        state_after, "stored",
        "a payload-less replay must not downgrade to no_body"
    );
    assert_eq!(parse_after, parse_before);
}

#[tokio::test]
async fn malformed_replay_over_stored_message_keeps_raw() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    let msg = make_msg(
        "m1",
        "t1",
        text_part(vec![header("Subject", "Hi")], "text/plain", "body"),
    );
    seed_message(&mut db, &fake, vec![msg], "h2").await;

    // The replay fetch returns malformed data; the batch must still commit
    // and the stored raw body must survive.
    let mut record = history_record("h3");
    record
        .messages_added
        .push(added(payload_less_msg("m1", "t1")));
    fake.queue_history(page(vec![record], "h3"));
    fake.queue_get_message(Ok(make_msg("m1", "t1", malformed_part("@@@not-base64@@@"))));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let (raw_after, state_after, parse_after) = read_raw(&db.conn, "m1");
    assert!(
        raw_after.is_some(),
        "malformed replay data must not wipe the cached raw"
    );
    assert_eq!(state_after, "stored");
    assert_eq!(
        parse_after, "parsed",
        "malformed replay data must not mark a stored message failed"
    );
}

#[tokio::test]
async fn check_now_all_sweeps_every_account() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);

    let entries = check_now_all(&mut db.conn, &[("acct-1", &fake)], NOW).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].account_id, ACCOUNT_ID);
    assert!(
        entries[0].outcome.is_ok(),
        "unseeded account reports needs-initial-sync, not an error"
    );
    assert_eq!(
        entries[0].outcome.as_ref().expect("ok outcome"),
        &PollOutcome::NeedsInitialSync
    );
    assert_eq!(
        fake.history_call_count(),
        0,
        "needs-initial-sync makes no history call"
    );
}

// ---------------------------------------------------------------------------
// Message body storage (relocated from the initial sync suite: bodies now
// arrive only through incremental history batches, ADR 0009)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn history_batch_stores_raw_mime_and_inline_part_bodies() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    let headers = vec![
        header("Subject", "Hello there"),
        header("From", "alice@example.com"),
    ];
    let msg = make_msg("m1", "t1", text_part(headers, "text/plain", "Hello world"));
    let mut record = history_record("h2");
    record.messages_added.push(added(msg));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let (raw, raw_state, parse_status) = read_raw(&db.conn, "m1");
    assert_eq!(raw_state, "stored");
    assert_eq!(parse_status, "parsed");
    let raw_str = String::from_utf8(raw.expect("raw mime present")).expect("utf8");
    assert!(
        raw_str.contains("Hello world"),
        "raw must contain decoded inline body: {raw_str}"
    );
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
async fn history_batch_stores_attachments_metadata_only() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    let root = MessagePart {
        part_id: None,
        mime_type: Some("multipart/mixed".to_owned()),
        filename: None,
        headers: vec![
            header("Subject", "Attachment test"),
            header("From", "alice@example.com"),
        ],
        body: None,
        parts: vec![
            text_part(vec![], "text/plain", "inline text"),
            attachment_part("application/pdf", "doc.pdf", "att-1"),
        ],
    };
    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(make_msg("m1", "t1", root)));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 2);

    let attachment = parts.iter().find(|p| p.3).expect("attachment part present");
    assert_eq!(attachment.1, "application/pdf");
    assert_eq!(
        attachment.2, "",
        "attachment body must be empty (metadata only)"
    );
    assert_eq!(attachment.4.as_deref(), Some("doc.pdf"));

    let inline = parts.iter().find(|p| !p.3).expect("inline part present");
    assert_eq!(inline.2, "inline text");
    assert_eq!(inline.4.as_deref(), None);

    let (raw, _, _) = read_raw(&db.conn, "m1");
    let raw_str = String::from_utf8(raw.expect("raw mime present")).expect("utf8");
    assert!(
        raw_str.contains("doc.pdf"),
        "attachment filename must appear in raw MIME"
    );
}

#[tokio::test]
async fn malformed_message_does_not_abort_batch() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    // t1 holds a valid message (m1) and a malformed one (m2); t2 holds a valid m3.
    let m2 = make_msg("m2", "t1", malformed_part("@@@not-base64@@@"));
    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(inline_msg("m1", "t1", "valid body")));
    record.messages_added.push(added(m2));
    record
        .messages_added
        .push(added(inline_msg("m3", "t2", "other body")));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(
        matches!(outcome, PollOutcome::Applied { .. }),
        "the batch must commit despite one malformed message, got {outcome:?}"
    );

    // m1 and m3 store bodies; m2 persists without aborting the batch and
    // carries the no_body terminal marker so lazy fetch never refetches it.
    assert_eq!(count_messages(&db.conn), 3);
    assert_eq!(count_message_by_provider_id(&db.conn, "m1"), 1);
    assert_eq!(
        count_message_by_provider_id(&db.conn, "m2"),
        1,
        "malformed message must be persisted as no_body"
    );
    let (_, m2_raw_state, m2_parse_status) = read_raw(&db.conn, "m2");
    assert_eq!(m2_raw_state, "no_body");
    assert_eq!(m2_parse_status, "failed");
    assert_eq!(
        count_message_by_provider_id(&db.conn, "m3"),
        1,
        "later messages must still be processed"
    );
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h2"));
}

#[tokio::test]
async fn thread_metadata_filled_from_added_messages() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1)
        .with_thread(thread_with("t1", vec![]));
    seed_initial(&mut db, &fake).await;

    // Metadata-only initial sync leaves t1 without subject/snippet; the first
    // history batch carrying real messages must fill them in.
    let first = {
        let mut m = make_msg("m1", "t1", text_part(vec![], "text/plain", "first body"));
        m.snippet = Some(String::new());
        m
    };
    let second = {
        let mut m = make_msg(
            "m2",
            "t1",
            text_part(
                vec![header("Subject", "Thread subject")],
                "text/plain",
                "second body",
            ),
        );
        m.snippet = Some("second snippet".to_owned());
        m.internal_date = Some("1700000009000".to_owned());
        m
    };
    let mut record = history_record("h2");
    record.messages_added.push(added(first));
    record.messages_added.push(added(second));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let (subject, snippet, latest_date_ms) = thread_metadata(&db.conn, "t1");
    assert_eq!(
        subject, "Thread subject",
        "subject must come from the added messages, not an empty index row"
    );
    assert_eq!(
        snippet, "second snippet",
        "snippet must skip empty snippets of earlier messages"
    );
    assert_eq!(latest_date_ms, 1700000009000);
}

#[tokio::test]
async fn inline_cid_image_is_decoded_not_treated_as_attachment() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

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
    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(make_msg("m1", "t1", root)));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    let (part_order, mime, body, is_attachment, file_name) = &parts[0];
    assert_eq!(*part_order, 0);
    assert_eq!(mime, "image/png");
    assert!(
        !*is_attachment,
        "inline CID part must not be classified as an attachment"
    );
    assert_eq!(file_name.as_deref(), None);
    // Non-UTF-8 inline binary is kept losslessly as base64.
    assert_eq!(body, &STANDARD.encode(image_bytes));
}

#[tokio::test]
async fn text_part_uses_declared_charset() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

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
    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(make_msg("m1", "t1", part)));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    assert_eq!(
        parts[0].2, "café",
        "body must be decoded with the declared charset"
    );
}

#[tokio::test]
async fn invalid_utf8_text_part_is_skipped_without_lossy_mangling() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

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
    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(make_msg("m1", "t1", part)));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(
        matches!(outcome, PollOutcome::Applied { .. }),
        "got {outcome:?}"
    );
    assert_eq!(count_message_by_provider_id(&db.conn, "m1"), 1);
    let (raw, raw_state, parse_status) = read_raw(&db.conn, "m1");
    assert_eq!(
        raw, None,
        "invalid UTF-8 must not be stored with lossy replacements"
    );
    assert_eq!(raw_state, "no_body");
    assert_eq!(parse_status, "failed");
}

#[tokio::test]
async fn base64_inline_body_tolerates_whitespace() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);
    seed_initial(&mut db, &fake).await;

    let encoded = STANDARD.encode("hello world");
    let wrapped: String = encoded
        .as_bytes()
        .chunks(4)
        .map(|chunk| {
            std::str::from_utf8(chunk)
                .expect("base64 is ascii")
                .to_owned()
        })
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
    let mut record = history_record("h2");
    record
        .messages_added
        .push(added(make_msg("m1", "t1", part)));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));

    let parts = parts_for(&db.conn, "m1");
    assert_eq!(parts.len(), 1);
    assert_eq!(
        parts[0].2, "hello world",
        "base64 line breaks must be tolerated"
    );
}

#[tokio::test]
async fn payload_less_message_retries_quota_error_before_storing() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h0", 0);
    let history_id = seed_initial(&mut db, &fake).await;

    let full = Message {
        id: "m1".to_owned(),
        thread_id: "t1".to_owned(),
        snippet: Some("snippet".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: Some(text_part(vec![], "text/plain", "hello")),
    };
    let mut record = history_record(&history_id);
    record
        .messages_added
        .push(added(payload_less_msg("m1", "t1")));
    fake.queue_history(page(vec![record], &history_id));
    fake.queue_get_message(Err(retryable_quota_error()));
    fake.queue_get_message(Ok(full));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(
        matches!(outcome, PollOutcome::Applied { .. }),
        "got {outcome:?}"
    );
    assert_eq!(fake.get_message_call_count(), 2);
    assert!(
        read_raw(&db.conn, "m1").0.is_some(),
        "body persisted after retry"
    );
}

#[tokio::test]
async fn persistent_quota_error_in_get_message_backs_off_after_retries() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h0", 0);
    let history_id = seed_initial(&mut db, &fake).await;

    let mut record = history_record(&history_id);
    record
        .messages_added
        .push(added(payload_less_msg("m1", "t1")));
    fake.queue_history(page(vec![record], &history_id));
    for _ in 0..5 {
        fake.queue_get_message(Err(retryable_quota_error()));
    }

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(
        matches!(outcome, PollOutcome::BackedOff { .. }),
        "got {outcome:?}"
    );
    assert_eq!(fake.get_message_call_count(), 5);
}
