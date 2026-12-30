use runegale_domain::{Account, AccountStatus, Provider};
use runegale_store::{
    open_db, AccountRepo, LabelRecord, LabelRepo, MessageLabelRepo, MessageRecord, MessageRepo,
    PageCursor, ParseStatus, PartRecord, PartRepo, RawState, SyncStateRepo, ThreadRecord,
    ThreadRepo,
};
use rusqlite::Connection;

struct TempDb {
    #[expect(dead_code, reason = "owns the TempDir for the test's lifetime")]
    dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl TempDb {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runegale.sqlite3");
        Self { dir, path }
    }
}

fn setup() -> (TempDb, Connection) {
    let db = TempDb::new();
    let conn = open_db(&db.path).expect("open_db");
    (db, conn)
}

fn seed_account(conn: &Connection, id: &str) {
    AccountRepo::upsert(
        conn,
        &Account {
            id: id.to_string(),
            provider: Provider::Gmail,
            email: format!("{id}@example.com"),
            display_name: id.to_uppercase(),
            status: AccountStatus::UpToDate,
        },
    )
    .expect("seed account");
}

fn seed_thread(conn: &Connection, account_id: &str, id: &str, latest_date_ms: i64) {
    ThreadRepo::upsert(
        conn,
        &ThreadRecord {
            id: id.to_string(),
            account_id: account_id.to_string(),
            provider_thread_id: format!("prov-{id}"),
            subject: format!("Subject {id}"),
            snippet: format!("Snippet {id}"),
            latest_date_ms,
            sync_order: 0,
        },
    )
    .expect("seed thread");
}

fn seed_message(
    conn: &Connection,
    account_id: &str,
    thread_id: &str,
    provider_id: &str,
    date_ms: i64,
) -> i64 {
    MessageRepo::upsert(
        conn,
        &MessageRecord {
            account_id: account_id.to_string(),
            thread_id: thread_id.to_string(),
            provider_message_id: provider_id.to_string(),
            subject: format!("Re: {provider_id}"),
            senders: vec!["alice@example.com".to_string()],
            date_ms,
            snippet: "snippet".to_string(),
            raw: None,
            raw_state: RawState::Absent,
            parse_status: ParseStatus::Pending,
        },
    )
    .expect("seed message")
}

#[test]
fn thread_list_orders_by_latest_date_desc() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-old", 1_000);
    seed_thread(&conn, "acc-1", "thr-new", 3_000);
    seed_thread(&conn, "acc-1", "thr-mid", 2_000);

    let list = ThreadRepo::list(&conn, "acc-1", 10, None).expect("list threads");
    let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["thr-new", "thr-mid", "thr-old"]);
}

