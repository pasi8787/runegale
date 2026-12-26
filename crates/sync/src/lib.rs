pub mod incremental;
pub mod initial;
pub mod lazy_fetch;
pub mod poller;
pub mod progress;

pub use incremental::{
    DEFAULT_BACKOFF_BASE, DEFAULT_BACKOFF_MAX, IncrementalSync, PollOutcome, SyncHealth,
    sync_health,
};
pub use initial::{
    InitialCursor, InitialPhase, InitialSync, InitialSyncReport, ProgressEvent, ProgressSink,
    SyncError,
};
pub use lazy_fetch::{LazyBodyFetch, LazyFetchOutcome, cached_thread_bodies, store_thread_bodies};
pub use poller::{
    MAX_POLL_INTERVAL_MS, POLL_INTERVAL_MS, CheckNowEntry, SyncPoller, check_now_all,
};
pub use progress::{
    ACCOUNT_STATUS_EVENT, AccountStatusEvents, AccountStatusPayload, EventEmit,
    SYNC_PROGRESS_EVENT, SyncProgressPayload, TauriProgressSink,
};