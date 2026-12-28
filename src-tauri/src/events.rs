//! Typed event emitters for the frontend event bus (#62).
//!
//! Event names and domain-only payloads live in `runegale_sync::progress`;
//! this module binds them to the Tauri `AppHandle`.

use std::sync::Arc;

use runegale_sync::{AccountStatusEvents, EventEmit, TauriProgressSink};
use tauri::{AppHandle, Emitter};

/// Emitter callback over the Tauri event bus; emission failures are logged
/// and never propagate into the sync tasks.
pub fn event_emitter(app: &AppHandle) -> EventEmit {
    let app = app.clone();
    Arc::new(move |event: &str, payload: serde_json::Value| {
        if let Err(error) = app.emit(event, &payload) {
            tracing::warn!(event = event, error = %error, "sync event emission failed");
        }
    })
}

/// `sync://progress` sink for [`runegale_sync::InitialSync`].
pub fn progress_sink(app: &AppHandle) -> TauriProgressSink {
    TauriProgressSink::new(event_emitter(app))
}

/// `account://status` transition emitter with per-account deduplication.
pub fn status_events(app: &AppHandle) -> AccountStatusEvents {
    AccountStatusEvents::new(event_emitter(app))
}
