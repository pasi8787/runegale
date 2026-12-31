//! Integration tests for lazy body fetch (ADR 0009 step 3, #77).
//!
//! A scripted fake [`GmailApi`] drives `threads.get(full)`; a temporary
//! SQLite database verifies cache-first behavior, single-fetch persistence,
//! and quota-exhaustion error surfacing.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryPage, Label, Message, MessageBodyData, MessageFormat, MessageHeader,
    MessagePage, MessagePart, Profile, Thread, ThreadPage,
};
use runegale_gmail::retry::QuotaRetryPolicy;
use runegale_store::{
    open_db, AccountRepo, MessageRecord, MessageRepo, ParseStatus, RawState, ThreadRecord,
    ThreadRepo,
};
use runegale_sync::{LazyBodyFetch, LazyFetchOutcome, SyncError};

const ACCOUNT_ID: &str = "acct-1";
const THREAD_ID: &str = "thr-1";

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    threads: HashMap<String, Thread>,
    thread_script: VecDeque<Result<Thread, ApiError>>,
    get_thread_calls: Vec<String>,
    get_thread_formats: Vec<MessageFormat>,
}

#[derive(Default)]
struct FakeGmailApi {
    state: Mutex<FakeState>,
}

impl FakeGmailApi {
    fn with_thread(&self, thread: Thread) -> &Self {
        let id = thread.id.clone();
        self.state.lock().unwrap().threads.insert(id, thread);
        self
    }

    fn queue_thread(&self, result: Result<Thread, ApiError>) -> &Self {
        self.state.lock().unwrap().thread_script.push_back(result);
        self
    }

    fn get_thread_call_count(&self) -> usize {
        self.state.lock().unwrap().get_thread_calls.len()
    }

    fn get_thread_formats(&self) -> Vec<MessageFormat> {
        self.state.lock().unwrap().get_thread_formats.clone()
    }
}

impl GmailApi for FakeGmailApi {
    async fn profile(&self) -> Result<Profile, ApiError> {
        unimplemented!("lazy fetch never calls profile")
    }

    async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
        unimplemented!("lazy fetch never calls list_labels")
    }

    async fn list_threads(
        &self,
        _query: &str,
        _page_token: Option<&str>,
        _page_size: u32,
    ) -> Result<ThreadPage, ApiError> {
        unimplemented!("lazy fetch never calls list_threads")
    }

    async fn get_thread(&self, id: &str, format: MessageFormat) -> Result<Thread, ApiError> {
        let mut st = self.state.lock().unwrap();
        st.get_thread_calls.push((*id).to_owned());
        st.get_thread_formats.push(format);
        if let Some(result) = st.thread_script.pop_front() {
            return result;
        }
        st.threads.get(id).cloned().ok_or_else(network_error)
    }

    async fn list_messages(
        &self,
        _query: &str,
        _page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        unimplemented!("lazy fetch never calls list_messages")
    }

    async fn get_message(&self, _id: &str, _format: MessageFormat) -> Result<Message, ApiError> {
        unimplemented!("lazy fetch never calls get_message")
    }

    async fn list_history(
        &self,
        _start_history_id: &str,
        _page_token: Option<&str>,
    ) -> Result<HistoryPage, ApiError> {
        unimplemented!("lazy fetch never calls list_history")
    }
}

fn network_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("retryable".to_owned(), "true".to_owned());
    ApiError::new(ApiErrorCode::Network, params_map)
}

fn retryable_quota_error() -> ApiError {
    let mut params_map = BTreeMap::new();
    params_map.insert("retryable".to_owned(), "true".to_owned());
    params_map.insert("status".to_owned(), "429".to_owned());
    ApiError::new(ApiErrorCode::Quota, params_map)
}

// Zero delays keep the quota-exhaustion path instant without a fake sleeper.
fn fast_policy(max_attempts: u32) -> QuotaRetryPolicy {
    QuotaRetryPolicy {
        max_attempts,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        retry_after_cap: Duration::ZERO,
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

fn payload_msg(id: &str, subject: &str, text: &str) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*THREAD_ID).to_owned(),
        snippet: Some((*text).to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: Some(text_part(
            vec![header("Subject", subject)],
            "text/plain",
            text,
        )),
    }
}

fn thread_with(id: &str, messages: Vec<Message>) -> Thread {
    Thread {
        id: (*id).to_owned(),
        history_id: None,
        messages,
    }
}

fn malformed_msg(id: &str) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*THREAD_ID).to_owned(),
        snippet: Some("broken".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: Some(MessagePart {
            part_id: None,
            mime_type: Some("text/plain".to_owned()),
            filename: None,
            headers: vec![header("Subject", "Broken")],
            body: Some(MessageBodyData {
                attachment_id: None,
                size: Some(3),
                data: Some("@@@not-base64@@@".to_owned()),
            }),
            parts: vec![],
        }),
    }
}

