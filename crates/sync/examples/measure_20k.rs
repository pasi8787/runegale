//! Synthetic large-mailbox measurement harness for the #60 open question
//! ("quota vs. 20k-message initial sync — measure").
//!
//! Drives [`InitialSync`] end-to-end against a generated corpus over a temp
//! SQLite database. Per-call `--latency-ms` sleep models real Gmail RTT so the
//! run approximates production pacing; `--latency-ms 0` isolates engine + DB
//! + decode cost.
//!
//! Only the list/get hot paths are charged latency, matching
//! the real call profile: about N/100 `threads.list` calls, plus N `threads.get`
//! calls, for N threads.
//!
//! Usage:
//!   cargo run -p runegale-sync --release --example measure_20k -- \
//!     --threads 20000 --messages-per-thread 2 --latency-ms 250

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryPage, Label, Message, MessageBodyData, MessageFormat, MessageHeader,
    MessagePage, MessagePart, Profile, Thread, ThreadPage,
};
use runegale_store::{AccountRepo, open_db};
use runegale_sync::{InitialPhase, InitialSync, ProgressEvent, ProgressSink};

const LOREM: &str = "The quarterly report is attached for review. Metrics improved across all regions this period and the team agrees the roadmap should reflect the new priorities before the next planning cycle begins. Please share feedback by the end of the week so we can incorporate changes into the final draft. Thanks for all the hard work and continued collaboration on making this product better for our users everywhere. ";

struct SyntheticApi {
    threads: usize,
    messages_per_thread: usize,
    latency: Duration,
    list_calls: Mutex<usize>,
    get_calls: Mutex<usize>,
}

impl SyntheticApi {
    fn message(&self, thread_idx: usize, msg_idx: usize) -> Message {
        let id = format!("m-{thread_idx}-{msg_idx}");
        let mut body_text = String::with_capacity(LOREM.len() * 3);
        for _ in 0..3 {
            body_text.push_str(LOREM);
        }
        let label_ids =
            if msg_idx.is_multiple_of(3) { vec!["INBOX".to_owned(), "UNREAD".to_owned()] } else { vec!["INBOX".to_owned()] };
        let mut payload = MessagePart {
            part_id: Some("0".to_owned()),
            mime_type: Some("text/plain".to_owned()),
            filename: None,
            headers: vec![
                MessageHeader { name: "Subject".to_owned(), value: format!("Mail {id}") },
                MessageHeader {
                    name: "Content-Type".to_owned(),
                    value: "text/plain; charset=\"UTF-8\"".to_owned(),
                },
            ],
            body: Some(MessageBodyData {
                attachment_id: None,
                size: Some(body_text.len() as u64),
                data: Some(STANDARD.encode(&body_text)),
            }),
            parts: vec![],
        };
        if thread_idx.is_multiple_of(10) {
            payload.parts.push(MessagePart {
                part_id: Some("1".to_owned()),
                mime_type: Some("application/pdf".to_owned()),
                filename: Some(format!("report-{thread_idx}.pdf")),
                headers: vec![MessageHeader {
                    name: "Content-Disposition".to_owned(),
                    value: "attachment; filename=\"report.pdf\"".to_owned(),
                }],
                body: Some(MessageBodyData {
                    attachment_id: Some(format!("att-{thread_idx}")),
                    size: Some(102_400),
                    data: None,
                }),
                parts: vec![],
            });
        }
        Message {
            id,
            thread_id: format!("t-{thread_idx}"),
            snippet: Some(body_text.chars().take(120).collect()),
            history_id: Some(format!("h-{thread_idx}-{msg_idx}")),
            label_ids,
            internal_date: Some(
                (1_700_000_000_000u64 + thread_idx as u64 * 60_000 + msg_idx as u64).to_string(),
            ),
            payload: Some(payload),
        }
    }

