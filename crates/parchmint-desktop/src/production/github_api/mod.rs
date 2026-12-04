//! GitHub App device authorization and discovery. Call on a desktop worker.
use std::{
    collections::BTreeMap,
    io::Read,
    time::{Duration, Instant},
};

use parchmint_platform_api::{CredentialSecret, CredentialStore};
use parchmint_ui_api::GitHubRepositoryList;
use reqwest::blocking::{Client, RequestBuilder};
use serde_json::{Value, json};

mod credentials;
pub(super) use credentials::stored_token;
use credentials::{AccountTokens, account_access, save_tokens};

pub(super) const VERIFY_URL: &str = "https://github.com/login/device";
pub(super) const CREATE_URL: &str = "https://github.com/new";
pub(super) fn installation_url() -> String {
    std::env::var("PARCHMINT_GITHUB_APP_SLUG")
        .ok()
        .or_else(|| option_env!("PARCHMINT_GITHUB_APP_SLUG").map(str::to_owned))
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 100
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .map_or_else(
            || "https://github.com/settings/installations".into(),
            |slug| format!("https://github.com/apps/{slug}/installations/new"),
        )
}
const CREDENTIAL_ID: &str = "github_account";
const GITHUB_API: &str = "https://api.github.com";
const MAX_RESPONSE: u64 = 4 * 1024 * 1024;
const INVALID: &str = "GitHub returned an invalid response.";

pub(super) struct DeviceAuthorization {
    pub(super) user_code: String,
    device_code: CredentialSecret,
    interval: Duration,
    expires: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GitHubRepository {
    pub(super) id: u64,
    pub(super) full_name: String,
}

impl From<GitHubRepository> for parchmint_ui_api::GitHubRepository {
    fn from(value: GitHubRepository) -> Self {
        Self {
            id: parchmint_ui_api::GitHubRepositoryId(value.id),
            full_name: value.full_name,
        }
    }
}

/// One active account per desktop. A second sign-in supersedes a pending one.
#[derive(Default)]
pub(super) struct Authorizations {
    generation: std::sync::atomic::AtomicU64,
    pending: std::sync::Mutex<Option<(u64, DeviceAuthorization)>>,
}

impl Authorizations {
    pub(super) fn begin(&self) -> Result<parchmint_ui_api::GitHubDeviceAuthorization, String> {
        use std::sync::atomic::Ordering;
        let generation = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| "GitHub sign-in is unavailable.")?;
            *pending = None;
            self.generation.fetch_add(1, Ordering::SeqCst) + 1
        };
        let device = GitHubClient::new()?.begin_device()?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "GitHub sign-in is unavailable.")?;
        if self.generation.load(Ordering::SeqCst) != generation {
            return Err("A newer GitHub sign-in has started.".into());
        }
        let ui = parchmint_ui_api::GitHubDeviceAuthorization {
            user_code: device.user_code.clone(),
            verification_uri: VERIFY_URL.into(),
            request_id: generation.to_string(),
        };
        *pending = Some((generation, device));
        Ok(ui)
    }

    pub(super) fn finish(
        &self,
        request_id: &str,
        cancelled: &std::sync::atomic::AtomicBool,
        store: &dyn CredentialStore,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let generation: u64 = request_id
            .parse()
            .map_err(|_| "Invalid GitHub sign-in request.")?;
        let device = self
            .pending
            .lock()
            .map_err(|_| "GitHub sign-in is unavailable.")?
            .take_if(|p| p.0 == generation)
            .ok_or("This GitHub sign-in has ended.")?
            .1;
        let stale = || {
            cancelled.load(Ordering::Acquire)
                || self.generation.load(Ordering::SeqCst) != generation
        };
        let token = GitHubClient::new()?.wait_for_token(&device, stale)?;
        let _guard = self
            .pending
            .lock()
            .map_err(|_| "GitHub sign-in is unavailable.")?;
        save_tokens(store, &token, stale)
    }
}

impl GitHubRepository {
    pub(super) fn clone_url(&self) -> String {
        format!("https://github.com/{}.git", self.full_name)
    }
}

pub(super) fn verified_remote(
    store: &dyn CredentialStore,
    id: u64,
) -> Result<(GitHubRepository, parchmint_history_git2::HistoryRemote), String> {
    let token = stored_token(store)?;
    let repository = GitHubClient::new()?.repository(&token, id)?;
    let remote =
        parchmint_history_git2::HistoryRemote::github(&repository.clone_url(), token.expose())
            .map_err(|e| e.to_string())?;
    Ok((repository, remote))
}

