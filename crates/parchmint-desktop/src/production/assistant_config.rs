//! Process-wide non-secret configuration and endpoint-bound credential storage.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

use parchmint_assistant_http::{HttpProvider, Protocol, ProviderConfig, ReqwestTransport};
use parchmint_chatgpt_auth::{
    Account, AuthClient, AuthError, Consent, HostId, LockedSessionStore, ProtectedStore, Secret,
    SignInTarget,
};
use parchmint_platform_api::{CredentialSecret, CredentialStore};
use parchmint_preferences::{
    AssistantAuthentication, AssistantPreferences, AssistantProvider, PreferenceCommand,
    PreferenceService,
};
use parchmint_ui_api::PlatformServices;
use sha2::{Digest, Sha256};

use super::block_on;

static NEXT_REFERENCE: AtomicU64 = AtomicU64::new(0);
static CHATGPT_AUTH_GENERATION: AtomicU64 = AtomicU64::new(0);
static CHATGPT_COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
static CHATGPT_PAUSED: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
static CHATGPT_ACCESS: std::sync::Mutex<std::collections::BTreeMap<String, PlanAccess>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
// Never release these while the process can still hold a copied bearer.
// Empty OS-lock files contain no credentials and must never be deleted in use.
static CHATGPT_PROCESS_LEASES: std::sync::Mutex<
    std::collections::BTreeMap<std::path::PathBuf, std::fs::File>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessLeaseError {
    InUse,
    Storage,
}

impl ProcessLeaseError {
    fn message(self) -> String {
        match self {
            Self::InUse => "ChatGPT is active in another ParchMint instance. Close it and try again.",
            Self::Storage => "Could not secure exclusive ChatGPT access in application data. No connection settings were changed.",
        }.into()
    }
    fn assistant_error(self) -> parchmint_assistant_api::AssistantError {
        match self {
            Self::InUse => parchmint_assistant_api::AssistantError::ChatGptInUse,
            Self::Storage => parchmint_assistant_api::AssistantError::InvalidConfiguration,
        }
    }
}

fn lock_path_is_link(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

fn process_lease_at(directory: &std::path::Path) -> Result<(), ProcessLeaseError> {
    use std::fs::{self, OpenOptions};
    fs::create_dir_all(directory).map_err(|_| ProcessLeaseError::Storage)?;
    let metadata = fs::symlink_metadata(directory).map_err(|_| ProcessLeaseError::Storage)?;
    if !metadata.is_dir() || lock_path_is_link(&metadata) {
        return Err(ProcessLeaseError::Storage);
    }
    let directory = fs::canonicalize(directory).map_err(|_| ProcessLeaseError::Storage)?;
    let mut leases = CHATGPT_PROCESS_LEASES
        .lock()
        .map_err(|_| ProcessLeaseError::Storage)?;
    if leases.contains_key(&directory) {
        return Ok(());
    }
    let path = directory.join("process.lock");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() || lock_path_is_link(&metadata) => {
            return Err(ProcessLeaseError::Storage);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(ProcessLeaseError::Storage),
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // No delete sharing: the lease file cannot be replaced while retained.
        options.share_mode(0x1 | 0x2).custom_flags(0x0020_0000);
    }
    let file = options
        .open(&path)
        .map_err(|_| ProcessLeaseError::Storage)?;
    let opened = file.metadata().map_err(|_| ProcessLeaseError::Storage)?;
    if !opened.is_file() || lock_path_is_link(&opened) {
        return Err(ProcessLeaseError::Storage);
    }
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => ProcessLeaseError::InUse,
        std::fs::TryLockError::Error(_) => ProcessLeaseError::Storage,
    })?;
    leases.insert(directory, file);
    Ok(())
}

fn process_lease(platform: &PlatformServices) -> Result<(), ProcessLeaseError> {
    process_lease_at(&chatgpt_directory(platform).map_err(|_| ProcessLeaseError::Storage)?)
}

pub(super) fn require_chatgpt_process(platform: &PlatformServices) -> Result<(), String> {
    process_lease(platform).map_err(ProcessLeaseError::message)
}

#[derive(Default)]
struct PlanAccess {
    generation: u64,
    disconnected: bool,
}

/// An account-scoped ticket is captured before copying a bearer. Disconnect
/// and reconnect both invalidate old tickets, including queued workers.
pub(super) struct PlanAccessTicket {
    account: String,
    generation: u64,
}

pub(super) fn plan_access_ticket(
    profile: &AssistantPreferences,
) -> Result<Option<PlanAccessTicket>, parchmint_assistant_api::AssistantError> {
    use parchmint_assistant_api::AssistantError;
    if profile.authentication != AssistantAuthentication::ChatGptPlan {
        return Ok(None);
    }
    let account = saved_account(profile)
        .map_err(|_| AssistantError::InvalidConfiguration)?
        .ok_or(AssistantError::MissingCredential)?
        .storage_key();
    if profile.chatgpt_credential_reference.as_deref() != Some(account.as_str()) {
        return Err(AssistantError::MissingCredential);
    }
    let access = CHATGPT_ACCESS
        .lock()
        .map_err(|_| AssistantError::InvalidConfiguration)?;
    let state = access.get(&account);
    if state.is_some_and(|state| state.disconnected) {
        return Err(AssistantError::MissingCredential);
    }
    Ok(Some(PlanAccessTicket {
        account,
        generation: state.map_or(0, |state| state.generation),
    }))
}

pub(super) fn validate_plan_access(
    ticket: Option<&PlanAccessTicket>,
) -> Result<(), parchmint_assistant_api::AssistantError> {
    use parchmint_assistant_api::AssistantError;
    let Some(ticket) = ticket else { return Ok(()) };
    let access = CHATGPT_ACCESS
        .lock()
        .map_err(|_| AssistantError::InvalidConfiguration)?;
    let state = access.get(&ticket.account);
    if state.is_some_and(|state| state.disconnected)
        || state.map_or(0, |state| state.generation) != ticket.generation
    {
        return Err(AssistantError::MissingCredential);
    }
    Ok(())
}

/// Called synchronously by the UI before its cancellation sweep. No disk or
/// network access: another window cannot enqueue a usable new plan request.
pub(super) fn begin_chatgpt_disconnect(profile: &AssistantPreferences) -> Result<(), String> {
    let account = saved_account(profile)
        .map_err(|error| error.to_string())?
        .ok_or("No saved ChatGPT account is selected.")?
        .storage_key();
    let mut access = CHATGPT_ACCESS
        .lock()
        .map_err(|_| "ChatGPT connection is unavailable.".to_owned())?;
    CHATGPT_AUTH_GENERATION.fetch_add(1, Ordering::AcqRel);
    let state = access.entry(account).or_default();
    state.disconnected = true;
    state.generation = state.generation.wrapping_add(1);
    Ok(())
}

