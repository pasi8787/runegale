use std::sync::{Arc, Mutex};

use runegale_domain::ApiErrorCode;
use runegale_gmail::tokens::{TokenError, TokenStore};
use runegale_gmail::vault::StoredToken;

mod common;

use common::MemoryVault;

fn test_store(vault: MemoryVault, server: &common::StubTokenServer) -> TokenStore<MemoryVault> {
    TokenStore::new("alice@example.com", "test-client-id", vault)
        .with_token_endpoint(server.endpoint())
}

#[tokio::test]
async fn vault_stores_refresh_token_only_never_access_token() {
    let vault = MemoryVault::default();
    let server = common::StubTokenServer::start(vec![(
        200,
        common::token_json(
            "ya29.access-token-value",
            3600,
            Some("ya29.refresh-token-value"),
            Some("https://www.googleapis.com/auth/gmail.readonly"),
        ),
    )])
    .await;
    let mut store = test_store(vault.clone(), &server);
    let access_token = store
        .exchange_code(
            "auth-code-value",
            "verifier-value",
            "http://127.0.0.1:1234/callback",
        )
        .await
        .expect("token exchange succeeds");
    assert_eq!(access_token, "ya29.access-token-value");

    let secret = vault.secret("alice@example.com");
    let persisted: serde_json::Value =
        serde_json::from_str(&secret).expect("persisted secret is json");
    let mut keys: Vec<&str> = persisted
        .as_object()
        .expect("persisted secret is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(keys, ["obtained_at", "refresh_token", "scope"]);
    assert_eq!(
        persisted["refresh_token"],
        serde_json::json!("ya29.refresh-token-value")
    );
    assert!(!secret.contains("ya29.access-token-value"));
    assert!(!secret.contains("auth-code-value"));
}

#[tokio::test]
async fn refresh_with_rotated_token_replaces_stored_entry() {
    let vault = MemoryVault::default();
    vault.seed(
        "alice@example.com",
        &StoredToken {
            refresh_token: "old-refresh-token".to_owned(),
            scope: Some("https://www.googleapis.com/auth/gmail.readonly".to_owned()),
            obtained_at: 1_000,
        },
    );
    let server = common::StubTokenServer::start(vec![(
        200,
        common::token_json(
            "ya29.refreshed-access-token",
            3600,
            Some("rotated-refresh-token"),
            None,
        ),
    )])
    .await;
    let mut store = test_store(vault.clone(), &server);
    let access_token = store.refresh().await.expect("refresh succeeds");
    assert_eq!(access_token, "ya29.refreshed-access-token");

    let secret = vault.secret("alice@example.com");
    let persisted: serde_json::Value =
        serde_json::from_str(&secret).expect("persisted secret is json");
    assert_eq!(
        persisted["refresh_token"],
        serde_json::json!("rotated-refresh-token")
    );
    assert_eq!(
        persisted["scope"],
        serde_json::json!("https://www.googleapis.com/auth/gmail.readonly")
    );
    assert!(!secret.contains("old-refresh-token"));
}

#[tokio::test]
async fn token_store_refreshes_proactively_under_60s() {
    let vault = MemoryVault::default();
    vault.seed(
        "alice@example.com",
        &StoredToken {
            refresh_token: "stored-refresh-token".to_owned(),
            scope: None,
            obtained_at: 0,
        },
    );
    let server = common::StubTokenServer::start(vec![
        (
            200,
            common::token_json("ya29.first-token", 3600, None, None),
        ),
        (
            200,
            common::token_json("ya29.second-token", 3600, None, None),
        ),
    ])
    .await;
    let now = Arc::new(Mutex::new(1_000_000u64));
    let mut store = test_store(vault, &server);
    store.set_clock(Arc::new({
        let now = now.clone();
        move || *now.lock().unwrap()
    }));
    store
        .exchange_code("auth-code", "verifier", "http://127.0.0.1:1234/callback")
        .await
        .expect("token exchange succeeds");
    assert_eq!(
        store.access_token().await.expect("fresh token"),
        "ya29.first-token"
    );

    *now.lock().unwrap() = 1_000_000 + 3_600_000 - 59_000;
    assert_eq!(
        store.access_token().await.expect("proactive refresh"),
        "ya29.second-token"
    );
}

#[tokio::test]
async fn token_store_refreshes_on_401() {
    let vault = MemoryVault::default();
    vault.seed(
        "alice@example.com",
        &StoredToken {
            refresh_token: "stored-refresh-token".to_owned(),
            scope: None,
            obtained_at: 0,
        },
    );
    let server = common::StubTokenServer::start(vec![
        (
            200,
            common::token_json("ya29.stale-token", 3600, None, None),
        ),
        (
            200,
            common::token_json("ya29.fresh-after-401", 3600, None, None),
        ),
    ])
    .await;
    let mut store = test_store(vault, &server);
    store
        .exchange_code("auth-code", "verifier", "http://127.0.0.1:1234/callback")
        .await
        .expect("token exchange succeeds");
    assert_eq!(
        store.access_token().await.expect("fresh token"),
        "ya29.stale-token"
    );

    // The Gmail API answers 401 for the cached token; the caller forces a
    // refresh, which must replace the in-memory token.
    let refreshed = store.refresh().await.expect("refresh after 401 succeeds");
    assert_eq!(refreshed, "ya29.fresh-after-401");
    assert_eq!(
        store.access_token().await.expect("refreshed token"),
        "ya29.fresh-after-401"
    );
}

#[tokio::test]
async fn invalid_grant_maps_to_invalid_grant_code() {
    let vault = MemoryVault::default();
    vault.seed(
        "alice@example.com",
        &StoredToken {
            refresh_token: "dead-refresh-token".to_owned(),
            scope: None,
            obtained_at: 0,
        },
    );
    let server = common::StubTokenServer::start(vec![(
        400,
        r#"{"error":"invalid_grant","error_description":"token revoked, callback https://x.example/cb?code=ya29.secret-material&state=xyz"}"#
            .to_owned(),
    )])
    .await;
    let mut store = test_store(vault, &server);
    let error = store.refresh().await.expect_err("invalid_grant must fail");
    assert_eq!(error.code(), Some(ApiErrorCode::InvalidGrant));
    let TokenError::InvalidGrant(api_error) = &error else {
        unreachable!("invalid_grant must carry the api error");
    };
    let description = api_error
        .params()
        .get("error_description")
        .map(String::as_str)
        .expect("error_description param");
    assert!(
        !description.contains("ya29.secret-material"),
        "secret query value leaked into error_description: {description}"
    );
    assert!(
        description.contains("state=xyz"),
        "non-secret values survive: {description}"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "writes a real Windows Credential Manager entry; run manually on Windows"]
fn windows_credential_manager_round_trip() {
    use runegale_gmail::vault::TokenVault;

    let vault = runegale_gmail::vault::CredentialManagerVault;
    let email = "roundtrip-test@example.com";
    let token = StoredToken {
        refresh_token: "roundtrip-refresh-token".to_owned(),
        scope: Some("https://www.googleapis.com/auth/gmail.readonly".to_owned()),
        obtained_at: 0,
    };
    vault.store(email, &token).expect("store token");
    assert_eq!(
        vault.load(email).expect("load token").as_ref(),
        Some(&token)
    );
    vault.delete(email).expect("delete token");
    assert_eq!(vault.load(email).expect("load after delete"), None);
}