    fn thread(&self, idx: usize) -> Thread {
        Thread {
            id: format!("t-{idx}"),
            history_id: Some(format!("h-{idx}")),
            messages: (0..self.messages_per_thread).map(|m| self.message(idx, m)).collect(),
        }
    }

    async fn charge(&self) {
        if !self.latency.is_zero() {
            tokio::time::sleep(self.latency).await;
        }
    }
}

impl GmailApi for SyntheticApi {
    async fn profile(&self) -> Result<Profile, ApiError> {
        Ok(Profile {
            email_address: "measure@example.com".to_owned(),
            messages_total: (self.threads * self.messages_per_thread) as u64,
            threads_total: self.threads as u64,
            history_id: "h-start".to_owned(),
        })
    }

    async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
        Ok(vec![
            Label { id: "INBOX".to_owned(), name: "Inbox".to_owned(), kind: Some("system".to_owned()), message_list_visibility: None, label_list_visibility: None },
            Label { id: "UNREAD".to_owned(), name: "Unread".to_owned(), kind: Some("system".to_owned()), message_list_visibility: None, label_list_visibility: None },
        ])
    }

    async fn list_threads(
        &self,
        _query: &str,
        page_token: Option<&str>,
        page_size: u32,
    ) -> Result<ThreadPage, ApiError> {
        self.charge().await;
        *self.list_calls.lock().unwrap() += 1;
        let start = page_token.and_then(|t| t.parse::<usize>().ok()).unwrap_or(0);
        let end = start.saturating_add(page_size as usize).min(self.threads);
        // Gmail list responses carry threads without message payloads.
        let threads: Vec<Thread> = (start..end)
            .map(|i| Thread { id: format!("t-{i}"), history_id: Some(format!("h-{i}")), messages: vec![] })
            .collect();
        let next = if end < self.threads { Some(end.to_string()) } else { None };
        Ok(ThreadPage { threads, next_page_token: next, result_size_estimate: Some(self.threads as u64) })
    }

    async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
        self.charge().await;
        *self.get_calls.lock().unwrap() += 1;
        let idx: usize = id
            .strip_prefix("t-")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| ApiError::new(ApiErrorCode::NotFound, BTreeMap::new()))?;
        if idx >= self.threads {
            return Err(ApiError::new(ApiErrorCode::NotFound, BTreeMap::new()));
        }
        Ok(self.thread(idx))
    }

    async fn list_messages(
        &self,
        _query: &str,
        _page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        Ok(MessagePage { messages: vec![], next_page_token: None, result_size_estimate: None })
    }

    async fn get_message(&self, _id: &str, _format: MessageFormat) -> Result<Message, ApiError> {
        Err(ApiError::new(ApiErrorCode::Network, BTreeMap::new()))
    }

    async fn list_history(
        &self,
        _start_history_id: &str,
        _page_token: Option<&str>,
    ) -> Result<HistoryPage, ApiError> {
        Ok(HistoryPage { history: vec![], next_page_token: None, history_id: None })
    }
}

struct TimingSink {
    first_seen: Mutex<HashMap<u8, Instant>>,
    last_phase: Mutex<InitialPhase>,
    milestones_every: u64,
}

impl ProgressSink for TimingSink {
    fn on_progress(&self, event: ProgressEvent) {
        let mut first = self.first_seen.lock().unwrap();
        first.entry(event.phase as u8).or_insert_with(Instant::now);
        drop(first);
        let phase_changed = {
            let mut last = self.last_phase.lock().unwrap();
            if *last != event.phase {
                *last = event.phase;
                true
            } else {
                false
            }
        };
        if phase_changed || (event.fetched > 0 && event.fetched.is_multiple_of(self.milestones_every)) {
            println!(
                "[progress] {:?} fetched={} estimate={}",
                event.phase, event.fetched, event.total_estimate
            );
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut threads = 20_000usize;
    let mut messages_per_thread = 2usize;
    let mut latency_ms: u64 = 0;
    let mut db_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--threads" => {
                threads = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--messages-per-thread" => {
                messages_per_thread = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--latency-ms" => {
                latency_ms = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--db" => {
                db_path = Some(args[i + 1].clone().into());
                i += 1;
            }
            other => panic!("unknown arg {other}"),
        }
        i += 1;
    }

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(run(threads, messages_per_thread, latency_ms, db_path));
}

