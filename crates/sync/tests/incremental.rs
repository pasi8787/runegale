//! Integration tests for incremental history sync (#61).
//!
//! A scripted fake [`GmailApi`] drives `users.history.list`; a temporary
//! SQLite database verifies batch commits, unread badges, deletes,
//! stale-history resync, backoff persistence, and check-now scheduling.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{params, Connection};

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryLabelDelta, HistoryMessageAdded, HistoryMessageDeleted, HistoryPage,
    HistoryRecord, Label, Message, MessageBodyData, MessageFormat, MessageHeader, MessagePage,
    MessagePart, Profile, Thread, ThreadPage,
};
use runegale_gmail::backoff::Rng;
use runegale_store::{AccountRepo, LabelRepo, SyncStateRepo, open_db};
use runegale_sync::{
    MAX_POLL_INTERVAL_MS, POLL_INTERVAL_MS, PollOutcome, ProgressEvent, ProgressSink, SyncError,
    SyncHealth, SyncPoller, check_now_all, sync_health, InitialSync,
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
        self.state.lock().unwrap().messages.insert(message.id.clone(), message);
        self
    }

    fn queue_history(&self, page: Result<HistoryPage, ApiError>) -> &Self {
        self.state.lock().unwrap().history_script.push_back(page);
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
        let st = self.state.lock().unwrap();
        let start = page_token
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0)
            .min(st.thread_ids.len());
        let end = start.saturating_add(page_size as usize).min(st.thread_ids.len());
        let ids: Vec<String> = st.thread_ids[start..end].to_vec();
        let threads: Vec<Thread> = ids
            .iter()
            .filter_map(|id| st.threads.get(id))
            .map(|t| Thread { messages: vec![], ..t.clone() })
            .collect();
        let next = if end < st.thread_ids.len() { Some(end.to_string()) } else { None };
        Ok(ThreadPage {
            threads,
            next_page_token: next,
            result_size_estimate: Some(st.thread_ids.len() as u64),
        })
    }

    async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
        self.state.lock().unwrap().threads.get(id).cloned().ok_or_else(network_error)
    }

    async fn list_messages(
        &self,
        _query: &str,
        _page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        Ok(MessagePage { messages: vec![], next_page_token: None, result_size_estimate: None })
    }

    async fn get_message(&self, id: &str, _format: MessageFormat) -> Result<Message, ApiError> {
        let mut st = self.state.lock().unwrap();
        st.get_message_calls.push((*id).to_owned());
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
        st.history_script
            .pop_front()
            .unwrap_or_else(|| Ok(HistoryPage { history: vec![], next_page_token: None, history_id: None }))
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
        payload: Some(text_part(vec![header("Subject", subject)], "text/plain", text)),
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
    Thread { id: (*id).to_owned(), history_id: None, messages }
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
    HistoryMessageDeleted { message_id: (*message_id).to_owned() }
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
    report.history_id.expect("initial sync records a history id")
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

fn read_state(conn: &Connection) -> runegale_store::SyncState {
    SyncStateRepo::get(conn, ACCOUNT_ID).expect("state query").expect("state row exists")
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
    serde_json::from_str::<Stored>(&read_state(conn).progress_json).expect("progress json").attempts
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
    AccountRepo::get(conn, ACCOUNT_ID).expect("account query").expect("account row").status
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
    let mut poller = SyncPoller::new(fake, &mut db.conn, ACCOUNT_ID)
        .with_poll_interval(interval_ms);
    poller.tick(now).await.expect("tick with clamped interval")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn history_batch_and_new_history_id_commit_together() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    assert_eq!(seed_initial(&mut db, &fake).await, "h1");

    // Page 1 carries a batch but page 2 fails: the poll must commit nothing,
    // so a crash here replays at most the last batch.
    let mut record = history_record("h2a");
    record.messages_added.push(added(inline_msg("m2", "t1", "two")));
    let page_one = HistoryPage {
        history: vec![record],
        next_page_token: Some("p2".to_owned()),
        history_id: Some("h2a".to_owned()),
    };
    fake.queue_history(Ok(page_one)).queue_history(Err(network_error()));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(count_messages(&db.conn), 1, "failed fetch must not apply page 1");
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h1"));

    // After the backoff window, a clean retry commits batch + cursor together.
    let until = read_state(&db.conn).backoff_until_ms.expect("backoff persisted");
    let mut retry = history_record("h2");
    retry.messages_added.push(added(inline_msg("m2", "t1", "two")));
    fake.queue_history(page(vec![retry], "h2"));

    let outcome = tick(&fake, &mut db, until).await;
    let PollOutcome::Applied { history_id, records_applied } = outcome else {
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
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;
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
    removed_record.labels_removed.push(label_delta(UNREAD, &["m1"]));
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

    let mut unread_record = history_record("h2");
    unread_record.labels_added.push(label_delta(UNREAD, &["m1"]));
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
    assert_eq!(count_parts(&db.conn), 1, "message parts are removed with the message");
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
            .query_row("SELECT COUNT(*) FROM message_labels", [], |row| row.get::<_, i64>(0))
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
        vec![dated_msg("m1", "t1", "First", "first snippet", "1700000000000", "one")],
    ));
    seed_initial(&mut db, &fake).await;
    assert_eq!(
        thread_metadata(&db.conn, "t1"),
        ("First".to_owned(), "first snippet".to_owned(), 1_700_000_000_000)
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
        ("Second".to_owned(), "second snippet".to_owned(), 1_700_000_009_000),
        "added messages must refresh thread subject/snippet/latest_date_ms"
    );

    // A batch carrying an older message must not regress latest_date_ms.
    let mut stale_batch = history_record("h3");
    stale_batch
        .messages_added
        .push(added(dated_msg("m3", "t1", "Old", "old snippet", "1699999999000", "old")));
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
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;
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
    assert_eq!(count_messages(&db.conn), 1);
    assert_eq!(count_threads(&db.conn), 1);
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h1"));
}

