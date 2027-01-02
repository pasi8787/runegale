use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runegale_domain::{Account, AccountStatus, ApiError, ApiErrorCode};
use runegale_gmail::api::{token_provider, GmailApi, MessageFormat, Thread, TokenProvider};
use runegale_gmail::client::GmailClient;
use runegale_gmail::flow::{ConnectFlow, OpenUrlError};
use runegale_gmail::oauth::{google_client_id, google_client_secret};
use runegale_gmail::retry::{with_quota_retry, QuotaRetryPolicy};
use runegale_gmail::tokens::{system_time_ms, TokenError, TokenStore};
use runegale_gmail::vault::CredentialManagerVault;
use runegale_store::{open_db, AccountRepo, ThreadRepo};
use runegale_sync::{
    cached_thread_bodies, check_now_all, store_thread_bodies, AccountStatusEvents, CheckNowEntry,
    InitialSync, LazyFetchOutcome, PollOutcome, ProgressSink, SyncError, SyncPoller,
    TauriProgressSink,
};
use rusqlite::Connection;
use tauri::AppHandle;

const DB_FILE_NAME: &str = "runegale.sqlite3";
// ADR 0009: one `threads.get(full)` costs 120 quota units against the
// 6,000-units/min ceiling, so the per-call prefetch budget caps a burst at
// 5 x 120 = 600 units regardless of how many ids the view passes.
pub const PREFETCH_MAX_THREADS: usize = 5;
const INITIAL_RETRY_BASE: Duration = Duration::from_secs(30);
const INITIAL_RETRY_MAX: Duration = Duration::from_secs(300);

/// Everything the account commands need; built once at startup and shared
/// across all IPC calls.
pub struct AppState {
    db: Arc<Mutex<Connection>>,
    flow: Arc<ConnectFlow<GmailClient>>,
    engine: Arc<SyncEngine>,
}

impl AppState {
    pub fn new(data_dir: &Path) -> Result<Self, AppStateError> {
        std::fs::create_dir_all(data_dir)?;
        let conn = open_db(&data_dir.join(DB_FILE_NAME))?;
        let db = Arc::new(Mutex::new(conn));
        // An absent client id or secret stays empty; the flow rejects them
        // with `missing_client_id`/`missing_client_secret` instead of failing
        // at startup.
        let client_id = google_client_id().unwrap_or_default().to_owned();
        let client_secret = google_client_secret().unwrap_or_default().to_owned();
        let flow = ConnectFlow::new(
            client_id.clone(),
            client_secret.clone(),
            Arc::new(CredentialManagerVault),
            Arc::new(|provider: Arc<dyn TokenProvider>| GmailClient::new(provider)),
            db.clone(),
            Arc::new(open_in_browser),
            Arc::new(system_time_ms),
        );
        let engine = SyncEngine::new(data_dir, client_id, client_secret)?;
        Ok(Self {
            db,
            flow: Arc::new(flow),
            engine: Arc::new(engine),
        })
    }

    pub fn db(&self) -> &Arc<Mutex<Connection>> {
        &self.db
    }

    pub fn flow(&self) -> &Arc<ConnectFlow<GmailClient>> {
        &self.flow
    }

    pub fn engine(&self) -> &Arc<SyncEngine> {
        &self.engine
    }
}

fn open_in_browser(url: &str) -> Result<(), OpenUrlError> {
    // Consent URLs are always https; the opener plugin enforces no scope here.
    tauri_plugin_opener::open_url(url, None::<&str>)
        .map_err(|error| OpenUrlError::new(error.to_string()))
}

#[derive(Debug)]
pub enum AppStateError {
    Io(std::io::Error),
    Db(rusqlite::Error),
}

impl From<std::io::Error> for AppStateError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for AppStateError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

impl std::fmt::Display for AppStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "data directory preparation failed: {error}"),
            Self::Db(error) => write!(f, "account database could not be opened: {error}"),
        }
    }
}

/// Owns the background sync tasks: resumable initial sync plus the 30 s
/// incremental poller for every account that holds credentials (#62).
pub struct SyncEngine {
    // A dedicated connection behind an async mutex for the short, purely
    // synchronous operations (account lookups, status writes, startup list).
    // WAL plus the busy timeout set inside `open_db` absorbs the write
    // contention with the commands' connection.
    //
    // Every network path — initial sync (#69), incremental ticks, and both
    // check-now entry points — bypasses this mutex with its own short-lived
    // connection: holding the engine-wide lock across network latency would
    // strand on-open body fetches and UI check-nows behind it.
    db: tokio::sync::Mutex<Connection>,
    db_path: PathBuf,
    vault: Arc<CredentialManagerVault>,
    client_id: String,
    client_secret: String,
    running: Mutex<HashSet<String>>,
    fetch_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(PartialEq)]
enum InitialOutcome {
    Done,
    InvalidGrant,
    Failed,
}

impl SyncEngine {
    pub fn new(
        data_dir: &Path,
        client_id: String,
        client_secret: String,
    ) -> Result<Self, AppStateError> {
        let conn = open_db(&data_dir.join(DB_FILE_NAME))?;
        Ok(Self {
            db: tokio::sync::Mutex::new(conn),
            db_path: data_dir.join(DB_FILE_NAME),
            vault: Arc::new(CredentialManagerVault),
            client_id,
            client_secret,
            running: Mutex::new(HashSet::new()),
            fetch_locks: Mutex::new(HashMap::new()),
        })
    }

    /// Spawns initial sync + poller for every account that can still refresh
    /// its grant; reauth-required accounts wait for an explicit reconnect.
    pub fn start_connected_accounts(self: &Arc<Self>, app: &AppHandle) {
        let accounts = {
            let conn = self.db.blocking_lock();
            match AccountRepo::list(&conn) {
                Ok(accounts) => accounts,
                Err(error) => {
                    tracing::error!(error = %error, "account list for sync startup failed");
                    return;
                }
            }
        };
        for account in accounts {
            if account.status == AccountStatus::ReauthRequired {
                tracing::info!(
                    account_id = %account.id,
                    status = account.status.as_str(),
                    "sync startup: account skipped; re-authentication required"
                );
                continue;
            }
            tracing::info!(
                account_id = %account.id,
                status = account.status.as_str(),
                "sync startup: resuming account sync"
            );
            self.start_account(app, account);
        }
    }

