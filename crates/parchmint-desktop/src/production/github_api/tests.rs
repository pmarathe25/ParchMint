use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};

#[test]
fn device_sign_in_lists_installed_private_repositories_and_checks_visibility_again() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let repository = json!({"id":123,"private":true,"full_name":"writer/novel"});
        let responses = [
            (
                "POST /device/code",
                json!({"device_code":"device-only","user_code":"ABCD-1234","verification_uri":VERIFY_URL,"interval":1,"expires_in":900}),
            ),
            (
                "POST /oauth/access_token",
                json!({"access_token":"old-access","token_type":"Bearer","refresh_token":"refresh-once","expires_in":1}),
            ),
            (
                "POST /oauth/access_token",
                json!({"access_token":"test-user-token","token_type":"Bearer","refresh_token":"rotated","expires_in":28800}),
            ),
            (
                "GET /user/installations?",
                json!({"installations":[{"id":87}]}),
            ),
            (
                "GET /user/installations/87/repositories?",
                json!({"repositories":[repository.clone(),{"id":456,"private":false,"full_name":"writer/public"},{"id":789,"private":true,"visibility":"internal","full_name":"studio/internal"}]}),
            ),
            ("POST /user/repos ", repository.clone()),
            (
                "GET /repositories/123 ",
                json!({"id":123,"private":false,"full_name":"writer/novel"}),
            ),
        ];
        for (expected, reply) in responses {
            let (mut conn, _) = server.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&conn);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(
                line.starts_with(expected),
                "expected {expected}, received {line}"
            );
            let mut length = 0;
            let mut bearer = false;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                let (key, val) = line.split_once(':').unwrap();
                if key.eq_ignore_ascii_case("content-length") {
                    length = val.trim().parse().unwrap();
                }
                if key.eq_ignore_ascii_case("authorization") {
                    bearer = val.trim() == "Bearer test-user-token";
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(
                bearer,
                !matches!(expected, "POST /device/code" | "POST /oauth/access_token")
            );
            if expected == "POST /user/repos " {
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!({"name":"novel","private":true,"auto_init":false})
                );
            }
            if expected == "POST /oauth/access_token" {
                let form = std::str::from_utf8(&body).unwrap();
                if reply["access_token"] == "old-access" {
                    assert!(form.contains("device_code=device-only"));
                } else {
                    assert!(form.contains("grant_type=refresh_token"));
                    assert!(form.contains("refresh_token=refresh-once"));
                    assert!(!form.contains("client_secret"));
                }
            }
            let reply = reply.to_string();
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .unwrap();
        }
    });
    let client = mock_client(&base);
    let authorization = client.begin_device().unwrap();
    let store = parchmint_platform_native::SessionCredentialStore::default();
    let tokens = client.wait_for_token(&authorization, || false).unwrap();
    assert!(save_tokens(&store, &tokens, || true).is_err());
    assert!(store.read(CREDENTIAL_ID).unwrap().is_none());
    save_tokens(&store, &tokens, || false).unwrap();
    let token = account_access(&store, || Ok(mock_client(&base)))
        .unwrap()
        .unwrap();
    assert_eq!(stored_token(&store).unwrap().expose(), token.expose());
    let repos = load_repositories(&store, || Ok(mock_client(&base))).unwrap();
    let created = client.create_private(&token, "novel").unwrap();
    assert_eq!(created.full_name, "writer/novel");
    assert_eq!(
        repos,
        GitHubRepositoryList::Repositories(vec![created.into()])
    );
    assert!(client.repository(&token, 123).is_err());
    worker.join().unwrap();
}

fn mock_client(base: &str) -> GitHubClient {
    GitHubClient {
        http: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        api: base.into(),
        oauth: base.into(),
        client_id: Some("Iv1.example".into()),
    }
}