#[tokio::test]
async fn rate_limit_persists_backoff_and_sets_syncing_slowly() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(quota_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    let PollOutcome::BackedOff { backoff_until_ms, delay_ms } = outcome else {
        panic!("expected BackedOff, got {outcome:?}");
    };
    assert_eq!(delay_ms, 1_000);
    assert_eq!(backoff_until_ms, NOW + 1_000);
    assert_eq!(read_state(&db.conn).backoff_until_ms, Some(NOW + 1_000));
    assert_eq!(sync_health(read_state(&db.conn).backoff_until_ms, NOW), SyncHealth::SyncingSlowly);
    assert_eq!(SyncHealth::SyncingSlowly.as_str(), "syncing-slowly");
    assert_eq!(account_status(&db.conn), AccountStatus::Syncing);

    // Inside the backoff window no API call is made.
    let outcome = tick_backed(&fake, &mut db, NOW + 500).await;
    assert_eq!(outcome, PollOutcome::BackingOff { until_ms: NOW + 1_000 });
    assert_eq!(fake.history_call_count(), 1);

    // The next failure escalates: the cap doubles (2s), so a draw within the
    // new cap still extends the window past the previous one.
    fake.queue_history(Err(quota_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 1_000).await;
    let PollOutcome::BackedOff { backoff_until_ms: until2, delay_ms: delay2 } = outcome else {
        panic!("expected BackedOff, got {outcome:?}");
    };
    assert!(delay2 <= 2_000, "second-attempt cap is base * 2^1 = 2000ms, got {delay2}");
    assert_eq!(until2, NOW + 1_000 + i64::try_from(delay2).expect("delay fits"));
    assert!(until2 > backoff_until_ms);
    assert_eq!(fake.history_call_count(), 2);

    // A successful batch clears the backoff and restores up-to-date health.
    let mut recovery = history_record("h2");
    recovery.messages_added.push(added(inline_msg("m2", "t1", "two")));
    fake.queue_history(page(vec![recovery], "h2"));
    let outcome = tick_backed(&fake, &mut db, until2).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    let state = read_state(&db.conn);
    assert_eq!(state.backoff_until_ms, None);
    assert_eq!(sync_health(state.backoff_until_ms, until2), SyncHealth::UpToDate);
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
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    let PollOutcome::BackedOff { backoff_until_ms, delay_ms } = outcome else {
        panic!("expected BackedOff for persistent error, got {outcome:?}");
    };
    assert_eq!(delay_ms, 1_000);
    assert_eq!(backoff_until_ms, NOW + 1_000);
    assert_eq!(read_state(&db.conn).backoff_until_ms, Some(NOW + 1_000));
    assert_eq!(persisted_attempts(&db.conn), 1);

    // Inside the backoff window no API call is made.
    let outcome = tick_backed(&fake, &mut db, NOW + 500).await;
    assert_eq!(outcome, PollOutcome::BackingOff { until_ms: NOW + 1_000 });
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
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_attempts(&db.conn), 1);

    fake.queue_history(page(vec![], "h2"));
    let outcome = tick_backed(&fake, &mut db, NOW + 1_000).await;
    assert!(matches!(outcome, PollOutcome::UpToDate));
    assert_eq!(persisted_attempts(&db.conn), 0, "success resets the attempt counter");

    // Two more failures must not escalate: the counter started over.
    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 60_000).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_attempts(&db.conn), 1);
    assert_eq!(persisted_persistent_attempts(&db.conn), 1);

    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, NOW + 120_000).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_persistent_attempts(&db.conn), 2, "below the escalation threshold");
}

#[tokio::test]
async fn invalid_grant_surfaces_immediately_without_backoff() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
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
    assert_eq!(read_state(&db.conn).backoff_until_ms, None, "invalid_grant must not back off");
    assert_eq!(persisted_attempts(&db.conn), 0, "invalid_grant must not consume attempts");
}

