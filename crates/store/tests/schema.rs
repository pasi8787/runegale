use std::path::Path;

use rusqlite::Connection;
use runegale_store::open_db;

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

    fn path(&self) -> &Path {
        &self.path
    }
}

fn seed_account(conn: &Connection) {
    conn.execute(
        "INSERT INTO accounts (id, provider, email, display_name, status)
         VALUES ('acc-1', 'gmail', 'alice@example.com', 'Alice', 'up_to_date')",
        [],
    )
    .expect("seed account");
    conn.execute(
        "INSERT INTO threads (id, account_id, provider_thread_id, subject)
         VALUES ('thr-1', 'acc-1', 'prov-thr-1', 'Hello world')",
        [],
    )
    .expect("seed thread");
}

fn insert_message(conn: &Connection, id: i64, subject: &str) {
    conn.execute(
        "INSERT INTO messages (id, account_id, thread_id, provider_message_id, subject, senders, snippet)
         VALUES (?1, 'acc-1', 'thr-1', ?2, ?3, '[\"alice@example.com\"]', 'snippet text')",
        rusqlite::params![id, format!("prov-msg-{id}"), subject],
    )
    .expect("insert message");
}

fn fts_row_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM messages_fts", [], |row| row.get(0))
        .expect("count fts")
}

#[test]
fn migrations_create_all_tables_and_indexes() {
    let db = TempDb::new();
    let conn = open_db(db.path()).expect("open_db");

    for table in [
        "schema_migrations",
        "accounts",
        "sync_state",
        "labels",
        "threads",
        "messages",
        "message_labels",
        "message_parts",
        "messages_fts",
        "message_parts_fts",
    ] {
        let found: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1",
                rusqlite::params![table],
                |row| row.get(0),
            )
            .expect("query sqlite_master");
        assert_eq!(found, 1, "expected table or view {table} to exist");
    }

    for index in [
        "idx_threads_order",
        "idx_messages_thread",
        "idx_messages_date",
    ] {
        let found: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                rusqlite::params![index],
                |row| row.get(0),
            )
            .expect("query sqlite_master");
        assert_eq!(found, 1, "expected index {index} to exist");
    }

    let queued: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'queued_operations'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    assert_eq!(queued, 0, "queued_operations must not exist (ADR-0002)");
}

#[test]
fn wal_mode_and_foreign_keys_enabled() {
    let db = TempDb::new();
    let conn = open_db(db.path()).expect("open_db");

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal_mode");
    assert_eq!(journal_mode, "wal");

    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign_keys");
    assert_eq!(foreign_keys, 1);

    seed_account(&conn);
    let violated = conn.execute(
        "INSERT INTO messages (account_id, thread_id, provider_message_id)
         VALUES ('acc-1', 'missing-thread', 'prov-msg-x')",
        [],
    );
    assert!(violated.is_err(), "foreign key violation must be rejected");
}

#[test]
fn fts_triggers_keep_index_in_sync() {
    let db = TempDb::new();
    let conn = open_db(db.path()).expect("open_db");
    seed_account(&conn);

    assert_eq!(fts_row_count(&conn), 0);

    insert_message(&conn, 1, "Rust compiler error");
    assert_eq!(fts_row_count(&conn), 1);
    let hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'rust'",
            [],
            |row| row.get(0),
        )
        .expect("fts match");
    assert_eq!(hits, 1);

    conn.execute(
        "UPDATE messages SET subject = 'Rust runtime panic' WHERE id = 1",
        [],
    )
    .expect("update message");
    assert_eq!(fts_row_count(&conn), 1);
    let stale: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'compiler'",
            [],
            |row| row.get(0),
        )
        .expect("fts match");
    assert_eq!(stale, 0, "old token must be removed by AFTER UPDATE trigger");
    let fresh: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'panic'",
            [],
            |row| row.get(0),
        )
        .expect("fts match");
    assert_eq!(fresh, 1);

    conn.execute("DELETE FROM messages WHERE id = 1", [])
        .expect("delete message");
    assert_eq!(fts_row_count(&conn), 0);
}

#[test]
fn message_parts_fts_indexes_bodies_and_tracks_changes() {
    let db = TempDb::new();
    let conn = open_db(db.path()).expect("open_db");
    seed_account(&conn);
    insert_message(&conn, 1, "Part body search");
    conn.execute(
        "INSERT INTO message_parts (id, message_id, mime_type, part_order, body, is_attachment)
         VALUES ('part-1', 1, 'text/plain', 0, 'resumable sync progress', 0)",
        [],
    )
    .expect("insert part");

    let hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM message_parts_fts WHERE message_parts_fts MATCH 'resumable'",
            [],
            |row| row.get(0),
        )
        .expect("fts match");
    assert_eq!(hits, 1);

    conn.execute(
        "UPDATE message_parts SET body = 'incremental sync' WHERE id = 'part-1'",
        [],
    )
    .expect("update part");
    let stale: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM message_parts_fts WHERE message_parts_fts MATCH 'resumable'",
            [],
            |row| row.get(0),
        )
        .expect("fts match");
    assert_eq!(stale, 0, "old body tokens must be removed by the UPDATE trigger");

    conn.execute("DELETE FROM message_parts WHERE id = 'part-1'", [])
        .expect("delete part");
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM message_parts_fts WHERE message_parts_fts MATCH 'incremental'",
            [],
            |row| row.get(0),
        )
        .expect("fts match");
    assert_eq!(remaining, 0, "deleted parts must be removed from the index");
}

#[test]
fn opening_twice_is_idempotent() {
    let db = TempDb::new();
    {
        let conn = open_db(db.path()).expect("open first");
        seed_account(&conn);
    }
    {
        let conn = open_db(db.path()).expect("open second");
        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("count migrations");
        assert_eq!(applied, 2, "each migration must run exactly once");
        let accounts: i64 = conn
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .expect("count accounts");
        assert_eq!(accounts, 1, "data must survive reopen");
    }
}