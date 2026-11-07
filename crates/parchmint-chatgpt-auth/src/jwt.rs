//! Small, fail-closed RS256 OIDC verifier using ring for RSA, never token-supplied
//! key URLs. Only the algorithm advertised by OpenAI discovery is accepted.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    Account, AuthError, ISSUER, MAX_DOCUMENT_BYTES, MAX_TOKEN_BYTES, Secret, bounded_text,
};

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
    typ: Option<String>,
    crit: Option<Vec<String>>,
    jku: Option<String>,
    x5u: Option<String>,
}

#[derive(Deserialize)]
struct KeySet {
    keys: Vec<Key>,
}

#[derive(Deserialize)]
struct Key {
    kid: Option<String>,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    purpose: Option<String>,
    key_ops: Option<Vec<String>>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: Audience,
    azp: Option<String>,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    nonce: Option<String>,
    email: Option<String>,
    at_hash: Option<String>,
}

pub(crate) struct Validation<'a> {
    pub client_id: &'a str,
    pub nonce: &'a Secret,
    pub require_nonce: bool,
    pub access_token: &'a Secret,
    pub now: u64,
}

pub(crate) fn verify(
    token: &Secret,
    jwks: &[u8],
    validation: Validation<'_>,
) -> Result<Account, AuthError> {
    if token.expose().len() > MAX_TOKEN_BYTES || jwks.len() > MAX_DOCUMENT_BYTES {
        return Err(AuthError::InvalidToken);
    }
    let parts: Vec<_> = token.expose().split('.').collect();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(AuthError::InvalidToken);
    }
    let header: Header =
        serde_json::from_slice(&decode(parts[0])?).map_err(|_| AuthError::InvalidToken)?;
    if header.alg != "RS256"
        || !bounded_text(&header.kid, 256)
        || header.typ.as_deref().is_some_and(|typ| typ != "JWT")
        || header.crit.as_ref().is_some_and(|crit| !crit.is_empty())
        || header.jku.is_some()
        || header.x5u.is_some()
    {
        return Err(AuthError::InvalidToken);
    }
    let keys: KeySet = serde_json::from_slice(jwks).map_err(|_| AuthError::InvalidToken)?;
    if keys.keys.len() > 64 {
        return Err(AuthError::InvalidToken);
    }
    let mut matching = keys
        .keys
        .iter()
        .filter(|key| key.kid.as_deref() == Some(header.kid.as_str()));
    let key = matching.next().ok_or(AuthError::InvalidToken)?;
    if matching.next().is_some()
        || key.kty != "RSA"
        || key.alg.as_deref().is_some_and(|alg| alg != "RS256")
        || key
            .purpose
            .as_deref()
            .is_some_and(|purpose| purpose != "sig")
        || key
            .key_ops
            .as_ref()
            .is_some_and(|ops| !ops.iter().any(|op| op == "verify"))
    {
        return Err(AuthError::InvalidToken);
    }
    let n = decode(key.n.as_deref().ok_or(AuthError::InvalidToken)?)?;
    let e = decode(key.e.as_deref().ok_or(AuthError::InvalidToken)?)?;
    if !(256..=1024).contains(&n.len()) || e.is_empty() || e.len() > 8 {
        return Err(AuthError::InvalidToken);
    }
    let signature = decode(parts[2])?;
    let signed_length = parts[0].len() + 1 + parts[1].len();
    RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            &token.expose().as_bytes()[..signed_length],
            &signature,
        )
        .map_err(|_| AuthError::InvalidToken)?;
    // Identity values are interpreted only after cryptographic verification.
    let claims: Claims =
        serde_json::from_slice(&decode(parts[1])?).map_err(|_| AuthError::InvalidToken)?;
    let (audience_matches, multiple) = match &claims.aud {
        Audience::One(value) => (value == validation.client_id, false),
        Audience::Many(values) => (
            values.iter().any(|value| value == validation.client_id),
            values.len() > 1,
        ),
    };
    if claims.iss != ISSUER
        || !bounded_text(&claims.sub, 512)
        || !audience_matches
        || (multiple && claims.azp.as_deref() != Some(validation.client_id))
        || claims
            .azp
            .as_deref()
            .is_some_and(|azp| azp != validation.client_id)
        || claims.exp <= validation.now.saturating_sub(5)
        || claims.exp <= claims.iat
        || claims.iat > validation.now.saturating_add(5)
        || claims
            .nbf
            .is_some_and(|nbf| nbf > validation.now.saturating_add(5))
    {
        return Err(AuthError::InvalidToken);
    }
    match claims.nonce {
        Some(nonce) if bool::from(nonce.as_bytes().ct_eq(validation.nonce.expose().as_bytes())) => {
        }
        None if !validation.require_nonce => {}
        _ => return Err(AuthError::InvalidToken),
    }
    if let Some(at_hash) = claims.at_hash {
        let hash = Sha256::digest(validation.access_token.expose().as_bytes());
        let supplied = decode(&at_hash)?;
        if !bool::from(supplied.as_slice().ct_eq(&hash[..16])) {
            return Err(AuthError::InvalidToken);
        }
    }
    if claims
        .email
        .as_ref()
        .is_some_and(|email| !bounded_text(email, 320))
    {
        return Err(AuthError::InvalidToken);
    }
    Ok(Account {
        issuer: claims.iss,
        subject: claims.sub,
        client_id: validation.client_id.to_owned(),
        email: claims.email,
    })
}

fn decode(value: &str) -> Result<Vec<u8>, AuthError> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| AuthError::InvalidToken)
}
