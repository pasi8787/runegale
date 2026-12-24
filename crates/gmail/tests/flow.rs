mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MemoryVault, StubTokenServer, token_json};
use rusqlite::Connection;
use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode, Provider};
use runegale_gmail::api::{
    GmailApi, HistoryPage, Label, Message, MessageFormat, MessagePage, Profile, Thread,
    ThreadPage, TokenProvider,
};
use runegale_gmail::flow::{ApiFactory, ConnectFlow, OpenUrl, OpenUrlError};
use runegale_gmail::tokens::{Clock, system_time_ms};
use runegale_gmail::vault::{StoredToken, TokenVault};
use runegale_store::{AccountRepo, open_db};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct TempDb {
    #[expect(dead_code, reason = "keeps the database file alive")]
    dir: tempfile::TempDir,
    conn: Arc<Mutex<Connection>>,
}

impl TempDb {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_db(&dir.path().join("runegale.sqlite3")).expect("open db");
        Self {
            dir,
            conn: Arc::new(Mutex::new(conn)),
        }
    }
}

fn fixed_clock() -> Clock {
    Arc::new(|| 1_700_000_000_000)
}

fn stored_token(refresh_token: &str) -> StoredToken {
    StoredToken {
        refresh_token: refresh_token.to_owned(),
        scope: None,
        obtained_at: system_time_ms(),
    }
}

struct FakeGmailApi {
    email: String,
}

fn unused_endpoint() -> ApiError {
    ApiError::new(ApiErrorCode::NotFound, BTreeMap::new())
}

impl GmailApi for FakeGmailApi {
    async fn profile(&self) -> Result<Profile, ApiError> {
        Ok(Profile {
            email_address: self.email.clone(),
            messages_total: 0,
            threads_total: 0,
            history_id: "1".to_owned(),
        })
    }

    async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
        Err(unused_endpoint())
    }

    async fn list_threads(
        &self,
        _query: &str,
        _page_token: Option<&str>,
        _page_size: u32,
    ) -> Result<ThreadPage, ApiError> {
        Err(unused_endpoint())
    }

    async fn get_thread(&self, _id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
        Err(unused_endpoint())
    }

    async fn list_messages(
        &self,
        _query: &str,
        _page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        Err(unused_endpoint())
    }

    async fn get_message(&self, _id: &str, _format: MessageFormat) -> Result<Message, ApiError> {
        Err(unused_endpoint())
    }

    async fn list_history(
        &self,
        _start_history_id: &str,
        _page_token: Option<&str>,
    ) -> Result<HistoryPage, ApiError> {
        Err(unused_endpoint())
    }
}

fn unused_api_factory() -> ApiFactory<FakeGmailApi> {
    Arc::new(|_provider: Arc<dyn TokenProvider>| {
        unreachable!("token refresh never builds an API client")
    })
}

fn fake_api_factory(email: &str) -> ApiFactory<FakeGmailApi> {
    let email = email.to_owned();
    Arc::new(move |_provider: Arc<dyn TokenProvider>| FakeGmailApi {
        email: email.clone(),
    })
}

fn query_param(value: &str, name: &str) -> Option<String> {
    let query = value.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, val) = pair.split_once('=')?;
        (key == name).then(|| val.to_owned())
    })
}

fn consent_redirect(auth_url: &str) -> (u16, String) {
    let state = query_param(auth_url, "state").expect("state in consent URL");
    let redirect = query_param(auth_url, "redirect_uri").expect("redirect_uri in consent URL");
    let redirect = redirect.replace("%3A", ":").replace("%2F", "/");
    let port = redirect
        .trim_end_matches('/')
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .expect("loopback port in redirect_uri");
    (port, state)
}

async fn hit_loopback(port: u16, query: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to loopback listener");
    let request = format!(
        "GET /?{query} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nconnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write consent request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("read consent response");
    response
}

async fn complete_consent(port: u16, state: &str, code: &str) {
    let response = hit_loopback(port, &format!("code={code}&state={state}")).await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "consent response: {response}"
    );
}

async fn deny_consent(port: u16, state: &str) {
    hit_loopback(port, &format!("error=access_denied&state={state}")).await;
}

fn capture_open_url() -> (OpenUrl, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let open_url: OpenUrl = Arc::new(move |url: &str| {
        let _ = tx.send(url.to_owned());
        Ok(())
    });
    (open_url, rx)
}

