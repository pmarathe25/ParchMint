use std::{
    collections::BTreeSet,
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    AUTHORIZE_URL, Account, AuthError, DISCOVERY_URL, HostId, HttpTransport, ISSUER, PendingSignIn,
    RESOURCE, ReqwestTransport, SCOPES, Secret, Session, SessionStore, TOKEN_URL, bounded_text,
    jwt, random_secret, transport, valid_client_id, valid_secret,
};

/// EnablePlan must only follow the user's explicit request to enable plan usage.
/// Ordinary sign-in must not force the user through consent repeatedly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    SignIn,
    EnablePlan,
}

pub enum SignInTarget<'a> {
    New,
    Returning(&'a Session),
    /// Reconnect a signed-out registration without retained tokens or hints.
    SignedOut(&'a Account),
}

pub struct AuthClient {
    transport: Arc<dyn HttpTransport>,
    pub(crate) clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: String,
    jwks_uri: String,
    id_token_signing_alg_values_supported: Vec<String>,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: Secret,
    refresh_token: Option<Secret>,
    id_token: Option<Secret>,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
    earliest_refresh_at: Option<u64>,
}

impl AuthClient {
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            transport,
            clock: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            }),
        }
    }

    pub fn production() -> Result<Self, AuthError> {
        Ok(Self::new(Arc::new(ReqwestTransport::new()?)))
    }

    /// Bind the callback socket before the caller opens the returned browser URL.
    /// The host ID must already have been persisted by the desktop integration.
    pub fn begin(
        &self,
        host_id: &HostId,
        target: SignInTarget<'_>,
        consent: Consent,
    ) -> Result<PendingSignIn, AuthError> {
        HostId::parse(host_id.as_str())?;
        let (account, hint) = match target {
            SignInTarget::New => (None, None),
            SignInTarget::Returning(session) => {
                (Some(session.account.clone()), Some(&session.id_token))
            }
            SignInTarget::SignedOut(account) => (Some(account.clone()), None),
        };
        if account.as_ref().is_some_and(|account| {
            account.issuer != ISSUER
                || !valid_client_id(&account.client_id)
                || !bounded_text(&account.subject, 512)
        }) {
            return Err(AuthError::Configuration);
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| AuthError::Listener)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| AuthError::Listener)?;
        let port = listener
            .local_addr()
            .map_err(|_| AuthError::Listener)?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
        let state = random_secret()?;
        let nonce = random_secret()?;
        let verifier = random_secret()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.expose().as_bytes()));
        let mut url = url::Url::parse(AUTHORIZE_URL).map_err(|_| AuthError::Configuration)?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair(
                    "client_id",
                    account
                        .as_ref()
                        .map_or("dynamic_agent_client", |account| &account.client_id),
                )
                .append_pair("ext_agent_host_id", host_id.as_str())
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("scope", SCOPES)
                .append_pair("resource", RESOURCE)
                .append_pair("state", state.expose())
                .append_pair("nonce", nonce.expose())
                .append_pair("code_challenge_method", "S256")
                .append_pair("code_challenge", &challenge);
            if account.is_none() {
                query.append_pair("agent_name_hint", "ParchMint");
            }
            if let Some(hint) = hint {
                query.append_pair("id_token_hint", hint.expose());
            }
            if consent == Consent::EnablePlan {
                query.append_pair("prompt", "consent");
            }
        }
        Ok(PendingSignIn {
            listener,
            authorization_url: Secret::new(url.to_string()),
            redirect_uri,
            host_id: host_id.clone(),
            state,
            nonce,
            verifier,
            account,
            started: Instant::now(),
        })
    }

    /// Consumes the attempt exactly once. Call on a worker. The caller must check
    /// cancellation/session generation again before activating and persisting it.
    pub fn finish(
        &self,
        pending: PendingSignIn,
        cancelled: &AtomicBool,
    ) -> Result<Session, AuthError> {
        let callback = pending.wait(cancelled)?;
        if cancelled.load(Ordering::Acquire) {
            return Err(AuthError::Cancelled);
        }
        let discovery = self.discovery()?;
        if cancelled.load(Ordering::Acquire) {
            return Err(AuthError::Cancelled);
        }
        let bytes = transport::success(self.transport.post_form(
            TOKEN_URL,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &callback.client_id),
                ("code", callback.code.expose()),
                ("code_verifier", pending.verifier.expose()),
                ("redirect_uri", &pending.redirect_uri),
                ("resource", RESOURCE),
            ],
        )?)?;
        let received_at = (self.clock)();
        let tokens = parse_tokens(&bytes)?;
        let id_token = tokens.id_token.ok_or(AuthError::InvalidToken)?;
        let jwks = transport::success(self.transport.get(&discovery.jwks_uri)?)?;
        let now = (self.clock)();
        let account = jwt::verify(
            &id_token,
            &jwks,
            jwt::Validation {
                client_id: &callback.client_id,
                nonce: &pending.nonce,
                require_nonce: true,
                access_token: &tokens.access_token,
                now,
            },
        )?;
        if pending
            .account
            .as_ref()
            .is_some_and(|previous| !same_identity(previous, &account))
        {
            return Err(AuthError::IdentityMismatch);
        }
        let scopes = parse_scopes(tokens.scope.as_deref().ok_or(AuthError::InvalidToken)?)?;
        if scopes.contains("offline_access") && tokens.refresh_token.is_none() {
            return Err(AuthError::InvalidToken);
        }
        let session = Session {
            account,
            host_id: pending.host_id,
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            id_token,
            nonce: pending.nonce,
            scopes,
            expires_at: received_at
                .checked_add(tokens.expires_in)
                .ok_or(AuthError::InvalidToken)?,
            earliest_refresh_at: tokens.earliest_refresh_at,
        };
        if cancelled.load(Ordering::Acquire) {
            // Best effort cleanup of a successfully minted, cancelled grant.
            let _ = self.revoke(&session);
            return Err(AuthError::Cancelled);
        }
        Ok(session)
    }

    /// Caller must hold the store's complete cross-process transaction lock and
    /// save the returned replacement before exposing its access token. Prefer
    /// access_token(), which enforces those rules.
    pub fn refresh(&self, session: &Session) -> Result<Session, AuthError> {
        let refresh = session
            .refresh_token
            .as_ref()
            .ok_or(AuthError::SignInRequired)?;
        let discovery = self.discovery()?;
        let bytes = transport::success(self.transport.post_form(
            TOKEN_URL,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &session.account.client_id),
                ("refresh_token", refresh.expose()),
                ("resource", RESOURCE),
            ],
        )?)?;
        let tokens = parse_tokens(&bytes)?;
        let now = (self.clock)();
        let (id_token, account) = if let Some(id_token) = tokens.id_token {
            let jwks = transport::success(self.transport.get(&discovery.jwks_uri)?)?;
            let account = jwt::verify(
                &id_token,
                &jwks,
                jwt::Validation {
                    client_id: &session.account.client_id,
                    nonce: &session.nonce,
                    require_nonce: false,
                    access_token: &tokens.access_token,
                    now,
                },
            )?;
            if !same_identity(&account, &session.account) {
                return Err(AuthError::IdentityMismatch);
            }
            (id_token, account)
        } else {
            (session.id_token.clone(), session.account.clone())
        };
        let scopes = match tokens.scope {
            Some(scope) => parse_scopes(&scope)?,
            None => session.scopes.clone(),
        };
        Ok(Session {
            account,
            host_id: session.host_id.clone(),
            access_token: tokens.access_token,
            refresh_token: Some(tokens.refresh_token.ok_or(AuthError::InvalidToken)?),
            id_token,
            nonce: session.nonce.clone(),
            scopes,
            expires_at: now
                .checked_add(tokens.expires_in)
                .ok_or(AuthError::InvalidToken)?,
            earliest_refresh_at: tokens.earliest_refresh_at,
        })
    }

    /// Reload under a lock, refresh if needed, durably replace, then return only
    /// the access token. This lock must cover all windows and processes.
    pub fn access_token(
        &self,
        store: &dyn SessionStore,
        account: &Account,
    ) -> Result<Secret, AuthError> {
        let mut guard = store.lock(account)?;
        let mut session = guard.load()?.ok_or(AuthError::SignInRequired)?;
        if !same_identity(account, session.account()) {
            return Err(AuthError::IdentityMismatch);
        }
        if !session.plan_enabled() {
            return Err(AuthError::PlanNotAuthorized);
        }
        let now = (self.clock)();
        if session.expires_at <= now.saturating_add(120)
            && session
                .earliest_refresh_at
                .is_none_or(|earliest| earliest <= now)
        {
            match self.refresh(&session) {
                Ok(replacement) => {
                    if guard.save(&replacement).is_err() {
                        // The old refresh token may already have been rotated.
                        // Never knowingly resume it after failing to persist the
                        // replacement. Best effort remote and local cleanup.
                        let _ = self.revoke(&replacement);
                        let _ = guard.clear();
                        return Err(AuthError::Storage);
                    }
                    session = replacement;
                }
                Err(AuthError::InvalidGrant) => {
                    guard.clear()?;
                    return Err(AuthError::SignInRequired);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(session.access_token((self.clock)())?.clone())
    }

    pub fn revoke(&self, session: &Session) -> Result<(), AuthError> {
        let Some(refresh) = session.refresh_token.as_ref() else {
            return Ok(());
        };
        let discovery = self.discovery()?;
        transport::success(self.transport.post_form(
            &discovery.revocation_endpoint,
            &[
                ("token", refresh.expose()),
                ("token_type_hint", "refresh_token"),
                ("client_id", &session.account.client_id),
            ],
        )?)
        .map(|_| ())
    }

    /// Stop/cancel this account's requests before calling. Local tokens are
    /// cleared even if remote revocation fails; report that failure to the user
    /// and offer ChatGPT settings. Retain Account and HostId separately.
    pub fn sign_out(&self, store: &dyn SessionStore, account: &Account) -> Result<(), AuthError> {
        let mut guard = store.lock(account)?;
        let result = match guard.load() {
            Ok(Some(session)) => self.revoke(&session),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        guard.clear()?;
        result
    }

    fn discovery(&self) -> Result<Discovery, AuthError> {
        let bytes = transport::success(self.transport.get(DISCOVERY_URL)?)?;
        let discovery: Discovery =
            serde_json::from_slice(&bytes).map_err(|_| AuthError::Configuration)?;
        if discovery.issuer != ISSUER
            || discovery.authorization_endpoint != AUTHORIZE_URL
            || discovery.token_endpoint != TOKEN_URL
            || !discovery
                .id_token_signing_alg_values_supported
                .iter()
                .any(|alg| alg == "RS256")
        {
            return Err(AuthError::Configuration);
        }
        transport::auth_url(&discovery.jwks_uri)?;
        transport::auth_url(&discovery.revocation_endpoint)?;
        Ok(discovery)
    }
}

fn parse_tokens(bytes: &[u8]) -> Result<Tokens, AuthError> {
    let tokens: Tokens = serde_json::from_slice(bytes).map_err(|_| AuthError::InvalidToken)?;
    if !tokens.token_type.eq_ignore_ascii_case("Bearer")
        || !(1..=86400).contains(&tokens.expires_in)
        || !valid_secret(&tokens.access_token)
        || tokens
            .refresh_token
            .as_ref()
            .is_some_and(|token| !valid_secret(token))
        || tokens
            .id_token
            .as_ref()
            .is_some_and(|token| !valid_secret(token))
    {
        return Err(AuthError::InvalidToken);
    }
    Ok(tokens)
}

fn parse_scopes(value: &str) -> Result<BTreeSet<String>, AuthError> {
    if value.len() > 4096 || !value.is_ascii() || value.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(AuthError::InvalidToken);
    }
    Ok(value.split_ascii_whitespace().map(str::to_owned).collect())
}

pub(crate) fn same_identity(left: &Account, right: &Account) -> bool {
    left.issuer == right.issuer
        && left.subject == right.subject
        && left.client_id == right.client_id
}
