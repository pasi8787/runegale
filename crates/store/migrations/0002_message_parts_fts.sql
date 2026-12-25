CREATE VIRTUAL TABLE message_parts_fts USING fts5(
    body,
    content='message_parts',
    content_rowid='rowid',
    tokenize='unicode61'
);

CREATE TRIGGER message_parts_fts_ai AFTER INSERT ON message_parts BEGIN
    INSERT INTO message_parts_fts (rowid, body)
    VALUES (new.rowid, new.body);
END;

CREATE TRIGGER message_parts_fts_au AFTER UPDATE OF body ON message_parts BEGIN
    INSERT INTO message_parts_fts (message_parts_fts, rowid, body)
    VALUES ('delete', old.rowid, old.body);
    INSERT INTO message_parts_fts (rowid, body)
    VALUES (new.rowid, new.body);
END;

CREATE TRIGGER message_parts_fts_ad AFTER DELETE ON message_parts BEGIN
    INSERT INTO message_parts_fts (message_parts_fts, rowid, body)
    VALUES ('delete', old.rowid, old.body);
END;