use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    net::TcpStream,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
    thread,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::{Value, json};

use super::*;

const JWKS: &[u8] = include_bytes!("../tests/fixtures/test-only-jwks.json");
const TEST_KEY: &[u8] = include_bytes!("../tests/fixtures/test-only-rsa.pk8");
const CLIENT: &str = "oaiapp_parchmint_test";

#[derive(Default)]
struct MockHttp {
    gets: Mutex<VecDeque<HttpResponse>>,
    posts: Mutex<VecDeque<HttpResponse>>,
    forms: Mutex<Vec<Vec<(String, String)>>>,
    urls: Mutex<Vec<String>>,
}

impl HttpTransport for MockHttp {
    fn get(&self, url: &str) -> Result<HttpResponse, AuthError> {
        self.urls.lock().unwrap().push(url.to_owned());
        self.gets
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(AuthError::Transport)
    }

    fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpResponse, AuthError> {
        self.urls.lock().unwrap().push(url.to_owned());
        self.forms.lock().unwrap().push(
            form.iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        );
        self.posts
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(AuthError::Transport)
    }
}

fn response(value: Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        body: serde_json::to_vec(&value).unwrap(),
    }
}

fn discovery() -> HttpResponse {
    response(json!({
        "issuer": ISSUER, "authorization_endpoint": AUTHORIZE_URL, "token_endpoint": TOKEN_URL,
        "revocation_endpoint": "https://auth.openai.com/api/accounts/oauth/revoke",
        "jwks_uri": "https://auth.openai.com/.well-known/jwks.json",
        "id_token_signing_alg_values_supported": ["RS256"]
    }))
}

fn client(mock: &Arc<MockHttp>) -> AuthClient {
    let mut client = AuthClient::new(mock.clone());
    client.clock = Arc::new(|| 1000);
    client
}

fn claims(nonce: &str) -> Value {
    json!({"iss": ISSUER, "sub": "subject-one", "aud": [CLIENT], "exp": 2000,
        "iat": 1000, "nonce": nonce, "email": "writer@example.invalid"})
}

fn sign(value: &Value) -> Secret {
    sign_with_header(
        value,
        &json!({"alg": "RS256", "kid": "parchmint-test-only", "typ": "JWT"}),
    )
}

fn sign_with_header(value: &Value, header: &Value) -> Secret {
    let body = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap()),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap())
    );
    let key = RsaKeyPair::from_pkcs8(TEST_KEY).unwrap();
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        body.as_bytes(),
        &mut signature,
    )
    .unwrap();
    Secret::new(format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

fn verify(token: &Secret) -> Result<Account, AuthError> {
    jwt::verify(
        token,
        JWKS,
        jwt::Validation {
            client_id: CLIENT,
            nonce: &Secret::new("nonce"),
            require_nonce: true,
            access_token: &Secret::new("access"),
            now: 1000,
        },
    )
}

fn session() -> Session {
    Session {
        account: Account {
            issuer: ISSUER.into(),
            subject: "subject-one".into(),
            client_id: CLIENT.into(),
            email: Some("writer@example.invalid".into()),
        },
        host_id: HostId::generate().unwrap(),
        access_token: Secret::new("access"),
        refresh_token: Some(Secret::new("refresh")),
        id_token: sign(&claims("nonce")),
        nonce: Secret::new("nonce"),
        scopes: SCOPES.split(' ').map(str::to_owned).collect(),
        expires_at: 2000,
        earliest_refresh_at: None,
    }
}

fn token_response(id_token: Option<&Secret>) -> HttpResponse {
    let mut value = json!({ "access_token": "replacement-access", "refresh_token": "replacement-refresh", "token_type": "Bearer", "expires_in": 3600, "scope": SCOPES });
    if let Some(id) = id_token {
        value["id_token"] = json!(id.expose());
    }
    response(value)
}

#[test]
fn host_ids_are_random_stable_serializable_uuid_v4_identifiers() {
    let first = HostId::generate().unwrap();
    assert_ne!(first, HostId::generate().unwrap());
    assert_eq!(HostId::parse(first.as_str()).unwrap(), first);
    assert!(HostId::parse("writer@example.invalid").is_err());
    assert!(HostId::parse("urn:uuid:00000000-0000-0000-0000-000000000000").is_err());
}

#[test]
fn new_authorization_is_pkce_bound_to_a_live_loopback_listener() {
    use sha2::{Digest, Sha256};
    let mock = Arc::new(MockHttp::default());
    let host = HostId::generate().unwrap();
    let pending = client(&mock)
        .begin(&host, SignInTarget::New, Consent::SignIn)
        .unwrap();
    let url = url::Url::parse(pending.authorization_url().expose()).unwrap();
    let query: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(query["client_id"], "dynamic_agent_client");
    assert_eq!(query["agent_name_hint"], "ParchMint");
    assert_eq!(query["ext_agent_host_id"], host.as_str());
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["code_challenge"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(pending.verifier.expose().as_bytes()))
    );
    assert_eq!(query["redirect_uri"], pending.redirect_uri);
    assert!(!query.contains_key("client_secret"));
    assert!(!query.contains_key("prompt"));
    assert!(TcpStream::connect(pending.listener.local_addr().unwrap()).is_ok());
    assert!(mock.urls.lock().unwrap().is_empty());
}