#[test]
fn unread_count_reflects_unread_label_membership() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-1", 2_000);
    seed_message(&conn, "acc-1", "thr-1", "gmsg-1", 2_000);
    seed_message(&conn, "acc-1", "thr-1", "gmsg-2", 1_000);

    let thread = ThreadRepo::get(&conn, "acc-1", "prov-thr-1")
        .expect("get thread")
        .expect("thread exists");
    assert_eq!(
        thread.unread_count, 0,
        "no UNREAD membership means no badge source"
    );
    let messages = MessageRepo::list_by_thread(&conn, "thr-1").expect("list messages");
    assert!(messages.iter().all(|m| !m.unread));

    LabelRepo::upsert(
        &conn,
        &LabelRecord {
            id: "lbl-unread".to_string(),
            account_id: "acc-1".to_string(),
            provider_label_id: LabelRepo::UNREAD_PROVIDER_LABEL_ID.to_string(),
            name: "UNREAD".to_string(),
            kind: "system".to_string(),
        },
    )
    .expect("upsert unread label");

    MessageLabelRepo::add(&conn, "acc-1", "gmsg-1", "lbl-unread").expect("add UNREAD to gmsg-1");
    let messages = MessageRepo::list_by_thread(&conn, "thr-1").expect("list messages");
    let gmsg1 = messages
        .iter()
        .find(|m| m.provider_message_id == "gmsg-1")
        .expect("gmsg-1");
    let gmsg2 = messages
        .iter()
        .find(|m| m.provider_message_id == "gmsg-2")
        .expect("gmsg-2");
    assert!(gmsg1.unread);
    assert!(!gmsg2.unread);
    let thread = ThreadRepo::get(&conn, "acc-1", "prov-thr-1")
        .expect("get thread")
        .expect("thread exists");
    assert_eq!(thread.unread_count, 1, "badge fires at unread_count >= 1");

    MessageLabelRepo::add(&conn, "acc-1", "gmsg-2", "lbl-unread").expect("add UNREAD to gmsg-2");
    let thread = ThreadRepo::get(&conn, "acc-1", "prov-thr-1")
        .expect("get thread")
        .expect("thread exists");
    assert_eq!(thread.unread_count, 2);

    MessageLabelRepo::remove(&conn, "acc-1", "gmsg-1", "lbl-unread").expect("remove UNREAD");
    MessageLabelRepo::remove(&conn, "acc-1", "gmsg-2", "lbl-unread").expect("remove UNREAD");
    let messages = MessageRepo::list_by_thread(&conn, "thr-1").expect("list messages");
    assert!(messages.iter().all(|m| !m.unread));
    let thread = ThreadRepo::get(&conn, "acc-1", "prov-thr-1")
        .expect("get thread")
        .expect("thread exists");
    assert_eq!(thread.unread_count, 0, "0 unread means no badge");
}

#[test]
fn message_upsert_is_idempotent_on_replay() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-1", 2_000);

    let record = MessageRecord {
        account_id: "acc-1".to_string(),
        thread_id: "thr-1".to_string(),
        provider_message_id: "gmsg-replay".to_string(),
        subject: "First pass".to_string(),
        senders: vec!["alice@example.com".to_string()],
        date_ms: 2_000,
        snippet: "first".to_string(),
        raw: Some(b"raw mime".to_vec()),
        raw_state: RawState::Stored,
        parse_status: ParseStatus::Parsed,
    };
    let first_id = MessageRepo::upsert(&conn, &record).expect("first upsert");

    let replay = MessageRecord {
        subject: "Second pass".to_string(),
        snippet: "second".to_string(),
        ..record.clone()
    };
    let second_id = MessageRepo::upsert(&conn, &replay).expect("replay upsert");

    assert_eq!(first_id, second_id, "replay must not create a second row");
    let messages = MessageRepo::list_by_thread(&conn, "thr-1").expect("list messages");
    assert_eq!(
        messages.len(),
        1,
        "same Gmail id twice leaves exactly one row"
    );
    assert_eq!(messages[0].subject, "Second pass");
    assert_eq!(messages[0].raw_state, RawState::Stored);
    assert_eq!(messages[0].parse_status, ParseStatus::Parsed);
}

#[test]
fn thread_list_pagination_cursor_returns_next_page() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    for (id, date) in [
        ("thr-5", 5_000),
        ("thr-4", 4_000),
        ("thr-3", 3_000),
        ("thr-2", 2_000),
        ("thr-1", 1_000),
    ] {
        seed_thread(&conn, "acc-1", id, date);
    }

    let mut collected: Vec<String> = Vec::new();
    let mut cursor = None;
    loop {
        let page = ThreadRepo::list(&conn, "acc-1", 2, cursor.as_ref()).expect("list page");
        if page.is_empty() {
            break;
        }
        let last = page.last().expect("non-empty page");
        cursor = Some(PageCursor {
            latest_date_ms: last.latest_date_ms,
            sync_order: last.sync_order,
        });
        collected.extend(page.into_iter().map(|t| t.id));
    }

    assert_eq!(collected, ["thr-5", "thr-4", "thr-3", "thr-2", "thr-1"]);

    let single = ThreadRepo::list(&conn, "acc-1", 1, None).expect("first page");
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].id, "thr-5");
}

