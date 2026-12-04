use super::{CREDENTIAL_ID, GitHubClient, INVALID, RequestError, request_json};
use parchmint_platform_api::{CredentialSecret, CredentialStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

// An account is shared by all open project windows. A successful rotation
// consumes the old refresh token, so read, refresh and replace it together.
static ACCOUNT_UPDATE: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize)]
pub(super) struct AccountTokens {
    access: String,
    refresh: Option<String>,
    expires_at: Option<u64>,
}

impl AccountTokens {
    pub(super) fn from_reply(reply: &Value) -> Result<Self, String> {
        if !reply["token_type"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        {
            return Err(INVALID.into());
        }
        let access = reply["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?;
        Ok(Self {
            access: access.into(),
            refresh: reply["refresh_token"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            expires_at: reply["expires_in"]
                .as_u64()
                .map(|ttl| now().saturating_add(ttl)),
        })
    }

    pub(super) fn access(&self) -> CredentialSecret {
        CredentialSecret::new(self.access.as_str())
    }

    fn persist(&self, store: &dyn CredentialStore) -> Result<(), String> {
        let encoded = serde_json::to_string(self).map_err(|_| INVALID)?;
        store
            .write(CREDENTIAL_ID, &CredentialSecret::new(encoded))
            .map_err(|_| "Could not save GitHub sign-in in the system credential store.".into())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn save_tokens(
    store: &dyn CredentialStore,
    tokens: &AccountTokens,
    cancelled: impl FnOnce() -> bool,
) -> Result<(), String> {
    let _update = ACCOUNT_UPDATE
        .lock()
        .map_err(|_| "GitHub sign-in is unavailable.")?;
    if cancelled() {
        return Err("GitHub sign-in was cancelled.".into());
    }
    tokens.persist(store)
}

pub(in crate::production) fn stored_token(
    store: &dyn CredentialStore,
) -> Result<CredentialSecret, String> {
    account_access(store, GitHubClient::new)?
        .ok_or_else(|| "Sign in to GitHub to choose a private repository.".into())
}

fn read_account(store: &dyn CredentialStore) -> Result<Option<CredentialSecret>, String> {
    store
        .read(CREDENTIAL_ID)
        .map_err(|_| "Could not read GitHub sign-in from the system credential store.".into())
}

pub(super) fn account_access(
    store: &dyn CredentialStore,
    client: impl FnOnce() -> Result<GitHubClient, String>,
) -> Result<Option<CredentialSecret>, String> {
    let _update = ACCOUNT_UPDATE
        .lock()
        .map_err(|_| "GitHub sign-in is unavailable.")?;
    let Some(stored) = read_account(store)? else {
        return Ok(None);
    };
    if !stored.expose().starts_with('{') {
        return Ok((!stored.expose().trim().is_empty()).then_some(stored));
    }
    let Ok(tokens) = serde_json::from_str::<AccountTokens>(stored.expose()) else {
        return Ok(None);
    };
    let Some(refresh) = tokens.refresh.as_deref() else {
        return Ok(tokens
            .expires_at
            .is_none_or(|expiry| now() < expiry)
            .then(|| tokens.access()));
    };
    if tokens
        .expires_at
        .is_none_or(|expiry| now().saturating_add(60) < expiry)
    {
        return Ok(Some(tokens.access()));
    }
    let client = client()?;
    let reply = match request_json(
        client
            .http
            .post(format!("{}/oauth/access_token", client.oauth))
            .form(&[
                ("client_id", client.require_id()?),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
            ]),
    ) {
        Err(RequestError::Unauthorized) => return Ok(None),
        result => result?,
    };
    if !read_account(store)?.is_some_and(|current| current.expose() == stored.expose()) {
        return Err(
            "GitHub sign-in changed in another window. Retry with the current account.".into(),
        );
    }
    match reply["error"].as_str() {
        Some("bad_refresh_token") => return Ok(None),
        Some(_) => return Err("GitHub could not renew your sign-in. Try again.".into()),
        None => {}
    }
    let rotated = AccountTokens::from_reply(&reply)?;
    rotated.persist(store)?;
    Ok(Some(rotated.access()))
}
