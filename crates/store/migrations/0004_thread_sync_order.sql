-- ADR 0010: threads.list order (best-effort newest-first) is the fallback
-- order for threads whose display metadata has not been fetched yet.
ALTER TABLE threads ADD COLUMN sync_order INTEGER NOT NULL DEFAULT 0;

-- The list query orders by (latest_date_ms DESC, sync_order ASC); extend the
-- existing order index so the tie-break stays index-backed.
DROP INDEX idx_threads_order;
CREATE INDEX idx_threads_order ON threads (account_id, latest_date_ms DESC, sync_order ASC);