#[test]
fn threads_list_query_returns_paginated_page_in_desc_order() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    for (id, date) in [
        ("thr-5", 5_000),
        ("thr-4", 4_000),
        ("thr-3", 3_000),
        ("thr-2", 2_000),
        ("thr-1", 1_000),
    ] {
        seed_thread(&conn, "acc-1", id, date);
        MessageRepo::upsert(
            &conn,
            &MessageRecord {
                account_id: "acc-1".to_string(),
                thread_id: id.to_string(),
                provider_message_id: format!("gmsg-{id}"),
                subject: format!("Re: {id}"),
                senders: vec![format!("sender-{id}@example.com")],
                date_ms: date,
                snippet: format!("snippet {id}"),
                raw: None,
                raw_state: RawState::Absent,
                parse_status: ParseStatus::Pending,
            },
        )
        .expect("seed message");
    }

    let first = ThreadRepo::list_items(&conn, "acc-1", None, 2, None).expect("first page");
    let ids: Vec<&str> = first.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["thr-5", "thr-4"], "newest-first by latest_date_ms");
    assert_eq!(
        first[0].senders,
        ["sender-thr-5@example.com"],
        "representative sender comes from the thread's newest message"
    );
    assert_eq!(first[0].subject, "Subject thr-5");
    assert_eq!(first[0].latest_date_ms, 5_000);
    assert_eq!(first[0].unread_count, 0);

    let last_of_first = first.last().expect("non-empty page");
    let cursor = PageCursor {
        latest_date_ms: last_of_first.latest_date_ms,
        sync_order: last_of_first.sync_order,
    };
    let second =
        ThreadRepo::list_items(&conn, "acc-1", None, 2, Some(&cursor)).expect("second page");
    let ids: Vec<&str> = second.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["thr-3", "thr-2"]);

    let third = ThreadRepo::list_items(
        &conn,
        "acc-1",
        None,
        2,
        Some(&PageCursor {
            latest_date_ms: second.last().expect("non-empty page").latest_date_ms,
            sync_order: second.last().expect("non-empty page").sync_order,
        }),
    )
    .expect("third page");
    let ids: Vec<&str> = third.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["thr-1"]);

    let empty = ThreadRepo::list_items(
        &conn,
        "acc-1",
        None,
        2,
        Some(&PageCursor {
            latest_date_ms: 1_000,
            sync_order: 0,
        }),
    )
    .expect("past-the-end page");
    assert!(empty.is_empty());
}

#[test]
fn threads_list_orders_same_date_ties_by_sync_order() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    // ADR 0010: threads whose dates have not arrived yet keep their list
    // position via sync_order; ties must not collapse into an arbitrary order.
    for (id, sync_order) in [("thr-a", 0i64), ("thr-b", 1), ("thr-c", 2)] {
        ThreadRepo::upsert(
            &conn,
            &ThreadRecord {
                id: id.to_string(),
                account_id: "acc-1".to_string(),
                provider_thread_id: format!("prov-{id}"),
                subject: String::new(),
                snippet: String::new(),
                latest_date_ms: 0,
                sync_order,
            },
        )
        .expect("seed thread");
    }

    let page = ThreadRepo::list_items(&conn, "acc-1", None, 2, None).expect("first page");
    let ids: Vec<&str> = page.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["thr-a", "thr-b"]);

    let cursor = PageCursor {
        latest_date_ms: page.last().expect("non-empty page").latest_date_ms,
        sync_order: page.last().expect("non-empty page").sync_order,
    };
    let rest = ThreadRepo::list_items(&conn, "acc-1", None, 2, Some(&cursor)).expect("second page");
    let ids: Vec<&str> = rest.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        ["thr-c"],
        "the cursor must resume after the tie-break key, not repeat it"
    );
}

