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
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.text().await.map_err(network_error)?;
        tracing::debug!(status = status.as_u16(), "gmail api response");
        tracing::trace!(
            body = %redact::redact_json(&body),
            "gmail api response body"
        );
        if !status.is_success() {
            return Err(map_error(
                status,
                &body,
                retry_after.as_deref(),
                resource,
                resource_id,
            ));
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
    retry_after: Option<&str>,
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
        // Retry-After hints travel as parsed numbers only; the raw header and
        // body never reach params (#73 redaction).
        if let Some(secs) = retry_after.and_then(|value| value.trim().parse::<u64>().ok()) {
            params.insert("retry_after_secs".to_owned(), secs.to_string());
        }
        if let Some(at_ms) = retry_after_timestamp_ms(body) {
            params.insert("retry_after_at_ms".to_owned(), at_ms.to_string());
        }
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

const RETRY_AFTER_MARKER: &str = "Retry after ";

/// Extracts the epoch-ms instant Gmail embeds in quota error messages as
/// `Retry after <RFC3339 UTC | "YYYY-MM-DD HH:MM:SS[.frac] UTC">`.
fn retry_after_timestamp_ms(body: &str) -> Option<i64> {
    let rest = body.find(RETRY_AFTER_MARKER)? + RETRY_AFTER_MARKER.len();
    parse_utc_timestamp_ms(body.get(rest..)?)
}

fn parse_utc_timestamp_ms(input: &str) -> Option<i64> {
    let date_end = input
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(input.len());
    let (date, rest) = input.split_at(date_end);
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
    {
        return None;
    }
    let (time, needs_z) = rest
        .strip_prefix(['T', 't'])
        .map(|rest| (rest, true))
        .or_else(|| rest.strip_prefix(' ').map(|rest| (rest, false)))?;
    let time_end = time
        .find(|c: char| !(c.is_ascii_digit() || c == ':' || c == '.'))
        .unwrap_or(time.len());
    let (time, rest) = time.split_at(time_end);
    let mut parts = time.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second_text = parts.next()?;
    if parts.next().is_some() || hour > 23 || minute > 59 {
        return None;
    }
    let (second_text, frac) = second_text.split_once('.').unwrap_or((second_text, ""));
    let second: u32 = second_text.parse().ok()?;
    if second > 60 {
        return None;
    }
    let mut frac_ms = 0i64;
    for (index, digit) in frac.chars().enumerate() {
        if index == 3 {
            break;
        }
        if !digit.is_ascii_digit() {
            return None;
        }
        frac_ms = frac_ms
            .checked_mul(10)?
            .checked_add(i64::from(digit.to_digit(10)?))?;
    }
    // Only explicit UTC markers are trusted: `Z` for the RFC3339 form, the
    // literal `UTC` for the space form. An offset suffix (+08:00, UTC-5, ...)
    // or a bare timestamp means the instant is unknown, so drop the hint.
    let rest = if needs_z {
        rest.strip_prefix(['Z', 'z'])?
    } else {
        rest.trim_start().strip_prefix("UTC")?
    };
    if rest.starts_with(|c: char| c.is_ascii_digit() || c == '+' || c == '-') {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let time_s = i64::from(hour)
        .checked_mul(3_600)?
        .checked_add(i64::from(minute).checked_mul(60)?)?
        .checked_add(i64::from(second))?;
    let epoch_s = days.checked_mul(86_400)?.checked_add(time_s)?;
    epoch_s
        .checked_mul(1_000)?
        .checked_add(frac_ms.checked_mul(scale_frac(frac))?)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

fn scale_frac(frac: &str) -> i64 {
    match frac.chars().count() {
        0 => 0,
        1 => 100,
        2 => 10,
        _ => 1,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let month = i64::from(month);
    let day = i64::from(day);
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era
        .checked_mul(365)?
        .checked_add(year_of_era / 4)?
        .checked_sub(year_of_era / 100)?
        .checked_add(day_of_year)?;
    era.checked_mul(146_097)?
        .checked_add(day_of_era)?
        .checked_sub(719_468)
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

#[cfg(test)]
mod tests {
    use super::parse_utc_timestamp_ms;

    #[test]
    fn parses_rfc3339_utc_timestamp() {
        assert_eq!(
            parse_utc_timestamp_ms("2026-12-26T12:00:00Z"),
            Some(1_798_286_400_000)
        );
        assert_eq!(
            parse_utc_timestamp_ms("2026-12-26T12:00:00.5Z"),
            Some(1_798_286_400_500)
        );
    }

    #[test]
    fn parses_space_form_utc_timestamp() {
        assert_eq!(
            parse_utc_timestamp_ms("2026-12-26 12:00:00.5 UTC"),
            Some(1_798_286_400_500)
        );
    }

    #[test]
    fn lowercase_t_and_z_forms_parse() {
        assert_eq!(
            parse_utc_timestamp_ms("2026-12-26t12:00:00z"),
            Some(1_798_286_400_000)
        );
    }

    #[test]
    fn offsets_are_rejected() {
        assert_eq!(parse_utc_timestamp_ms("2026-12-26T12:00:00+08:00"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26T12:00:00-05:00"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26 12:00:00 UTC+01:00"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26 12:00:00 UTC-5"), None);
    }

    #[test]
    fn missing_utc_markers_are_rejected() {
        assert_eq!(parse_utc_timestamp_ms("2026-12-26T12:00:00"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26 12:00:00"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-2612:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26 12:00:00 GMT"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-12-26T12:00:00+0000"), None);
    }

    #[test]
    fn invalid_dates_are_rejected() {
        assert_eq!(parse_utc_timestamp_ms("2026-02-31T00:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-00-10T00:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("2026-01-00T00:00:00Z"), None);
    }

    #[test]
    fn leap_days_follow_the_calendar() {
        assert!(parse_utc_timestamp_ms("2028-02-29T00:00:00Z").is_some());
        assert_eq!(parse_utc_timestamp_ms("2026-02-29T00:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("1900-02-29T00:00:00Z"), None);
        assert!(parse_utc_timestamp_ms("2000-02-29T00:00:00Z").is_some());
    }

    #[test]
    fn nine_digit_years_return_none_instead_of_overflowing() {
        assert_eq!(parse_utc_timestamp_ms("999999999-01-01T00:00:00Z"), None);
        assert_eq!(parse_utc_timestamp_ms("999999999-12-31 23:59:59 UTC"), None);
    }
}