fn reopen_plan_access(
    account: &Account,
    generation: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> bool {
    let Ok(mut access) = CHATGPT_ACCESS.lock() else {
        return false;
    };
    if cancelled.load(Ordering::Acquire)
        || CHATGPT_AUTH_GENERATION.load(Ordering::Acquire) != generation
    {
        return false;
    }
    let state = access.entry(account.storage_key()).or_default();
    state.generation = state.generation.wrapping_add(1);
    state.disconnected = false;
    true
}

struct ProtectedCredentials(Arc<dyn CredentialStore>);

impl ProtectedStore for ProtectedCredentials {
    fn read(&self, key: &str) -> Result<Option<Secret>, AuthError> {
        self.0
            .read(key)
            .map(|value| value.map(|value| Secret::new(value.expose())))
            .map_err(|_| AuthError::Storage)
    }
    fn write(&self, key: &str, value: &Secret) -> Result<(), AuthError> {
        self.0
            .write(key, &CredentialSecret::new(value.expose()))
            .map_err(|_| AuthError::Storage)
    }
    fn delete(&self, key: &str) -> Result<(), AuthError> {
        self.0.delete(key).map_err(|_| AuthError::Storage)
    }
}

fn chatgpt_directory(platform: &PlatformServices) -> Result<std::path::PathBuf, AuthError> {
    let paths =
        block_on(platform.application_paths.application_paths()).map_err(|_| AuthError::Storage)?;
    Ok(paths.data().join("chatgpt"))
}

fn chatgpt_store(platform: &PlatformServices) -> Result<LockedSessionStore, AuthError> {
    let protected = platform.credentials.clone().ok_or(AuthError::Storage)?;
    Ok(LockedSessionStore::new(
        chatgpt_directory(platform)?.join("locks"),
        Arc::new(ProtectedCredentials(protected)),
    ))
}

fn host_id(platform: &PlatformServices) -> Result<HostId, AuthError> {
    use std::{
        fs::{self, OpenOptions},
        io::{Read, Write},
    };
    let directory = chatgpt_directory(platform)?;
    fs::create_dir_all(&directory).map_err(|_| AuthError::Storage)?;
    let metadata = fs::symlink_metadata(&directory).map_err(|_| AuthError::Storage)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(AuthError::Storage);
    }
    let path = directory.join("host-id");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            return Err(AuthError::Storage);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(AuthError::Storage),
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| AuthError::Storage)?;
    file.try_lock().map_err(|_| AuthError::Busy)?;
    let mut existing = String::new();
    (&mut file)
        .take(128)
        .read_to_string(&mut existing)
        .map_err(|_| AuthError::Storage)?;
    if !existing.is_empty() {
        return HostId::parse(&existing);
    }
    let host = HostId::generate()?;
    file.write_all(host.as_str().as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| AuthError::Storage)?;
    #[cfg(unix)]
    fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| AuthError::Storage)?;
    Ok(host)
}

fn saved_account(profile: &AssistantPreferences) -> Result<Option<Account>, AuthError> {
    let Some(registration) = profile.chatgpt_registration.as_deref() else {
        return Ok(None);
    };
    if registration.len() > 4096 {
        return Err(AuthError::Configuration);
    }
    let account: Account =
        serde_json::from_str(registration).map_err(|_| AuthError::Configuration)?;
    if account.issuer != parchmint_chatgpt_auth::ISSUER
        || Some(account.storage_key()).as_ref() != profile.chatgpt_account_binding.as_ref()
    {
        return Err(AuthError::IdentityMismatch);
    }
    Ok(Some(account))
}

fn registered_account(
    profile: &AssistantPreferences,
    key: Option<&str>,
) -> Result<Option<Account>, AuthError> {
    let Some(key) = key else { return Ok(None) };
    if let Some(registration) = profile
        .chatgpt_accounts
        .iter()
        .find(|entry| entry.key == key)
    {
        if registration.registration.len() > 4096 {
            return Err(AuthError::Configuration);
        }
        let account: Account = serde_json::from_str(&registration.registration)
            .map_err(|_| AuthError::Configuration)?;
        if account.issuer != parchmint_chatgpt_auth::ISSUER || account.storage_key() != key {
            return Err(AuthError::IdentityMismatch);
        }
        return Ok(Some(account));
    }
    let account = saved_account(profile)?.ok_or(AuthError::IdentityMismatch)?;
    if account.storage_key() != key {
        return Err(AuthError::IdentityMismatch);
    }
    Ok(Some(account))
}

fn remember_account(
    profile: &mut AssistantPreferences,
    account: &Account,
) -> Result<(), AuthError> {
    let key = account.storage_key();
    let label = format!(
        "{} · {}",
        account.email.as_deref().unwrap_or("ChatGPT account"),
        &key[key.len() - 8..]
    );
    let entry = parchmint_preferences::ChatGptAccountRegistration {
        key: key.clone(),
        label,
        registration: serde_json::to_string(account).map_err(|_| AuthError::Configuration)?,
    };
    if let Some(existing) = profile
        .chatgpt_accounts
        .iter_mut()
        .find(|entry| entry.key == key)
    {
        *existing = entry;
    } else {
        profile.chatgpt_accounts.push(entry);
    }
    Ok(())
}

pub(super) fn check_plan_pause(
    profile: &AssistantPreferences,
) -> Result<(), parchmint_assistant_api::AssistantError> {
    use parchmint_assistant_api::AssistantError;
    if profile.authentication != AssistantAuthentication::ChatGptPlan {
        return Ok(());
    }
    let account = saved_account(profile)
        .map_err(|_| AssistantError::InvalidConfiguration)?
        .ok_or(AssistantError::MissingCredential)?;
    if CHATGPT_PAUSED
        .lock()
        .map_err(|_| AssistantError::InvalidConfiguration)?
        .contains(&account.storage_key())
    {
        return Err(AssistantError::PlanUsageLimitReached);
    }
    Ok(())
}

pub(super) fn pause_plan_after_error(
    profile: &AssistantPreferences,
    error: &parchmint_assistant_api::AssistantError,
) {
    if profile.authentication == AssistantAuthentication::ChatGptPlan
        && matches!(
            error,
            parchmint_assistant_api::AssistantError::PlanUsageLimitReached
        )
        && let Ok(Some(account)) = saved_account(profile)
        && let Ok(mut paused) = CHATGPT_PAUSED.lock()
    {
        paused.insert(account.storage_key());
    }
}