fn payload_less_msg(id: &str) -> Message {
    Message {
        id: (*id).to_owned(),
        thread_id: (*THREAD_ID).to_owned(),
        snippet: Some("no payload".to_owned()),
        history_id: None,
        label_ids: vec![],
        internal_date: Some("1700000000000".to_owned()),
        payload: None,
    }
}

fn seed_thread(conn: &Connection) {
    ThreadRepo::upsert(
        conn,
        &ThreadRecord {
            id: format!("{ACCOUNT_ID}:{THREAD_ID}"),
            account_id: ACCOUNT_ID.to_owned(),
            provider_thread_id: THREAD_ID.to_owned(),
            subject: "Thread".to_owned(),
            snippet: "snippet".to_owned(),
            latest_date_ms: 1_700_000_000_000,
            sync_order: 0,
        },
    )
    .expect("seed thread");
}

fn seed_cached_message(conn: &Connection, provider_message_id: &str, raw_state: RawState) {
    MessageRepo::upsert(
        conn,
        &MessageRecord {
            account_id: ACCOUNT_ID.to_owned(),
            thread_id: format!("{ACCOUNT_ID}:{THREAD_ID}"),
            provider_message_id: (*provider_message_id).to_owned(),
            subject: "Seeded".to_owned(),
            senders: vec![],
            date_ms: 1_700_000_000_000,
            snippet: "snippet".to_owned(),
            raw: match raw_state {
                RawState::Stored => Some(b"cached body".to_vec()),
                RawState::Absent | RawState::NoBody => None,
            },
            raw_state,
            parse_status: ParseStatus::Pending,
        },
    )
    .expect("seed message");
}

fn raw_state(conn: &Connection, provider_message_id: &str) -> String {
    conn.query_row(
        "SELECT raw_state FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
        rusqlite::params![ACCOUNT_ID, provider_message_id],
        |row| row.get(0),
    )
    .expect("raw state row")
}

fn body_of(conn: &Connection, provider_message_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT mp.body FROM message_parts mp
         JOIN messages m ON mp.message_id = m.id
         WHERE m.account_id = ?1 AND m.provider_message_id = ?2",
        rusqlite::params![ACCOUNT_ID, provider_message_id],
        |row| row.get(0),
    )
    .ok()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fully_cached_thread_costs_zero_network_calls() {
    let mut db = setup();
    seed_thread(&db.conn);
    seed_cached_message(&db.conn, "msg-1", RawState::Stored);
    seed_cached_message(&db.conn, "msg-2", RawState::Stored);
    let fake = FakeGmailApi::default();

    let outcome = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;

    assert_eq!(
        outcome.expect("cached outcome"),
        LazyFetchOutcome::Cached { messages: 2 }
    );
    assert_eq!(fake.get_thread_call_count(), 0);
}

#[tokio::test]
async fn uncached_thread_fetches_once_and_persists_bodies() {
    let mut db = setup();
    seed_thread(&db.conn);
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(
        THREAD_ID,
        vec![
            payload_msg("msg-1", "First", "hello"),
            payload_msg("msg-2", "Second", "world"),
        ],
    ));

    let outcome = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;

    assert_eq!(
        outcome.expect("fetch outcome"),
        LazyFetchOutcome::Fetched { messages: 2 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
    // ADR 0009: the on-open fetch must request the full payload, never a
    // metadata-only variant.
    assert_eq!(fake.get_thread_formats(), vec![MessageFormat::Full]);
    assert_eq!(raw_state(&db.conn, "msg-1"), "stored");
    assert_eq!(raw_state(&db.conn, "msg-2"), "stored");
    assert_eq!(body_of(&db.conn, "msg-1").as_deref(), Some("hello"));
    assert_eq!(body_of(&db.conn, "msg-2").as_deref(), Some("world"));
}

#[tokio::test]
async fn second_open_is_a_cache_hit() {
    let mut db = setup();
    seed_thread(&db.conn);
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(
        THREAD_ID,
        vec![
            payload_msg("msg-1", "First", "hello"),
            payload_msg("msg-2", "Second", "world"),
        ],
    ));

    let first = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        first.expect("first open"),
        LazyFetchOutcome::Fetched { messages: 2 }
    );

    let second = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        second.expect("second open"),
        LazyFetchOutcome::Cached { messages: 2 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
}

