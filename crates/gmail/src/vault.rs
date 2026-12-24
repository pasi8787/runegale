use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub const VAULT_SERVICE: &str = "runegale";

/// The only token material that is ever persisted. Access tokens live in
/// memory inside [`crate::tokens::TokenStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredToken {
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub obtained_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    NoEntry,
    Unexpected(String),
}

impl From<keyring::Error> for VaultError {
    fn from(error: keyring::Error) -> Self {
        match error {
            keyring::Error::NoEntry => Self::NoEntry,
            other => Self::Unexpected(other.to_string()),
        }
    }
}

pub trait TokenVault: Send + Sync {
    fn store(&self, email: &str, token: &StoredToken) -> Result<(), VaultError>;
    fn load(&self, email: &str) -> Result<Option<StoredToken>, VaultError>;
    fn delete(&self, email: &str) -> Result<(), VaultError>;
}

impl<V: TokenVault + ?Sized> TokenVault for Arc<V> {
    fn store(&self, email: &str, token: &StoredToken) -> Result<(), VaultError> {
        (**self).store(email, token)
    }

    fn load(&self, email: &str) -> Result<Option<StoredToken>, VaultError> {
        (**self).load(email)
    }

    fn delete(&self, email: &str) -> Result<(), VaultError> {
        (**self).delete(email)
    }
}

fn stored_token_from_secret(secret: &str) -> Result<Option<StoredToken>, VaultError> {
    serde_json::from_str(secret)
        .map(Some)
        .map_err(|_| VaultError::Unexpected("token deserialization failed".to_owned()))
}

/// Stores one entry per account in the platform credential store:
/// service [`VAULT_SERVICE`], username = account email, secret = JSON
/// [`StoredToken`]. Only one writer (the active [`crate::tokens::TokenStore`])
/// touches an account's entry at a time.
pub struct CredentialManagerVault;

impl CredentialManagerVault {
    fn entry(&self, email: &str) -> Result<keyring::Entry, VaultError> {
        keyring::Entry::new(VAULT_SERVICE, email).map_err(VaultError::from)
    }
}

impl TokenVault for CredentialManagerVault {
    fn store(&self, email: &str, token: &StoredToken) -> Result<(), VaultError> {
        let entry = self.entry(email)?;
        let secret = serde_json::to_string(token)
            .map_err(|_| VaultError::Unexpected("token serialization failed".to_owned()))?;
        entry.set_password(&secret)?;
        Ok(())
    }

    fn load(&self, email: &str) -> Result<Option<StoredToken>, VaultError> {
        let entry = self.entry(email)?;
        match entry.get_password() {
            Ok(secret) => stored_token_from_secret(&secret),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn delete(&self, email: &str) -> Result<(), VaultError> {
        let entry = self.entry(email)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexpected_deserialization_error_does_not_embed_secret_text() {
        let fragment = "fragment-that-would-leak";
        let secret = format!(r#"{{"refresh_token": "rt", "obtained_at": "{fragment}"}}"#);
        let error = stored_token_from_secret(&secret)
            .expect_err("malformed stored token is rejected");
        let message = format!("{error:?}");
        assert!(!message.contains(fragment), "message: {message}");
        assert!(
            message.contains("token deserialization failed"),
            "message: {message}"
        );
    }
}