pub(super) fn retry_chatgpt_plan(
    preferences: &dyn PreferenceService,
    expected: AssistantPreferences,
) -> Result<AssistantPreferences, String> {
    let current = block_on(preferences.load())
        .map_err(|_| "Could not load assistant settings.".to_owned())?;
    if current.values.assistant != expected
        || expected.authentication != AssistantAuthentication::ChatGptPlan
    {
        return Err("Provider settings changed. Reopen ChatGPT settings.".into());
    }
    let account = saved_account(&expected)
        .map_err(|error| error.to_string())?
        .ok_or("Connect your ChatGPT account first.")?;
    CHATGPT_PAUSED
        .lock()
        .map_err(|_| "ChatGPT connection is unavailable.".to_owned())?
        .remove(&account.storage_key());
    Ok(current.values.assistant)
}

pub(super) fn history_binding(
    profile: &AssistantPreferences,
    provider_binding: &str,
) -> Result<String, parchmint_assistant_api::AssistantError> {
    if profile.authentication == AssistantAuthentication::ChatGptPlan {
        let account = saved_account(profile)
            .map_err(|_| parchmint_assistant_api::AssistantError::InvalidConfiguration)?
            .ok_or(parchmint_assistant_api::AssistantError::MissingCredential)?;
        if profile.chatgpt_credential_reference.as_deref() != Some(account.storage_key().as_str()) {
            return Err(parchmint_assistant_api::AssistantError::MissingCredential);
        }
        Ok(format!("{provider_binding}:{}", account.storage_key()))
    } else {
        Ok(format!(
            "{provider_binding}:{}",
            profile.credential_reference.as_deref().unwrap_or("no-auth")
        ))
    }
}

fn read_plan_credential(
    platform: &PlatformServices,
    profile: &AssistantPreferences,
) -> Result<Option<CredentialSecret>, AuthError> {
    let Some(reference) = profile.chatgpt_credential_reference.as_deref() else {
        return Ok(None);
    };
    let account = saved_account(profile)?.ok_or(AuthError::IdentityMismatch)?;
    if account.storage_key() != reference {
        return Err(AuthError::IdentityMismatch);
    }
    let ticket = plan_access_ticket(profile).map_err(|_| AuthError::SignInRequired)?;
    let store = chatgpt_store(platform)?;
    let token = AuthClient::production()?.access_token(&store, &account)?;
    validate_plan_access(ticket.as_ref()).map_err(|_| AuthError::SignInRequired)?;
    Ok(Some(CredentialSecret::new(token.expose())))
}

pub(super) fn workflow_credential(
    platform: &PlatformServices,
    profile: &AssistantPreferences,
    binding: &str,
) -> Result<Option<CredentialSecret>, parchmint_assistant_api::AssistantError> {
    use parchmint_assistant_api::AssistantError;
    if profile.authentication != AssistantAuthentication::ChatGptPlan {
        return read_credential(platform, profile, binding)
            .map_err(|_| AssistantError::InvalidConfiguration);
    }
    process_lease(platform).map_err(ProcessLeaseError::assistant_error)?;
    if provider(profile)
        .map_err(|_| AssistantError::InvalidConfiguration)?
        .credential_binding()
        != binding
    {
        return Err(AssistantError::InvalidConfiguration);
    }
    read_plan_credential(platform, profile).map_err(|error| match error {
        AuthError::SignInRequired
        | AuthError::InvalidGrant
        | AuthError::InvalidClient
        | AuthError::PlanNotAuthorized => AssistantError::Unauthorized,
        AuthError::Transport | AuthError::Busy => AssistantError::Transport,
        AuthError::Http(429) => AssistantError::RateLimited,
        AuthError::Http(status) => AssistantError::ServiceUnavailable(status),
        _ => AssistantError::InvalidConfiguration,
    })
}