#[tokio::test]
async fn add_flow_persists_account_and_vault_entry_and_returns_no_tokens() {
    let db = TempDb::new();
    let vault = MemoryVault::default();
    let server = StubTokenServer::start(vec![(
        200,
        token_json("access-token-1", 3600, Some("refresh-token-1"), None),
    )])
    .await;
    let (open_url, mut url_rx) = capture_open_url();
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        fake_api_factory("alice@example.com"),
        db.conn.clone(),
        open_url,
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_secs(10));
    let flow = Arc::new(flow);
    let task_flow = flow.clone();
    let handle = tokio::spawn(async move { task_flow.connect().await });

    let auth_url = url_rx.recv().await.expect("consent URL opened");
    let (port, state) = consent_redirect(&auth_url);
    complete_consent(port, &state, "grant-code-1").await;

    let account = handle
        .await
        .expect("connect task joins")
        .expect("connect succeeds");

    assert_eq!(account.provider, Provider::Gmail);
    assert_eq!(account.email, "alice@example.com");
    assert_eq!(account.display_name, "alice@example.com");
    assert_eq!(account.status, AccountStatus::Connected);
    assert_eq!(account.id.len(), 32);

    // Consent URL carries PKCE and offline access; the redirect targets the loopback.
    assert!(auth_url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
    assert!(auth_url.contains("client_id=test-client-id"));
    assert!(auth_url.contains("response_type=code"));
    assert!(auth_url.contains("code_challenge_method=S256"));
    assert!(auth_url.contains("access_type=offline"));
    assert!(auth_url.contains("prompt=consent"));
    assert!(auth_url.contains(&format!(
        "redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}"
    )));

    // The account row exists and the returned value carries no token material.
    let stored = AccountRepo::get(&db.conn.lock().expect("db lock"), &account.id)
        .expect("account lookup")
        .expect("account row");
    assert_eq!(stored.email, "alice@example.com");
    assert!(!format!("{account:?}").contains("access-token-1"));
    assert!(!format!("{account:?}").contains("refresh-token-1"));
    assert!(url_rx.try_recv().is_err());

    // The vault holds only the refresh token.
    let secret = vault.secret("alice@example.com");
    assert!(secret.contains("refresh-token-1"));
    assert!(!secret.contains("access-token-1"));

    // The token endpoint saw a single authorization-code exchange.
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.contains("grant_type=authorization_code"));
    assert!(requests[0].body.contains("code_verifier="));
    assert!(requests[0]
        .body
        .contains("client_secret=test-client-secret"));
}

#[tokio::test]
async fn revoked_refresh_token_sets_only_that_account_reauth_required() {
    let db = TempDb::new();
    let alice = Account {
        id: "acc-alice".to_owned(),
        provider: Provider::Gmail,
        email: "alice@example.com".to_owned(),
        display_name: "alice@example.com".to_owned(),
        status: AccountStatus::Connected,
    };
    let bob = Account {
        id: "acc-bob".to_owned(),
        provider: Provider::Gmail,
        email: "bob@example.com".to_owned(),
        display_name: "bob@example.com".to_owned(),
        status: AccountStatus::Connected,
    };
    AccountRepo::upsert(&db.conn.lock().expect("db lock"), &alice).expect("seed alice");
    AccountRepo::upsert(&db.conn.lock().expect("db lock"), &bob).expect("seed bob");

    let vault = MemoryVault::default();
    vault.seed("alice@example.com", &stored_token("refresh-token-alice"));
    vault.seed("bob@example.com", &stored_token("refresh-token-bob"));

    let server = StubTokenServer::start(vec![(
        400,
        r#"{"error":"invalid_grant","error_description":"Token has been revoked"}"#.to_owned(),
    )])
    .await;
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        unused_api_factory(),
        db.conn.clone(),
        Arc::new(|_url: &str| Ok(())),
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint());

    let account = flow
        .refresh(&alice.id)
        .await
        .expect("revoked grant resolves to reauth instead of failing the flow");
    assert_eq!(account.id, alice.id);
    assert_eq!(account.status, AccountStatus::ReauthRequired);

    // Only Alice's row flips; Bob keeps his status untouched.
    let alice_stored = AccountRepo::get(&db.conn.lock().expect("db lock"), &alice.id)
        .expect("lookup alice")
        .expect("alice row");
    assert_eq!(alice_stored.status, AccountStatus::ReauthRequired);
    let bob_stored = AccountRepo::get(&db.conn.lock().expect("db lock"), &bob.id)
        .expect("lookup bob")
        .expect("bob row");
    assert_eq!(bob_stored.status, AccountStatus::Connected);

    // The revoked grant is not deleted; reconnect replaces it.
    assert!(vault
        .secret("alice@example.com")
        .contains("refresh-token-alice"));
    assert!(vault
        .secret("bob@example.com")
        .contains("refresh-token-bob"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.contains("grant_type=refresh_token"));
    assert!(requests[0]
        .body
        .contains("client_secret=test-client-secret"));
}