#[test]
fn reauthorization_reuses_registration_and_only_explicit_plan_enable_forces_consent() {
    let mock = Arc::new(MockHttp::default());
    let saved = session();
    let pending = client(&mock)
        .begin(
            saved.host_id(),
            SignInTarget::Returning(&saved),
            Consent::EnablePlan,
        )
        .unwrap();
    let url = url::Url::parse(pending.authorization_url().expose()).unwrap();
    let query: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(query["client_id"], CLIENT);
    assert_eq!(query["id_token_hint"], saved.id_token.expose());
    assert_eq!(query["prompt"], "consent");
    assert!(!query.contains_key("agent_name_hint"));
    let after_logout = client(&mock)
        .begin(
            saved.host_id(),
            SignInTarget::SignedOut(saved.account()),
            Consent::SignIn,
        )
        .unwrap();
    assert!(
        !after_logout
            .authorization_url()
            .expose()
            .contains("id_token_hint")
    );
}

#[test]
fn callbacks_require_state_and_exact_path_and_disallow_parameter_pollution() {
    let mock = Arc::new(MockHttp::default());
    let pending = client(&mock)
        .begin(
            &HostId::generate().unwrap(),
            SignInTarget::New,
            Consent::SignIn,
        )
        .unwrap();
    let valid = format!(
        "/auth/callback?state={}&code=code&client_id={CLIENT}",
        pending.state.expose()
    );
    assert_eq!(pending.validate_target(&valid).unwrap().client_id, CLIENT);
    assert!(matches!(
        pending.validate_target(&valid.replace("/auth/callback", "/callback")),
        Err(AuthError::InvalidCallback)
    ));
    assert!(matches!(
        pending.validate_target(&valid.replace(pending.state.expose(), "wrong")),
        Err(AuthError::StateMismatch)
    ));
    assert!(matches!(
        pending.validate_target(&format!("{valid}&code=another")),
        Err(AuthError::InvalidCallback)
    ));
    assert!(matches!(
        pending.validate_target(&format!("{valid}&bad=%xx")),
        Err(AuthError::InvalidCallback)
    ));
    assert!(
        pending
            .validate_target(&valid.replace(CLIENT, "dynamic_agent_client"))
            .is_err()
    );
    assert!(
        pending
            .validate_target(&valid.replace(&format!("&client_id={CLIENT}"), ""))
            .is_err()
    );
}

#[test]
fn returning_callback_cannot_replace_the_client_registration() {
    let mock = Arc::new(MockHttp::default());
    let saved = session();
    let pending = client(&mock)
        .begin(
            saved.host_id(),
            SignInTarget::Returning(&saved),
            Consent::SignIn,
        )
        .unwrap();
    let target = format!("/auth/callback?state={}&code=code", pending.state.expose());
    assert_eq!(pending.validate_target(&target).unwrap().client_id, CLIENT);
    assert!(matches!(
        pending.validate_target(&format!("{target}&client_id=oaiapp_other")),
        Err(AuthError::IdentityMismatch)
    ));
    assert!(matches!(
        pending.validate_target(&format!(
            "/auth/callback?state={}&error=access_denied",
            pending.state.expose()
        )),
        Err(AuthError::ConsentDenied)
    ));
    assert!(matches!(
        pending.validate_target("/auth/callback?state=wrong&error=access_denied"),
        Err(AuthError::StateMismatch)
    ));
}

