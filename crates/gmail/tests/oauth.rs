use runegale_gmail::oauth::{
    build_auth_url, build_token_exchange_params, generate_state, google_client_id,
    google_client_secret, PkcePair, AUTH_ENDPOINT, GMAIL_READONLY_SCOPE, TOKEN_ENDPOINT,
};

#[test]
fn pkce_verifier_length_and_charset_valid() {
    for _ in 0..32 {
        let pair = PkcePair::generate();
        let verifier = pair.verifier();
        assert!(
            (43..=128).contains(&verifier.len()),
            "verifier length {} out of RFC 7636 range",
            verifier.len()
        );
        assert!(
            verifier.chars().all(|c| c.is_ascii_alphanumeric()
                || c == '-'
                || c == '_'
                || c == '.'
                || c == '~'),
            "verifier contains non-unreserved character: {verifier}"
        );
        assert_eq!(
            pair.challenge(),
            PkcePair::s256_challenge(verifier),
            "challenge must be base64url(sha256(verifier))"
        );
    }
}

#[test]
fn pkce_s256_challenge_matches_rfc_vectors() {
    assert_eq!(
        PkcePair::s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[test]
fn state_nonce_is_random_and_base64url() {
    let first = generate_state();
    let second = generate_state();
    assert!(first.len() >= 43, "state must cover >= 32 random bytes");
    assert!(
        first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "state must be base64url without padding"
    );
    assert_ne!(first, second, "state nonce must not repeat");
}

#[test]
fn auth_url_contains_pkce_and_readonly_scope() {
    let url = build_auth_url(
        "test-client-id.apps.googleusercontent.com",
        "http://127.0.0.1:54321/",
        "nonce-state",
        "challenge-value",
    );
    assert!(url.starts_with(&format!("{AUTH_ENDPOINT}?")));
    for expected in [
        "client_id=test-client-id.apps.googleusercontent.com",
        "redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2F",
        "response_type=code",
        "scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.readonly",
        "state=nonce-state",
        "code_challenge=challenge-value",
        "code_challenge_method=S256",
        "access_type=offline",
        "prompt=consent",
    ] {
        assert!(url.contains(expected), "auth url missing {expected}: {url}");
    }
    assert!(
        !url.contains("client_secret"),
        "public client must never embed a secret: {url}"
    );
    assert_eq!(
        GMAIL_READONLY_SCOPE,
        "https://www.googleapis.com/auth/gmail.readonly"
    );
}

#[test]
fn token_exchange_params_omit_secret_when_unset() {
    let params = build_token_exchange_params(
        "test-client-id",
        "auth-code",
        "verifier-value",
        "http://127.0.0.1:54321/",
        None,
    );
    let as_map: std::collections::BTreeMap<&str, &str> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(as_map["grant_type"], "authorization_code");
    assert_eq!(as_map["code"], "auth-code");
    assert_eq!(as_map["code_verifier"], "verifier-value");
    assert_eq!(as_map["redirect_uri"], "http://127.0.0.1:54321/");
    assert_eq!(as_map["client_id"], "test-client-id");
    assert!(!as_map.contains_key("client_secret"));
    assert_eq!(TOKEN_ENDPOINT, "https://oauth2.googleapis.com/token");
}

#[test]
fn token_exchange_params_include_secret_when_set() {
    let params = build_token_exchange_params(
        "test-client-id",
        "auth-code",
        "verifier-value",
        "http://127.0.0.1:54321/",
        Some("test-client-secret"),
    );
    let as_map: std::collections::BTreeMap<&str, &str> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(as_map["grant_type"], "authorization_code");
    assert_eq!(as_map["code"], "auth-code");
    assert_eq!(as_map["code_verifier"], "verifier-value");
    assert_eq!(as_map["redirect_uri"], "http://127.0.0.1:54321/");
    assert_eq!(as_map["client_id"], "test-client-id");
    assert_eq!(as_map["client_secret"], "test-client-secret");
}

// option_env! bakes values at compile time (ADR 0008), so the tests compare
// against the same env as seen at build time: unset -> None, set -> reflected.
// Any hardcoded credential would diverge from this and fail the guard.
#[test]
fn google_client_secret_comes_only_from_build_env() {
    assert_eq!(
        google_client_secret(),
        option_env!("RUNEGALE_GOOGLE_CLIENT_SECRET"),
        "client secret must come only from RUNEGALE_GOOGLE_CLIENT_SECRET at build time, never hardcoded"
    );
}

#[test]
fn google_client_id_comes_only_from_build_env() {
    assert_eq!(
        google_client_id(),
        option_env!("RUNEGALE_GOOGLE_CLIENT_ID"),
        "client id must come only from RUNEGALE_GOOGLE_CLIENT_ID at build time, never hardcoded"
    );
}
