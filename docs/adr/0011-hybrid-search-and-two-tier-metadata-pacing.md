# Hybrid search via server-side `q=` with local cache-fill; two-tier metadata pacing

Whole-body search is a product requirement (the spec excludes only attachment
content/filename search), but ADR-0009's lazy bodies mean the local store only
ever contains bodies the user opened — after a month of normal use that is a
few percent of a large mailbox, and no amount of waiting closes the gap short
of the ~8 h eager body sync 0009 rejected (corrected quota math: 24k threads ×
120 units ÷ 6,000 units/min ≈ 8 h for full bodies, ≈ 2.7 h even for
metadata-only `threads.get`; there is no batch metadata endpoint). Meanwhile
ADR-0010's constant 1 s/thread phase-C pace sits at ~6.7 h for 24k threads
while leaving most of the metadata quota headroom unused, so the list stays
informationless far longer than it needs to. Gmail's list endpoints accept `q=`
— full Gmail search syntax, server-side, over the whole mailbox including body
text — for 10 quota units per page, but return ids only (each `messages.list`
item contains `id` and `threadId`; each `threads.list` item contains no message
list). This decision fixes both problems: search becomes a hybrid of the
server index and the local cache, and phase C becomes two-tier so the first
screen is enriched in seconds while the rest enriches in the background.

## Decision

