use std::{fmt, io::Read, time::Duration};

use crate::{AuthError, MAX_DOCUMENT_BYTES};

/// Sensitive HTTP payload. Its Debug implementation never prints the body.
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Injectable for offline contract tests. Implementations must bound responses,
/// disable redirects and retries, and never log URLs, forms, or bodies.
pub trait HttpTransport: Send + Sync {
    fn get(&self, url: &str) -> Result<HttpResponse, AuthError>;
    fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpResponse, AuthError>;
}

pub struct ReqwestTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, AuthError> {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .https_only(true)
            .build()
            .map_err(|_| AuthError::Transport)?;
        Ok(Self { client })
    }
}

pub(crate) fn auth_url(value: &str) -> Result<url::Url, AuthError> {
    let url = url::Url::parse(value).map_err(|_| AuthError::Configuration)?;
    if url.scheme() != "https"
        || url.host_str() != Some("auth.openai.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(AuthError::Configuration);
    }
    Ok(url)
}

fn response(response: reqwest::blocking::Response) -> Result<HttpResponse, AuthError> {
    let status = response.status().as_u16();
    if response
        .content_length()
        .is_some_and(|size| size > MAX_DOCUMENT_BYTES as u64)
    {
        return Err(AuthError::InvalidToken);
    }
    let mut body = Vec::new();
    response
        .take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| AuthError::Transport)?;
    if body.len() > MAX_DOCUMENT_BYTES {
        return Err(AuthError::InvalidToken);
    }
    Ok(HttpResponse { status, body })
}

impl HttpTransport for ReqwestTransport {
    fn get(&self, value: &str) -> Result<HttpResponse, AuthError> {
        response(
            self.client
                .get(auth_url(value)?)
                .send()
                .map_err(|_| AuthError::Transport)?,
        )
    }

    fn post_form(&self, value: &str, form: &[(&str, &str)]) -> Result<HttpResponse, AuthError> {
        response(
            self.client
                .post(auth_url(value)?)
                .form(form)
                .send()
                .map_err(|_| AuthError::Transport)?,
        )
    }
}

pub(crate) fn success(response: HttpResponse) -> Result<Vec<u8>, AuthError> {
    if response.body.len() > MAX_DOCUMENT_BYTES {
        return Err(AuthError::InvalidToken);
    }
    if response.status == 200 {
        return Ok(response.body);
    }
    let value = serde_json::from_slice::<serde_json::Value>(&response.body).ok();
    let code = value
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(serde_json::Value::as_str);
    Err(match code {
        Some(
            "invalid_grant"
            | "invalid_refresh_token"
            | "token_expired"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
            | "refresh_token_reused",
        ) => AuthError::InvalidGrant,
        Some("invalid_client") => AuthError::InvalidClient,
        _ => AuthError::Http(response.status),
    })
}
