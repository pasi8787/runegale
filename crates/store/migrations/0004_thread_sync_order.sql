-- ADR 0010: threads.list order (best-effort newest-first) is the fallback
-- order for threads whose display metadata has not been fetched yet.
ALTER TABLE threads ADD COLUMN sync_order INTEGER NOT NULL DEFAULT 0;

-- The list query orders by (latest_date_ms DESC, sync_order ASC); extend the
-- existing order index so the tie-break stays index-backed.
DROP INDEX idx_threads_order;
CREATE INDEX idx_threads_order ON threads (account_id, latest_date_ms DESC, sync_order ASC);

-- Pre-ADR-0010 installs completed with every thread at latest_date_ms = 0
-- and no order, so the shared DEFAULT of 0 would tie every migrated row on
-- the same (date, order) key and break keyset pagination. Number rows per
-- account in insertion order; rowid ASC is the order threads.list returned
-- them. The window function keeps the backfill linear; the correlated
-- COUNT(*) subquery it replaces was quadratic (~53 s at 40k rows).
UPDATE threads
SET sync_order = numbered.sync_order
FROM (
    SELECT rowid AS thread_rowid,
           ROW_NUMBER() OVER (PARTITION BY account_id ORDER BY rowid) - 1 AS sync_order
    FROM threads
) AS numbered
WHERE threads.rowid = numbered.thread_rowid;
