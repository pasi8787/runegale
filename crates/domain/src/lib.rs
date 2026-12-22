use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    Gmail,
    Microsoft,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Gmail => "gmail",
            Provider::Microsoft => "microsoft",
        }
    }
}

impl FromStr for Provider {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "gmail" => Ok(Provider::Gmail),
            "microsoft" => Ok(Provider::Microsoft),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccountStatus {
    Connected,
    Syncing,
    UpToDate,
    ReauthRequired,
    Error,
}

impl AccountStatus {
    pub const ALL: [AccountStatus; 5] = [
        AccountStatus::Connected,
        AccountStatus::Syncing,
        AccountStatus::UpToDate,
        AccountStatus::ReauthRequired,
        AccountStatus::Error,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AccountStatus::Connected => "connected",
            AccountStatus::Syncing => "syncing",
            AccountStatus::UpToDate => "up_to_date",
            AccountStatus::ReauthRequired => "reauth_required",
            AccountStatus::Error => "error",
        }
    }
}

impl FromStr for AccountStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "connected" => Ok(AccountStatus::Connected),
            "syncing" => Ok(AccountStatus::Syncing),
            "up_to_date" => Ok(AccountStatus::UpToDate),
            "reauth_required" => Ok(AccountStatus::ReauthRequired),
            "error" => Ok(AccountStatus::Error),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub provider: Provider,
    pub email: String,
    pub display_name: String,
    pub status: AccountStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncPhase {
    Idle,
    Initial,
    Incremental,
}

impl SyncPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncPhase::Idle => "idle",
            SyncPhase::Initial => "initial",
            SyncPhase::Incremental => "incremental",
        }
    }
}

impl FromStr for SyncPhase {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(SyncPhase::Idle),
            "initial" => Ok(SyncPhase::Initial),
            "incremental" => Ok(SyncPhase::Incremental),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadListItem {
    pub thread_id: String,
    pub subject: String,
    pub snippet: String,
    pub senders: Vec<String>,
    pub latest_date_ms: i64,
    pub unread_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiErrorCode {
    InvalidGrant,
    Network,
    Quota,
    NotFound,
    ParseFailed,
}

impl ApiErrorCode {
    pub const ALL: [ApiErrorCode; 5] = [
        ApiErrorCode::InvalidGrant,
        ApiErrorCode::Network,
        ApiErrorCode::Quota,
        ApiErrorCode::NotFound,
        ApiErrorCode::ParseFailed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ApiErrorCode::InvalidGrant => "invalid_grant",
            ApiErrorCode::Network => "network",
            ApiErrorCode::Quota => "quota",
            ApiErrorCode::NotFound => "not_found",
            ApiErrorCode::ParseFailed => "parse_failed",
        }
    }
}

impl FromStr for ApiErrorCode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "invalid_grant" => Ok(ApiErrorCode::InvalidGrant),
            "network" => Ok(ApiErrorCode::Network),
            "quota" => Ok(ApiErrorCode::Quota),
            "not_found" => Ok(ApiErrorCode::NotFound),
            "parse_failed" => Ok(ApiErrorCode::ParseFailed),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    code: ApiErrorCode,
    params: BTreeMap<String, String>,
}

impl ApiError {
    pub fn new(code: ApiErrorCode, params: BTreeMap<String, String>) -> Self {
        Self { code, params }
    }

    pub fn code(&self) -> ApiErrorCode {
        self.code
    }

    pub fn params(&self) -> &BTreeMap<String, String> {
        &self.params
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_status_covers_design_schema_values() {
        let expected: [&str; 5] = [
            "connected",
            "syncing",
            "up_to_date",
            "reauth_required",
            "error",
        ];
        let actual: Vec<&str> = AccountStatus::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(actual, expected);
        for value in expected {
            let parsed: AccountStatus = value.parse().expect("schema value must parse");
            assert_eq!(parsed.as_str(), value);
        }
        assert!("offline".parse::<AccountStatus>().is_err());
    }

    #[test]
    fn thread_list_item_carries_no_provider_secrets() {
        let item = ThreadListItem {
            thread_id: "1940b2c3d4e5f6a7".to_string(),
            subject: "Quarterly report".to_string(),
            snippet: "Please find the report attached.".to_string(),
            senders: vec!["Alice <alice@example.com>".to_string()],
            latest_date_ms: 1_766_505_600_000,
            unread_count: 2,
        };
        let surface = format!("{item:?}").to_lowercase();
        for forbidden in [
            "token",
            "secret",
            "credential",
            "password",
            "oauth",
            "refresh",
            "bearer",
            "authorization",
        ] {
            assert!(
                !surface.contains(forbidden),
                "ThreadListItem must not expose {forbidden:?}"
            );
        }
    }

    #[test]
    fn api_error_variants_have_no_display_text() {
        let codes: Vec<&str> = ApiErrorCode::ALL.iter().map(|c| c.as_str()).collect();
        let mut sorted = codes.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            codes.len(),
            "each variant needs a distinct code"
        );

        for code in ApiErrorCode::ALL {
            let mut params = BTreeMap::new();
            params.insert("retry_after_ms".to_string(), "30".to_string());
            let err = ApiError::new(code, params.clone());
            assert_eq!(err.code(), code);
            assert_eq!(err.params(), &params);

            let machine = err.code().as_str();
            assert!(
                machine.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{machine} must be a machine code, not display text"
            );
            assert_eq!(machine.parse::<ApiErrorCode>().unwrap(), code);
        }
    }
}
