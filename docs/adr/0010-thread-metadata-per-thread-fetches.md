# Thread display metadata is fetched per thread; list endpoints are index-only

ADR 0009 assumed the initial thread index via `threads.list` would yield
per-thread display metadata (subject, snippet, date). It does not: both
`threads.list` and `messages.list` return ids only (`threadId` at most), and
per-message metadata requires a `get` per message. The assumption was observed
in production on Windows: threads were stored with empty subject/snippet and
`latest_date_ms = 0`, so the list showed informationless rows with epoch dates
and arbitrary (id-ordered) order, and `threads.list`'s unstable
`resultSizeEstimate` overwrote the accurate `profile.threadsTotal`,
misreporting progress totals.

## Decision

- Phase B (thread index) stores provider thread ids only. Progress totals come
  from `profile.threads_total`; per-page `resultSizeEstimate` is never trusted.
- A new phase C fetches per-thread metadata via `threads.get(format=metadata)`
  in `threads.list` order (best-effort newest-first), writing subject/snippet/
  date into the thread row and the message rows. Metadata upserts never touch
  `raw`/`raw_state`, so a body cached on open is never downgraded.
- The thread list orders by `latest_date_ms DESC, sync_order ASC`: dated
  threads (real date) lead newest-first, unfetched threads fall back to index
  order. Fetched rows gain their date immediately, so the view fills
  top-down during phase C and resumes correctly after a crash (the undated set
  only shrinks).
- Bodies stay lazy (ADR 0009 step 3 unchanged).
- Threads created by incremental history (synthetic records) receive unique
  negative `sync_order` values, dated or undated alike: their
  `(latest_date_ms, sync_order)` key must stay unique against phase B's
  0..n-1 numbering or keyset pagination skips rows.
- Upgraded installs: migration 0004 backfills `sync_order` per account in
  insertion order, and the runtime detects accounts that completed with
  stage `"done"` but still hold undated rows (pre-ADR-0010 builds stored
  every thread date-less) and downgrades them to phase C — otherwise no
  writer would remain to fetch their display metadata. The heal is
  one-shot: completing phase C writes a `metadata_done` marker into the
  progress state, so rows phase C can never date (threads deleted
  server-side — skipped with a warning rather than failing the run — or
  threads without `internalDate`) do not re-trigger the heal on every
  start; they stay date-less until the next full resync prunes them.
- The `metadata_done` marker must survive the incremental poller, which
  rewrites `progress_json` on every tick: the poller merges its attempt
  counters into the stored object instead of replacing it, and the initial
  sync treats a non-initial phase plus a persisted history id and a
  completed cursor as the durable completion signal. Without this, a
  restarted app would misread the poller's schema as "stage A" and re-sync
  — and re-fetch metadata for — every account on every start.
- Quota: `threads.get` metadata costs a fraction of the 120-unit full format
  (unpublished; budgeted at ≤40 units conservatively), so phase C paces at a
  conservative constant rate per call and relies on the existing quota-aware
  retry backpressure (`Retry-After`, exponential backoff) as the hard limiter.
  A 20k-thread mailbox takes hours, not minutes, to fully enrich; that
  background cost is accepted, consistent with 0009's rejection of
  quota-saturated sync.

## Considered Options

- `messages.list` plus a `messages.get` per message: rejected — the message
  list returns ids only too, `messages.get` spends more quota per unit of
  metadata than `threads.get`, and per-thread fetches keep thread grouping
  atomic.
- Eager body sync (the removed original phase C): rejected by ADR 0009.
- Ordering unfetched threads by rowid or provider id: rejected — provider ids
  are opaque and not order-preserving; the observed order was arbitrary.
- Gating the list on full enrichment: rejected — top-down fill delivers
  usable rows earlier and matches the resumable-cursor design.

## Consequences

- The thread list is useful (sender, subject, date, newest-first) from the
  first pages of phase B onward, and enriches top-down while phase C runs.
- Sync progress gains a `thread_metadata` phase; the state machine passes it
  through unchanged.
- The list cursor's keyset tie-breaker becomes `sync_order` (list position)
  instead of thread id.
- The legacy stage `"c"` (the removed full-body phase C) resumes at the new
  metadata phase C, which is exactly the state those accounts are in: full
  thread index, no metadata. Pre-upgrade `"done"` accounts are downgraded to
  phase C at runtime (see above); the completed-cursor flag survives the
  heal, so polling proceeds, and the `metadata_done` marker written when
  phase C completes makes the heal one-shot.