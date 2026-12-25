use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use runegale_domain::{ApiError, ApiErrorCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::api::{
    GmailApi, HistoryPage, Label, LabelsPage, Message, MessageFormat, MessagePage, Profile,
    Thread, ThreadPage, TokenProvider,
};
use crate::oauth::encode_component;
use crate::redact;

const GMAIL_BASE_URL: &str = "https://gmail.googleapis.com";
const USERS_PATH: &str = "/gmail/v1/users/me";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Real `reqwest`-based [`GmailApi`]; the access token is injected per request
/// through a [`TokenProvider`] callback and never placed in a URL or a log.
pub struct GmailClient {
    http: reqwest::Client,
    base_url: String,
    token_provider: Arc<dyn TokenProvider>,
}

impl GmailClient {
    pub fn new(token_provider: Arc<dyn TokenProvider>) -> Self {
        Self::with_base_url(token_provider, GMAIL_BASE_URL)
    }

    pub fn with_base_url(
        token_provider: Arc<dyn TokenProvider>,
        base_url: impl Into<String>,
    ) -> Self {
        // reqwest is built with rustls-no-provider, so a process-level crypto
        // provider must be installed before the TLS connector is built.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("reqwest client builder only fails on invalid configuration");
        Self {
            http,
            base_url: base_url.into(),
            token_provider,
        }
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(String, String)],
        resource: &'static str,
        resource_id: Option<&str>,
    ) -> Result<T, ApiError> {
        let token = self.token_provider.access_token().await?;
        let mut builder = self
            .http
            .get(format!("{}{}{}", self.base_url, USERS_PATH, path));
        for (key, value) in query {
            builder = builder.query(&[(key.as_str(), value.as_str())]);
        }
        let request = builder
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {token}"),
            )
            .build()
            .map_err(network_error)?;
        tracing::debug!(
            url = %request.url(),
            headers = ?redact::headers_for_log(request.headers()),
            "gmail api request"
        );
        let response = self.http.execute(request).await.map_err(network_error)?;
        let status = response.status();
        let body = response.text().await.map_err(network_error)?;
        tracing::debug!(status = status.as_u16(), "gmail api response");
        tracing::trace!(
            body = %redact::redact_json(&body),
            "gmail api response body"
        );
        if !status.is_success() {
            return Err(map_error(status, &body, resource, resource_id));
        }
        serde_json::from_str(&body).map_err(|_| {
            let mut params = BTreeMap::new();
            params.insert("resource".to_owned(), resource.to_owned());
            params.insert(
                "detail".to_owned(),
                "response deserialization failed".to_owned(),
            );
            ApiError::new(ApiErrorCode::ParseFailed, params)
        })
    }
}

impl GmailApi for GmailClient {
    async fn profile(&self) -> Result<Profile, ApiError> {
        self.fetch("/profile", &[], "profile", None).await
    }

    async fn list_labels(&self) -> Result<Vec<Label>, ApiError> {
        let page: LabelsPage = self.fetch("/labels", &[], "labels", None).await?;
        Ok(page.labels)
    }

    async fn list_threads(
        &self,
        query: &str,
        page_token: Option<&str>,
        page_size: u32,
    ) -> Result<ThreadPage, ApiError> {
        let params = list_params(query, page_token, Some(page_size));
        self.fetch("/threads", &params, "threads", None).await
    }

    async fn get_thread(
        &self,
        id: &str,
        format: MessageFormat,
    ) -> Result<Thread, ApiError> {
        let params = [(
            "format".to_owned(),
            format.as_str().to_owned(),
        )];
        self.fetch(
            &format!("/threads/{}", encode_component(id)),
            &params,
            "thread",
            Some(id),
        )
        .await
    }

    async fn list_messages(
        &self,
        query: &str,
        page_token: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        let params = list_params(query, page_token, None);
        self.fetch("/messages", &params, "messages", None).await
    }

    async fn get_message(&self, id: &str, format: MessageFormat) -> Result<Message, ApiError> {
        let params = [(
            "format".to_owned(),
            format.as_str().to_owned(),
        )];
        self.fetch(
            &format!("/messages/{}", encode_component(id)),
            &params,
            "message",
            Some(id),
        )
        .await
    }

    async fn list_history(
        &self,
        start_history_id: &str,
        page_token: Option<&str>,
    ) -> Result<HistoryPage, ApiError> {
        let mut params = vec![("startHistoryId".to_owned(), start_history_id.to_owned())];
        if let Some(token) = page_token {
            params.push(("pageToken".to_owned(), token.to_owned()));
        }
        self.fetch("/history", &params, "history", Some(start_history_id))
            .await
    }
}

fn list_params(
    query: &str,
    page_token: Option<&str>,
    page_size: Option<u32>,
) -> Vec<(String, String)> {
    let mut params = vec![("q".to_owned(), query.to_owned())];
    if let Some(token) = page_token {
        params.push(("pageToken".to_owned(), token.to_owned()));
    }
    if let Some(size) = page_size {
        params.push(("maxResults".to_owned(), size.to_string()));
    }
    params
}

fn network_error(error: reqwest::Error) -> ApiError {
    let mut params = BTreeMap::new();
    params.insert("retryable".to_owned(), "true".to_owned());
    params.insert("detail".to_owned(), redact::scrub_query_secrets(&error.to_string()));
    ApiError::new(ApiErrorCode::Network, params)
}

fn map_error(
    status: reqwest::StatusCode,
    body: &str,
    resource: &str,
    resource_id: Option<&str>,
) -> ApiError {
    let mut params = BTreeMap::new();
    params.insert("status".to_owned(), status.as_u16().to_string());
    if let Some(reason) = error_message(body) {
        params.insert("reason".to_owned(), reason);
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN
            && (body.contains("rateLimitExceeded")
                || body.contains("userRateLimitExceeded")
                || body.contains("RESOURCE_EXHAUSTED")))
    {
        params.insert("retryable".to_owned(), "true".to_owned());
        return ApiError::new(ApiErrorCode::Quota, params);
    }
    if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
        params.insert("retryable".to_owned(), "true".to_owned());
        return ApiError::new(ApiErrorCode::Network, params);
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        params.insert("resource".to_owned(), resource.to_owned());
        if let Some(id) = resource_id {
            params.insert("id".to_owned(), id.to_owned());
        }
        return ApiError::new(ApiErrorCode::NotFound, params);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return ApiError::new(ApiErrorCode::InvalidGrant, params);
    }
    // The domain has no generic 4xx code; ParseFailed is the only variant that
    // is neither retryable nor routed to reconnect/resync handling.
    ApiError::new(ApiErrorCode::ParseFailed, params)
}

fn error_message(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: Option<ErrorDetail>,
    }

    #[derive(Deserialize)]
    struct ErrorDetail {
        message: Option<String>,
    }

    serde_json::from_str::<ErrorBody>(body)
        .ok()?
        .error?
        .message
        .map(|message| redact::scrub_query_secrets(&message))
}