#[test]
fn upsert_metadata_never_downgrades_a_cached_body() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-1", 1_000);
    let raw = b"raw mime".to_vec();
    MessageRepo::upsert(
        &conn,
        &MessageRecord {
            account_id: "acc-1".to_string(),
            thread_id: "thr-1".to_string(),
            provider_message_id: "gmsg-1".to_string(),
            subject: "Old subject".to_string(),
            senders: vec!["old@example.com".to_string()],
            date_ms: 1_000,
            snippet: "old snippet".to_string(),
            raw: Some(raw.clone()),
            raw_state: RawState::Stored,
            parse_status: ParseStatus::Parsed,
        },
    )
    .expect("seed stored message");

    // A metadata refresh (initial phase C, incremental poll) updates display
    // fields without touching the cached body (ADR 0010).
    MessageRepo::upsert_metadata(
        &conn,
        &MessageRecord {
            account_id: "acc-1".to_string(),
            thread_id: "thr-1".to_string(),
            provider_message_id: "gmsg-1".to_string(),
            subject: "New subject".to_string(),
            senders: vec!["new@example.com".to_string()],
            date_ms: 2_000,
            snippet: "new snippet".to_string(),
            raw: None,
            raw_state: RawState::Absent,
            parse_status: ParseStatus::Pending,
        },
    )
    .expect("metadata upsert");

    let (subject, raw_state, stored_raw): (String, String, Option<Vec<u8>>) = conn
        .query_row(
            "SELECT subject, raw_state, raw FROM messages
             WHERE account_id = 'acc-1' AND provider_message_id = 'gmsg-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("message row");
    assert_eq!(subject, "New subject");
    assert_eq!(raw_state, RawState::Stored.as_str());
    assert_eq!(
        stored_raw,
        Some(raw),
        "the cached body must survive a metadata refresh"
    );
}

#[test]
fn threads_list_probe_fetch_reveals_whether_another_page_follows() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    for (id, date) in [("thr-3", 3_000), ("thr-2", 2_000), ("thr-1", 1_000)] {
        seed_thread(&conn, "acc-1", id, date);
    }

    // The command page size is 2, so it probes with limit 3: a probe that
    // fills all 3 rows means more pages follow, a short probe ends the list.
    let page_limit: i64 = 2;
    let probe_limit = page_limit + 1;

    let first_probe =
        ThreadRepo::list_items(&conn, "acc-1", None, probe_limit, None).expect("first probe");
    assert_eq!(
        first_probe.len(),
        3,
        "probe sees the extra row past the page"
    );
    assert!(
        first_probe.len() as i64 > page_limit,
        "extra row => more pages"
    );

    let last_of_page = &first_probe[usize::try_from(page_limit).expect("page limit >= 1") - 1];
    let cursor = PageCursor {
        latest_date_ms: last_of_page.latest_date_ms,
        sync_order: last_of_page.sync_order,
    };
    let second_probe = ThreadRepo::list_items(&conn, "acc-1", None, probe_limit, Some(&cursor))
        .expect("second probe");
    assert_eq!(
        second_probe.len(),
        1,
        "final page returns only the remainder"
    );
    assert!(
        (second_probe.len() as i64) <= page_limit,
        "short probe => no cursor advertised"
    );
}