    pub fn start_account(self: &Arc<Self>, app: &AppHandle, account: Account) {
        let account_id = account.id.clone();
        {
            let mut running = self.running.lock().expect("engine running lock");
            if !running.insert(account_id.clone()) {
                return;
            }
        }
        let engine = self.clone();
        let app = app.clone();
        // SyncPoller holds `&mut dyn Rng`, which is not Send, so the account
        // task cannot live on tauri's shared runtime. It gets a dedicated
        // thread plus its own current-thread runtime instead; the tokio
        // mutex on the shared connection stays runtime-agnostic.
        let spawned = std::thread::Builder::new()
            .name("runegale-sync".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("sync runtime could not be built");
                runtime.block_on(engine.run_account(app, account));
            });
        if spawned.is_err() {
            self.running
                .lock()
                .expect("engine running lock")
                .remove(&account_id);
            tracing::error!("sync worker thread for account {account_id} could not be spawned");
        }
    }

    async fn run_account(self: &Arc<Self>, app: AppHandle, account: Account) {
        let account_id = account.id.clone();
        let status = crate::events::status_events(&app);
        let sink = crate::events::progress_sink(&app);
        let api = self.client_for(&account);

        self.set_status(&account_id, AccountStatus::Syncing).await;
        status.transition(&account_id, AccountStatus::Syncing);

        let mut initial_outcome = self
            .initial_sync_with_status(&api, &account_id, &sink, &status)
            .await;
        // A failed initial sync must never reach the poll loop: the mailbox is
        // incomplete and every tick would report UpToDate (#78). Retry is
        // deliberately unbounded: the worker's lifetime is the account's
        // lifetime, InvalidGrant exits via the branch below, and the poll loop
        // retries forever on the same terms — the capped 5 m cadence bounds
        // API load, not the attempt count.
        let mut attempt = 0u32;
        while initial_outcome == InitialOutcome::Failed {
            attempt = attempt.saturating_add(1);
            let delay = initial_retry_delay(attempt);
            tracing::warn!(
                attempt,
                delay_ms = delay.as_millis(),
                "initial sync failed; retrying after backoff"
            );
            tokio::time::sleep(delay).await;
            initial_outcome = self
                .initial_sync_with_status(&api, &account_id, &sink, &status)
                .await;
        }
        if initial_outcome == InitialOutcome::InvalidGrant {
            self.finish(&account_id);
            return;
        }

        loop {
            tokio::time::sleep(Duration::from_millis(
                runegale_sync::POLL_INTERVAL_MS as u64,
            ))
            .await;
            let now_ms = system_time_ms() as i64;
            let outcome = self.run_poll(&account_id, &api, now_ms, false).await;
            match outcome {
                Ok(PollOutcome::Applied { .. }) => {
                    self.set_status(&account_id, AccountStatus::UpToDate).await;
                    // New mail arrived without a status change; dedup would
                    // swallow it, so emit unconditionally to refresh open lists.
                    status.notify(&account_id, AccountStatus::UpToDate);
                }
                Ok(PollOutcome::UpToDate) => {
                    self.set_status(&account_id, AccountStatus::UpToDate).await;
                    status.transition(&account_id, AccountStatus::UpToDate);
                }
                Ok(PollOutcome::NotDue { .. } | PollOutcome::BackingOff { .. }) => {}
                Ok(PollOutcome::BackedOff { .. }) => {
                    // incremental sync persists the syncing-slowly state and
                    // marks the account syncing; mirror it on the bus.
                    status.transition(&account_id, AccountStatus::Syncing);
                }
                Ok(PollOutcome::NeedsInitialSync | PollOutcome::ResyncRequested) => {
                    if self
                        .initial_sync_with_status(&api, &account_id, &sink, &status)
                        .await
                        == InitialOutcome::InvalidGrant
                    {
                        self.finish(&account_id);
                        return;
                    }
                }
                Err(error) => {
                    if is_invalid_grant(&error) {
                        self.set_status(&account_id, AccountStatus::ReauthRequired)
                            .await;
                        status.transition(&account_id, AccountStatus::ReauthRequired);
                        self.finish(&account_id);
                        return;
                    }
                    tracing::warn!(error = %error, "incremental poll failed");
                    self.set_status(&account_id, AccountStatus::Error).await;
                    status.transition(&account_id, AccountStatus::Error);
                }
            }
        }
    }

    async fn initial_sync_with_status(
        &self,
        api: &GmailClient,
        account_id: &str,
        sink: &TauriProgressSink,
        status: &AccountStatusEvents,
    ) -> InitialOutcome {
        let outcome = self.run_initial_sync(api, account_id, sink).await;
        let status_value = match outcome {
            InitialOutcome::Done => AccountStatus::UpToDate,
            InitialOutcome::InvalidGrant => AccountStatus::ReauthRequired,
            InitialOutcome::Failed => AccountStatus::Error,
        };
        self.set_status(account_id, status_value).await;
        status.transition(account_id, status_value);
        outcome
    }

    /// Runs the resumable initial sync on a dedicated connection: holding
    /// the engine-wide [`Self::db`] lock across the multi-hour phase-C loop
    /// would strand every body fetch and check-now behind it (#69). WAL plus
    /// the busy timeout absorb the write contention with the other
    /// connections; the resumable cursor keeps a failed run cheap to retry.
    async fn run_initial_sync<A: GmailApi>(
        &self,
        api: &A,
        account_id: &str,
        sink: &dyn ProgressSink,
    ) -> InitialOutcome {
        let mut conn = match self.open_db_conn() {
            Ok(conn) => conn,
            Err(error) => {
                tracing::error!(error = %error, "initial sync database connection failed");
                return InitialOutcome::Failed;
            }
        };
        match InitialSync::new(api, &mut conn, account_id, sink)
            .run()
            .await
        {
            Ok(_) => InitialOutcome::Done,
            Err(error) if is_invalid_grant(&error) => InitialOutcome::InvalidGrant,
            Err(error) => {
                tracing::warn!(error = %error, "initial sync failed");
                InitialOutcome::Failed
            }
        }
    }

    fn open_db_conn(&self) -> Result<Connection, rusqlite::Error> {
        open_db(&self.db_path)
    }

    /// Runs one incremental poll (scheduled tick or manual check-now) on a
    /// dedicated short-lived connection, so the engine-wide [`Self::db`] mutex
    /// is never held across the poller's network awaits.
    async fn run_poll<A: GmailApi>(
        &self,
        account_id: &str,
        api: &A,
        now_ms: i64,
        bypass_schedule: bool,
    ) -> Result<PollOutcome, SyncError> {
        let mut conn = self.open_db_conn().map_err(SyncError::Sql)?;
        let mut poller = SyncPoller::new(api, &mut conn, account_id);
        if bypass_schedule {
            poller.check_now(now_ms).await
        } else {
            poller.tick(now_ms).await
        }
    }

    fn account_row(&self, account_id: &str) -> Result<Option<Account>, runegale_store::StoreError> {
        let conn = self.open_db_conn()?;
        AccountRepo::get(&conn, account_id)
    }

    /// Budgeted newest-first prefetch of a view's thread bodies (ADR 0009
    /// final step): skips already-resolved threads, spends at most
    /// [`PREFETCH_MAX_THREADS`] network fetches, and aborts the remaining
    /// ids when quota backpressure exhausts retry, so scrolling never turns
    /// into a request storm.
    pub async fn prefetch_thread_bodies(
        &self,
        account_id: &str,
        provider_thread_ids: &[String],
        policy: &QuotaRetryPolicy,
    ) -> Result<PrefetchReport, LazyFetchError> {
        let account = match self.account_row(account_id) {
            Ok(Some(account)) => account,
            Ok(None) => return Err(LazyFetchError::AccountNotFound),
            Err(error) => {
                tracing::warn!(error = %error, "account lookup for prefetch failed");
                return Err(LazyFetchError::Store);
            }
        };
        if account.status == AccountStatus::ReauthRequired {
            return Err(LazyFetchError::ReauthRequired);
        }
        let api = self.client_for(&account);
        self.prefetch_thread_bodies_with(account_id, provider_thread_ids, &api, policy)
            .await
    }

    async fn prefetch_thread_bodies_with<A: GmailApi>(
        &self,
        account_id: &str,
        provider_thread_ids: &[String],
        api: &A,
        policy: &QuotaRetryPolicy,
    ) -> Result<PrefetchReport, LazyFetchError> {
        let ordered = self.prefetch_order(account_id, provider_thread_ids)?;
        let mut report = PrefetchReport {
            entries: Vec::new(),
            error: None,
        };
        let mut budget = PREFETCH_MAX_THREADS;
        let total_ids = ordered.len();
        let mut already_cached = 0usize;
        let mut processed = 0usize;
        for id in ordered {
            if budget == 0 {
                break;
            }
            match self.thread_bodies_cached(account_id, &id) {
                Ok(Some(_)) => {
                    already_cached += 1;
                    processed += 1;
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        provider_thread_id = %id,
                        "prefetch stopped; remaining ids deferred to the next scroll"
                    );
                    report.error = Some(error);
                    break;
                }
            }
            budget -= 1;
            match self
                .ensure_thread_bodies_with_policy(account_id, &id, api, policy)
                .await
            {
                Ok(outcome) => {
                    processed += 1;
                    report.entries.push(PrefetchEntry {
                        provider_thread_id: id,
                        outcome,
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        provider_thread_id = %id,
                        "prefetch stopped; remaining ids deferred to the next scroll"
                    );
                    report.error = Some(error);
                    break;
                }
            }
        }
        let fetched = report
            .entries
            .iter()
            .filter(|entry| matches!(entry.outcome, LazyFetchOutcome::Fetched { .. }))
            .count();
        tracing::info!(
            account_id,
            fetched,
            cached = report.entries.len() - fetched,
            already_cached,
            deferred = total_ids - processed,
            "thread body prefetch complete"
        );
        Ok(report)
    }

    /// Defensive re-sort: the frontend already sends newest-first, but the
    /// store order wins on conflict. Ids with no indexed thread row are
    /// dropped (they cannot be displayed anyway).
    fn prefetch_order(
        &self,
        account_id: &str,
        provider_thread_ids: &[String],
    ) -> Result<Vec<String>, LazyFetchError> {
        let mut unique: Vec<&str> = Vec::new();
        for id in provider_thread_ids {
            if !unique.contains(&id.as_str()) {
                unique.push(id);
            }
        }
        let conn = self.open_db_conn().map_err(|error| {
            tracing::warn!(error = %error, "prefetch order connection failed");
            LazyFetchError::Store
        })?;
        let mut ordered: Vec<(String, i64)> = Vec::new();
        for id in unique {
            let summary = ThreadRepo::get(&conn, account_id, id).map_err(|error| {
                tracing::warn!(error = %error, "thread lookup for prefetch order failed");
                LazyFetchError::Store
            })?;
            if let Some(summary) = summary {
                ordered.push((id.to_owned(), summary.latest_date_ms));
            }
        }
        ordered.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        Ok(ordered.into_iter().map(|(id, _)| id).collect())
    }

    /// Lazy-fetches one thread's message bodies behind quota retry (ADR 0009 step 3).
    pub async fn fetch_thread_bodies(
        &self,
        account_id: &str,
        provider_thread_id: &str,
    ) -> Result<LazyFetchOutcome, LazyFetchError> {
        let account = match self.account_row(account_id) {
            Ok(Some(account)) => account,
            Ok(None) => return Err(LazyFetchError::AccountNotFound),
            Err(error) => {
                tracing::warn!(error = %error, "account lookup for lazy fetch failed");
                return Err(LazyFetchError::Store);
            }
        };
        if account.status == AccountStatus::ReauthRequired {
            return Err(LazyFetchError::ReauthRequired);
        }
        let api = self.client_for(&account);
        let outcome = self
            .ensure_thread_bodies(account_id, provider_thread_id, &api)
            .await;
        match &outcome {
            Ok(LazyFetchOutcome::Cached { messages }) => tracing::info!(
                account_id,
                provider_thread_id = %provider_thread_id,
                outcome = "cached",
                messages,
                "thread body fetch complete"
            ),
            Ok(LazyFetchOutcome::Fetched { messages }) => tracing::info!(
                account_id,
                provider_thread_id = %provider_thread_id,
                outcome = "fetched",
                messages,
                "thread body fetch complete"
            ),
            Err(error) => tracing::warn!(
                account_id,
                provider_thread_id = %provider_thread_id,
                error = %error,
                "thread body fetch failed"
            ),
        }
        outcome
    }

    async fn ensure_thread_bodies<A: GmailApi>(
        &self,
        account_id: &str,
        provider_thread_id: &str,
        api: &A,
    ) -> Result<LazyFetchOutcome, LazyFetchError> {
        self.ensure_thread_bodies_with_policy(
            account_id,
            provider_thread_id,
            api,
            &QuotaRetryPolicy::default(),
        )
        .await
    }

    async fn ensure_thread_bodies_with_policy<A: GmailApi>(
        &self,
        account_id: &str,
        provider_thread_id: &str,
        api: &A,
        policy: &QuotaRetryPolicy,
    ) -> Result<LazyFetchOutcome, LazyFetchError> {
        if let Some(outcome) = self.thread_bodies_cached(account_id, provider_thread_id)? {
            return Ok(outcome);
        }
        // The per-thread lock coalesces concurrent opens of the same thread;
        // the network call and its retry sleeps run with no DB lock held so
        // background sync keeps working while a thread is loading.
        let lock = self.thread_fetch_lock(account_id, provider_thread_id);
        let _guard = lock.lock().await;
        if let Some(outcome) = self.thread_bodies_cached(account_id, provider_thread_id)? {
            return Ok(outcome);
        }
        let thread: Thread = with_quota_retry(policy, || {
            api.get_thread(provider_thread_id, MessageFormat::Full)
        })
        .await
        .map_err(|error| LazyFetchError::Sync(SyncError::Api(error)))?;
        let conn = self.open_db_conn().map_err(|error| {
            tracing::warn!(error = %error, "body store connection failed");
            LazyFetchError::Store
        })?;
        if let Some(outcome) = cached_thread_bodies(&conn, account_id, provider_thread_id)
            .map_err(LazyFetchError::Sync)?
            .map(|messages| LazyFetchOutcome::Cached { messages })
        {
            return Ok(outcome);
        }
        let messages = store_thread_bodies(&conn, account_id, provider_thread_id, &thread)
            .map_err(LazyFetchError::Sync)?;
        Ok(LazyFetchOutcome::Fetched { messages })
    }

    fn thread_bodies_cached(
        &self,
        account_id: &str,
        provider_thread_id: &str,
    ) -> Result<Option<LazyFetchOutcome>, LazyFetchError> {
        let conn = self.open_db_conn().map_err(|error| {
            tracing::warn!(error = %error, "cached body check connection failed");
            LazyFetchError::Store
        })?;
        Ok(cached_thread_bodies(&conn, account_id, provider_thread_id)
            .map_err(LazyFetchError::Sync)?
            .map(|messages| LazyFetchOutcome::Cached { messages }))
    }

    fn thread_fetch_lock(
        &self,
        account_id: &str,
        provider_thread_id: &str,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let key = format!("{account_id}:{provider_thread_id}");
        let mut locks = self.fetch_locks.lock().expect("fetch locks lock");
        locks.entry(key).or_default().clone()
    }

    pub async fn check_now(&self, account_id: &str) -> Result<PollOutcome, SyncCheckError> {
        let account = self.account(account_id).await?;
        if account.status == AccountStatus::ReauthRequired {
            return Err(SyncCheckError::ReauthRequired);
        }
        let api = self.client_for(&account);
        let now_ms = system_time_ms() as i64;
        self.run_poll(account_id, &api, now_ms, true)
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "account check now failed");
                SyncCheckError::Sync(error)
            })
    }

    pub async fn check_now_all(&self) -> Result<Vec<CheckNowEntry>, SyncCheckError> {
        let accounts = {
            let conn = self.db.lock().await;
            AccountRepo::list(&conn)?
        };
        let accounts: Vec<Account> = accounts
            .into_iter()
            .filter(|account| account.status != AccountStatus::ReauthRequired)
            .collect();
        let clients: Vec<GmailClient> = accounts
            .iter()
            .map(|account| self.client_for(account))
            .collect();
        let targets: Vec<(&str, &GmailClient)> = accounts
            .iter()
            .zip(&clients)
            .map(|(account, client)| (account.id.as_str(), client))
            .collect();
        let mut conn = self.open_db_conn().map_err(|error| {
            tracing::warn!(error = %error, "check now all database connection failed");
            SyncCheckError::Sync(SyncError::Sql(error))
        })?;
        let now_ms = system_time_ms() as i64;
        Ok(check_now_all(&mut conn, &targets, now_ms).await)
    }

    async fn account(&self, account_id: &str) -> Result<Account, SyncCheckError> {
        let conn = self.db.lock().await;
        AccountRepo::get(&conn, account_id)
            .map_err(SyncCheckError::Store)?
            .ok_or(SyncCheckError::AccountNotFound)
    }

    async fn set_status(&self, account_id: &str, status: AccountStatus) {
        let conn = self.db.lock().await;
        if let Err(error) = AccountRepo::set_status(&conn, account_id, status) {
            tracing::warn!(error = %error, "account status update failed");
        }
    }

    fn finish(&self, account_id: &str) {
        self.running
            .lock()
            .expect("engine running lock")
            .remove(account_id);
    }

    fn client_for(&self, account: &Account) -> GmailClient {
        let store = TokenStore::new(
            account.email.clone(),
            self.client_id.clone(),
            self.vault.clone(),
        )
        .with_client_secret(self.client_secret.clone());
        let tokens = Arc::new(tokio::sync::Mutex::new(store));
        let provider = token_provider({
            let tokens = tokens.clone();
            move || {
                let tokens = tokens.clone();
                async move {
                    tokens
                        .lock()
                        .await
                        .access_token()
                        .await
                        .map_err(token_error_to_api_error)
                }
            }
        });
        GmailClient::new(provider)
    }
}

