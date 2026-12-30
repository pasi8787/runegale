use runegale_domain::{Account, AccountStatus, Provider};
use rusqlite::{params, Connection, OptionalExtension};

use crate::models::{
    LabelRecord, MessageRecord, MessageSummary, PageCursor, PartRecord, StoreError, SyncState,
    ThreadListItem, ThreadMessage, ThreadRecord, ThreadSummary,
};

const UNREAD_LABEL_ID: &str = "UNREAD";

pub struct AccountRepo;

impl AccountRepo {
    pub fn upsert(conn: &Connection, account: &Account) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO accounts (id, provider, email, display_name, status)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               provider = excluded.provider,
               email = excluded.email,
               display_name = excluded.display_name,
               status = excluded.status",
            params![
                account.id,
                account.provider.as_str(),
                account.email,
                account.display_name,
                account.status.as_str(),
            ],
        )?;
        Ok(())
    }

    pub fn set_status(
        conn: &Connection,
        account_id: &str,
        status: AccountStatus,
    ) -> Result<(), StoreError> {
        conn.execute(
            "UPDATE accounts SET status = ?1 WHERE id = ?2",
            params![status.as_str(), account_id],
        )?;
        Ok(())
    }

    pub fn list(conn: &Connection) -> Result<Vec<Account>, StoreError> {
        let mut statement = conn.prepare(
            "SELECT id, provider, email, display_name, status FROM accounts ORDER BY email ASC",
        )?;
        let rows = statement.query_map([], |row| {
            let provider_raw: String = row.get(1)?;
            let status_raw: String = row.get(4)?;
            Ok((
                row.get(0)?,
                provider_raw,
                row.get(2)?,
                row.get(3)?,
                status_raw,
            ))
        })?;
        let mut accounts = Vec::new();
        for row in rows {
            let (id, provider_raw, email, display_name, status_raw) = row?;
            let provider: Provider = provider_raw.parse().map_err(|_| {
                StoreError::InvalidValue(format!("invalid provider {provider_raw:?}"))
            })?;
            let status: AccountStatus = status_raw.parse().map_err(|_| {
                StoreError::InvalidValue(format!("invalid account status {status_raw:?}"))
            })?;
            accounts.push(Account {
                id,
                provider,
                email,
                display_name,
                status,
            });
        }
        Ok(accounts)
    }

    pub fn get(conn: &Connection, account_id: &str) -> Result<Option<Account>, StoreError> {
        let row = conn
            .query_row(
                "SELECT id, provider, email, display_name, status FROM accounts WHERE id = ?1",
                params![account_id],
                |row| {
                    let provider_raw: String = row.get(1)?;
                    let status_raw: String = row.get(4)?;
                    Ok((
                        row.get(0)?,
                        provider_raw,
                        row.get(2)?,
                        row.get(3)?,
                        status_raw,
                    ))
                },
            )
            .optional()?;
        let Some((id, provider_raw, email, display_name, status_raw)) = row else {
            return Ok(None);
        };
        let provider: Provider = provider_raw
            .parse()
            .map_err(|_| StoreError::InvalidValue(format!("invalid provider {provider_raw:?}")))?;
        let status: AccountStatus = status_raw.parse().map_err(|_| {
            StoreError::InvalidValue(format!("invalid account status {status_raw:?}"))
        })?;
        Ok(Some(Account {
            id,
            provider,
            email,
            display_name,
            status,
        }))
    }
}

pub struct ThreadRepo;