#[test]
fn repository_discovery_distinguishes_sign_in_empty_access_and_service_errors() {
    use GitHubRepositoryList::{Repositories, SignInRequired};

    let store = parchmint_platform_native::SessionCredentialStore::default();
    let never_contact_github = || panic!("sign-in state is known without contacting GitHub");
    assert_eq!(
        load_repositories(&store, never_contact_github),
        Ok(SignInRequired)
    );
    let expired = CredentialSecret::new(r#"{"access":"expired","refresh":null,"expires_at":0}"#);
    store.write(CREDENTIAL_ID, &expired).unwrap();
    assert_eq!(
        load_repositories(&store, never_contact_github),
        Ok(SignInRequired)
    );

    store
        .write(CREDENTIAL_ID, &CredentialSecret::new("test-user-token"))
        .unwrap();
    assert_eq!(
        discovery_response(
            &store,
            "GET /user/installations?",
            "200 OK",
            r#"{"installations":[]}"#
        ),
        Ok(Repositories(Vec::new())),
    );
    assert_eq!(
        discovery_response(&store, "GET /user/installations?", "401 Unauthorized", "{}"),
        Ok(SignInRequired),
    );
    assert!(discovery_response(&store, "GET /user/installations?", "403 Forbidden", "{}").is_err());
    assert!(
        discovery_response(
            &store,
            "GET /user/installations?",
            "503 Service Unavailable",
            "{}"
        )
        .is_err()
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    assert!(load_repositories(&store, || Ok(mock_client(&base))).is_err());

    let expired =
        CredentialSecret::new(r#"{"access":"expired","refresh":"revoked","expires_at":0}"#);
    store.write(CREDENTIAL_ID, &expired).unwrap();
    assert_eq!(
        discovery_response(
            &store,
            "POST /oauth/access_token ",
            "200 OK",
            r#"{"error":"bad_refresh_token"}"#
        ),
        Ok(SignInRequired),
    );
}

fn discovery_response(
    store: &dyn CredentialStore,
    expected: &'static str,
    status: &'static str,
    reply: &'static str,
) -> Result<GitHubRepositoryList, String> {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let (mut conn, _) = server.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(&conn);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with(expected), "unexpected request {line}");
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        write!(
            conn,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
    });
    let result = load_repositories(store, || Ok(mock_client(&base)));
    worker.join().unwrap();
    result
}

#[test]
fn verifies_private_repository_identity_and_builds_github_only_urls() {
    let mut metadata = json!({"private":true,"id":45,"full_name":"writer/novel","clone_url":"https://unrelated.invalid"});
    let repo = parse_repository(&metadata).unwrap();
    assert_eq!(repo.clone_url(), "https://github.com/writer/novel.git");
    for invalid in [
        "a/b/c",
        "../repo",
        "name/..",
        "writer:pass@host/repo",
        "a/%2f",
        "a/repo?other",
    ] {
        metadata["full_name"] = invalid.into();
        assert!(parse_repository(&metadata).is_err());
    }
    metadata["full_name"] = "writer/novel".into();
    metadata["private"] = false.into();
    assert!(parse_repository(&metadata).is_err());
    metadata["private"] = true.into();
    metadata["visibility"] = "internal".into();
    assert!(parse_repository(&metadata).is_err());
}

#[test]
fn device_session_validates_site_deadline_and_user_code() {
    let now = Instant::now();
    let mut reply = json!({"verification_uri":VERIFY_URL,"user_code":"ABCD-1234","device_code":"sensitive","expires_in":900,"interval":5});
    let device = parse_device(&reply, now).unwrap();
    assert_eq!(device.expires - now, Duration::from_secs(900));
    assert_eq!(device.user_code, "ABCD-1234");
    reply["verification_uri"] = "https://example.org/device".into();
    assert!(parse_device(&reply, now).is_err());
    reply["verification_uri"] = VERIFY_URL.into();
    reply["expires_in"] = 0.into();
    assert!(parse_device(&reply, now).is_err());
}

#[test]
fn device_polling_obeys_slow_down_and_ends_on_denial_or_expiry() {
    let mut interval = Duration::from_secs(5);
    for code in ["authorization_pending", "slow_down", "slow_down"] {
        assert!(
            poll_result(&json!({"error":code}), &mut interval)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(interval.as_secs(), 15);
    for code in [
        "expired_token",
        "access_denied",
        "incorrect_client_credentials",
    ] {
        assert!(poll_result(&json!({"error":code}), &mut interval).is_err());
    }
    let token = poll_result(
        &json!({"access_token":"example","token_type":"bearer"}),
        &mut interval,
    )
    .unwrap()
    .unwrap();
    assert_eq!(token.access().expose(), "example");
    assert!(!format!("{:?}", token.access()).contains("example"));
}
