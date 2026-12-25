# Index metadata first; fetch message bodies lazily with bounded per-view prefetch

Gmail's quota makes eager body sync of a large mailbox structurally hostile:
`threads.get` with `format=full` costs 120 quota units against a hard
6,000-units/min/user ceiling (not raisable via billing), so a full-body initial
sync of a 24k-message mailbox needs ≥48 min of pure quota budget at best — and
competes with the user's own email opens for the same budget. We observed
production quota failures within seconds of starting Phase C. Initial sync is
therefore metadata-only (profile, labels, thread index via `threads.list` —
~1% of the quota bodies would need, ~57 s for 24k threads); message bodies are
fetched lazily on open, cached permanently in the local store so each message
costs at most one network call per lifetime, with a budgeted newest-first
per-view prefetch covering what is on screen and ahead of the scroll cursor.

## Considered Options

- Unbounded background body sync (metadata + paced full sync of everything):
  rejected — the quota ceiling caps full-thread fetches at 50/min no matter the
  pacing, so large mailboxes take ≥48 min to ~2 h of quota-saturated background
  work, and no mainstream client does this (only full-offline-mirror tools like
  mbsync, which accept the cost as a feature).
- Bounded eager window from day one (latest N or last K days): deferred —
  validated by Outlook's cached-mode slider and Mimestream's synchronized
  range, but it is a policy knob (setting + window-diff logic) that layers onto
  the lazy-fetch architecture later without re-architecting; the quota-aware
  pacing/backoff machinery built for prefetch serves it when we add it.
- User-configurable sync time window as a v1 setting: deferred with the above.
- Unread-first prefetch priority: rejected — real mailboxes accumulate
  thousands of auto-sorted, never-read newsletters, so the unread set is noise,
  not signal; newest-first within the current view inherits the user's own
  label-based filtering. An unread/recency boost may be added later as a
  documented tuning knob if cold-open latency ever measurably hurts.

## Consequences

- Opening an uncached message costs one `threads.get` (~250 ms) behind a
  loading overlay; the body is cached forever and full-text search stays local.
- The resumable initial-sync cursor still gates "sync complete" state, and an
  aborted initial sync must never fall through to incremental polling reporting
  `UpToDate` on an empty mailbox (issue #78) — with metadata-only sync the
  failure window is far smaller, but the completion flag remains required.
- Quota backpressure (respect `Retry-After`, exponential backoff on 403/429)
  applies to every body-fetch path: on-open, prefetch, and any future warm
  window.