#[test]
fn verifies_rsa_signature_and_all_required_identity_claims() {
    assert_eq!(
        verify(&sign(&claims("nonce"))).unwrap().subject,
        "subject-one"
    );
    for (field, value) in [
        ("iss", json!("https://attacker.invalid")),
        ("aud", json!("oaiapp_wrong")),
        ("exp", json!(900)),
        ("iat", json!(1010)),
        ("nbf", json!(1010)),
        ("sub", json!("")),
        ("nonce", json!("wrong")),
        ("azp", json!("oaiapp_wrong")),
    ] {
        let mut value_to_sign = claims("nonce");
        value_to_sign[field] = value;
        assert_eq!(
            verify(&sign(&value_to_sign)),
            Err(AuthError::InvalidToken),
            "{field}"
        );
    }
    for field in ["iss", "sub", "aud", "exp", "iat", "nonce"] {
        let mut value = claims("nonce");
        value.as_object_mut().unwrap().remove(field);
        assert_eq!(
            verify(&sign(&value)),
            Err(AuthError::InvalidToken),
            "missing {field}"
        );
    }
}

#[test]
fn refuses_algorithm_confusion_external_keys_unknown_keys_and_tampered_signature() {
    for header in [
        json!({"alg":"none", "kid":"parchmint-test-only"}),
        json!({"alg":"HS256", "kid":"parchmint-test-only"}),
        json!({"alg":"RS256", "kid":"unknown"}),
        json!({"alg":"RS256", "kid":"parchmint-test-only", "jku":"https://attacker.invalid/key"}),
        json!({"alg":"RS256", "kid":"parchmint-test-only", "crit":["new-extension"]}),
    ] {
        assert_eq!(
            verify(&sign_with_header(&claims("nonce"), &header)),
            Err(AuthError::InvalidToken)
        );
    }
    let valid = sign(&claims("nonce"));
    let mut parts: Vec<_> = valid.expose().split('.').map(str::to_owned).collect();
    let mut signature = URL_SAFE_NO_PAD.decode(&parts[2]).unwrap();
    signature[0] ^= 0xff;
    parts[2] = URL_SAFE_NO_PAD.encode(signature);
    assert_eq!(
        verify(&Secret::new(parts.join("."))),
        Err(AuthError::InvalidToken)
    );
}

#[test]
fn validates_authorized_party_and_optional_access_token_hash() {
    use sha2::{Digest, Sha256};
    let mut value = claims("nonce");
    value["aud"] = json!([CLIENT, "another-client"]);
    assert_eq!(verify(&sign(&value)), Err(AuthError::InvalidToken));
    value["azp"] = json!(CLIENT);
    value["at_hash"] = json!(URL_SAFE_NO_PAD.encode(&Sha256::digest(b"access")[..16]));
    assert!(verify(&sign(&value)).is_ok());
    value["at_hash"] = json!(URL_SAFE_NO_PAD.encode([0; 16]));
    assert_eq!(verify(&sign(&value)), Err(AuthError::InvalidToken));
}

fn send_callback(pending: &PendingSignIn, target: String) -> thread::JoinHandle<()> {
    let address = pending.listener.local_addr().unwrap();
    thread::spawn(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        write!(stream, "GET {target} HTTP/1.1\r\nHost: {address}\r\n\r\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"));
        assert!(!reply.contains("code=secret-code"));
    })
}

#[test]
fn completes_mocked_oauth_exchange_without_trusting_callback_scopes() {
    let mock = Arc::new(MockHttp::default());
    let auth = client(&mock);
    let pending = auth
        .begin(
            &HostId::generate().unwrap(),
            SignInTarget::New,
            Consent::SignIn,
        )
        .unwrap();
    let token = sign(&claims(pending.nonce.expose()));
    mock.gets.lock().unwrap().extend([
        discovery(),
        HttpResponse {
            status: 200,
            body: JWKS.to_vec(),
        },
    ]);
    let mut body: Value = serde_json::from_slice(&token_response(Some(&token)).body).unwrap();
    body["scope"] = json!("openid profile email");
    mock.posts.lock().unwrap().push_back(response(body));
    let target = format!(
        "/auth/callback?state={}&code=secret-code&client_id={CLIENT}&scope=chatgpt.tokens.use.direct",
        pending.state.expose()
    );
    let redirect = pending.redirect_uri.clone();
    let verifier = pending.verifier.clone();
    let browser = send_callback(&pending, target);
    let result = auth.finish(pending, &AtomicBool::new(false)).unwrap();
    browser.join().unwrap();
    assert!(!result.plan_enabled());
    assert!(matches!(
        result.access_token(1000),
        Err(AuthError::PlanNotAuthorized)
    ));
    let forms = mock.forms.lock().unwrap();
    let form: HashMap<_, _> = forms[0].iter().cloned().collect();
    assert_eq!(form["client_id"], CLIENT);
    assert_eq!(form["redirect_uri"], redirect);
    assert_eq!(form["code_verifier"], verifier.expose());
    assert!(!form.contains_key("client_secret"));
}