fn token_error_to_api_error(error: TokenError) -> ApiError {
    match error {
        TokenError::InvalidGrant(error) => error,
        TokenError::Vault(_) | TokenError::Transport(_) | TokenError::Rejected(_) => {
            ApiError::new(ApiErrorCode::Network, BTreeMap::new())
        }
    }
}

fn initial_retry_delay(attempt: u32) -> Duration {
    let factor = 1u32
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(u32::MAX);
    INITIAL_RETRY_BASE
        .saturating_mul(factor)
        .min(INITIAL_RETRY_MAX)
}

fn is_invalid_grant(error: &SyncError) -> bool {
    matches!(
        error,
        SyncError::Api(api_error) if api_error.code() == ApiErrorCode::InvalidGrant
    )
}

#[derive(Debug)]
pub enum SyncCheckError {
    AccountNotFound,
    ReauthRequired,
    Sync(SyncError),
    Store(runegale_store::StoreError),
    Internal,
}

impl SyncCheckError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::AccountNotFound => "account_not_found",
            Self::ReauthRequired => "reauth_required",
            Self::Sync(_) | Self::Store(_) => "sync",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for SyncCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccountNotFound => f.write_str("account not found"),
            Self::ReauthRequired => f.write_str("account requires reconnection"),
            Self::Sync(_) | Self::Internal => f.write_str("sync check failed"),
            Self::Store(_) => f.write_str("local account storage failed"),
        }
    }
}