pub(super) fn connect_chatgpt_plan(
    preferences: &dyn PreferenceService,
    platform: &PlatformServices,
    window: parchmint_platform_api::WindowCapability,
    expected: AssistantPreferences,
    account_key: Option<String>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) -> Result<AssistantPreferences, String> {
    let generation = CHATGPT_AUTH_GENERATION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let attempt_cancelled = || {
        cancelled.load(Ordering::Acquire)
            || CHATGPT_AUTH_GENERATION.load(Ordering::Acquire) != generation
    };
    if attempt_cancelled() {
        return Err("ChatGPT sign-in was cancelled.".into());
    }
    let before = block_on(preferences.load())
        .map_err(|_| "Could not load assistant settings.".to_owned())?;
    if before.values.assistant != expected {
        return Err("Provider settings changed. Try sign-in again.".into());
    }
    require_chatgpt_process(platform)?;
    let host = host_id(platform).map_err(|error| error.to_string())?;
    let store = chatgpt_store(platform).map_err(|error| error.to_string())?;
    let client = AuthClient::production().map_err(|error| error.to_string())?;
    let account =
        registered_account(&expected, account_key.as_deref()).map_err(|error| error.to_string())?;
    let existing = account
        .as_ref()
        .map(|account| store.load(&account.storage_key()))
        .transpose()
        .map_err(|error| error.to_string())?
        .flatten();
    let target = match (&existing, &account) {
        (Some(session), _) => SignInTarget::Returning(session),
        (None, Some(account)) => SignInTarget::SignedOut(account),
        _ => SignInTarget::New,
    };
    let consent = if existing
        .as_ref()
        .is_some_and(|session| !session.plan_enabled())
    {
        Consent::EnablePlan
    } else {
        Consent::SignIn
    };
    let pending = client
        .begin(&host, target, consent)
        .map_err(|error| error.to_string())?;
    let url = pending.authorization_url().expose();
    if !url.starts_with(&format!("{}?", parchmint_chatgpt_auth::AUTHORIZE_URL)) {
        return Err("ChatGPT sign-in destination was invalid.".into());
    }
    let intent = parchmint_platform_api::ValidatedExternalIntent::https_url(url)
        .map_err(|_| "ChatGPT sign-in destination was invalid.".to_owned())?;
    block_on(platform.external_open.open(window, intent))
        .map_err(|_| "Could not open ChatGPT sign-in in your browser.".to_owned())?;
    let session = client
        .finish(pending, &cancelled)
        .map_err(|error| error.to_string())?;
    let _commit = CHATGPT_COMMIT
        .lock()
        .map_err(|_| "ChatGPT connection is unavailable.".to_owned())?;
    if attempt_cancelled() {
        let _ = client.revoke(&session);
        return Err("ChatGPT sign-in was cancelled.".into());
    }
    // OAuth may take minutes. Never overwrite another window's provider/key
    // choices with the settings captured before opening the browser.
    let current = block_on(preferences.load())
        .map_err(|_| "Could not load assistant settings.".to_owned())?;
    if current.values.assistant != expected {
        let _ = client.revoke(&session);
        return Err("Provider settings changed during sign-in. Try again.".into());
    }
    let reference = match store.save(&session) {
        Ok(reference) => reference,
        Err(error) => {
            let _ = client.revoke(&session);
            return Err(error.to_string());
        }
    };
    if attempt_cancelled() {
        let _ = client.sign_out(&store, session.account());
        return Err("ChatGPT sign-in was cancelled.".into());
    }
    let mut updated = current.values.assistant;
    if let Some(previous) = saved_account(&updated).map_err(|error| error.to_string())? {
        remember_account(&mut updated, &previous).map_err(|error| error.to_string())?;
    }
    remember_account(&mut updated, session.account()).map_err(|error| error.to_string())?;
    updated.provider = AssistantProvider::OpenAi;
    updated.authentication = AssistantAuthentication::ChatGptPlan;
    updated.chatgpt_account_binding = Some(session.account().storage_key());
    updated.chatgpt_account_label = updated
        .chatgpt_accounts
        .iter()
        .find(|entry| entry.key == reference)
        .map(|entry| entry.label.clone());
    updated.chatgpt_registration = Some(
        serde_json::to_string(session.account())
            .map_err(|_| "Could not save ChatGPT account metadata.".to_owned())?,
    );
    updated.chatgpt_credential_reference = session.plan_enabled().then_some(reference.clone());
    // Preserve the separate API-key reference, but never use it on this route.
    if expected.provider != AssistantProvider::OpenAi {
        updated.model = AssistantPreferences::default().model;
    }
    if block_on(preferences.update(
        current.revision,
        PreferenceCommand::SetAssistant(Box::new(updated.clone())),
    ))
    .is_err()
    {
        // Do not delete a previously registered account's shared credentials.
        // New registrations have no pre-existing consumers and can be revoked.
        if account
            .as_ref()
            .is_none_or(|account| account.storage_key() != reference)
        {
            let _ = client.sign_out(&store, session.account());
        }
        return Err("Provider settings changed during sign-in. Try again.".into());
    }
    if attempt_cancelled()
        || (session.plan_enabled()
            && !reopen_plan_access(session.account(), generation, &cancelled))
    {
        // Cancellation may arrive while the preference store is publishing.
        // Roll back only our own profile, never another window's newer choice.
        let _ = client.sign_out(&store, session.account());
        if let Ok(snapshot) = block_on(preferences.load())
            && snapshot.values.assistant == updated
        {
            let mut restored = expected;
            if restored.chatgpt_account_binding.as_deref() == Some(reference.as_str()) {
                restored.chatgpt_credential_reference = None;
            }
            let _ = block_on(preferences.update(
                snapshot.revision,
                PreferenceCommand::SetAssistant(Box::new(restored)),
            ));
        }
        return Err("ChatGPT sign-in was cancelled.".into());
    }
    // Identity-only consent is a successful sign-in, but never a usable plan
    // credential. Returning the profile keeps the UI ready for explicit consent.
    Ok(updated)
}

pub(super) fn disconnect_chatgpt_plan(
    preferences: &dyn PreferenceService,
    platform: &PlatformServices,
    expected: AssistantPreferences,
) -> Result<AssistantPreferences, String> {
    require_chatgpt_process(platform)?;
    CHATGPT_AUTH_GENERATION.fetch_add(1, Ordering::AcqRel);
    let _commit = CHATGPT_COMMIT
        .lock()
        .map_err(|_| "ChatGPT connection is unavailable.".to_owned())?;
    let current = block_on(preferences.load())
        .map_err(|_| "Could not load assistant settings.".to_owned())?;
    if current.values.assistant != expected {
        return Err("Provider settings changed. Try sign-out again.".into());
    }
    let account = saved_account(&expected).map_err(|error| error.to_string())?;
    if account.is_some() {
        begin_chatgpt_disconnect(&expected)?;
    }
    let mut updated = current.values.assistant;
    updated.chatgpt_credential_reference = None;
    // Leave the selected billing method unchanged; reconnect or switch to an
    // API key explicitly. Retain verified registration identity for reconnect.
    block_on(preferences.update(
        current.revision,
        PreferenceCommand::SetAssistant(Box::new(updated.clone())),
    ))
    .map_err(|_| "Could not save ChatGPT sign-out. Try again.".to_owned())?;
    if let Some(account) = account {
        let store = chatgpt_store(platform).map_err(|error| error.to_string())?;
        if AuthClient::production()
            .and_then(|client| client.sign_out(&store, &account))
            .is_err()
        {
            // Also covers client initialization failures and a busy transaction:
            // never claim local cleanup unless the live pointer is cleared.
            return Err(if store.clear(&account.storage_key()).is_err() {
                "ChatGPT was disconnected in ParchMint, but protected credentials could not be cleared. Disconnect ParchMint in ChatGPT settings.".into()
            } else {
                "Signed out locally. Remote revocation was not confirmed; disconnect ParchMint in ChatGPT settings.".into()
            });
        }
    }
    Ok(updated)
}

pub(super) fn choose_model(
    preferences: &dyn PreferenceService,
    expected: AssistantPreferences,
    model: String,
) -> Result<AssistantPreferences, String> {
    if model.is_empty()
        || model.len() > 256
        || model.trim() != model
        || model.chars().any(char::is_control)
    {
        return Err("Invalid model name.".into());
    }
    let snapshot = block_on(preferences.load())
        .map_err(|_| "Could not load AI assistant settings.".to_owned())?;
    if snapshot.values.assistant != expected {
        return Err("Provider settings changed. Reopen the model picker.".into());
    }
    let mut updated = snapshot.values.assistant;
    updated.model = model;
    block_on(preferences.update(
        snapshot.revision,
        PreferenceCommand::SetAssistant(Box::new(updated.clone())),
    ))
    .map_err(|_| "Provider settings changed. Reopen the model picker.".to_owned())?;
    Ok(updated)
}