#[tokio::test]
async fn transient_failures_do_not_count_toward_resync_escalation() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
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
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }), "3 total but 1 persistent: no escalation");
    assert_eq!(persisted_attempts(&db.conn), 3);
    assert_eq!(persisted_persistent_attempts(&db.conn), 1);

    // Persistent failures then escalate on their own threshold (3).
    fake.queue_history(Err(parse_failed_error()));
    let until = read_state(&db.conn).backoff_until_ms.expect("backoff persisted");
    let outcome = tick_backed(&fake, &mut db, until).await;
    assert!(matches!(outcome, PollOutcome::BackedOff { .. }));
    assert_eq!(persisted_persistent_attempts(&db.conn), 2);

    let until = read_state(&db.conn).backoff_until_ms.expect("backoff persisted");
    fake.queue_history(Err(parse_failed_error()));
    let outcome = tick_backed(&fake, &mut db, until).await;
    assert_eq!(outcome, PollOutcome::ResyncRequested);
    assert_eq!(persisted_persistent_attempts(&db.conn), 0, "resync wipes the progress row");
}

#[tokio::test]
async fn check_now_runs_off_schedule_and_bypasses_backoff() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000)).expect("set schedule");
    SyncStateRepo::set_backoff_until(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000)).expect("set backoff");

    let mut record = history_record("h2");
    record.messages_added.push(added(inline_msg("m2", "t1", "two")));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = check_now(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(fake.history_call_count(), 1);
    assert_eq!(count_messages(&db.conn), 2);
    let state = read_state(&db.conn);
    assert_eq!(state.backoff_until_ms, None, "success clears the backoff window");
    assert_eq!(state.next_poll_at_ms, Some(NOW + POLL_INTERVAL_MS), "success resumes the schedule");

    // A scheduled tick inside the (re-armed) window is still skipped.
    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000)).expect("set schedule");
    SyncStateRepo::set_backoff_until(&db.conn, ACCOUNT_ID, Some(NOW + 3_600_000)).expect("set backoff");
    fake.queue_history(page(vec![], "h3"));
    let outcome = tick(&fake, &mut db, NOW + 60_000).await;
    assert_eq!(outcome, PollOutcome::BackingOff { until_ms: NOW + 3_600_000 });
    assert_eq!(fake.history_call_count(), 1);

    // Check-now runs again despite the window.
    let outcome = check_now(&fake, &mut db, NOW + 60_000).await;
    assert_eq!(outcome, PollOutcome::UpToDate);
    assert_eq!(fake.history_call_count(), 2);
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h3"));
}

#[tokio::test]
async fn poll_interval_respects_60s_bound() {
    assert_eq!(POLL_INTERVAL_MS, 30_000);
    const { assert!(POLL_INTERVAL_MS <= MAX_POLL_INTERVAL_MS) };
    const { assert!(MAX_POLL_INTERVAL_MS <= 60_000) };

    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 1).with_thread(thread_with("t1", vec![inline_msg("m1", "t1", "one")]));
    seed_initial(&mut db, &fake).await;

    fake.queue_history(page(vec![], "h2"));
    let outcome = tick(&fake, &mut db, NOW).await;
    assert_eq!(outcome, PollOutcome::UpToDate);
    assert_eq!(read_history_id(&db.conn).as_deref(), Some("h2"), "cursor advances even on empty batches");
    assert_eq!(read_state(&db.conn).next_poll_at_ms, Some(NOW + 30_000));

    let outcome = tick(&fake, &mut db, NOW + 29_999).await;
    assert_eq!(outcome, PollOutcome::NotDue { next_poll_at_ms: NOW + 30_000 });
    assert_eq!(fake.history_call_count(), 1);

    let outcome = tick(&fake, &mut db, NOW + 30_000).await;
    assert_eq!(outcome, PollOutcome::UpToDate);
    assert_eq!(fake.history_call_count(), 2);

    // An interval above the G3 bound is clamped, never stretched past 60s.
    SyncStateRepo::set_next_poll_at(&db.conn, ACCOUNT_ID, None).expect("reset schedule");
    tick_clamped(&fake, &mut db, NOW + 120_000, 120_000).await;
    assert_eq!(read_state(&db.conn).next_poll_at_ms, Some(NOW + 120_000 + 60_000));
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
    record.messages_added.push(added(payload_less_msg("m9", "t9")));
    fake.queue_history(page(vec![record], "h2"));

    let outcome = tick(&fake, &mut db, NOW).await;
    assert!(matches!(outcome, PollOutcome::Applied { .. }));
    assert_eq!(fake.get_message_call_count(), 1);
    assert_eq!(count_messages(&db.conn), 1);
    assert_eq!(count_threads(&db.conn), 1, "history-created threads get a synthetic record");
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
async fn check_now_all_sweeps_every_account() {
    let mut db = setup();
    let fake = FakeGmailApi::new();
    fake.with_profile("h1", 0);

    let entries = check_now_all(&mut db.conn, &[("acct-1", &fake)], NOW).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].account_id, ACCOUNT_ID);
    assert!(entries[0].outcome.is_ok(), "unseeded account reports needs-initial-sync, not an error");
    assert_eq!(
        entries[0].outcome.as_ref().expect("ok outcome"),
        &PollOutcome::NeedsInitialSync
    );
    assert_eq!(fake.history_call_count(), 0, "needs-initial-sync makes no history call");
}