impl ThreadRepo {
    pub fn upsert(conn: &Connection, thread: &ThreadRecord) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO threads (id, account_id, provider_thread_id, subject, snippet, latest_date_ms, sync_order)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(account_id, provider_thread_id) DO UPDATE SET
               subject = excluded.subject,
               snippet = excluded.snippet,
               latest_date_ms = excluded.latest_date_ms",
            params![
                thread.id,
                thread.account_id,
                thread.provider_thread_id,
                thread.subject,
                thread.snippet,
                thread.latest_date_ms,
                thread.sync_order,
            ],
        )?;
        Ok(())
    }

    pub fn list(
        conn: &Connection,
        account_id: &str,
        limit: i64,
        cursor: Option<&PageCursor>,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT id, provider_thread_id, subject, snippet, latest_date_ms, unread_count, sync_order
             FROM threads
             WHERE account_id = ?1
               AND (?3 IS NULL
                    OR latest_date_ms < ?3
                    OR (latest_date_ms = ?3 AND sync_order > ?4))
             ORDER BY latest_date_ms DESC, sync_order ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                account_id,
                limit,
                cursor.map(|c| c.latest_date_ms),
                cursor.map(|c| c.sync_order),
            ],
            |row| {
                Ok(ThreadSummary {
                    id: row.get(0)?,
                    provider_thread_id: row.get(1)?,
                    subject: row.get(2)?,
                    snippet: row.get(3)?,
                    latest_date_ms: row.get(4)?,
                    unread_count: row.get(5)?,
                    sync_order: row.get(6)?,
                })
            },
        )?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    pub fn list_items(
        conn: &Connection,
        account_id: &str,
        location: Option<&str>,
        limit: i64,
        cursor: Option<&PageCursor>,
    ) -> Result<Vec<ThreadListItem>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT t.id, t.provider_thread_id, t.subject, t.snippet,
                    (SELECT m.senders FROM messages m
                      WHERE m.thread_id = t.id
                      ORDER BY m.date_ms DESC, m.id ASC LIMIT 1),
                    t.latest_date_ms, t.unread_count, t.sync_order
             FROM threads t
             WHERE t.account_id = ?1
               AND (?5 IS NULL OR EXISTS (
                   SELECT 1
                   FROM messages lm
                   JOIN message_labels ml ON ml.message_id = lm.id
                   JOIN labels l ON l.id = ml.label_id
                   WHERE lm.thread_id = t.id AND l.provider_label_id = ?5))
               AND (?3 IS NULL
                    OR t.latest_date_ms < ?3
                    OR (t.latest_date_ms = ?3 AND t.sync_order > ?4))
             ORDER BY t.latest_date_ms DESC, t.sync_order ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                account_id,
                limit,
                cursor.map(|c| c.latest_date_ms),
                cursor.map(|c| c.sync_order),
                location,
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, u32>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                provider_thread_id,
                subject,
                snippet,
                senders_raw,
                latest_date_ms,
                unread_count,
                sync_order,
            ) = row?;
            let senders = match senders_raw {
                Some(raw) => serde_json::from_str(&raw)?,
                None => Vec::new(),
            };
            out.push(ThreadListItem {
                id,
                provider_thread_id,
                subject,
                snippet,
                senders,
                latest_date_ms,
                unread_count,
                sync_order,
            });
        }
        Ok(out)
    }

    pub fn get(
        conn: &Connection,
        account_id: &str,
        provider_thread_id: &str,
    ) -> Result<Option<ThreadSummary>, StoreError> {
        let summary = conn
            .query_row(
                "SELECT id, provider_thread_id, subject, snippet, latest_date_ms, unread_count, sync_order
                 FROM threads
                 WHERE account_id = ?1 AND provider_thread_id = ?2",
                params![account_id, provider_thread_id],
                |row| {
                    Ok(ThreadSummary {
                        id: row.get(0)?,
                        provider_thread_id: row.get(1)?,
                        subject: row.get(2)?,
                        snippet: row.get(3)?,
                        latest_date_ms: row.get(4)?,
                        unread_count: row.get(5)?,
                        sync_order: row.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(summary)
    }
}

pub struct MessageRepo;

impl MessageRepo {
    pub fn upsert(conn: &Connection, message: &MessageRecord) -> Result<i64, StoreError> {
        let senders = serde_json::to_string(&message.senders)?;
        conn.execute(
            "INSERT INTO messages (account_id, thread_id, provider_message_id, subject, senders,
                                   date_ms, snippet, raw, raw_state, parse_status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(account_id, provider_message_id) DO UPDATE SET
               thread_id = excluded.thread_id,
               subject = excluded.subject,
               senders = excluded.senders,
               date_ms = excluded.date_ms,
               snippet = excluded.snippet,
               raw = excluded.raw,
               raw_state = excluded.raw_state,
               parse_status = excluded.parse_status",
            params![
                message.account_id,
                message.thread_id,
                message.provider_message_id,
                message.subject,
                senders,
                message.date_ms,
                message.snippet,
                message.raw,
                message.raw_state.as_str(),
                message.parse_status.as_str(),
            ],
        )?;
        let id = conn.query_row(
            "SELECT id FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
            params![message.account_id, message.provider_message_id],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// ADR 0010: metadata-only refresh for threads discovered by initial sync.
    /// The conflict path never touches `raw`/`raw_state`/`parse_status`, so a
    /// body cached on open is never downgraded by a later metadata upsert.
    pub fn upsert_metadata(conn: &Connection, message: &MessageRecord) -> Result<i64, StoreError> {
        let senders = serde_json::to_string(&message.senders)?;
        conn.execute(
            "INSERT INTO messages (account_id, thread_id, provider_message_id, subject, senders,
                                   date_ms, snippet, raw, raw_state, parse_status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 'absent', 'pending')
             ON CONFLICT(account_id, provider_message_id) DO UPDATE SET
               thread_id = excluded.thread_id,
               subject = excluded.subject,
               senders = excluded.senders,
               date_ms = excluded.date_ms,
               snippet = excluded.snippet",
            params![
                message.account_id,
                message.thread_id,
                message.provider_message_id,
                message.subject,
                senders,
                message.date_ms,
                message.snippet,
            ],
        )?;
        let id = conn.query_row(
            "SELECT id FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
            params![message.account_id, message.provider_message_id],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn list_by_thread(
        conn: &Connection,
        thread_id: &str,
    ) -> Result<Vec<MessageSummary>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT id, thread_id, provider_message_id, subject, senders, date_ms, unread,
                    snippet, raw_state, parse_status
             FROM messages
             WHERE thread_id = ?1
             ORDER BY date_ms DESC, id ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, bool>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                thread_id,
                provider_message_id,
                subject,
                senders_raw,
                date_ms,
                unread,
                snippet,
                raw_state,
                parse_status,
            ) = row?;
            out.push(MessageSummary {
                id,
                thread_id,
                provider_message_id,
                subject,
                senders: serde_json::from_str(&senders_raw)?,
                date_ms,
                unread,
                snippet,
                raw_state: raw_state
                    .parse()
                    .map_err(|_| StoreError::InvalidValue(raw_state))?,
                parse_status: parse_status
                    .parse()
                    .map_err(|_| StoreError::InvalidValue(parse_status))?,
            });
        }
        Ok(out)
    }

    /// Thread contents for the reading pane (#69): every message with its
    /// stored raw MIME and decoded parts, newest first. Parts are fetched
    /// per message in `part_order` order; a thread's message count is small
    /// enough that the extra queries stay cheap.
    pub fn list_full_by_thread(
        conn: &Connection,
        account_id: &str,
        provider_thread_id: &str,
    ) -> Result<Vec<ThreadMessage>, StoreError> {
        // Resolve through (account, provider id): the IPC boundary speaks
        // provider thread ids, and the account scoping keeps a guessed
        // provider id from reading another account's thread.
        let thread_id: Option<String> = conn
            .query_row(
                "SELECT id FROM threads WHERE account_id = ?1 AND provider_thread_id = ?2",
                params![account_id, provider_thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(thread_id) = thread_id else {
            return Ok(Vec::new());
        };
        let summaries = Self::list_by_thread(conn, &thread_id)?;
        let mut out = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let raw = conn.query_row(
                "SELECT raw FROM messages WHERE id = ?1",
                params![summary.id],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )?;
            let parts = PartRepo::list_by_message(conn, summary.id)?;
            out.push(ThreadMessage {
                summary,
                raw,
                parts,
            });
        }
        Ok(out)
    }
}

pub struct PartRepo;

impl PartRepo {
    pub fn upsert(conn: &Connection, part: &PartRecord) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO message_parts (id, message_id, mime_type, part_order, body,
                                        is_attachment, file_name)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(message_id, part_order) DO UPDATE SET
               id = excluded.id,
               mime_type = excluded.mime_type,
               body = excluded.body,
               is_attachment = excluded.is_attachment,
               file_name = excluded.file_name",
            params![
                part.id,
                part.message_id,
                part.mime_type,
                part.part_order,
                part.body,
                part.is_attachment,
                part.file_name,
            ],
        )?;
        Ok(())
    }

    pub fn list_by_message(
        conn: &Connection,
        message_id: i64,
    ) -> Result<Vec<PartRecord>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT id, message_id, mime_type, part_order, body, is_attachment, file_name
             FROM message_parts
             WHERE message_id = ?1
             ORDER BY part_order ASC",
        )?;
        let rows = stmt.query_map(params![message_id], |row| {
            Ok(PartRecord {
                id: row.get(0)?,
                message_id: row.get(1)?,
                mime_type: row.get(2)?,
                part_order: row.get(3)?,
                body: row.get(4)?,
                is_attachment: row.get(5)?,
                file_name: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

pub struct LabelRepo;

impl LabelRepo {
    pub const UNREAD_PROVIDER_LABEL_ID: &'static str = UNREAD_LABEL_ID;

    pub fn upsert(conn: &Connection, label: &LabelRecord) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO labels (id, account_id, provider_label_id, name, kind)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, provider_label_id) DO UPDATE SET
               name = excluded.name,
               kind = excluded.kind",
            params![
                label.id,
                label.account_id,
                label.provider_label_id,
                label.name,
                label.kind,
            ],
        )?;
        Ok(())
    }

    pub fn get_by_provider_id(
        conn: &Connection,
        account_id: &str,
        provider_label_id: &str,
    ) -> Result<Option<LabelRecord>, StoreError> {
        let label = conn
            .query_row(
                "SELECT id, account_id, provider_label_id, name, kind
                 FROM labels
                 WHERE account_id = ?1 AND provider_label_id = ?2",
                params![account_id, provider_label_id],
                |row| {
                    Ok(LabelRecord {
                        id: row.get(0)?,
                        account_id: row.get(1)?,
                        provider_label_id: row.get(2)?,
                        name: row.get(3)?,
                        kind: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(label)
    }
}

pub struct MessageLabelRepo;

impl MessageLabelRepo {
    pub fn add(
        conn: &Connection,
        account_id: &str,
        provider_message_id: &str,
        label_id: &str,
    ) -> Result<(), StoreError> {
        conn.execute(
            "INSERT OR IGNORE INTO message_labels (message_id, label_id)
             SELECT id, ?3 FROM messages WHERE account_id = ?1 AND provider_message_id = ?2",
            params![account_id, provider_message_id, label_id],
        )?;
        Self::sync_unread(conn, account_id, provider_message_id)
    }

    pub fn remove(
        conn: &Connection,
        account_id: &str,
        provider_message_id: &str,
        label_id: &str,
    ) -> Result<(), StoreError> {
        conn.execute(
            "DELETE FROM message_labels
             WHERE label_id = ?3
               AND message_id IN (SELECT id FROM messages
                                  WHERE account_id = ?1 AND provider_message_id = ?2)",
            params![account_id, provider_message_id, label_id],
        )?;
        Self::sync_unread(conn, account_id, provider_message_id)
    }

    fn sync_unread(
        conn: &Connection,
        account_id: &str,
        provider_message_id: &str,
    ) -> Result<(), StoreError> {
        conn.execute(
            "UPDATE messages SET unread = (
                SELECT COUNT(*) > 0
                FROM message_labels ml
                JOIN labels l ON l.id = ml.label_id
                WHERE ml.message_id = messages.id AND l.provider_label_id = ?3
             )
             WHERE account_id = ?1 AND provider_message_id = ?2",
            params![account_id, provider_message_id, UNREAD_LABEL_ID],
        )?;
        conn.execute(
            "UPDATE threads SET unread_count = (
                SELECT COUNT(*) FROM messages m
                WHERE m.thread_id = threads.id AND m.unread = 1
             )
             WHERE id = (SELECT thread_id FROM messages
                         WHERE account_id = ?1 AND provider_message_id = ?2)",
            params![account_id, provider_message_id],
        )?;
        Ok(())
    }
}

pub struct SyncStateRepo;

impl SyncStateRepo {
    pub fn ensure(conn: &Connection, account_id: &str) -> Result<SyncState, StoreError> {
        conn.execute(
            "INSERT OR IGNORE INTO sync_state (account_id) VALUES (?1)",
            params![account_id],
        )?;
        Self::get(conn, account_id)?.ok_or_else(|| {
            StoreError::InvalidValue(format!("sync_state missing for {account_id:?}"))
        })
    }

    pub fn get(conn: &Connection, account_id: &str) -> Result<Option<SyncState>, StoreError> {
        let state = conn
            .query_row(
                "SELECT account_id, history_id, initial_cursor_json, progress_json,
                        next_poll_at_ms, backoff_until_ms
                 FROM sync_state WHERE account_id = ?1",
                params![account_id],
                |row| {
                    Ok(SyncState {
                        account_id: row.get(0)?,
                        history_id: row.get(1)?,
                        initial_cursor_json: row.get(2)?,
                        progress_json: row.get(3)?,
                        next_poll_at_ms: row.get(4)?,
                        backoff_until_ms: row.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(state)
    }

    pub fn save_cursor(
        conn: &Connection,
        account_id: &str,
        history_id: Option<&str>,
        initial_cursor_json: Option<&str>,
        progress_json: &str,
    ) -> Result<(), StoreError> {
        conn.execute(
            "UPDATE sync_state
             SET history_id = ?2, initial_cursor_json = ?3, progress_json = ?4
             WHERE account_id = ?1",
            params![account_id, history_id, initial_cursor_json, progress_json],
        )?;
        Ok(())
    }

    pub fn set_next_poll_at(
        conn: &Connection,
        account_id: &str,
        next_poll_at_ms: Option<i64>,
    ) -> Result<(), StoreError> {
        conn.execute(
            "UPDATE sync_state SET next_poll_at_ms = ?2 WHERE account_id = ?1",
            params![account_id, next_poll_at_ms],
        )?;
        Ok(())
    }

    pub fn set_backoff_until(
        conn: &Connection,
        account_id: &str,
        backoff_until_ms: Option<i64>,
    ) -> Result<(), StoreError> {
        conn.execute(
            "UPDATE sync_state SET backoff_until_ms = ?2 WHERE account_id = ?1",
            params![account_id, backoff_until_ms],
        )?;
        Ok(())
    }
}

pub fn delete_and_resync(conn: &mut Connection, account_id: &str) -> Result<(), StoreError> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM message_labels
         WHERE message_id IN (SELECT id FROM messages WHERE account_id = ?1)",
        params![account_id],
    )?;
    tx.execute(
        "DELETE FROM message_parts
         WHERE message_id IN (SELECT id FROM messages WHERE account_id = ?1)",
        params![account_id],
    )?;
    tx.execute(
        "DELETE FROM messages WHERE account_id = ?1",
        params![account_id],
    )?;
    tx.execute(
        "DELETE FROM labels WHERE account_id = ?1",
        params![account_id],
    )?;
    tx.execute(
        "DELETE FROM threads WHERE account_id = ?1",
        params![account_id],
    )?;
    tx.execute(
        "UPDATE sync_state
         SET history_id = NULL, initial_cursor_json = NULL, progress_json = '{}',
             next_poll_at_ms = NULL, backoff_until_ms = NULL
         WHERE account_id = ?1",
        params![account_id],
    )?;
    tx.commit()?;
    Ok(())
}