#[test]
fn cancellation_and_declined_consent_never_exchange_a_code() {
    let mock = Arc::new(MockHttp::default());
    let auth = client(&mock);
    let pending = auth
        .begin(
            &HostId::generate().unwrap(),
            SignInTarget::New,
            Consent::SignIn,
        )
        .unwrap();
    assert!(matches!(
        auth.finish(pending, &AtomicBool::new(true)),
        Err(AuthError::Cancelled)
    ));
    let pending = auth
        .begin(
            &HostId::generate().unwrap(),
            SignInTarget::New,
            Consent::SignIn,
        )
        .unwrap();
    let target = format!(
        "/auth/callback?state={}&error=access_denied",
        pending.state.expose()
    );
    let browser = send_callback(&pending, target);
    assert!(matches!(
        auth.finish(pending, &AtomicBool::new(false)),
        Err(AuthError::ConsentDenied)
    ));
    browser.join().unwrap();
    assert!(mock.urls.lock().unwrap().is_empty());
}

#[derive(Default)]
struct MemorySecrets {
    values: Mutex<HashMap<String, String>>,
    fail_key: Mutex<Option<String>>,
}

impl ProtectedStore for MemorySecrets {
    fn read(&self, key: &str) -> Result<Option<Secret>, AuthError> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .map(Secret::new))
    }
    fn write(&self, key: &str, value: &Secret) -> Result<(), AuthError> {
        assert!(key.len() <= 128);
        assert!(value.expose().encode_utf16().count() * 2 <= 2560);
        if self.fail_key.lock().unwrap().as_deref() == Some(key) {
            return Err(AuthError::Storage);
        }
        self.values
            .lock()
            .unwrap()
            .insert(key.to_owned(), value.expose().to_owned());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), AuthError> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "parchmint-auth-test-{}",
            random_secret().unwrap().expose()
        )))
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[test]
fn credential_generations_fit_windows_limits_and_round_trip_large_tokens() {
    let directory = TestDirectory::new();
    let backend = Arc::new(MemorySecrets::default());
    let store = LockedSessionStore::new(directory.0.clone(), backend.clone());
    let mut session = session();
    session.access_token = Secret::new("a".repeat(12000));
    session.refresh_token = Some(Secret::new("r".repeat(9000)));
    let reference = store.save(&session).unwrap();
    let restored = store.load(&reference).unwrap().unwrap();
    assert_eq!(
        restored.access_token(1000).unwrap().expose(),
        session.access_token(1000).unwrap().expose()
    );
    assert!(backend.values.lock().unwrap().len() > 20);
    store.clear(&reference).unwrap();
    assert!(store.load(&reference).unwrap().is_none());
    assert!(backend.values.lock().unwrap().is_empty());
}

#[test]
fn failed_pointer_commit_keeps_complete_old_generation() {
    let directory = TestDirectory::new();
    let backend = Arc::new(MemorySecrets::default());
    let store = LockedSessionStore::new(directory.0.clone(), backend.clone());
    let mut session = session();
    let reference = store.save(&session).unwrap();
    let original_entries = backend.values.lock().unwrap().len();
    *backend.fail_key.lock().unwrap() = Some(reference.clone());
    session.access_token = Secret::new("new-token");
    assert_eq!(store.save(&session), Err(AuthError::Storage));
    assert_eq!(
        store
            .load(&reference)
            .unwrap()
            .unwrap()
            .access_token(1000)
            .unwrap()
            .expose(),
        "access"
    );
    assert_eq!(backend.values.lock().unwrap().len(), original_entries);
}

#[test]
fn independent_store_instances_cannot_refresh_the_same_registration_concurrently() {
    let directory = TestDirectory::new();
    let backend = Arc::new(MemorySecrets::default());
    let first = LockedSessionStore::new(directory.0.clone(), backend.clone());
    let second = LockedSessionStore::new(directory.0.clone(), backend);
    let session = session();
    first.save(&session).unwrap();
    let guard = first.lock(session.account()).unwrap();
    assert!(matches!(
        second.lock(session.account()),
        Err(AuthError::Busy)
    ));
    drop(guard);
    assert!(second.lock(session.account()).is_ok());
}

