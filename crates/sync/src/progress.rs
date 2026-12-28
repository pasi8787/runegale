//! Event adapters bridging the sync crate onto a Tauri event bus (#62).
//!
//! The adapters stay decoupled from Tauri itself: they emit through a plain
//! callback, so tests can drive them with a recorder instead of a window.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use runegale_domain::AccountStatus;
use serde::Serialize;

use crate::initial::{InitialPhase, ProgressEvent, ProgressSink};

pub const SYNC_PROGRESS_EVENT: &str = "sync://progress";
pub const ACCOUNT_STATUS_EVENT: &str = "account://status";

/// Emitter callback: event name plus an already-serialized domain payload.
pub type EventEmit = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncProgressPayload {
    pub phase: &'static str,
    pub fetched: u64,
    pub total_estimate: u64,
}

impl From<&ProgressEvent> for SyncProgressPayload {
    fn from(event: &ProgressEvent) -> Self {
        Self {
            phase: match event.phase {
                InitialPhase::ProfileLabels => "profile_labels",
                InitialPhase::ThreadIndex => "thread_index",
                InitialPhase::ThreadMetadata => "thread_metadata",
            },
            fetched: event.fetched,
            total_estimate: event.total_estimate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountStatusPayload {
    pub account_id: String,
    pub status: &'static str,
}

/// [`ProgressSink`] that forwards each progress event as a
/// `sync://progress` payload through the emitter callback.
pub struct TauriProgressSink {
    emit: EventEmit,
}

impl TauriProgressSink {
    pub fn new(emit: EventEmit) -> Self {
        Self { emit }
    }
}

impl ProgressSink for TauriProgressSink {
    fn on_progress(&self, event: ProgressEvent) {
        if let Ok(payload) = serde_json::to_value(SyncProgressPayload::from(&event)) {
            (self.emit)(SYNC_PROGRESS_EVENT, payload);
        }
    }
}

/// Emits `account://status` transitions, deduplicated per account so a
/// repeated status never crosses the bus twice.
pub struct AccountStatusEvents {
    emit: EventEmit,
    last: Mutex<HashMap<String, &'static str>>,
}

impl AccountStatusEvents {
    pub fn new(emit: EventEmit) -> Self {
        Self {
            emit,
            last: Mutex::new(HashMap::new()),
        }
    }

    /// Records the transition and emits it only when the status changed;
    /// returns whether an event went out.
    pub fn transition(&self, account_id: &str, status: AccountStatus) -> bool {
        let status_str = status.as_str();
        {
            let mut last = self.last.lock().expect("status dedup lock");
            if last.get(account_id).is_some_and(|seen| *seen == status_str) {
                return false;
            }
            last.insert(account_id.to_owned(), status_str);
        }
        self.emit_status(account_id, status)
    }

    /// Emits even when the status equals the last emitted one. Used when
    /// data changed without a status change (an incremental poll applied
    /// new records), so listeners know to refresh.
    pub fn notify(&self, account_id: &str, status: AccountStatus) -> bool {
        self.last
            .lock()
            .expect("status dedup lock")
            .insert(account_id.to_owned(), status.as_str());
        self.emit_status(account_id, status)
    }

    fn emit_status(&self, account_id: &str, status: AccountStatus) -> bool {
        let payload = AccountStatusPayload {
            account_id: account_id.to_owned(),
            status: status.as_str(),
        };
        match serde_json::to_value(&payload) {
            Ok(payload) => {
                (self.emit)(ACCOUNT_STATUS_EVENT, payload);
                true
            }
            Err(_) => false,
        }
    }
}
