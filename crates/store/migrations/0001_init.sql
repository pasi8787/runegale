CREATE TABLE accounts (
    id TEXT PRIMARY KEY NOT NULL,
    provider TEXT NOT NULL,
    email TEXT NOT NULL,
    display_name TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL DEFAULT (strftime('%s', 'now') * 1000)
);

CREATE TABLE sync_state (
    account_id TEXT PRIMARY KEY NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    history_id TEXT,
    initial_cursor_json TEXT,
    progress_json TEXT NOT NULL DEFAULT '{}',
    next_poll_at_ms INTEGER,
    backoff_until_ms INTEGER
);

CREATE TABLE labels (
    id TEXT PRIMARY KEY NOT NULL,
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    provider_label_id TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    UNIQUE (account_id, provider_label_id)
);

CREATE TABLE threads (
    id TEXT PRIMARY KEY NOT NULL,
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    provider_thread_id TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    latest_date_ms INTEGER NOT NULL DEFAULT 0,
    unread_count INTEGER NOT NULL DEFAULT 0,
    UNIQUE (account_id, provider_thread_id)
);

CREATE INDEX idx_threads_order ON threads (account_id, latest_date_ms DESC);

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    provider_message_id TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    senders TEXT NOT NULL DEFAULT '[]',
    date_ms INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    snippet TEXT NOT NULL DEFAULT '',
    raw BLOB,
    raw_state TEXT NOT NULL DEFAULT 'absent',
    parse_status TEXT NOT NULL DEFAULT 'pending',
    UNIQUE (account_id, provider_message_id)
);

CREATE INDEX idx_messages_thread ON messages (thread_id, date_ms DESC);
CREATE INDEX idx_messages_date ON messages (account_id, date_ms DESC);

CREATE TABLE message_labels (
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    label_id TEXT NOT NULL REFERENCES labels(id) ON DELETE CASCADE,
    PRIMARY KEY (message_id, label_id)
);

CREATE TABLE message_parts (
    id TEXT PRIMARY KEY NOT NULL,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    mime_type TEXT NOT NULL,
    part_order INTEGER NOT NULL,
    body TEXT NOT NULL DEFAULT '',
    is_attachment INTEGER NOT NULL DEFAULT 0,
    file_name TEXT,
    UNIQUE (message_id, part_order)
);

CREATE VIRTUAL TABLE messages_fts USING fts5(
    subject,
    senders,
    snippet,
    content='messages',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts (rowid, subject, senders, snippet)
    VALUES (new.id, new.subject, new.senders, new.snippet);
END;

CREATE TRIGGER messages_fts_au AFTER UPDATE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, subject, senders, snippet)
    VALUES ('delete', old.id, old.subject, old.senders, old.snippet);
    INSERT INTO messages_fts (rowid, subject, senders, snippet)
    VALUES (new.id, new.subject, new.senders, new.snippet);
END;

CREATE TRIGGER messages_fts_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, subject, senders, snippet)
    VALUES ('delete', old.id, old.subject, old.senders, old.snippet);
END;