async fn run(threads: usize, messages_per_thread: usize, latency_ms: u64, db_path: Option<PathBuf>) {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = db_path.unwrap_or_else(|| tmp.path().join("measure.sqlite3"));
    let mut conn = open_db(&db_path).unwrap();
    AccountRepo::upsert(
        &conn,
        &Account {
            id: "acct-measure".to_owned(),
            provider: Provider::Gmail,
            email: "measure@example.com".to_owned(),
            display_name: "Measure".to_owned(),
            status: AccountStatus::Connected,
        },
    )
    .expect("seed account");
    let api = Arc::new(SyntheticApi {
        threads,
        messages_per_thread,
        latency: Duration::from_millis(latency_ms),
        list_calls: Mutex::new(0),
        get_calls: Mutex::new(0),
    });
    let sink = TimingSink {
        first_seen: Mutex::new(HashMap::new()),
        last_phase: Mutex::new(InitialPhase::ProfileLabels),
        milestones_every: 2_000,
    };

    let start = Instant::now();
    let report = InitialSync::new(&*api, &mut conn, "acct-measure", &sink)
        .with_page_size(100)
        .run()
        .await
        .expect("initial sync failed");
    let total = start.elapsed();

    let first = sink.first_seen.lock().unwrap().clone();
    let between = |a: InitialPhase, b: InitialPhase| {
        first
            .get(&(b as u8))
            .zip(first.get(&(a as u8)))
            .map(|(end, start)| end.saturating_duration_since(*start).as_millis())
            .unwrap_or(0)
    };
    let phase_a_ms = between(InitialPhase::ProfileLabels, InitialPhase::ThreadIndex);
    let phase_b_ms = between(InitialPhase::ThreadIndex, InitialPhase::MessageBodies);
    let phase_c_ms = first
        .get(&(InitialPhase::MessageBodies as u8))
        .map(|c| total.saturating_sub(c.saturating_duration_since(start)).as_millis())
        .unwrap_or(0);

    let (msg_count, thread_count, part_count): (u64, u64, u64) = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM messages), (SELECT COUNT(*) FROM threads), (SELECT COUNT(*) FROM message_parts)",
            [],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64, row.get::<_, i64>(2)? as u64)),
        )
        .unwrap();
    let fts_hits: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'quarterly'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|n| n as u64)
        .unwrap_or(u64::MAX);

    println!();
    println!("=== measurement: threads={threads} msgs/thread={messages_per_thread} latency={latency_ms}ms ===");
    println!(
        "report: indexed={} stored={}",
        report.threads_indexed, report.messages_stored
    );
    println!(
        "api calls: threads.list={} threads.get={}",
        *api.list_calls.lock().unwrap(),
        *api.get_calls.lock().unwrap()
    );
    println!("phase A (profile+labels): {phase_a_ms} ms");
    println!("phase B (thread index):   {phase_b_ms} ms");
    println!("phase C (message bodies): {phase_c_ms} ms");
    println!("TOTAL wall-clock:         {} ms", total.as_millis());
    let secs = total.as_secs_f64().max(1e-9);
    println!(
        "throughput: {:.0} messages/s, {:.1} threads/s",
        msg_count as f64 / secs,
        thread_count as f64 / secs
    );
    println!("db rows: messages={msg_count} threads={thread_count} parts={part_count}");
    println!("fts 'quarterly' hits: {fts_hits} (expect {msg_count})");
    println!("db size: {:.1} MB", std::fs::metadata(&db_path).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0));
}