pub(super) fn discover_repositories(
    store: &dyn CredentialStore,
) -> Result<GitHubRepositoryList, String> {
    load_repositories(store, GitHubClient::new)
}

fn load_repositories(
    store: &dyn CredentialStore,
    client: impl Fn() -> Result<GitHubClient, String>,
) -> Result<GitHubRepositoryList, String> {
    let Some(token) = account_access(store, &client)? else {
        return Ok(GitHubRepositoryList::SignInRequired);
    };
    match client()?.private_repositories(&token) {
        Ok(repositories) => Ok(GitHubRepositoryList::Repositories(
            repositories.into_iter().map(Into::into).collect(),
        )),
        Err(RequestError::Unauthorized) => Ok(GitHubRepositoryList::SignInRequired),
        Err(error) => Err(error.into()),
    }
}

pub(super) struct GitHubClient {
    http: Client,
    api: String,
    oauth: String,
    client_id: Option<String>,
}

impl GitHubClient {
    pub(super) fn new() -> Result<Self, String> {
        let http = Client::builder()
            .user_agent(concat!("ParchMint/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| "Could not initialize the GitHub connection.")?;
        Ok(Self {
            http,
            api: GITHUB_API.into(),
            oauth: "https://github.com/login".into(),
            client_id: client_id(),
        })
    }

    fn require_id(&self) -> Result<&str, String> {
        self.client_id.as_deref().ok_or_else(|| {
            "This build has no GitHub sign-in configured. Use a ParchMint build with GitHub Sync enabled."
                .into()
        })
    }

    pub(super) fn begin_device(&self) -> Result<DeviceAuthorization, String> {
        let response = request_json(
            self.http
                .post(format!("{}/device/code", self.oauth))
                .form(&[("client_id", self.require_id()?)]),
        )?;
        parse_device(&response, Instant::now())
    }

    fn wait_for_token(
        &self,
        device: &DeviceAuthorization,
        cancelled: impl Fn() -> bool,
    ) -> Result<AccountTokens, String> {
        let mut interval = device.interval;
        let client = self.require_id()?;
        loop {
            let wake = Instant::now() + interval;
            loop {
                if cancelled() {
                    return Err("GitHub sign-in was cancelled.".into());
                }
                let now = Instant::now();
                if now >= device.expires {
                    return Err("The GitHub sign-in code expired. Connect again.".into());
                }
                if now >= wake {
                    break;
                }
                std::thread::sleep((wake - now).min(Duration::from_millis(200)));
            }
            let reply = request_json(
                self.http
                    .post(format!("{}/oauth/access_token", self.oauth))
                    .form(&[
                        ("client_id", client),
                        ("device_code", device.device_code.expose()),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ]),
            )?;
            if cancelled() {
                return Err("GitHub sign-in was cancelled.".into());
            }
            if let Some(token) = poll_result(&reply, &mut interval)? {
                return Ok(token);
            }
        }
    }

    fn private_repositories(
        &self,
        token: &CredentialSecret,
    ) -> Result<Vec<GitHubRepository>, RequestError> {
        let mut repos = BTreeMap::new();
        self.each_page(
            token,
            "/user/installations",
            "installations",
            |installation| {
                let id = positive_id(installation)?;
                self.each_page(
                    token,
                    &format!("/user/installations/{id}/repositories"),
                    "repositories",
                    |repo| {
                        if is_private(repo) {
                            let repo = parse_repository(repo)?;
                            repos.insert(repo.id, repo);
                        }
                        Ok(())
                    },
                )
            },
        )?;
        let mut result: Vec<_> = repos.into_values().collect();
        result.sort_by(|a, b| a.full_name.cmp(&b.full_name));
        Ok(result)
    }

    fn each_page(
        &self,
        token: &CredentialSecret,
        path: &str,
        key: &str,
        mut visit: impl FnMut(&Value) -> Result<(), RequestError>,
    ) -> Result<(), RequestError> {
        for page in 1.. {
            let value = request_json(
                self.http
                    .get(format!("{}{path}?per_page=100&page={page}", self.api))
                    .bearer_auth(token.expose()),
            )?;
            let items = value[key].as_array().ok_or(INVALID)?;
            for item in items {
                visit(item)?;
            }
            if items.len() < 100 {
                break;
            }
        }
        Ok(())
    }

    /// Refresh identity and visibility immediately before sending project objects.
    pub(super) fn repository(
        &self,
        token: &CredentialSecret,
        id: u64,
    ) -> Result<GitHubRepository, String> {
        let value = request_json(
            self.http
                .get(format!("{}/repositories/{id}", self.api))
                .bearer_auth(token.expose()),
        )?;
        let repo = parse_repository(&value)?;
        if repo.id != id {
            return Err("The GitHub repository identity changed.".into());
        }
        Ok(repo)
    }

    pub(super) fn create_private(
        &self,
        token: &CredentialSecret,
        name: &str,
    ) -> Result<GitHubRepository, String> {
        if !valid_component(name) || name.len() > 100 {
            return Err(
                "Choose a repository name using letters, numbers, dots, underscores, or hyphens."
                    .into(),
            );
        }
        let value = request_json(
            self.http
                .post(format!("{}/user/repos", self.api))
                .bearer_auth(token.expose())
                .header("Content-Type", "application/json")
                .body(json!({"name": name, "private": true, "auto_init": false}).to_string()),
        )?;
        parse_repository(&value)
    }
}

fn client_id() -> Option<String> {
    std::env::var("PARCHMINT_GITHUB_CLIENT_ID")
        .ok()
        .or_else(|| option_env!("PARCHMINT_GITHUB_CLIENT_ID").map(str::to_owned))
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        })
}

