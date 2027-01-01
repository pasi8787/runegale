# Logging and troubleshooting

The app logs sync-engine activity to two sinks: the console (stdout) and a
rolling log file in the app data directory. Both sinks are initialized once at
startup in `src-tauri/src/main.rs` and are active in release builds, so sync
behavior is observable without a debugger attached.

## Where the log file lives

The log file sits next to the SQLite database (`runegale.sqlite3`) in the
platform app data directory:

| Platform | Location |
| --- | --- |
| Windows | `%APPDATA%\dev.runegale.app\` |
| macOS | `~/Library/Application Support/dev.runegale.app/` |
| Linux | `~/.local/share/dev.runegale.app/` |

Files are named `runegale.<YYYY-MM-DD>.log`. Rotation is daily; the 30 most
recent files are kept, older ones are pruned automatically.

If the log file cannot be created (for example, the data directory is not
writable), the app logs a warning to stderr and continues with console-only
logging instead of failing to start.

Log lines reach the file through a non-blocking worker, so they are buffered
briefly instead of written inline. The worker is shut down and flushed on a
clean exit or an error exit — `run()` can also return `Err` once the event loop
is running, not only during startup, and the flush behavior is identical — so
buffered lines make it to the file. A crash or forced termination can still lose whatever was buffered at
that moment.

## Log levels

The default level is `info`. Override it with the `RUST_LOG` environment
variable, for example `RUST_LOG=debug` or `RUST_LOG=runegale=trace`. Note that
the HTTP client logs request/response metadata at debug level, so verbose
levels produce significantly more output.

An invalid `RUST_LOG` value fails silently: the override is discarded and
logging falls back to the default `info` level, as if the variable were unset.
A typo such as `RUST_LOG=runegale=debgu` therefore looks like the override was
ignored.

Secret material (OAuth tokens, client secrets, authorization headers, query
parameters such as `code=`) is redacted to `[REDACTED]` before anything reaches
either sink; this is enforced by the redacting subscriber wrapper, not by
discipline at call sites.

## Reading the logs

Log lines are structured `key=value` fields, so they grep well. The fields that
recur across sinks:

- `account_id` — the account a line refers to
- `phase` / `stage` — initial-sync progress (`profile_labels`, `thread_index`,
  `thread_metadata`, …)
- `elapsed_ms` — time spent in the current phase
- `reason` — why a poll was skipped (see below)

### Sync lifecycle events at info level

| Event | Message | Notes |
| --- | --- | --- |
| Boot resume | `sync startup: resuming account sync` | One line per account started at launch |
| Boot skip | `sync startup: account skipped; re-authentication required` | Account needs OAuth reconnect |
| Poll: up to date | `incremental poll found no new changes` | Follows the batch-commit line; `records_applied=0` |
| Poll: applied | `incremental history batch committed` | `records_applied`, `history_id` |
| Poll: not due | `incremental poll skipped; not due yet` | `next_poll_at_ms` |
| Poll: backing off | `incremental poll skipped; backoff window active` | `backoff_until_ms` |
| Poll: needs initial sync | `incremental poll skipped; initial sync required` | `reason=missing-history-cursor` or `initial-sync-incomplete` |
| Phase C progress | `initial sync phase C progress` | Every 500 threads: `threads_enriched`, `threads_remaining`, `elapsed_ms` |
| Phase C complete | `initial sync phase C complete` | Pre-existing completion line |
| Body prefetch | `thread body prefetch complete` | Aggregate: `fetched`, `cached`, `already_cached`, `deferred` |
| Body fetch | `thread body fetch complete` | Per opened thread: `outcome=cached|fetched`, `messages` |

Failures stay at `warn`/`error` level as before (quota aborts, store errors,
poll failures).

## Troubleshooting recipes

**Sync appears stuck.** Check the most recent `incremental poll` or
`initial sync phase C progress` line. Phase C can legitimately run for a long
time (roughly one thread per second at background pace); progress lines every
500 enriched threads show it is advancing.

**Account never syncs.** Look for `sync startup: account skipped;
re-authentication required` — the user must reconnect the account in the UI.

**Quota problems.** Search for `quota` or `backoff`: poll backoff windows and
`BackedOff` escalations explain why polling paused.

**Log file missing.** Verify the app data directory exists and is writable;
the database lives in the same directory, so if the database is there but the
log is not, check the startup stderr message about the file sink.