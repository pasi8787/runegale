use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection};

// Every open_db connection must absorb write contention with the other
// connections (commands, background sync, lazy body fetches) instead of
// failing with SQLITE_BUSY at the default 0 ms timeout.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../migrations/0001_init.sql")),
    (
        "0002_message_parts_fts",
        include_str!("../migrations/0002_message_parts_fts.sql"),
    ),
    (
        "0003_threads_bodies_empty",
        include_str!("../migrations/0003_threads_bodies_empty.sql"),
    ),
    (
        "0004_thread_sync_order",
        include_str!("../migrations/0004_thread_sync_order.sql"),
    ),
];

/// The full migration list, exposed so upgrade tests can replay a prefix
/// and verify a migration against pre-migration data.
#[doc(hidden)]
pub fn migrations() -> &'static [(&'static str, &'static str)] {
    MIGRATIONS
}

pub fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    let mut conn = Connection::open(path)?;
    // Set before any write-capable pragma or migration statement: opening a
    // fresh database concurrently with another opener must wait out the
    // writer rather than error with SQLITE_BUSY mid-migration.
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    apply_migrations(&mut conn)?;
    Ok(conn)
}

fn apply_migrations(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            name TEXT PRIMARY KEY NOT NULL,
            applied_at_ms INTEGER NOT NULL DEFAULT (strftime('%s', 'now') * 1000)
        );",
    )?;
    for (name, sql) in MIGRATIONS {
        let applied: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM schema_migrations WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        if applied {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (name) VALUES (?1)",
            params![name],
        )?;
        tx.commit()?;
    }
    Ok(())
}