fn positive_id(value: &Value) -> Result<u64, String> {
    value["id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| INVALID.into())
}

fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn parse_repository(value: &Value) -> Result<GitHubRepository, String> {
    if !is_private(value) {
        return Err("Choose a private GitHub repository.".into());
    }
    let name = value["full_name"].as_str().ok_or(INVALID)?;
    let (owner, repo) = name.split_once('/').ok_or(INVALID)?;
    if !valid_component(owner) || !valid_component(repo) {
        return Err(INVALID.into());
    }
    Ok(GitHubRepository {
        id: positive_id(value)?,
        full_name: name.into(),
    })
}

fn is_private(value: &Value) -> bool {
    value["private"] == true && value["visibility"].as_str().is_none_or(|v| v == "private")
}

fn parse_device(value: &Value, now: Instant) -> Result<DeviceAuthorization, String> {
    if value["verification_uri"].as_str() != Some(VERIFY_URL) {
        return Err(INVALID.into());
    }
    let seconds = value["expires_in"]
        .as_u64()
        .filter(|n| (1..=3600).contains(n))
        .ok_or(INVALID)?;
    let interval = value["interval"].as_u64().unwrap_or(5);
    if !(1..=seconds).contains(&interval) {
        return Err(INVALID.into());
    }
    let code = value["user_code"].as_str().ok_or(INVALID)?;
    if code.is_empty()
        || code.len() > 32
        || !code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(INVALID.into());
    }
    let device_code = value["device_code"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?;
    Ok(DeviceAuthorization {
        user_code: code.into(),
        device_code: CredentialSecret::new(device_code),
        expires: now + Duration::from_secs(seconds),
        interval: Duration::from_secs(interval),
    })
}

fn poll_result(reply: &Value, interval: &mut Duration) -> Result<Option<AccountTokens>, String> {
    match reply["error"].as_str() {
        Some("authorization_pending") => Ok(None),
        Some("slow_down") => {
            *interval += Duration::from_secs(5);
            Ok(None)
        }
        Some("access_denied") => Err("GitHub sign-in was declined.".into()),
        Some("expired_token") => Err("The GitHub sign-in code expired. Connect again.".into()),
        Some(_) => {
            Err("GitHub could not authorize this app. Check that device flow is enabled.".into())
        }
        None => AccountTokens::from_reply(reply).map(Some),
    }
}

enum RequestError {
    Unauthorized,
    Other(String),
}

impl From<String> for RequestError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for RequestError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<RequestError> for String {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Unauthorized => "GitHub sign-in expired. Sign in again.".into(),
            RequestError::Other(message) => message,
        }
    }
}

fn request_json(request: RequestBuilder) -> Result<Value, RequestError> {
    let response = request
        .header("Accept", "application/json")
        .send()
        .map_err(|_| "Could not reach GitHub. Check the connection and retry.")?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            401 => RequestError::Unauthorized,
            403 => "GitHub denied access. Check app installation, repository permissions, and rate limits.".into(),
            404 => "GitHub could not find this resource for the connected account.".into(),
            status => format!("GitHub returned HTTP {status}.").into(),
        });
    }
    let mut body = Vec::new();
    response
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut body)
        .map_err(|_| INVALID)?;
    if body.len() as u64 > MAX_RESPONSE {
        return Err(INVALID.into());
    }
    serde_json::from_slice(&body).map_err(|_| INVALID.into())
}

#[cfg(test)]
mod tests;
