pub mod incremental;
pub mod initial;
pub mod lazy_fetch;
pub mod poller;
pub mod progress;

pub use incremental::{
    sync_health, IncrementalSync, PollOutcome, SyncHealth, DEFAULT_BACKOFF_BASE,
    DEFAULT_BACKOFF_MAX,
};
pub use initial::{
    InitialCursor, InitialPhase, InitialSync, InitialSyncReport, ProgressEvent, ProgressSink,
    SyncError,
};
pub use lazy_fetch::{cached_thread_bodies, store_thread_bodies, LazyBodyFetch, LazyFetchOutcome};
pub use poller::{
    check_now_all, CheckNowEntry, SyncPoller, MAX_POLL_INTERVAL_MS, POLL_INTERVAL_MS,
};
pub use progress::{
    AccountStatusEvents, AccountStatusPayload, EventEmit, SyncProgressPayload, TauriProgressSink,
    ACCOUNT_STATUS_EVENT, SYNC_PROGRESS_EVENT,
};