#[tokio::test]
async fn partially_cached_thread_refetches_and_completes() {
    let mut db = setup();
    seed_thread(&db.conn);
    seed_cached_message(&db.conn, "msg-1", RawState::Stored);
    seed_cached_message(&db.conn, "msg-2", RawState::Absent);
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(
        THREAD_ID,
        vec![
            payload_msg("msg-1", "First", "hello"),
            payload_msg("msg-2", "Second", "world"),
        ],
    ));

    let outcome = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;

    assert_eq!(
        outcome.expect("fetch outcome"),
        LazyFetchOutcome::Fetched { messages: 2 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
    assert_eq!(raw_state(&db.conn, "msg-2"), "stored");

    let cached = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        cached.expect("cached outcome"),
        LazyFetchOutcome::Cached { messages: 2 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
}

#[tokio::test]
async fn quota_exhaustion_surfaces_the_api_error() {
    let mut db = setup();
    let fake = FakeGmailApi::default();
    for _ in 0..3 {
        fake.queue_thread(Err(retryable_quota_error()));
    }

    let outcome = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .with_policy(fast_policy(3))
        .ensure_thread_bodies(THREAD_ID)
        .await;

    match outcome {
        Err(SyncError::Api(error)) => assert_eq!(error.code(), ApiErrorCode::Quota),
        other => panic!("expected quota error, got {other:?}"),
    }
    assert_eq!(fake.get_thread_call_count(), 3);
}

#[tokio::test]
async fn malformed_only_thread_is_terminal_after_first_fetch() {
    let mut db = setup();
    seed_thread(&db.conn);
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(THREAD_ID, vec![malformed_msg("msg-bad")]));

    let first = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        first.expect("first open"),
        LazyFetchOutcome::Fetched { messages: 1 }
    );
    assert_eq!(raw_state(&db.conn, "msg-bad"), "no_body");

    let second = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        second.expect("second open"),
        LazyFetchOutcome::Cached { messages: 1 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
}

#[tokio::test]
async fn payload_less_message_is_terminal_after_first_fetch() {
    let mut db = setup();
    seed_thread(&db.conn);
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(THREAD_ID, vec![payload_less_msg("msg-empty")]));

    let first = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        first.expect("first open"),
        LazyFetchOutcome::Fetched { messages: 1 }
    );
    assert_eq!(raw_state(&db.conn, "msg-empty"), "no_body");

    let second = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        second.expect("second open"),
        LazyFetchOutcome::Cached { messages: 1 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
}

#[tokio::test]
async fn empty_thread_is_terminal_after_first_fetch() {
    let mut db = setup();
    seed_thread(&db.conn);
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(THREAD_ID, vec![]));

    let first = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        first.expect("first open"),
        LazyFetchOutcome::Fetched { messages: 0 }
    );

    let second = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;
    assert_eq!(
        second.expect("second open"),
        LazyFetchOutcome::Cached { messages: 0 }
    );
    assert_eq!(fake.get_thread_call_count(), 1);
}

#[tokio::test]
async fn empty_fetch_of_unindexed_thread_surfaces_store_error() {
    let mut db = setup();
    // No seed_thread: the thread has no indexed row to hold the marker.
    let fake = FakeGmailApi::default();
    fake.with_thread(thread_with(THREAD_ID, vec![]));

    let outcome = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .ensure_thread_bodies(THREAD_ID)
        .await;

    match outcome {
        Err(SyncError::Store(_)) => {}
        other => panic!("expected store error for unindexed thread, got {other:?}"),
    }
    assert_eq!(fake.get_thread_call_count(), 1);
    let markers: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?1 AND bodies_empty = 1",
            rusqlite::params![format!("{ACCOUNT_ID}:{THREAD_ID}")],
            |row| row.get(0),
        )
        .expect("count markers");
    assert_eq!(
        markers, 0,
        "no marker row may claim the unindexed thread is resolved"
    );
}

#[tokio::test]
async fn quota_error_then_success_retries_and_persists() {
    let mut db = setup();
    seed_thread(&db.conn);
    let fake = FakeGmailApi::default();
    fake.queue_thread(Err(retryable_quota_error()));
    fake.with_thread(thread_with(
        THREAD_ID,
        vec![payload_msg("msg-1", "First", "hello")],
    ));

    let outcome = LazyBodyFetch::new(&fake, &mut db.conn, ACCOUNT_ID)
        .with_policy(fast_policy(3))
        .ensure_thread_bodies(THREAD_ID)
        .await;

    assert_eq!(
        outcome.expect("retry outcome"),
        LazyFetchOutcome::Fetched { messages: 1 }
    );
    assert_eq!(fake.get_thread_call_count(), 2);
    assert_eq!(raw_state(&db.conn, "msg-1"), "stored");
}