pub(super) fn provider(profile: &AssistantPreferences) -> Result<HttpProvider, String> {
    profile.validate_system_prompts()?;
    if profile.authentication == AssistantAuthentication::ChatGptPlan
        && profile.provider != AssistantProvider::OpenAi
    {
        return Err("ChatGPT plan usage requires the OpenAI provider.".into());
    }
    let (protocol, endpoint) = match profile.provider {
        AssistantProvider::OpenAi => (
            if profile.authentication == AssistantAuthentication::ChatGptPlan {
                Protocol::ChatGptPlan
            } else {
                Protocol::OpenAiResponses
            },
            "https://api.openai.com/v1".to_owned(),
        ),
        AssistantProvider::OpenAiCompatible => (
            Protocol::OpenAiCompatible,
            profile.endpoint.trim().to_owned(),
        ),
        AssistantProvider::Anthropic => (
            Protocol::AnthropicMessages,
            "https://api.anthropic.com/v1".to_owned(),
        ),
    };
    let require_credential = profile.authentication != AssistantAuthentication::None;
    let transport = ReqwestTransport::new().map_err(|error| error.to_string())?;
    let provider = HttpProvider::new(
        ProviderConfig {
            protocol,
            base_url: endpoint,
            model: profile.model.trim().to_owned(),
            ask_system_prompt: profile.ask_system_prompt.clone(),
            research_system_prompt: profile.research_system_prompt.clone(),
            require_credential,
            compatible_function_tools: profile.compatible_function_tools,
            compatible_streaming: profile.compatible_streaming,
        },
        Arc::new(transport),
    )
    .map_err(|error| error.to_string())?;
    if !require_credential && !provider.is_local_endpoint() {
        return Err("No-authentication mode is available only for a local endpoint.".into());
    }
    Ok(provider)
}

fn store_for<'a>(
    platform: &'a PlatformServices,
    reference: &str,
) -> Result<&'a dyn CredentialStore, String> {
    let store = if reference.starts_with("session_") {
        &platform.session_credentials
    } else if reference.starts_with("os_") {
        &platform.credentials
    } else {
        return Err("The saved credential reference is invalid.".into());
    };
    store
        .as_deref()
        .ok_or_else(|| "Secure credential storage is unavailable.".into())
}

pub(super) fn read_credential(
    platform: &PlatformServices,
    profile: &AssistantPreferences,
    binding: &str,
) -> Result<Option<CredentialSecret>, String> {
    if profile.authentication == AssistantAuthentication::ChatGptPlan {
        require_chatgpt_process(platform)?;
        if provider(profile)?.credential_binding() != binding {
            return Err("ChatGPT credentials cannot be used with this provider.".into());
        }
        return read_plan_credential(platform, profile).map_err(|error| error.to_string());
    }
    if profile.authentication == AssistantAuthentication::None {
        return Ok(None);
    }
    let Some(reference) = profile.credential_reference.as_deref() else {
        return Ok(None);
    };
    if profile.credential_binding.as_deref() != Some(binding) {
        return Ok(None);
    }
    store_for(platform, reference)?
        .read(reference)
        .map_err(|_| "Secure credential storage is unavailable.".into())
}

pub(super) fn configure(
    preferences: &dyn PreferenceService,
    platform: &PlatformServices,
    mut requested: AssistantPreferences,
    key: &str,
    session_only: bool,
    remove_key: bool,
) -> Result<AssistantPreferences, String> {
    requested.validate_system_prompts()?;
    if requested.authentication != AssistantAuthentication::ChatGptPlan
        && (!(1..=28).contains(&requested.reset_day)
            || requested.monthly_budget_cents == 0
            || requested.warning_cents > requested.monthly_budget_cents)
    {
        return Err(
            "Enter a valid monthly limit, warning amount, and reset day from 1 to 28.".into(),
        );
    }
    let provider = provider(&requested)?;
    let binding = provider.credential_binding();
    let current = block_on(preferences.load())
        .map_err(|_| "Could not load AI assistant settings.".to_owned())?;
    let previous = current.values.assistant;
    // Connection metadata can only be changed by the verified OAuth flow, never
    // by a settings form carrying stale values from another project window.
    requested.chatgpt_credential_reference = previous.chatgpt_credential_reference.clone();
    requested.chatgpt_account_binding = previous.chatgpt_account_binding.clone();
    requested.chatgpt_account_label = previous.chatgpt_account_label.clone();
    requested.chatgpt_registration = previous.chatgpt_registration.clone();
    requested.chatgpt_accounts = previous.chatgpt_accounts.clone();
    requested.credential_reference = None;
    requested.credential_binding = None;
    let mut created = None;
    if requested.authentication == AssistantAuthentication::ChatGptPlan {
        if !key.is_empty() || remove_key {
            return Err("Switch to API key authentication to edit the saved API key.".into());
        }
        requested.credential_reference = previous.credential_reference.clone();
        requested.credential_binding = previous.credential_binding.clone();
    } else if requested.authentication == AssistantAuthentication::ApiKey {
        if !key.is_empty() {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let sequence = NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed);
            let digest = Sha256::digest(
                format!("{binding}:{timestamp}:{sequence}:{}", std::process::id()).as_bytes(),
            );
            let digest = digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let reference = format!("{}_{digest}", if session_only { "session" } else { "os" });
            store_for(platform, &reference)?
                .write(&reference, &CredentialSecret::new(key))
                .map_err(|_| {
                    "Could not save the key in secure storage. Try session-only storage.".to_owned()
                })?;
            requested.credential_reference = Some(reference.clone());
            requested.credential_binding = Some(binding.clone());
            created = Some(reference);
        } else if !remove_key
            && previous.credential_binding.as_deref() == Some(binding.as_str())
            && let Some(reference) = previous.credential_reference.as_deref()
        {
            let existing = store_for(platform, reference)?
                .read(reference)
                .map_err(|_| "Secure credential storage is unavailable.".to_owned())?;
            if existing.is_some() {
                requested.credential_reference = previous.credential_reference.clone();
                requested.credential_binding = previous.credential_binding.clone();
            }
        }
    }
    if block_on(preferences.update(
        current.revision,
        PreferenceCommand::SetAssistant(Box::new(requested.clone())),
    ))
    .is_err()
    {
        if let Some(reference) = created.as_deref()
            && let Ok(store) = store_for(platform, reference)
        {
            let _ = store.delete(reference);
        }
        return Err(
            "Could not save AI assistant settings. Your key entry has been retained.".into(),
        );
    }
    if let Some(previous_reference) = previous.credential_reference.as_deref()
        && requested.credential_reference.as_deref() != Some(previous_reference)
        && let Ok(store) = store_for(platform, previous_reference)
    {
        let _ = store.delete(previous_reference);
    }
    Ok(requested)
}