#[tokio::test]
async fn reconnect_reruns_flow_for_existing_account() {
    let db = TempDb::new();
    let alice = Account {
        id: "acc-alice".to_owned(),
        provider: Provider::Gmail,
        email: "alice@example.com".to_owned(),
        display_name: "Alice".to_owned(),
        status: AccountStatus::ReauthRequired,
    };
    AccountRepo::upsert(&db.conn.lock().expect("db lock"), &alice).expect("seed alice");
    let alice_id = alice.id.clone();

    let vault = MemoryVault::default();
    vault.seed("alice@example.com", &stored_token("stale-refresh-token"));

    let server = StubTokenServer::start(vec![(
        200,
        token_json("access-token-2", 3600, Some("refresh-token-2"), None),
    )])
    .await;
    let (open_url, mut url_rx) = capture_open_url();
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        fake_api_factory("alice@example.com"),
        db.conn.clone(),
        open_url,
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_secs(10));
    let flow = Arc::new(flow);
    let task_flow = flow.clone();
    let handle = tokio::spawn(async move { task_flow.reconnect(&alice_id).await });

    let auth_url = url_rx.recv().await.expect("reconnect reopens consent");
    let (port, state) = consent_redirect(&auth_url);
    complete_consent(port, &state, "reconnect-code-1").await;

    let account = handle
        .await
        .expect("reconnect task joins")
        .expect("reconnect succeeds");
    assert_eq!(account.id, alice.id, "reconnect keeps the account id");
    assert_eq!(account.email, "alice@example.com");
    assert_eq!(account.status, AccountStatus::Connected);
    // The profile endpoint exposes no display name; the address replaces the stale one.
    assert_eq!(account.display_name, "alice@example.com");

    let stored = AccountRepo::get(&db.conn.lock().expect("db lock"), &alice.id)
        .expect("lookup alice")
        .expect("alice row");
    assert_eq!(stored.status, AccountStatus::Connected);

    // The stale refresh token is replaced by the new one.
    let secret = vault.secret("alice@example.com");
    assert!(secret.contains("refresh-token-2"));
    assert!(!secret.contains("stale-refresh-token"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.contains("grant_type=authorization_code"));
    assert!(url_rx.try_recv().is_err());
}