impl std::error::Error for SyncCheckError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sync(error) => Some(error),
            Self::Store(error) => Some(error),
            Self::AccountNotFound | Self::ReauthRequired | Self::Internal => None,
        }
    }
}

impl From<runegale_store::StoreError> for SyncCheckError {
    fn from(error: runegale_store::StoreError) -> Self {
        tracing::warn!(error = %error, "account store error");
        Self::Store(error)
    }
}

/// One thread's outcome inside a prefetch batch (ADR 0009 final step, #77).
#[derive(Debug)]
pub struct PrefetchEntry {
    pub provider_thread_id: String,
    pub outcome: LazyFetchOutcome,
}

/// Partial-success prefetch report: `error` is set (with code `quota` on
/// exhausted backpressure) when the batch aborted before covering every
/// remaining id.
#[derive(Debug)]
pub struct PrefetchReport {
    pub entries: Vec<PrefetchEntry>,
    pub error: Option<LazyFetchError>,
}

#[derive(Debug)]
pub enum LazyFetchError {
    AccountNotFound,
    ReauthRequired,
    Store,
    Sync(SyncError),
}

impl LazyFetchError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::AccountNotFound => "account_not_found",
            Self::ReauthRequired => "reauth_required",
            Self::Store => "store",
            Self::Sync(error) => {
                if is_invalid_grant(error) {
                    return "reauth_required";
                }
                match error {
                    SyncError::Api(api_error) if api_error.code() == ApiErrorCode::Quota => "quota",
                    SyncError::Store(_) | SyncError::Sql(_) => "store",
                    _ => "sync",
                }
            }
        }
    }
}

