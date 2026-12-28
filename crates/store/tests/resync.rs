use runegale_domain::{Account, AccountStatus, Provider};
use runegale_store::{
    delete_and_resync, open_db, AccountRepo, LabelRecord, LabelRepo, MessageLabelRepo,
    MessageRecord, MessageRepo, ParseStatus, PartRecord, PartRepo, RawState, SyncStateRepo,
    ThreadRecord, ThreadRepo,
};
use rusqlite::Connection;

struct TempDb {
    #[expect(dead_code, reason = "owns the TempDir for the test's lifetime")]
    dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl TempDb {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runegale.sqlite3");
        Self { dir, path }
    }
}

fn setup() -> (TempDb, Connection) {
    let db = TempDb::new();
    let conn = open_db(&db.path).expect("open_db");
    (db, conn)
}

fn seed_account(conn: &Connection, id: &str) {
    AccountRepo::upsert(
        conn,
        &Account {
            id: id.to_string(),
            provider: Provider::Gmail,
            email: format!("{id}@example.com"),
            display_name: id.to_uppercase(),
            status: AccountStatus::UpToDate,
        },
    )
    .expect("seed account");
}

fn seed_full_account(conn: &mut Connection, account_id: &str, history_id: &str) {
    seed_account(conn, account_id);
    ThreadRepo::upsert(
        conn,
        &ThreadRecord {
            id: format!("thr-{account_id}"),
            account_id: account_id.to_string(),
            provider_thread_id: format!("prov-thr-{account_id}"),
            subject: "Subject".to_string(),
            snippet: "Snippet".to_string(),
            latest_date_ms: 2_000,
            sync_order: 0,
        },
    )
    .expect("seed thread");
    let message_row_id = MessageRepo::upsert(
        conn,
        &MessageRecord {
            account_id: account_id.to_string(),
            thread_id: format!("thr-{account_id}"),
            provider_message_id: format!("gmsg-{account_id}"),
            subject: "Re: Subject".to_string(),
            senders: vec!["alice@example.com".to_string()],
            date_ms: 2_000,
            snippet: "snippet".to_string(),
            raw: Some(b"raw mime".to_vec()),
            raw_state: RawState::Stored,
            parse_status: ParseStatus::Parsed,
        },
    )
    .expect("seed message");
    PartRepo::upsert(
        conn,
        &PartRecord {
            id: format!("part-{account_id}"),
            message_id: message_row_id.to_string(),
            mime_type: "text/plain".to_string(),
            part_order: 0,
            body: "inline body".to_string(),
            is_attachment: false,
            file_name: None,
        },
    )
    .expect("seed part");
    LabelRepo::upsert(
        conn,
        &LabelRecord {
            id: format!("lbl-unread-{account_id}"),
            account_id: account_id.to_string(),
            provider_label_id: LabelRepo::UNREAD_PROVIDER_LABEL_ID.to_string(),
            name: "UNREAD".to_string(),
            kind: "system".to_string(),
        },
    )
    .expect("seed label");
    MessageLabelRepo::add(
        conn,
        account_id,
        &format!("gmsg-{account_id}"),
        &format!("lbl-unread-{account_id}"),
    )
    .expect("seed label membership");
    SyncStateRepo::ensure(conn, account_id).expect("ensure sync state");
    SyncStateRepo::save_cursor(
        conn,
        account_id,
        Some(history_id),
        Some(&format!("{{\"pageToken\":\"{account_id}\"}}")),
        "{\"phase\":\"initial\"}",
    )
    .expect("save cursor");
    SyncStateRepo::set_next_poll_at(conn, account_id, Some(9_999)).expect("set next poll");
    SyncStateRepo::set_backoff_until(conn, account_id, Some(8_888)).expect("set backoff");
}

fn table_count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).expect("count")
}

#[test]
fn delete_and_resync_removes_all_provider_rows_for_account() {
    let (_db, mut conn) = setup();
    seed_full_account(&mut conn, "acc-1", "history-1");

    delete_and_resync(&mut conn, "acc-1").expect("delete_and_resync");

    assert_eq!(
        table_count(
            &conn,
            "SELECT COUNT(*) FROM threads WHERE account_id = 'acc-1'"
        ),
        0
    );
    assert_eq!(
        table_count(
            &conn,
            "SELECT COUNT(*) FROM messages WHERE account_id = 'acc-1'"
        ),
        0
    );
    assert_eq!(
        table_count(&conn, "SELECT COUNT(*) FROM message_parts"),
        0,
        "message_parts rows must go with their messages"
    );
    assert_eq!(
        table_count(&conn, "SELECT COUNT(*) FROM message_labels"),
        0,
        "message_labels rows must go with their messages"
    );
    assert_eq!(
        table_count(
            &conn,
            "SELECT COUNT(*) FROM labels WHERE account_id = 'acc-1'"
        ),
        0
    );
    assert_eq!(
        table_count(&conn, "SELECT COUNT(*) FROM messages_fts"),
        0,
        "FTS index must be drained by the delete triggers"
    );

    let threads = ThreadRepo::list(&conn, "acc-1", 10, None).expect("list threads");
    assert!(threads.is_empty());

    let state = SyncStateRepo::get(&conn, "acc-1")
        .expect("get sync state")
        .expect("sync state row survives the reset");
    assert_eq!(state.history_id, None);
    assert_eq!(state.initial_cursor_json, None);
    assert_eq!(state.progress_json, "{}");
    assert_eq!(state.next_poll_at_ms, None);
    assert_eq!(state.backoff_until_ms, None);
}

#[test]
fn delete_and_resync_leaves_other_accounts_untouched() {
    let (_db, mut conn) = setup();
    seed_full_account(&mut conn, "acc-1", "history-1");
    seed_full_account(&mut conn, "acc-2", "history-2");

    delete_and_resync(&mut conn, "acc-1").expect("delete_and_resync");

    assert_eq!(
        table_count(
            &conn,
            "SELECT COUNT(*) FROM threads WHERE account_id = 'acc-1'"
        ),
        0
    );
    assert_eq!(
        table_count(
            &conn,
            "SELECT COUNT(*) FROM messages WHERE account_id = 'acc-1'"
        ),
        0
    );

    let threads = ThreadRepo::list(&conn, "acc-2", 10, None).expect("list acc-2 threads");
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].id, "thr-acc-2");
    let messages = MessageRepo::list_by_thread(&conn, "thr-acc-2").expect("list acc-2 messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].provider_message_id, "gmsg-acc-2");
    let parts = PartRepo::list_by_message(&conn, messages[0].id).expect("list acc-2 parts");
    assert_eq!(parts.len(), 1);
    let unread_label = LabelRepo::get_by_provider_id(&conn, "acc-2", "UNREAD")
        .expect("get acc-2 label")
        .expect("acc-2 label survives");
    assert_eq!(unread_label.id, "lbl-unread-acc-2");

    let state = SyncStateRepo::get(&conn, "acc-2")
        .expect("get acc-2 sync state")
        .expect("acc-2 sync state survives");
    assert_eq!(state.history_id.as_deref(), Some("history-2"));
    assert_eq!(state.next_poll_at_ms, Some(9_999));
    assert_eq!(state.backoff_until_ms, Some(8_888));
}