#[test]
fn refresh_reloads_and_commits_rotated_credentials_before_exposing_access() {
    let directory = TestDirectory::new();
    let backend = Arc::new(MemorySecrets::default());
    let store = LockedSessionStore::new(directory.0.clone(), backend);
    let mut saved = session();
    saved.expires_at = 1050;
    let reference = store.save(&saved).unwrap();
    let mock = Arc::new(MockHttp::default());
    mock.gets.lock().unwrap().push_back(discovery());
    mock.posts.lock().unwrap().push_back(token_response(None));
    let auth = client(&mock);
    assert_eq!(
        auth.access_token(&store, saved.account()).unwrap().expose(),
        "replacement-access"
    );
    let loaded = store.load(&reference).unwrap().unwrap();
    assert_eq!(
        loaded.refresh_token.as_ref().unwrap().expose(),
        "replacement-refresh"
    );
    assert_eq!(loaded.expires_at(), 4600);
    assert_eq!(
        auth.access_token(&store, saved.account()).unwrap().expose(),
        "replacement-access"
    );
    assert_eq!(mock.forms.lock().unwrap().len(), 1);
    let forms = mock.forms.lock().unwrap();
    let form: HashMap<_, _> = forms[0].iter().cloned().collect();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["client_id"], CLIENT);
    assert_eq!(form["refresh_token"], "refresh");
    assert!(!form.contains_key("scope"));
}

#[test]
fn refresh_rejects_a_different_identity_even_with_a_valid_signature() {
    let mock = Arc::new(MockHttp::default());
    mock.gets.lock().unwrap().extend([
        discovery(),
        HttpResponse {
            status: 200,
            body: JWKS.to_vec(),
        },
    ]);
    let mut value = claims("nonce");
    value["sub"] = json!("other-user");
    mock.posts
        .lock()
        .unwrap()
        .push_back(token_response(Some(&sign(&value))));
    assert!(matches!(
        client(&mock).refresh(&session()),
        Err(AuthError::IdentityMismatch)
    ));
}

#[test]
fn terminal_refresh_failure_clears_tokens_but_temporary_failure_preserves_them() {
    for (status, code, cleared) in [
        (400, "invalid_grant", true),
        (503, "temporarily_unavailable", false),
    ] {
        let directory = TestDirectory::new();
        let store =
            LockedSessionStore::new(directory.0.clone(), Arc::new(MemorySecrets::default()));
        let mut saved = session();
        saved.expires_at = 1050;
        let reference = store.save(&saved).unwrap();
        let mock = Arc::new(MockHttp::default());
        mock.gets.lock().unwrap().push_back(discovery());
        mock.posts.lock().unwrap().push_back(HttpResponse {
            status,
            body: serde_json::to_vec(&json!({"error":code})).unwrap(),
        });
        assert!(client(&mock).access_token(&store, saved.account()).is_err());
        assert_eq!(store.load(&reference).unwrap().is_none(), cleared);
    }
}

#[test]
fn signout_clears_local_tokens_when_remote_revocation_is_unconfirmed() {
    let directory = TestDirectory::new();
    let store = LockedSessionStore::new(directory.0.clone(), Arc::new(MemorySecrets::default()));
    let saved = session();
    let reference = store.save(&saved).unwrap();
    let mock = Arc::new(MockHttp::default());
    assert_eq!(
        client(&mock).sign_out(&store, saved.account()),
        Err(AuthError::Transport)
    );
    assert!(store.load(&reference).unwrap().is_none());
}

#[test]
fn redirect_and_discovery_origins_fail_closed_without_sending_tokens() {
    for url in [
        "http://auth.openai.com/key",
        "https://attacker.invalid/key",
        "https://auth.openai.com.attacker.invalid/key",
        "https://user:password@auth.openai.com/key",
        "https://auth.openai.com:444/key",
    ] {
        assert!(transport::auth_url(url).is_err());
    }
    let mock = Arc::new(MockHttp::default());
    let mut malicious: Value = serde_json::from_slice(&discovery().body).unwrap();
    malicious["token_endpoint"] = json!("https://attacker.invalid/token");
    mock.gets.lock().unwrap().push_back(response(malicious));
    assert!(matches!(
        client(&mock).refresh(&session()),
        Err(AuthError::Configuration)
    ));
    assert!(mock.forms.lock().unwrap().is_empty());
}

#[test]
fn debug_and_error_messages_never_contain_credentials() {
    let saved = session();
    let pending = client(&Arc::new(MockHttp::default()))
        .begin(
            saved.host_id(),
            SignInTarget::Returning(&saved),
            Consent::SignIn,
        )
        .unwrap();
    let formatted = format!(
        "{saved:?} {pending:?} {:?} {}",
        Secret::new("sensitive-secret"),
        AuthError::InvalidToken
    );
    assert!(!formatted.contains("sensitive-secret"));
    assert!(!formatted.contains(saved.id_token.expose()));
    assert!(!formatted.contains(pending.state.expose()));
}