#[test]
fn threads_list_query_filters_threads_by_location_label_membership() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-inbox", 3_000);
    seed_thread(&conn, "acc-1", "thr-sent", 2_000);
    seed_thread(&conn, "acc-1", "thr-bare", 1_000);
    seed_message(&conn, "acc-1", "thr-inbox", "gmsg-thr-inbox", 3_000);
    seed_message(&conn, "acc-1", "thr-sent", "gmsg-thr-sent", 2_000);
    seed_message(&conn, "acc-1", "thr-bare", "gmsg-thr-bare", 1_000);

    for (id, provider_label_id, name) in [
        ("lbl-inbox", "INBOX", "Inbox"),
        ("lbl-sent", "SENT", "Sent Mail"),
    ] {
        LabelRepo::upsert(
            &conn,
            &LabelRecord {
                id: id.to_string(),
                account_id: "acc-1".to_string(),
                provider_label_id: provider_label_id.to_string(),
                name: name.to_string(),
                kind: "system".to_string(),
            },
        )
        .expect("upsert label");
    }
    MessageLabelRepo::add(&conn, "acc-1", "gmsg-thr-inbox", "lbl-inbox")
        .expect("label inbox message");
    MessageLabelRepo::add(&conn, "acc-1", "gmsg-thr-sent", "lbl-sent").expect("label sent message");

    let inbox =
        ThreadRepo::list_items(&conn, "acc-1", Some("INBOX"), 10, None).expect("inbox page");
    let ids: Vec<&str> = inbox.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        ["thr-inbox"],
        "only the thread carrying the INBOX label matches"
    );
    assert_eq!(
        inbox[0].senders,
        ["alice@example.com"],
        "filtered rows keep the representative sender"
    );

    let sent = ThreadRepo::list_items(&conn, "acc-1", Some("SENT"), 10, None).expect("sent page");
    let ids: Vec<&str> = sent.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        ["thr-sent"],
        "a label on another thread's message must not match"
    );

    let all = ThreadRepo::list_items(&conn, "acc-1", None, 10, None).expect("all threads");
    assert_eq!(all.len(), 3, "no location filter lists every thread");

    let unknown =
        ThreadRepo::list_items(&conn, "acc-1", Some("DRAFT"), 10, None).expect("unknown location");
    assert!(
        unknown.is_empty(),
        "unknown provider_label_id matches nothing"
    );
}

