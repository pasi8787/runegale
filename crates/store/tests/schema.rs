use std::path::Path;
use std::time::{Duration, Instant};

use runegale_store::{migrations, open_db, PageCursor, ThreadRepo};
use rusqlite::{params, Connection};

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
    assert_eq!(
        stale, 0,
        "old token must be removed by AFTER UPDATE trigger"
    );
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
    assert_eq!(
        stale, 0,
        "old body tokens must be removed by the UPDATE trigger"
    );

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
        assert_eq!(applied, 4, "each migration must run exactly once");
        let accounts: i64 = conn
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .expect("count accounts");
        assert_eq!(accounts, 1, "data must survive reopen");
    }
}

#[test]
fn migration_0004_backfills_unique_sync_orders_for_upgraded_installs() {
    let db = TempDb::new();
    let conn = Connection::open(db.path()).expect("open raw db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            name TEXT PRIMARY KEY NOT NULL,
            applied_at_ms INTEGER NOT NULL DEFAULT (strftime('%s', 'now') * 1000)
        );",
    )
    .expect("schema_migrations");
    // Replay only the pre-ADR-0010 migrations, as an upgraded install has.
    for (name, sql) in migrations() {
        if *name == "0004_thread_sync_order" {
            break;
        }
        conn.execute_batch(sql).expect("apply earlier migration");
        conn.execute(
            "INSERT INTO schema_migrations (name) VALUES (?1)",
            params![name],
        )
        .expect("record migration");
    }
    conn.execute(
        "INSERT INTO accounts (id, provider, email, display_name, status)
         VALUES ('acc-1', 'gmail', 'alice@example.com', 'Alice', 'up_to_date'),
                ('acc-2', 'gmail', 'bob@example.com', 'Bob', 'up_to_date')",
        [],
    )
    .expect("seed accounts");
    // Old builds stored list-order threads with no date and no order column.
    for (account_id, provider_thread_id) in [
        ("acc-1", "t-a"),
        ("acc-1", "t-b"),
        ("acc-1", "t-c"),
        ("acc-2", "t-x"),
    ] {
        conn.execute(
            "INSERT INTO threads (id, account_id, provider_thread_id, subject)
             VALUES (?1, ?2, ?3, 'legacy body')",
            params![
                format!("{account_id}:{provider_thread_id}"),
                account_id,
                provider_thread_id
            ],
        )
        .expect("seed thread");
    }
    conn.execute_batch(
        migrations()
            .iter()
            .find(|(name, _)| *name == "0004_thread_sync_order")
            .expect("0004 exists")
            .1,
    )
    .expect("apply 0004");

    // Every account's rows must get unique orders in insertion order; the
    // shared DEFAULT of 0 would tie them all on the (date, order) key and
    // break keyset pagination.
    let mut stmt = conn
        .prepare(
            "SELECT account_id, provider_thread_id, sync_order FROM threads
             ORDER BY account_id, sync_order",
        )
        .expect("prepare");
    let orders: Vec<(String, String, i64)> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .expect("query orders")
        .map(|row| row.expect("order row"))
        .collect();
    assert_eq!(
        orders,
        vec![
            ("acc-1".to_owned(), "t-a".to_owned(), 0),
            ("acc-1".to_owned(), "t-b".to_owned(), 1),
            ("acc-1".to_owned(), "t-c".to_owned(), 2),
            ("acc-2".to_owned(), "t-x".to_owned(), 0),
        ]
    );

    // Keyset paging over the migrated rows must visit every thread: with all
    // dates at 0 the (date, order) key is exactly what the backfill fixes.
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = ThreadRepo::list_items(&conn, "acc-1", None, 1, cursor.as_ref()).expect("page");
        if page.is_empty() {
            break;
        }
        let last = page.last().expect("non-empty page");
        seen.push(last.provider_thread_id.clone());
        cursor = Some(PageCursor {
            latest_date_ms: last.latest_date_ms,
            sync_order: last.sync_order,
        });
    }
    assert_eq!(seen, vec!["t-a", "t-b", "t-c"]);
}

#[test]
fn migration_0004_backfill_stays_linear_at_scale() {
    let db = TempDb::new();
    let conn = Connection::open(db.path()).expect("open raw db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            name TEXT PRIMARY KEY NOT NULL,
            applied_at_ms INTEGER NOT NULL DEFAULT (strftime('%s', 'now') * 1000)
        );",
    )
    .expect("schema_migrations");
    for (name, sql) in migrations() {
        if *name == "0004_thread_sync_order" {
            break;
        }
        conn.execute_batch(sql).expect("apply earlier migration");
        conn.execute(
            "INSERT INTO schema_migrations (name) VALUES (?1)",
            params![name],
        )
        .expect("record migration");
    }
    conn.execute(
        "INSERT INTO accounts (id, provider, email, display_name, status)
         VALUES ('acc-big', 'gmail', 'big@example.com', 'Big', 'up_to_date')",
        [],
    )
    .expect("seed account");
    let mut stmt = conn
        .prepare(
            "INSERT INTO threads (id, account_id, provider_thread_id, subject)
             VALUES (?1, 'acc-big', ?2, 'legacy body')",
        )
        .expect("prepare");
    // One transaction keeps the seed fast; only the migration itself is timed.
    conn.execute_batch("BEGIN").expect("begin seed");
    for i in 0..40_000 {
        stmt.execute(params![format!("acc-big:t-{i}"), format!("t-{i}")])
            .expect("seed thread");
    }
    conn.execute_batch("COMMIT").expect("commit seed");
    drop(stmt);

    let sql = migrations()
        .iter()
        .find(|(name, _)| *name == "0004_thread_sync_order")
        .expect("0004 exists")
        .1;
    let started = Instant::now();
    conn.execute_batch(sql).expect("apply 0004");
    // The correlated COUNT(*) subquery this replaced was quadratic (~53 s at
    // 40k rows); the window-function backfill must stay comfortably linear.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "0004 backfill must stay linear; took {:?}",
        started.elapsed()
    );

    let (count, distinct, min_order, max_order): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COUNT(DISTINCT sync_order), MIN(sync_order), MAX(sync_order)
             FROM threads WHERE account_id = 'acc-big'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("check orders");
    assert_eq!(
        (count, distinct, min_order, max_order),
        (40_000, 40_000, 0, 39_999),
        "40k rows must get unique 0..n-1 orders in insertion order"
    );
}

#[test]
fn open_db_waits_out_a_locked_database_instead_of_erroring_sqlite_busy() {
    // A fresh open must set busy_timeout before any write-capable statement
    // (the journal_mode pragma and the migration writes included), so an
    // opener racing a concurrent writer waits instead of failing with
    // SQLITE_BUSY at the default 0 ms timeout.
    let db = TempDb::new();
    let holder = Connection::open(db.path()).expect("open holder");
    holder
        .execute_batch("BEGIN EXCLUSIVE")
        .expect("take exclusive lock");
    let releaser = std::thread::spawn({
        let holder = holder;
        move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(holder);
        }
    });
    let started = Instant::now();
    let conn = open_db(db.path()).expect("open_db must busy-wait, not error");
    let elapsed = started.elapsed();
    releaser.join().expect("release thread");
    assert!(
        elapsed >= Duration::from_millis(200),
        "open_db must wait out the exclusive lock; returned after {elapsed:?}"
    );
    drop(conn);
}