#[cfg(test)]
mod tests {
    use super::*;
    use parchmint_platform_native::{SessionCredentialStore, testing::NativeFixture};
    use parchmint_preferences::{FilePreferenceStore, PreferenceCoordinator};

    struct TestApplicationPaths(parchmint_platform_api::ApplicationPaths);

    impl parchmint_platform_api::ApplicationPathService for TestApplicationPaths {
        fn application_paths(
            &self,
        ) -> parchmint_platform_api::AsyncResult<parchmint_platform_api::ApplicationPaths> {
            let paths = self.0.clone();
            Box::pin(async move { Ok(paths) })
        }
    }

    fn fixture_platform(store: Arc<dyn CredentialStore>) -> PlatformServices {
        let directory =
            std::env::temp_dir().join(format!("parchmint-ai-platform-{}", std::process::id()));
        fixture_platform_at(&directory, store)
    }

    fn fixture_platform_at(
        directory: &std::path::Path,
        store: Arc<dyn CredentialStore>,
    ) -> PlatformServices {
        let fixture = NativeFixture::new();
        let paths = Arc::new(TestApplicationPaths(
            parchmint_platform_api::ApplicationPaths::new(
                directory.join("configuration"),
                directory,
                directory.join("cache"),
            ),
        ));
        PlatformServices::new(
            fixture.menus(),
            fixture.dialogs(),
            fixture.clipboard(),
            fixture.external_open(),
            paths,
            fixture.appearance(),
        )
        .with_session_credentials(store)
    }

    #[test]
    fn process_lease_child_probe() {
        let Some(directory) = std::env::var_os("PARCHMINT_TEST_CHATGPT_LEASE_DIRECTORY") else {
            return;
        };
        assert_eq!(
            process_lease_at(std::path::Path::new(&directory)),
            Err(ProcessLeaseError::InUse)
        );
    }