impl std::fmt::Display for LazyFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccountNotFound => f.write_str("account not found"),
            Self::ReauthRequired => f.write_str("account requires reconnection"),
            Self::Store => f.write_str("local account storage failed"),
            Self::Sync(_) => f.write_str("thread body fetch failed"),
        }
    }
}

impl std::error::Error for LazyFetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sync(error) => Some(error),
            Self::AccountNotFound | Self::ReauthRequired | Self::Store => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use runegale_domain::Provider;
    use runegale_gmail::api::{HistoryPage, Label, Message, MessagePage, Profile, ThreadPage};
    use runegale_store::{SyncStateRepo, ThreadRecord, ThreadRepo};

    fn api_error(code: ApiErrorCode) -> SyncError {
        SyncError::Api(ApiError::new(code, BTreeMap::new()))
    }

    #[test]
    fn lazy_fetch_error_code_maps_sync_errors_to_ipc_strings() {
        assert_eq!(
            LazyFetchError::Sync(api_error(ApiErrorCode::InvalidGrant)).code(),
            "reauth_required"
        );
        assert_eq!(
            LazyFetchError::Sync(api_error(ApiErrorCode::Quota)).code(),
            "quota"
        );
        assert_eq!(
            LazyFetchError::Sync(api_error(ApiErrorCode::Network)).code(),
            "sync"
        );
        assert_eq!(
            LazyFetchError::Sync(SyncError::Store(runegale_store::StoreError::InvalidValue(
                "bad".to_owned()
            )))
            .code(),
            "store"
        );
        assert_eq!(
            LazyFetchError::Sync(SyncError::Sql(rusqlite::Error::QueryReturnedNoRows)).code(),
            "store"
        );
        assert_eq!(LazyFetchError::AccountNotFound.code(), "account_not_found");
        assert_eq!(LazyFetchError::ReauthRequired.code(), "reauth_required");
        assert_eq!(LazyFetchError::Store.code(), "store");
    }

    #[derive(Default)]
    struct SlowFakeApi {
        calls: std::sync::Mutex<usize>,
    }

    impl GmailApi for SlowFakeApi {
        async fn profile(&self) -> Result<Profile, ApiError> {
            unreachable!("profile is not used")
        }

        async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
            unreachable!("labels are not used")
        }

        async fn list_threads(
            &self,
            _query: &str,
            _page_token: Option<&str>,
            _page_size: u32,
        ) -> Result<ThreadPage, ApiError> {
            unreachable!("thread list is not used")
        }

        async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
            *self.calls.lock().expect("calls lock") += 1;
            // Long enough that a concurrent open reaches the coalescing
            // lock while the first fetch is still in flight.
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(Thread {
                id: (*id).to_owned(),
                history_id: None,
                messages: vec![],
            })
        }

        async fn list_messages(
            &self,
            _query: &str,
            _page_token: Option<&str>,
        ) -> Result<MessagePage, ApiError> {
            unreachable!("message list is not used")
        }

        async fn get_message(
            &self,
            _id: &str,
            _format: MessageFormat,
        ) -> Result<Message, ApiError> {
            unreachable!("message get is not used")
        }

        async fn list_history(
            &self,
            _start_history_id: &str,
            _page_token: Option<&str>,
        ) -> Result<HistoryPage, ApiError> {
            unreachable!("history is not used")
        }
    }

    #[tokio::test]
    async fn concurrent_opens_of_one_thread_fetch_only_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        {
            let conn = engine.db.lock().await;
            AccountRepo::upsert(
                &conn,
                &Account {
                    id: "acct-1".to_owned(),
                    provider: Provider::Gmail,
                    email: "user@example.com".to_owned(),
                    display_name: "User".to_owned(),
                    status: AccountStatus::Connected,
                },
            )
            .expect("seed account");
            ThreadRepo::upsert(
                &conn,
                &ThreadRecord {
                    id: "acct-1:thr-1".to_owned(),
                    account_id: "acct-1".to_owned(),
                    provider_thread_id: "thr-1".to_owned(),
                    subject: "Subject".to_owned(),
                    snippet: String::new(),
                    latest_date_ms: 0,
                    sync_order: 0,
                },
            )
            .expect("seed thread");
        }
        let fake = SlowFakeApi::default();
        let (first, second) = tokio::join!(
            engine.ensure_thread_bodies("acct-1", "thr-1", &fake),
            engine.ensure_thread_bodies("acct-1", "thr-1", &fake),
        );
        let outcomes = [first.expect("first open"), second.expect("second open")];
        let fetched = outcomes
            .iter()
            .filter(|o| matches!(o, LazyFetchOutcome::Fetched { .. }))
            .count();
        assert_eq!(fetched, 1, "concurrent opens must coalesce into one fetch");
        assert_eq!(*fake.calls.lock().expect("calls lock"), 1);
    }

    fn quota_api_error() -> ApiError {
        let mut params = BTreeMap::new();
        params.insert("retryable".to_owned(), "true".to_owned());
        ApiError::new(ApiErrorCode::Quota, params)
    }

    #[derive(Default)]
    struct PrefetchFakeApi {
        calls: std::sync::Mutex<Vec<String>>,
        script: std::sync::Mutex<std::collections::VecDeque<Result<Thread, ApiError>>>,
    }

    impl PrefetchFakeApi {
        fn queue(&self, result: Result<Thread, ApiError>) {
            self.script.lock().expect("script lock").push_back(result);
        }

        fn call_ids(&self) -> Vec<String> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl GmailApi for PrefetchFakeApi {
        async fn profile(&self) -> Result<Profile, ApiError> {
            unreachable!("profile is not used")
        }

        async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
            unreachable!("labels are not used")
        }

        async fn list_threads(
            &self,
            _query: &str,
            _page_token: Option<&str>,
            _page_size: u32,
        ) -> Result<ThreadPage, ApiError> {
            unreachable!("thread list is not used")
        }

        async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
            self.calls.lock().expect("calls lock").push(id.to_owned());
            let scripted = self.script.lock().expect("script lock").pop_front();
            match scripted {
                Some(result) => result,
                None => Ok(Thread {
                    id: (*id).to_owned(),
                    history_id: None,
                    messages: vec![],
                }),
            }
        }

        async fn list_messages(
            &self,
            _query: &str,
            _page_token: Option<&str>,
        ) -> Result<MessagePage, ApiError> {
            unreachable!("message list is not used")
        }

        async fn get_message(
            &self,
            _id: &str,
            _format: MessageFormat,
        ) -> Result<Message, ApiError> {
            unreachable!("message get is not used")
        }

        async fn list_history(
            &self,
            _start_history_id: &str,
            _page_token: Option<&str>,
        ) -> Result<HistoryPage, ApiError> {
            unreachable!("history is not used")
        }
    }

    async fn seed_prefetch_account(engine: &SyncEngine, thread_count: usize) {
        {
            let conn = engine.db.lock().await;
            AccountRepo::upsert(
                &conn,
                &Account {
                    id: "acct-1".to_owned(),
                    provider: Provider::Gmail,
                    email: "user@example.com".to_owned(),
                    display_name: "User".to_owned(),
                    status: AccountStatus::Connected,
                },
            )
            .expect("seed account");
            for index in 0..thread_count {
                ThreadRepo::upsert(
                    &conn,
                    &ThreadRecord {
                        id: format!("acct-1:thr-{index}"),
                        account_id: "acct-1".to_owned(),
                        provider_thread_id: format!("thr-{index}"),
                        subject: format!("Subject {index}"),
                        snippet: String::new(),
                        latest_date_ms: i64::try_from(index).expect("index fits") * 1_000,
                        sync_order: 0,
                    },
                )
                .expect("seed thread");
            }
        }
    }

    fn thread_ids(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|index| format!("thr-{index}")).collect()
    }

    #[tokio::test]
    async fn prefetch_budget_caps_fetches_and_orders_newest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        seed_prefetch_account(&engine, 8).await;
        let fake = PrefetchFakeApi::default();
        // Unsorted input, a duplicate, and an id with no thread row: the
        // engine must dedupe, drop the unknown id, and re-sort by recency.
        let requested = vec![
            "thr-2".to_owned(),
            "thr-7".to_owned(),
            "thr-2".to_owned(),
            "thr-9".to_owned(),
            "thr-0".to_owned(),
            "thr-5".to_owned(),
            "thr-4".to_owned(),
            "thr-1".to_owned(),
            "thr-6".to_owned(),
            "thr-3".to_owned(),
        ];
        let report = engine
            .prefetch_thread_bodies_with("acct-1", &requested, &fake, &QuotaRetryPolicy::default())
            .await
            .expect("prefetch");
        assert!(report.error.is_none());
        assert_eq!(report.entries.len(), PREFETCH_MAX_THREADS);
        assert_eq!(
            fake.call_ids(),
            vec!["thr-7", "thr-6", "thr-5", "thr-4", "thr-3"]
        );
        assert!(report
            .entries
            .iter()
            .all(|entry| matches!(entry.outcome, LazyFetchOutcome::Fetched { messages: 0 })));
    }

    #[tokio::test]
    async fn prefetch_skips_resolved_threads_without_spending_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        seed_prefetch_account(&engine, 6).await;
        {
            let conn = engine.db.lock().await;
            // thr-5 and thr-4 resolve through the empty-body marker; thr-3
            // through a stored message row.
            conn.execute(
                "UPDATE threads SET bodies_empty = 1 WHERE id IN ('acct-1:thr-5', 'acct-1:thr-4')",
                [],
            )
            .expect("resolve marker");
            conn.execute(
                "INSERT INTO messages (account_id, thread_id, provider_message_id, raw_state)
                 VALUES ('acct-1', 'acct-1:thr-3', 'msg-3', 'stored')",
                [],
            )
            .expect("resolve message");
        }
        let fake = PrefetchFakeApi::default();
        let report = engine
            .prefetch_thread_bodies_with(
                "acct-1",
                &thread_ids(0..6),
                &fake,
                &QuotaRetryPolicy::default(),
            )
            .await
            .expect("prefetch");
        assert!(report.error.is_none());
        assert_eq!(
            fake.call_ids(),
            vec!["thr-2", "thr-1", "thr-0"],
            "resolved threads must not consume the budget"
        );
        assert_eq!(report.entries.len(), 3);
    }

    #[tokio::test]
    async fn prefetch_aborts_remaining_ids_on_exhausted_quota() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        seed_prefetch_account(&engine, 4).await;
        let fake = PrefetchFakeApi::default();
        fake.queue(Err(quota_api_error()));
        // One attempt, no sleeps: the scripted quota error exhausts the
        // policy immediately, which must abort the rest of the batch.
        let policy = QuotaRetryPolicy {
            max_attempts: 1,
            ..QuotaRetryPolicy::default()
        };
        let report = engine
            .prefetch_thread_bodies_with("acct-1", &thread_ids(0..4), &fake, &policy)
            .await
            .expect("prefetch reports partial success");
        assert!(report.entries.is_empty());
        assert_eq!(
            report.error.as_ref().map(|error| error.code()),
            Some("quota")
        );
        assert_eq!(
            fake.call_ids(),
            vec!["thr-3"],
            "batch must abort after quota"
        );
    }

    #[tokio::test]
    async fn prefetch_reports_entries_collected_before_quota_abort() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        seed_prefetch_account(&engine, 4).await;
        let fake = PrefetchFakeApi::default();
        // The first two fetches succeed; the scripted quota error aborts the third.
        fake.queue(Ok(Thread {
            id: "thr-3".to_owned(),
            history_id: None,
            messages: vec![],
        }));
        fake.queue(Ok(Thread {
            id: "thr-2".to_owned(),
            history_id: None,
            messages: vec![],
        }));
        fake.queue(Err(quota_api_error()));
        let policy = QuotaRetryPolicy {
            max_attempts: 1,
            ..QuotaRetryPolicy::default()
        };
        let report = engine
            .prefetch_thread_bodies_with("acct-1", &thread_ids(0..4), &fake, &policy)
            .await
            .expect("prefetch reports partial success instead of propagating");
        assert_eq!(
            report
                .entries
                .iter()
                .map(|entry| entry.provider_thread_id.as_str())
                .collect::<Vec<_>>(),
            vec!["thr-3", "thr-2"],
            "entries collected before the abort must survive into the report"
        );
        assert_eq!(
            report.error.as_ref().map(|error| error.code()),
            Some("quota")
        );
        assert_eq!(
            fake.call_ids(),
            vec!["thr-3", "thr-2", "thr-1"],
            "batch must abort after quota"
        );
    }

    #[tokio::test]
    async fn prefetch_store_error_mid_batch_keeps_partial_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        seed_prefetch_account(&engine, 4).await;
        {
            let conn = engine.db.lock().await;
            // A non-integer marker value makes the cached-check read fail for thr-1.
            conn.execute(
                "UPDATE threads SET bodies_empty = 'corrupt' WHERE id = 'acct-1:thr-1'",
                [],
            )
            .expect("corrupt marker");
        }
        let fake = PrefetchFakeApi::default();
        let report = engine
            .prefetch_thread_bodies_with(
                "acct-1",
                &thread_ids(0..4),
                &fake,
                &QuotaRetryPolicy::default(),
            )
            .await
            .expect("store error aborts with a partial report instead of discarding it");
        assert_eq!(
            report
                .entries
                .iter()
                .map(|entry| entry.provider_thread_id.as_str())
                .collect::<Vec<_>>(),
            vec!["thr-3", "thr-2"],
            "entries collected before a store error must survive into the report"
        );
        assert_eq!(
            report.error.as_ref().map(|error| error.code()),
            Some("store")
        );
        assert_eq!(
            fake.call_ids(),
            vec!["thr-3", "thr-2"],
            "batch must abort on store error"
        );
    }

    #[tokio::test]
    async fn body_fetch_progresses_while_a_long_initial_sync_holds_the_engine_db_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        {
            let conn = engine.db.lock().await;
            AccountRepo::upsert(
                &conn,
                &Account {
                    id: "acct-1".to_owned(),
                    provider: Provider::Gmail,
                    email: "user@example.com".to_owned(),
                    display_name: "User".to_owned(),
                    status: AccountStatus::Connected,
                },
            )
            .expect("seed account");
            ThreadRepo::upsert(
                &conn,
                &ThreadRecord {
                    id: "acct-1:thr-1".to_owned(),
                    account_id: "acct-1".to_owned(),
                    provider_thread_id: "thr-1".to_owned(),
                    subject: "Subject".to_owned(),
                    snippet: String::new(),
                    latest_date_ms: 0,
                    sync_order: 0,
                },
            )
            .expect("seed thread");
        }
        // Stands in for the multi-hour initial sync pinning the engine-wide
        // connection (#69): the on-open fetch must not queue behind it.
        let held = engine.db.lock().await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            engine.ensure_thread_bodies("acct-1", "thr-1", &SlowFakeApi::default()),
        )
        .await
        .expect("on-open body fetch must not strand behind the engine db lock");
        let outcome = outcome.expect("fetch succeeds while the lock is held");
        assert!(matches!(outcome, LazyFetchOutcome::Fetched { .. }));
        drop(held);
    }

    #[derive(Default)]
    struct FakeInitialApi;

    struct NoopSink;

    impl ProgressSink for NoopSink {
        fn on_progress(&self, _event: runegale_sync::ProgressEvent) {}
    }

    impl GmailApi for FakeInitialApi {
        async fn profile(&self) -> Result<Profile, ApiError> {
            Ok(Profile {
                email_address: "user@example.com".to_owned(),
                messages_total: 1,
                threads_total: 1,
                history_id: "hist-1".to_owned(),
            })
        }

        async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
            Ok(vec![])
        }

        async fn list_threads(
            &self,
            _query: &str,
            _page_token: Option<&str>,
            _page_size: u32,
        ) -> Result<ThreadPage, ApiError> {
            Ok(ThreadPage {
                threads: vec![Thread {
                    id: "thr-1".to_owned(),
                    history_id: None,
                    messages: vec![],
                }],
                next_page_token: None,
                result_size_estimate: Some(1),
            })
        }

        async fn get_thread(&self, id: &str, _format: MessageFormat) -> Result<Thread, ApiError> {
            Ok(Thread {
                id: (*id).to_owned(),
                history_id: None,
                messages: vec![Message {
                    id: "msg-1".to_owned(),
                    thread_id: (*id).to_owned(),
                    snippet: Some("snippet".to_owned()),
                    history_id: None,
                    label_ids: vec![],
                    internal_date: Some("1700000000000".to_owned()),
                    payload: None,
                }],
            })
        }

        async fn list_messages(
            &self,
            _query: &str,
            _page_token: Option<&str>,
        ) -> Result<MessagePage, ApiError> {
            unreachable!("message list is not used")
        }

        async fn get_message(
            &self,
            _id: &str,
            _format: MessageFormat,
        ) -> Result<Message, ApiError> {
            unreachable!("message get is not used")
        }

        async fn list_history(
            &self,
            _start_history_id: &str,
            _page_token: Option<&str>,
        ) -> Result<HistoryPage, ApiError> {
            // Empty page: the initial-sync tests never poll, but the
            // incremental-poll test drives this fake through list_history.
            Ok(HistoryPage {
                history: vec![],
                history_id: None,
                next_page_token: None,
            })
        }
    }

    #[tokio::test]
    async fn initial_sync_does_not_take_the_engine_db_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        {
            let conn = engine.db.lock().await;
            AccountRepo::upsert(
                &conn,
                &Account {
                    id: "acct-1".to_owned(),
                    provider: Provider::Gmail,
                    email: "user@example.com".to_owned(),
                    display_name: "User".to_owned(),
                    status: AccountStatus::Connected,
                },
            )
            .expect("seed account");
        }
        let held = engine.db.lock().await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            engine.run_initial_sync(&FakeInitialApi, "acct-1", &NoopSink),
        )
        .await
        .expect("initial sync must run on its own connection, not the engine db lock");
        assert!(matches!(outcome, InitialOutcome::Done));
        drop(held);
    }

    #[tokio::test]
    async fn incremental_poll_does_not_hold_the_engine_db_lock_across_network() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine =
            SyncEngine::new(dir.path(), "client".to_owned(), "secret".to_owned()).expect("engine");
        {
            let conn = engine.db.lock().await;
            AccountRepo::upsert(
                &conn,
                &Account {
                    id: "acct-1".to_owned(),
                    provider: Provider::Gmail,
                    email: "user@example.com".to_owned(),
                    display_name: "User".to_owned(),
                    status: AccountStatus::Connected,
                },
            )
            .expect("seed account");
            SyncStateRepo::ensure(&conn, "acct-1").expect("sync state");
            // A completed initial cursor plus a history id let the poller
            // reach the network (list_history) instead of short-circuiting
            // on NeedsInitialSync.
            SyncStateRepo::save_cursor(
                &conn,
                "acct-1",
                Some("hist-0"),
                Some(r#"{"completed":true}"#),
                "{}",
            )
            .expect("seed cursor");
        }
        // Stands in for any other task holding the engine-wide connection
        // while this poll's network call is in flight: the poll must not
        // queue behind the lock, nor hold it across the await.
        let held = engine.db.lock().await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            engine.run_poll("acct-1", &FakeInitialApi, system_time_ms() as i64, true),
        )
        .await
        .expect("incremental poll must not strand behind the engine db lock");
        assert!(matches!(
            outcome.expect("poll succeeds on its own connection"),
            PollOutcome::UpToDate
        ));
        drop(held);
    }

    #[test]
    fn initial_retry_delay_doubles_and_caps() {
        assert_eq!(initial_retry_delay(1), Duration::from_secs(30));
        assert_eq!(initial_retry_delay(2), Duration::from_secs(60));
        assert_eq!(initial_retry_delay(3), Duration::from_secs(120));
        assert_eq!(initial_retry_delay(4), Duration::from_secs(240));
        assert_eq!(initial_retry_delay(5), Duration::from_secs(300));
        assert_eq!(initial_retry_delay(6), Duration::from_secs(300));
        assert_eq!(initial_retry_delay(u32::MAX), Duration::from_secs(300));
    }
}
