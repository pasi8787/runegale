//! Integration tests for the Tauri event adapters (#62).
//!
//! The adapters bridge the sync crate's [`ProgressSink`] and account-status
//! transitions onto a generic emitter callback, so these tests exercise the
//! real bridging code with a recording fake instead of a Tauri window.

use std::sync::Mutex;

use runegale_domain::AccountStatus;
use runegale_sync::{
    AccountStatusEvents, AccountStatusPayload, EventEmit, InitialPhase, ProgressEvent,
    ProgressSink, SyncProgressPayload, TauriProgressSink,
};

#[derive(Default)]
struct Recorder {
    events: Vec<(String, serde_json::Value)>,
}

fn fake_emitter() -> (EventEmit, std::sync::Arc<Mutex<Recorder>>) {
    let recorder = std::sync::Arc::new(Mutex::new(Recorder::default()));
    let sink_recorder = recorder.clone();
    let emit: EventEmit = std::sync::Arc::new(move |event: &str, payload: serde_json::Value| {
        sink_recorder
            .lock()
            .unwrap()
            .events
            .push((event.to_owned(), payload));
    });
    (emit, recorder)
}

fn recorded(recorder: &std::sync::Arc<Mutex<Recorder>>) -> Vec<(String, serde_json::Value)> {
    std::mem::take(&mut recorder.lock().unwrap().events)
}

#[test]
fn progress_sink_emits_phase_fetched_and_estimate() {
    let (emit, recorder) = fake_emitter();
    let sink = TauriProgressSink::new(emit);

    sink.on_progress(ProgressEvent {
        phase: InitialPhase::ProfileLabels,
        fetched: 0,
        total_estimate: 0,
    });
    sink.on_progress(ProgressEvent {
        phase: InitialPhase::ThreadIndex,
        fetched: 42,
        total_estimate: 100,
    });
    sink.on_progress(ProgressEvent {
        phase: InitialPhase::ThreadMetadata,
        fetched: 7,
        total_estimate: 100,
    });

    let events = recorded(&recorder);
    assert_eq!(events.len(), 3, "one event per progress callback");
    let expected_phases = ["profile_labels", "thread_index", "thread_metadata"];
    for (index, (name, payload)) in events.iter().enumerate() {
        assert_eq!(name, "sync://progress");
        let expected = SyncProgressPayload {
            phase: expected_phases[index],
            fetched: [0, 42, 7][index],
            total_estimate: [0, 100, 100][index],
        };
        assert_eq!(
            serde_json::to_value(&expected).unwrap(),
            *payload,
            "payload carries only phase, fetched and total_estimate"
        );
    }
}

#[test]
fn notify_re_emits_unchanged_status_without_breaking_dedup() {
    let (emit, recorder) = fake_emitter();
    let status = AccountStatusEvents::new(emit);

    assert!(status.transition("acct-1", AccountStatus::UpToDate));
    assert!(
        status.notify("acct-1", AccountStatus::UpToDate),
        "data-changed notifications bypass dedup"
    );
    assert!(
        !status.transition("acct-1", AccountStatus::UpToDate),
        "dedup memory stays accurate after notify"
    );

    let events = recorded(&recorder);
    assert_eq!(events.len(), 2, "one transition plus one notify");
    for (name, payload) in &events {
        assert_eq!(name, "account://status");
        assert_eq!(payload["status"], serde_json::json!("up_to_date"));
    }
}

#[test]
fn status_transitions_emit_events_in_order() {
    let (emit, recorder) = fake_emitter();
    let transitions = AccountStatusEvents::new(emit);

    assert!(transitions.transition("acct-1", AccountStatus::Syncing));
    assert!(
        !transitions.transition("acct-1", AccountStatus::Syncing),
        "a repeated status is not re-emitted"
    );
    assert!(transitions.transition("acct-1", AccountStatus::UpToDate));
    assert!(transitions.transition("acct-2", AccountStatus::ReauthRequired));

    let events = recorded(&recorder);
    assert_eq!(events.len(), 3, "deduplicated transitions only");
    let expected = [
        ("acct-1", "syncing"),
        ("acct-1", "up_to_date"),
        ("acct-2", "reauth_required"),
    ];
    for (index, (name, payload)) in events.iter().enumerate() {
        assert_eq!(name, "account://status");
        let (account_id, status) = expected[index];
        let expected_payload = AccountStatusPayload {
            account_id: account_id.to_owned(),
            status,
        };
        assert_eq!(serde_json::to_value(&expected_payload).unwrap(), *payload);
        let keys: Vec<&String> = payload.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            vec![&"account_id".to_owned(), &"status".to_owned()],
            "payload is domain-only: no tokens, no prose"
        );
    }
}
