use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use runegale_domain::ApiError;
use serde::Deserialize;

/// Default page size for list endpoints; Gmail accepts `maxResults` up to 500.
pub const DEFAULT_PAGE_SIZE: u32 = 100;

pub type BoxTokenFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, ApiError>> + Send + 'a>>;

/// Supplies the in-memory access token for API calls; exchange/refresh policy
/// belongs to the #57 token module, never to this trait.
pub trait TokenProvider: Send + Sync {
    fn access_token(&self) -> BoxTokenFuture<'_>;
}

struct ClosureTokenProvider<F, Fut> {
    provider: F,
    _future: PhantomData<fn() -> Fut>,
}

impl<F, Fut> TokenProvider for ClosureTokenProvider<F, Fut>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<String, ApiError>> + Send + 'static,
{
    fn access_token(&self) -> BoxTokenFuture<'_> {
        Box::pin((self.provider)())
    }
}

/// Wraps a closure (or async block factory) as a [`TokenProvider`].
pub fn token_provider<F, Fut>(provider: F) -> Arc<dyn TokenProvider>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<String, ApiError>> + Send + 'static,
{
    Arc::new(ClosureTokenProvider {
        provider,
        _future: PhantomData,
    })
}

/// Read-only Gmail REST surface shared by the real client and sync-test fakes.
pub trait GmailApi: Send + Sync {
    fn profile(&self) -> impl Future<Output = Result<Profile, ApiError>> + Send;

    fn list_labels(&self) -> impl Future<Output = Result<Vec<Label>, ApiError>> + Send;

    fn list_threads(
        &self,
        query: &str,
        page_token: Option<&str>,
        page_size: u32,
    ) -> impl Future<Output = Result<ThreadPage, ApiError>> + Send;

    fn get_thread(
        &self,
        id: &str,
        format: MessageFormat,
    ) -> impl Future<Output = Result<Thread, ApiError>> + Send;

    fn list_messages(
        &self,
        query: &str,
        page_token: Option<&str>,
    ) -> impl Future<Output = Result<MessagePage, ApiError>> + Send;

    fn get_message(
        &self,
        id: &str,
        format: MessageFormat,
    ) -> impl Future<Output = Result<Message, ApiError>> + Send;

    /// Stale `start_history_id` surfaces as `ApiErrorCode::NotFound` with
    /// `resource = "history"` so #61 can trigger a resync.
    fn list_history(
        &self,
        start_history_id: &str,
        page_token: Option<&str>,
    ) -> impl Future<Output = Result<HistoryPage, ApiError>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub email_address: String,
    pub messages_total: u64,
    pub threads_total: u64,
    pub history_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    pub id: String,
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub message_list_visibility: Option<String>,
    #[serde(default)]
    pub label_list_visibility: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LabelsPage {
    #[serde(default)]
    pub labels: Vec<Label>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageFormat {
    #[default]
    Full,
    Metadata,
    Raw,
    Minimal,
}

impl MessageFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Metadata => "metadata",
            Self::Raw => "raw",
            Self::Minimal => "minimal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: String,
    #[serde(default)]
    pub history_id: Option<String>,
    #[serde(default)]
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPage {
    #[serde(default)]
    pub threads: Vec<Thread>,
    #[serde(default)]
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub result_size_estimate: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub thread_id: String,
    #[serde(default)]
    pub snippet: Option<String>,
    #[serde(default)]
    pub history_id: Option<String>,
    #[serde(default)]
    pub label_ids: Vec<String>,
    #[serde(default)]
    pub internal_date: Option<String>,
    #[serde(default)]
    pub payload: Option<MessagePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePart {
    #[serde(default)]
    pub part_id: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub headers: Vec<MessageHeader>,
    #[serde(default)]
    pub body: Option<MessageBodyData>,
    #[serde(default)]
    pub parts: Vec<MessagePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MessageHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageBodyData {
    #[serde(default)]
    pub attachment_id: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePage {
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub result_size_estimate: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    #[serde(default)]
    pub history: Vec<HistoryRecord>,
    #[serde(default)]
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub history_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub id: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub messages_added: Vec<HistoryMessageAdded>,
    #[serde(default)]
    pub messages_deleted: Vec<HistoryMessageDeleted>,
    #[serde(default)]
    pub labels_added: Vec<HistoryLabelDelta>,
    #[serde(default)]
    pub labels_removed: Vec<HistoryLabelDelta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HistoryMessageAdded {
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMessageDeleted {
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryLabelDelta {
    pub id: String,
    #[serde(default)]
    pub message_ids: Vec<String>,
}