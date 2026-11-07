//! Public-client Sign in with ChatGPT for ParchMint's local runtime.
//!
//! Independently authored from the public protocol documentation. No OpenAI
//! devkit source is included. Browser launch, user-visible consent, and protected
//! credential persistence belong to the desktop/platform integration.

mod callback;
mod client;
mod jwt;
mod storage;
mod transport;

pub use callback::PendingSignIn;
pub use client::{AuthClient, Consent, SignInTarget};
pub use storage::{LockedSessionStore, ProtectedStore, SessionStore, SessionStoreGuard};
pub use transport::{HttpResponse, HttpTransport, ReqwestTransport};

use std::{collections::BTreeSet, fmt};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const ISSUER: &str = "https://auth.openai.com";
pub const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const MAX_DOCUMENT_BYTES: usize = 256 * 1024;
const MAX_TOKEN_BYTES: usize = 32 * 1024;

/// Deliberately redacted. Explicit exposure is only for transport or protected
/// storage, never UI, diagnostics, environment variables, or command lines.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Stable installation identity. Generate once, persist before first sign-in,
/// and reuse across sign-outs. This is not an authentication credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostId(String);

impl HostId {
    pub fn generate() -> Result<Self, AuthError> {
        let mut bytes = [0_u8; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| AuthError::Random)?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self(format!(
            "urn:uuid:{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )))
    }

    /// Accept the UUIDv4 form this implementation emits; do not use user IDs.
    pub fn parse(value: &str) -> Result<Self, AuthError> {
        let uuid = value
            .strip_prefix("urn:uuid:")
            .ok_or(AuthError::Configuration)?;
        if uuid.len() != 36
            || !uuid.bytes().enumerate().all(|(i, byte)| {
                if [8, 13, 18, 23].contains(&i) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
            || uuid.as_bytes()[14] != b'4'
            || !matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
        {
            return Err(AuthError::Configuration);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A registration belongs to one verified subject and issued client ID.
/// Email is display metadata, never the registration key or workspace ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub issuer: String,
    pub subject: String,
    pub client_id: String,
    pub email: Option<String>,
}

impl Account {
    /// Opaque identifier suitable for the platform credential-store key.
    pub fn storage_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(format!(
            "{}\0{}\0{}",
            self.issuer, self.subject, self.client_id
        ));
        format!(
            "chatgpt_{}",
            hash.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    account: Account,
    host_id: HostId,
    access_token: Secret,
    refresh_token: Option<Secret>,
    id_token: Secret,
    nonce: Secret,
    scopes: BTreeSet<String>,
    expires_at: u64,
    earliest_refresh_at: Option<u64>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("credentials", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl Session {
    pub fn account(&self) -> &Account {
        &self.account
    }
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
    pub fn plan_enabled(&self) -> bool {
        self.scopes.contains(PLAN_SCOPE) && self.scopes.contains("resource.invoke")
    }

    /// Never hands out expired or identity-only credentials for inference.
    pub fn access_token(&self, now: u64) -> Result<&Secret, AuthError> {
        if !self.plan_enabled() {
            return Err(AuthError::PlanNotAuthorized);
        }
        if now >= self.expires_at {
            return Err(AuthError::SignInRequired);
        }
        Ok(&self.access_token)
    }

    pub fn encode_for_protected_storage(&self) -> Result<Secret, AuthError> {
        serde_json::to_string(self)
            .map(Secret::new)
            .map_err(|_| AuthError::Storage)
    }

    /// Only call on a record read from the authenticated user's protected store.
    /// Deserialization is not an alternative to validating an OAuth exchange.
    pub fn from_protected_storage(secret: &Secret) -> Result<Self, AuthError> {
        if secret.expose().len() > MAX_DOCUMENT_BYTES {
            return Err(AuthError::Storage);
        }
        let session: Self =
            serde_json::from_str(secret.expose()).map_err(|_| AuthError::Storage)?;
        if session.account.issuer != ISSUER
            || !valid_client_id(&session.account.client_id)
            || !bounded_text(&session.account.subject, 512)
            || HostId::parse(session.host_id.as_str()).is_err()
            || !valid_secret(&session.access_token)
            || !valid_secret(&session.id_token)
            || !valid_secret(&session.nonce)
            || session
                .refresh_token
                .as_ref()
                .is_some_and(|token| !valid_secret(token))
        {
            return Err(AuthError::Storage);
        }
        Ok(session)
    }
}

/// Safe errors never contain callback query values, tokens, or response bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    Configuration,
    Random,
    Listener,
    Cancelled,
    TimedOut,
    InvalidCallback,
    StateMismatch,
    ConsentDenied,
    InvalidToken,
    IdentityMismatch,
    PlanNotAuthorized,
    SignInRequired,
    Transport,
    Http(u16),
    InvalidGrant,
    InvalidClient,
    Storage,
    Busy,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Configuration => "ChatGPT sign-in configuration is invalid.",
            Self::Random => "Could not prepare secure ChatGPT sign-in.",
            Self::Listener => "Could not start the local ChatGPT sign-in callback.",
            Self::Cancelled => "ChatGPT sign-in was cancelled.",
            Self::TimedOut => "ChatGPT sign-in timed out. Please try again.",
            Self::InvalidCallback | Self::StateMismatch => {
                "ChatGPT sign-in callback could not be verified."
            }
            Self::ConsentDenied => "ChatGPT sign-in permission was declined.",
            Self::InvalidToken => "ChatGPT sign-in credentials could not be verified.",
            Self::IdentityMismatch => {
                "ChatGPT sign-in returned a different account or registration."
            }
            Self::PlanNotAuthorized => "This sign-in does not authorize ChatGPT plan usage.",
            Self::SignInRequired | Self::InvalidGrant => "Please sign in to ChatGPT again.",
            Self::InvalidClient => "The ChatGPT registration could not be accepted.",
            Self::Transport | Self::Http(_) => {
                "Could not contact ChatGPT sign-in. Please try again."
            }
            Self::Storage => "Could not safely save ChatGPT credentials.",
            Self::Busy => "Another ChatGPT account operation is running. Please try again.",
        })
    }
}

impl std::error::Error for AuthError {}

fn random_secret() -> Result<Secret, AuthError> {
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AuthError::Random)?;
    Ok(Secret::new(URL_SAFE_NO_PAD.encode(bytes)))
}

fn bounded_text(value: &str, maximum: usize) -> bool {
    !value.is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
}

fn valid_secret(value: &Secret) -> bool {
    bounded_text(value.expose(), MAX_TOKEN_BYTES)
}

fn valid_client_id(value: &str) -> bool {
    value.starts_with("oaiapp_")
        && value.len() <= 256
        && value.len() > 7
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

#[cfg(test)]
mod tests;