- **Target model confirmed**: list-only index + lazy body-on-open (issue #84
  candidate #3). ADR-0009 stands unchanged, including its deferral of the
  bounded eager warm window — server-side search removes the discovery need for
  a warm window and lazy fetching removes the reading need.
- **Phase C becomes two-tier** (amends ADR-0010's "conservative constant rate
  per call" clause; everything else in 0010 — top-down fill, `sync_order`
  tie-breaker, `metadata_done` heal — stands):
  - **C0 burst**: the undated threads at the head of the list — first list
    page (50) plus prefetch lookahead, ~55 threads — fetched back-to-back at
    ~250 ms pacing. ~2,200 quota units, completing in ~15 s, which keeps
    ≥3,600 units/min headroom at all times for user actions (send = 100,
    thread open = 120, search page = 10). The burst is sized to the first
    screen only: a larger burst (e.g. 150 threads = a full minute's budget)
    would stall user actions for the remainder of the quota window.
  - **C1 background**: remaining threads at a budgeted ~50–60 calls/min
    (~2,000–2,400 units/min), with the existing quota-aware retry (`Retry-After`,
    exponential backoff) as the hard limiter. Full enrichment of a 24k-thread
    mailbox still takes hours; it never blocks the UI.
- **Search is a hybrid of two layers**, merged per query:
  - **Local layer** (always, instant, offline): FTS5 over `messages_fts`
    (subject/senders/snippet) and `message_parts_fts` (bodies of cached
    messages), bm25-ranked with `snippet()` highlighting. This is the layer
    G6 (< 500 ms) is measured against, over cached messages.
  - **Server layer** (online): `messages.list` with `q=` — the documented
    newest-first ordering and per-message granularity are why `messages.list`
    and not `threads.list` (whose ordering is undocumented); results are
    collapsed to thread rows via the returned `threadId`. 10 units/page,
    `nextPageToken` pass-through for "load more". `resultSizeEstimate` is an
    estimate and is never displayed as a count.
  - **Merge**: results are deduplicated by thread id; a server hit that is
    already cached renders as a single rich local row.
- **Server-only hits are cache-filled, metadata-first**: for the visible
  window only, `threads.get(format=metadata)` (≤40 units each, persisted via
  the existing metadata upsert that never downgrades a cached body) makes the
  row renderable; bodies stay lazy (open = 120 units, cached forever). Every
  server-only result the user sees becomes a permanent local hit, so repeated
  searches cost less over time — the cache learns from search, the opposite of
  eager sync.
- **Query syntax**: Gmail search syntax passes through to `q=` verbatim. The
  local layer handles bare words and quoted phrases (plus a conservative
  `from:`/`subject:` column restriction); operator queries
  (`after:`, `is:`, `has:`, `label:`, …) are server-only when online and show
  an explicit "requires connection" message offline rather than silently
  dropping operators.
- **Body FTS uses the trigram tokenizer** (or unicode61+trigram dual columns):
  the default unicode61 tokenizer produces a single token for a run of Japanese
  characters, so body search would fail for JA mail (story #40). Trigram gives
  substring matching in both English and Japanese.
- **Freshness asymmetry is accepted, not special-cased**: the local index is
  fresher for brand-new mail (30 s poller) than the server search index (no
  documented indexing SLA); the union merge means neither layer's staleness is
  user-visible.
- **Offline scope for v1** (narrows the "everything works offline" intent):
  cached content and the local search layer work offline; whole-mailbox body
  search, opening uncached threads, new mail, and sending require a
  connection. Two distinct banners, both driven by existing state: "sync not
  complete — results may be incomplete" while `metadata_done` is false
  (transient, hours), and "offline — searching cached mail only" when the
  server layer is unreachable (per-moment, structural).
- **Acceptance metrics** (issue #84): connect → first row with real
  subject/date < 10 s; connect → first list page enriched < 30 s; open an
  indexed thread → first body < 1 s; send/search/open available from the
  second one onward; full enrichment completes in the background with zero UI
  blocking.

## Considered Options

- Eager full-body sync: rejected by ADR-0009; the corrected floor is ~8 h of
  quota-saturated background work for 24k threads, and it competes with user
  actions for the same budget.
- Bounded eager warm window (latest N / last K days): remains deferred per
  0009. Server-side `q=` covers discovery and lazy fetching covers reading, so
  the window would add a settings surface and quota burn without changing the
  decision.
- Local-only search scoped to cached content: rejected — the spec requires
  body search, and the failure mode is silent: "no results" for a keyword that
  exists in an unopened old message is indistinguishable from "does not
  exist". The permanent coverage gap (~few percent of bodies cached) cannot be
  closed by waiting.
- Server-only search (no local layer): rejected — ids-only results with no
  offline story, undocumented `threads.list` ordering, and a network round
  trip on every keystroke's result render.
- `threads.list` with `q=` for the server layer: rejected in favor of
  `messages.list` — documented newest-first ordering and per-message
  precision; thread grouping is recovered from the returned `threadId`.
- C0 burst sized to the first few pages (~150 threads): rejected — 150 × 40 =
  6,000 units consumes an entire minute's budget in ~20 s, stalling sends and
  opens (which would hit `403 userRateLimitExceeded` and `Retry-After` waits)
  for the rest of the window.
- Unread-first prioritization: remains rejected per 0009 — the unread set is
  dominated by newsletters and automated mail; recency (list position) is the
  primary signal.

## Consequences

- The first screen carries real subject/sender/date within ~10–30 s of
  connect; the state machine's "syncing blocks only while the list is
  unpopulated" contract (issue #65) now matches user perception.
- The frontend must refresh the thread list on `sync://progress` events, not
  only on `up_to_date`, so rows stream in while phase B is still enumerating
  and C0 is filling.
- New IPC surface: a local search command, a server search command with page
  tokens, and the existing lazy-fetch path reused for opening hits; #69's
  `thread_get` remains the prerequisite for rendering bodies at all.
- `message_parts_fts` needs a tokenizer migration (trigram), and #40's search
  acceptance depends on it; the external-content triggers from migrations
  0001/0002 carry over.
- Threads found via `q=` that phase B has not indexed yet must be insertable
  into the store by the cache-fill path (today `store_thread_bodies` assumes
  an indexed row exists) — a small gap to close in the search work.
- The spec's offline guarantee needs an amendment matching the scope above;
  G6's wording ("50k cached Messages") already implies the local-layer
  measurement this decision makes explicit.
- Issue #84's decision checklist is satisfied by this ADR; its remaining
  checklist items are the two sync-side implementation tasks (C0/C1 pacing,
  progress-driven list refresh) and the spec amendment.