    #[test]
    fn process_lease_is_retained_and_excludes_another_process() {
        let directory = std::env::temp_dir().join(format!(
            "parchmint-ai-process-lease-{}-{}",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        process_lease_at(&directory).unwrap();
        // Repeated calls retain the same lease; no operation-scoped guard drops it.
        process_lease_at(&directory).unwrap();
        assert_eq!(
            std::fs::metadata(directory.join("process.lock"))
                .unwrap()
                .len(),
            0
        );
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("production::assistant_config::tests::process_lease_child_probe")
            .arg("--nocapture")
            .env("PARCHMINT_TEST_CHATGPT_LEASE_DIRECTORY", &directory)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "child lease check failed: {} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "child lease check did not execute"
        );
        // Test-only cleanup; production never releases or removes a live lease.
        CHATGPT_PROCESS_LEASES
            .lock()
            .unwrap()
            .remove(&std::fs::canonicalize(&directory).unwrap());
        std::fs::remove_file(directory.join("process.lock")).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn nonowner_disconnect_preserves_preferences_credentials_and_gate() {
        use std::fs::OpenOptions;
        let directory = std::env::temp_dir().join(format!(
            "parchmint-ai-nonowner-{}-{}",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let lock_directory = directory.join("chatgpt");
        std::fs::create_dir_all(&lock_directory).unwrap();
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock_directory.join("process.lock"))
            .unwrap();
        lease.try_lock().unwrap();
        let account = Account {
            issuer: parchmint_chatgpt_auth::ISSUER.into(),
            subject: "nonowner-subject".into(),
            client_id: "oaiapp_nonowner-test".into(),
            email: None,
        };
        let profile = AssistantPreferences {
            authentication: AssistantAuthentication::ChatGptPlan,
            chatgpt_account_binding: Some(account.storage_key()),
            chatgpt_credential_reference: Some(account.storage_key()),
            chatgpt_registration: Some(serde_json::to_string(&account).unwrap()),
            ..Default::default()
        };
        let path = directory.join("preferences.json");
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let snapshot = block_on(service.load()).unwrap();
        block_on(service.update(
            snapshot.revision,
            PreferenceCommand::SetAssistant(Box::new(profile.clone())),
        ))
        .unwrap();
        let platform = fixture_platform_at(&directory, Arc::new(SessionCredentialStore::default()));
        let ticket = plan_access_ticket(&profile).unwrap();
        assert!(
            require_chatgpt_process(&platform)
                .unwrap_err()
                .contains("another ParchMint instance")
        );
        assert!(
            disconnect_chatgpt_plan(&service, &platform, profile.clone())
                .unwrap_err()
                .contains("another ParchMint instance")
        );
        assert_eq!(block_on(service.load()).unwrap().values.assistant, profile);
        assert!(validate_plan_access(ticket.as_ref()).is_ok());
        assert!(matches!(
            workflow_credential(&platform, &profile, "unused"),
            Err(parchmint_assistant_api::AssistantError::ChatGptInUse)
        ));
        drop(lease);
        std::fs::remove_file(lock_directory.join("process.lock")).unwrap();
        std::fs::remove_dir(lock_directory).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn plan_selection_preserves_api_key_without_using_it_and_switches_back_explicitly() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-plan-settings-{}-{}.json",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let platform = fixture_platform(Arc::new(SessionCredentialStore::default()));
        let api = configure(
            &service,
            &platform,
            AssistantPreferences::default(),
            "retained-api-secret",
            true,
            false,
        )
        .unwrap();
        let mut plan = api.clone();
        plan.authentication = AssistantAuthentication::ChatGptPlan;
        let plan = configure(&service, &platform, plan, "", false, false).unwrap();
        assert_eq!(plan.credential_reference, api.credential_reference);
        assert_eq!(plan.credential_binding, api.credential_binding);
        let plan_binding = provider(&plan).unwrap().credential_binding();
        assert_ne!(plan_binding, provider(&api).unwrap().credential_binding());
        assert!(
            read_credential(&platform, &plan, &plan_binding)
                .unwrap()
                .is_none()
        );
        assert!(
            configure(
                &service,
                &platform,
                plan.clone(),
                "replacement",
                true,
                false
            )
            .is_err()
        );
        assert!(configure(&service, &platform, plan.clone(), "", true, true).is_err());
        let disconnected = disconnect_chatgpt_plan(&service, &platform, plan).unwrap();
        assert_eq!(
            disconnected.authentication,
            AssistantAuthentication::ChatGptPlan
        );
        assert_eq!(disconnected.credential_reference, api.credential_reference);
        let restored = configure(&service, &platform, api, "", true, false).unwrap();
        assert_eq!(
            read_credential(
                &platform,
                &restored,
                &provider(&restored).unwrap().credential_binding()
            )
            .unwrap()
            .unwrap()
            .expose(),
            "retained-api-secret"
        );
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("retained-api-secret")
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn plan_history_and_credentials_are_bound_to_registration_not_email() {
        let account = Account {
            issuer: parchmint_chatgpt_auth::ISSUER.into(),
            subject: "subject-one".into(),
            client_id: "oaiapp_registration-one".into(),
            email: Some("example@example.test".into()),
        };
        let mut profile = AssistantPreferences {
            authentication: AssistantAuthentication::ChatGptPlan,
            chatgpt_credential_reference: Some(account.storage_key()),
            chatgpt_account_binding: Some(account.storage_key()),
            chatgpt_registration: Some(serde_json::to_string(&account).unwrap()),
            ..Default::default()
        };
        let original = history_binding(&profile, "plan-provider").unwrap();
        let other = Account {
            client_id: "oaiapp_registration-two".into(),
            ..account
        };
        profile.chatgpt_registration = Some(serde_json::to_string(&other).unwrap());
        assert!(history_binding(&profile, "plan-provider").is_err());
        profile.chatgpt_account_binding = Some(other.storage_key());
        assert!(history_binding(&profile, "plan-provider").is_err());
        profile.chatgpt_credential_reference = Some(other.storage_key());
        assert_ne!(
            original,
            history_binding(&profile, "plan-provider").unwrap()
        );
        profile.provider = AssistantProvider::OpenAiCompatible;
        profile.endpoint = "https://untrusted.example/v1".into();
        assert!(provider(&profile).is_err());
        assert!(
            read_credential(
                &fixture_platform(Arc::new(SessionCredentialStore::default())),
                &profile,
                "plan-provider"
            )
            .is_err()
        );
    }

    #[test]
    fn account_registry_preserves_distinct_registrations_and_explicit_new_choice() {
        let first = Account {
            issuer: parchmint_chatgpt_auth::ISSUER.into(),
            subject: "first-subject".into(),
            client_id: "oaiapp_first-registration".into(),
            email: Some("same@example.test".into()),
        };
        let second = Account {
            subject: "second-subject".into(),
            client_id: "oaiapp_second-registration".into(),
            ..first.clone()
        };
        let mut profile = AssistantPreferences::default();
        remember_account(&mut profile, &first).unwrap();
        remember_account(&mut profile, &second).unwrap();
        remember_account(&mut profile, &first).unwrap();
        let choices = profile.chatgpt_account_choices();
        assert_eq!(choices.len(), 2);
        assert_ne!(choices[0].key, choices[1].key);
        assert_ne!(choices[0].label, choices[1].label);
        assert_eq!(
            registered_account(&profile, Some(&first.storage_key())).unwrap(),
            Some(first)
        );
        assert_eq!(
            registered_account(&profile, Some(&second.storage_key())).unwrap(),
            Some(second)
        );
        assert!(registered_account(&profile, None).unwrap().is_none());
        assert!(registered_account(&profile, Some("unknown-registration")).is_err());
        profile.chatgpt_accounts[0].key = profile.chatgpt_accounts[1].key.clone();
        assert!(registered_account(&profile, Some(&profile.chatgpt_accounts[0].key)).is_err());
    }

    #[test]
    fn disconnect_gate_blocks_queued_bearers_and_does_not_affect_other_accounts() {
        use parchmint_assistant_api::AssistantError;
        let sequence = NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed);
        let make_profile = |suffix| {
            let account = Account {
                issuer: parchmint_chatgpt_auth::ISSUER.into(),
                subject: format!("gate-{sequence}-{suffix}"),
                client_id: "oaiapp_gate-test".into(),
                email: None,
            };
            AssistantPreferences {
                authentication: AssistantAuthentication::ChatGptPlan,
                chatgpt_account_binding: Some(account.storage_key()),
                chatgpt_credential_reference: Some(account.storage_key()),
                chatgpt_registration: Some(serde_json::to_string(&account).unwrap()),
                ..Default::default()
            }
        };
        let first = make_profile("first");
        let second = make_profile("second");
        let copied_bearer = plan_access_ticket(&first).unwrap();
        let other_bearer = plan_access_ticket(&second).unwrap();
        assert!(validate_plan_access(copied_bearer.as_ref()).is_ok());
        begin_chatgpt_disconnect(&first).unwrap();
        assert!(matches!(
            plan_access_ticket(&first),
            Err(AssistantError::MissingCredential)
        ));
        assert_eq!(
            validate_plan_access(copied_bearer.as_ref()),
            Err(AssistantError::MissingCredential)
        );
        assert!(validate_plan_access(other_bearer.as_ref()).is_ok());
        assert!(
            plan_access_ticket(&AssistantPreferences::default())
                .unwrap()
                .is_none()
        );
        // A later explicit reconnect opens a NEW generation. Bearers copied
        // before sign-out stay invalid even though the same account is usable.
        let account = first.chatgpt_account_binding.as_ref().unwrap();
        {
            let mut access = CHATGPT_ACCESS.lock().unwrap();
            let state = access.get_mut(account).unwrap();
            state.generation += 1;
            state.disconnected = false;
        }
        assert_eq!(
            validate_plan_access(copied_bearer.as_ref()),
            Err(AssistantError::MissingCredential)
        );
        let reconnected = plan_access_ticket(&first).unwrap();
        assert!(validate_plan_access(reconnected.as_ref()).is_ok());
        CHATGPT_ACCESS.lock().unwrap().remove(account);
    }

    #[test]
    fn quota_pause_is_per_registration_and_only_explicit_retry_clears_it() {
        use parchmint_assistant_api::AssistantError;
        let sequence = NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed);
        let make_profile = |subject: String| {
            let account = Account {
                issuer: parchmint_chatgpt_auth::ISSUER.into(),
                subject,
                client_id: "oaiapp_quota-test".into(),
                email: None,
            };
            AssistantPreferences {
                authentication: AssistantAuthentication::ChatGptPlan,
                chatgpt_credential_reference: Some(account.storage_key()),
                chatgpt_account_binding: Some(account.storage_key()),
                chatgpt_registration: Some(serde_json::to_string(&account).unwrap()),
                ..Default::default()
            }
        };
        let first = make_profile(format!("quota-{sequence}-first"));
        let second = make_profile(format!("quota-{sequence}-second"));
        pause_plan_after_error(&first, &AssistantError::PlanUsageLimitReached);
        assert_eq!(
            check_plan_pause(&first),
            Err(AssistantError::PlanUsageLimitReached)
        );
        assert!(check_plan_pause(&second).is_ok());
        // A transient error and a model change must not reset the pause.
        pause_plan_after_error(&first, &AssistantError::Transport);
        let mut changed_model = first.clone();
        changed_model.model = "another-model".into();
        assert_eq!(
            check_plan_pause(&changed_model),
            Err(AssistantError::PlanUsageLimitReached)
        );
        pause_plan_after_error(&second, &AssistantError::PlanUsageLimitReached);
        let path = std::env::temp_dir().join(format!(
            "parchmint-quota-{}-{sequence}.json",
            std::process::id()
        ));
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let snapshot = block_on(service.load()).unwrap();
        block_on(service.update(
            snapshot.revision,
            PreferenceCommand::SetAssistant(Box::new(first.clone())),
        ))
        .unwrap();
        assert!(retry_chatgpt_plan(&service, second.clone()).is_err());
        assert_eq!(retry_chatgpt_plan(&service, first.clone()).unwrap(), first);
        assert!(check_plan_pause(&first).is_ok());
        assert_eq!(
            check_plan_pause(&second),
            Err(AssistantError::PlanUsageLimitReached)
        );
        CHATGPT_PAUSED
            .lock()
            .unwrap()
            .remove(second.chatgpt_account_binding.as_ref().unwrap());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn protected_store_adapter_keeps_values_out_of_debug_and_round_trips() {
        let adapter = ProtectedCredentials(Arc::new(SessionCredentialStore::default()));
        let secret = Secret::new("synthetic-protected-token");
        adapter.write("test-reference", &secret).unwrap();
        let restored = adapter.read("test-reference").unwrap().unwrap();
        assert_eq!(restored.expose(), secret.expose());
        assert!(!format!("{restored:?}").contains(secret.expose()));
        adapter.delete("test-reference").unwrap();
        assert!(adapter.read("test-reference").unwrap().is_none());
    }

    #[test]
    fn cancelled_sign_in_does_not_create_preferences_or_open_browser() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-cancelled-signin-{}-{}.json",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let platform = fixture_platform(Arc::new(SessionCredentialStore::default()));
        let result = connect_chatgpt_plan(
            &service,
            &platform,
            parchmint_platform_api::WindowCapability::new(1, 1),
            AssistantPreferences::default(),
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        assert_eq!(result.unwrap_err(), "ChatGPT sign-in was cancelled.");
        assert!(!path.exists());
    }

    #[test]
    fn model_selection_does_not_overwrite_new_provider_or_credentials() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-ai-model-selection-{}-{}.json",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let platform = fixture_platform(Arc::new(SessionCredentialStore::default()));
        let first = configure(
            &service,
            &platform,
            AssistantPreferences::default(),
            "first-secret",
            true,
            false,
        )
        .unwrap();
        let mut changed = first.clone();
        changed.provider = AssistantProvider::Anthropic;
        changed.model = parchmint_preferences::DEFAULT_ANTHROPIC_MODEL.into();
        let second = configure(&service, &platform, changed, "second-secret", true, false).unwrap();
        assert!(choose_model(&service, first, "stale-model".into()).is_err());
        assert_eq!(block_on(service.load()).unwrap().values.assistant, second);
        assert_eq!(
            read_credential(
                &platform,
                &second,
                &provider(&second).unwrap().credential_binding()
            )
            .unwrap()
            .unwrap()
            .expose(),
            "second-secret"
        );
        let selected = choose_model(&service, second.clone(), "new-model".into()).unwrap();
        assert_eq!(selected.model, "new-model");
        assert_eq!(selected.credential_reference, second.credential_reference);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn session_key_is_bound_to_the_endpoint_and_not_written_to_preferences() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-ai-settings-{}-{}.json",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let platform = fixture_platform(Arc::new(SessionCredentialStore::default()));
        let profile = AssistantPreferences {
            provider: AssistantProvider::OpenAiCompatible,
            model: "model".into(),
            endpoint: "https://provider-a.example/v1".into(),
            ..Default::default()
        };
        let saved = configure(
            &service,
            &platform,
            profile,
            "test-private-value",
            true,
            false,
        )
        .unwrap();
        let binding = provider(&saved).unwrap().credential_binding();
        assert_eq!(
            read_credential(&platform, &saved, &binding)
                .unwrap()
                .unwrap()
                .expose(),
            "test-private-value"
        );
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("test-private-value")
        );
        let mut changed = saved.clone();
        changed.endpoint = "https://provider-b.example/v1".into();
        let changed_binding = provider(&changed).unwrap().credential_binding();
        assert!(
            read_credential(&platform, &saved, &changed_binding)
                .unwrap()
                .is_none()
        );
        let changed = configure(&service, &platform, changed, "", true, false).unwrap();
        assert!(changed.credential_reference.is_none());
        assert!(
            read_credential(&platform, &changed, &changed_binding)
                .unwrap()
                .is_none()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn no_authentication_is_restricted_to_local_endpoints() {
        let mut profile = AssistantPreferences {
            provider: AssistantProvider::OpenAiCompatible,
            model: "model".into(),
            endpoint: "https://remote.example/v1".into(),
            authentication: AssistantAuthentication::None,
            ..Default::default()
        };
        assert!(provider(&profile).is_err());
        profile.endpoint = "http://localhost:8080/v1".into();
        assert!(provider(&profile).is_ok());
    }

    #[test]
    fn anthropic_key_is_bound_to_its_native_provider() {
        let path = std::env::temp_dir().join(format!(
            "parchmint-anthropic-settings-{}-{}.json",
            std::process::id(),
            NEXT_REFERENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(&path)));
        let platform = fixture_platform(Arc::new(SessionCredentialStore::default()));
        let saved = configure(
            &service,
            &platform,
            AssistantPreferences {
                provider: AssistantProvider::Anthropic,
                model: "claude-sonnet-4-6".into(),
                ..Default::default()
            },
            "test-anthropic-key",
            true,
            false,
        )
        .unwrap();
        let anthropic_binding = provider(&saved).unwrap().credential_binding();
        assert!(
            read_credential(&platform, &saved, &anthropic_binding)
                .unwrap()
                .is_some()
        );
        let other = AssistantPreferences {
            provider: AssistantProvider::OpenAi,
            ..saved.clone()
        };
        let other_binding = provider(&other).unwrap().credential_binding();
        assert_ne!(anthropic_binding, other_binding);
        assert!(
            read_credential(&platform, &saved, &other_binding)
                .unwrap()
                .is_none()
        );
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("test-anthropic-key")
        );
        std::fs::remove_file(path).unwrap();
    }
}