#[test]
fn part_and_label_repos_round_trip() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-1", 2_000);
    let message_id = seed_message(&conn, "acc-1", "thr-1", "gmsg-1", 2_000);

    PartRepo::upsert(
        &conn,
        &PartRecord {
            id: "part-1".to_string(),
            message_id: message_id.to_string(),
            mime_type: "text/plain".to_string(),
            part_order: 0,
            body: "inline body".to_string(),
            is_attachment: false,
            file_name: None,
        },
    )
    .expect("upsert inline part");
    PartRepo::upsert(
        &conn,
        &PartRecord {
            id: "part-2".to_string(),
            message_id: message_id.to_string(),
            mime_type: "application/pdf".to_string(),
            part_order: 1,
            body: String::new(),
            is_attachment: true,
            file_name: Some("report.pdf".to_string()),
        },
    )
    .expect("upsert attachment");

    let parts = PartRepo::list_by_message(&conn, message_id).expect("list parts");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].body, "inline body");
    assert!(!parts[0].is_attachment);
    assert!(parts[1].is_attachment);
    assert_eq!(parts[1].file_name.as_deref(), Some("report.pdf"));

    LabelRepo::upsert(
        &conn,
        &LabelRecord {
            id: "lbl-inbox".to_string(),
            account_id: "acc-1".to_string(),
            provider_label_id: "INBOX".to_string(),
            name: "Inbox".to_string(),
            kind: "system".to_string(),
        },
    )
    .expect("upsert label");
    let label = LabelRepo::get_by_provider_id(&conn, "acc-1", "INBOX")
        .expect("get label")
        .expect("label exists");
    assert_eq!(label.name, "Inbox");

    let state = SyncStateRepo::ensure(&conn, "acc-1").expect("ensure sync state");
    assert_eq!(state.account_id, "acc-1");
    assert!(state.history_id.is_none());
    assert_eq!(state.progress_json, "{}");
}
#[test]
fn thread_get_returns_messages_and_parts_newest_first() {
    let (_db, conn) = setup();
    seed_account(&conn, "acc-1");
    seed_thread(&conn, "acc-1", "thr-1", 3_000);
    seed_thread(&conn, "acc-1", "thr-other", 9_000);

    let seed_full_message = |provider_id: &str, date_ms: i64, thread_id: &str| -> i64 {
        MessageRepo::upsert(
            &conn,
            &MessageRecord {
                account_id: "acc-1".to_string(),
                thread_id: thread_id.to_string(),
                provider_message_id: provider_id.to_string(),
                subject: format!("Re: {provider_id}"),
                senders: vec!["alice@example.com".to_string()],
                date_ms,
                snippet: "snippet".to_string(),
                raw: Some(format!("raw-{provider_id}").into_bytes()),
                raw_state: RawState::Stored,
                parse_status: ParseStatus::Parsed,
            },
        )
        .expect("seed full message")
    };
    let old_id = seed_full_message("gmsg-old", 1_000, "thr-1");
    let new_id = seed_full_message("gmsg-new", 3_000, "thr-1");
    let other_id = seed_full_message("gmsg-other", 9_000, "thr-other");

    PartRepo::upsert(
        &conn,
        &PartRecord {
            id: "part-old".to_string(),
            message_id: old_id.to_string(),
            mime_type: "text/plain".to_string(),
            part_order: 0,
            body: "old body".to_string(),
            is_attachment: false,
            file_name: None,
        },
    )
    .expect("upsert old part");
    PartRepo::upsert(
        &conn,
        &PartRecord {
            id: "part-new-html".to_string(),
            message_id: new_id.to_string(),
            mime_type: "text/html".to_string(),
            part_order: 0,
            body: "<p>new body</p>".to_string(),
            is_attachment: false,
            file_name: None,
        },
    )
    .expect("upsert new html part");
    PartRepo::upsert(
        &conn,
        &PartRecord {
            id: "part-new-att".to_string(),
            message_id: new_id.to_string(),
            mime_type: "image/png".to_string(),
            part_order: 1,
            body: String::new(),
            is_attachment: true,
            file_name: Some("logo.png".to_string()),
        },
    )
    .expect("upsert new attachment part");

    let messages =
        MessageRepo::list_full_by_thread(&conn, "acc-1", "prov-thr-1").expect("list full thread");
    assert_eq!(
        messages.len(),
        2,
        "messages from other threads never leak into the read"
    );
    let provider_ids: Vec<&str> = messages
        .iter()
        .map(|m| m.summary.provider_message_id.as_str())
        .collect();
    assert_eq!(provider_ids, ["gmsg-new", "gmsg-old"], "newest first");
    assert_eq!(messages[0].raw.as_deref(), Some("raw-gmsg-new".as_bytes()));
    assert_eq!(messages[0].summary.date_ms, 3_000);
    assert_eq!(messages[1].summary.date_ms, 1_000);

    let new_parts = &messages[0].parts;
    assert_eq!(new_parts.len(), 2);
    assert_eq!(new_parts[0].body, "<p>new body</p>");
    assert!(!new_parts[0].is_attachment);
    assert_eq!(new_parts[1].file_name.as_deref(), Some("logo.png"));
    assert!(new_parts[1].is_attachment);
    assert_eq!(messages[1].parts.len(), 1);
    assert_eq!(messages[1].parts[0].body, "old body");
    assert_ne!(other_id, new_id);

    let foreign =
        MessageRepo::list_full_by_thread(&conn, "acc-other", "prov-thr-1").expect("foreign read");
    assert!(foreign.is_empty(), "another account's thread never leaks");
}

#[test]
fn account_list_returns_all_accounts_ordered_by_email() {
    let (_db, conn) = setup();
    assert!(AccountRepo::list(&conn).expect("list accounts").is_empty());

    seed_account(&conn, "acc-b");
    seed_account(&conn, "acc-a");

    let accounts = AccountRepo::list(&conn).expect("list accounts");
    let emails: Vec<&str> = accounts.iter().map(|a| a.email.as_str()).collect();
    assert_eq!(emails, vec!["acc-a@example.com", "acc-b@example.com"]);
    assert_eq!(accounts[0].id, "acc-a");
    assert_eq!(accounts[0].status, AccountStatus::UpToDate);
}