#[tokio::test]
async fn cancel_or_timeout_leaves_no_partial_account() {
    // Timeout: nobody completes the browser consent.
    let db = TempDb::new();
    let vault = MemoryVault::default();
    let server = StubTokenServer::start(vec![]).await;
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        unused_api_factory(),
        db.conn.clone(),
        Arc::new(|_url: &str| Ok(())),
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_millis(100));
    let error = flow
        .connect()
        .await
        .expect_err("waiting for consent must time out");
    assert_eq!(error.code(), "timeout");
    assert!(AccountRepo::list(&db.conn.lock().expect("db lock"))
        .expect("list accounts")
        .is_empty());
    assert!(vault
        .load("alice@example.com")
        .expect("vault load")
        .is_none());

    // Access denied: the browser comes back with an error instead of a code.
    let db = TempDb::new();
    let vault = MemoryVault::default();
    let server = StubTokenServer::start(vec![]).await;
    let (open_url, mut url_rx) = capture_open_url();
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        unused_api_factory(),
        db.conn.clone(),
        open_url,
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_secs(10));
    let flow = Arc::new(flow);
    let task_flow = flow.clone();
    let handle = tokio::spawn(async move { task_flow.connect().await });

    let auth_url = url_rx.recv().await.expect("consent URL opened");
    let (port, state) = consent_redirect(&auth_url);
    deny_consent(port, &state).await;

    let error = handle
        .await
        .expect("connect task joins")
        .expect_err("denied consent must fail");
    assert_eq!(error.code(), "cancelled");
    assert!(AccountRepo::list(&db.conn.lock().expect("db lock"))
        .expect("list accounts")
        .is_empty());
    assert!(vault
        .load("alice@example.com")
        .expect("vault load")
        .is_none());
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn reconnect_with_changed_google_account_rekeys_the_vault_entry() {
    let db = TempDb::new();
    let alice = Account {
        id: "acc-alice".to_owned(),
        provider: Provider::Gmail,
        email: "alice@example.com".to_owned(),
        display_name: "alice@example.com".to_owned(),
        status: AccountStatus::ReauthRequired,
    };
    AccountRepo::upsert(&db.conn.lock().expect("db lock"), &alice).expect("seed alice");
    let alice_id = alice.id.clone();

    let vault = MemoryVault::default();
    vault.seed("alice@example.com", &stored_token("stale-refresh-token"));

    let server = StubTokenServer::start(vec![(
        200,
        token_json("access-token-2", 3600, Some("refresh-token-2"), None),
    )])
    .await;
    let (open_url, mut url_rx) = capture_open_url();
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        fake_api_factory("bob@example.com"),
        db.conn.clone(),
        open_url,
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_secs(10));
    let flow = Arc::new(flow);
    let task_flow = flow.clone();
    let handle = tokio::spawn(async move { task_flow.reconnect(&alice_id).await });

    let auth_url = url_rx.recv().await.expect("reconnect reopens consent");
    let (port, state) = consent_redirect(&auth_url);
    complete_consent(port, &state, "reconnect-code-2").await;

    let account = handle
        .await
        .expect("reconnect task joins")
        .expect("reconnect succeeds");
    assert_eq!(account.id, alice.id, "reconnect keeps the account id");
    assert_eq!(account.email, "bob@example.com");

    // The old account's entry is deleted; the new one lives under the new email.
    assert!(vault
        .load("alice@example.com")
        .expect("vault load")
        .is_none());
    let secret = vault.secret("bob@example.com");
    assert!(secret.contains("refresh-token-2"));
    assert!(!secret.contains("stale-refresh-token"));

    let stored = AccountRepo::get(&db.conn.lock().expect("db lock"), &alice.id)
        .expect("lookup alice")
        .expect("alice row");
    assert_eq!(stored.email, "bob@example.com");
}

#[tokio::test]
async fn browser_open_failure_surfaces_immediately() {
    let db = TempDb::new();
    let vault = MemoryVault::default();
    let server = StubTokenServer::start(vec![]).await;
    let open_url: OpenUrl = Arc::new(|_url: &str| {
        Err(OpenUrlError::new("no default browser registered"))
    });
    let flow = ConnectFlow::new(
        "test-client-id",
        "test-client-secret",
        Arc::new(vault.clone()),
        unused_api_factory(),
        db.conn.clone(),
        open_url,
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_secs(10));

    let error = flow
        .connect()
        .await
        .expect_err("browser open failure must fail the flow");
    assert_eq!(error.code(), "browser_open");
    assert!(AccountRepo::list(&db.conn.lock().expect("db lock"))
        .expect("list accounts")
        .is_empty());
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn missing_client_secret_fails_before_consent() {
    let db = TempDb::new();
    let vault = MemoryVault::default();
    let server = StubTokenServer::start(vec![]).await;
    let (open_url, mut url_rx) = capture_open_url();
    let flow = ConnectFlow::new(
        "test-client-id",
        "",
        Arc::new(vault.clone()),
        unused_api_factory(),
        db.conn.clone(),
        open_url,
        fixed_clock(),
    )
    .with_token_endpoint(server.endpoint())
    .with_callback_timeout(Duration::from_secs(10));

    let error = flow
        .connect()
        .await
        .expect_err("a client id without a secret must fail the flow");
    assert_eq!(error.code(), "missing_client_secret");
    assert!(url_rx.try_recv().is_err(), "no consent URL may be opened");
    assert!(server.requests().is_empty());
    assert!(AccountRepo::list(&db.conn.lock().expect("db lock"))
        .expect("list accounts")
        .is_empty());
}