use std::{
    collections::BTreeMap,
    fmt,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use subtle::ConstantTimeEq;

use crate::{Account, AuthError, HostId, Secret, valid_client_id};

const MAX_CALLBACK_BYTES: usize = 16 * 1024;
const CALLBACK_PATH: &str = "/auth/callback";

/// One-use authorization attempt. Dropping it closes the loopback listener.
/// Never display or log the authorization URL except opening the system browser.
pub struct PendingSignIn {
    pub(crate) listener: TcpListener,
    pub(crate) authorization_url: Secret,
    pub(crate) redirect_uri: String,
    pub(crate) host_id: HostId,
    pub(crate) state: Secret,
    pub(crate) nonce: Secret,
    pub(crate) verifier: Secret,
    pub(crate) account: Option<Account>,
    pub(crate) started: Instant,
}

impl fmt::Debug for PendingSignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingSignIn").finish_non_exhaustive()
    }
}

impl PendingSignIn {
    pub fn authorization_url(&self) -> &Secret {
        &self.authorization_url
    }

    pub(crate) fn wait(&self, cancelled: &AtomicBool) -> Result<Callback, AuthError> {
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(AuthError::Cancelled);
            }
            if self.started.elapsed() >= Duration::from_secs(180) {
                return Err(AuthError::TimedOut);
            }
            match self.listener.accept() {
                Ok((mut stream, peer)) => {
                    if peer.ip() != std::net::IpAddr::V4(Ipv4Addr::LOCALHOST) {
                        continue;
                    }
                    let result = self.read_request(&mut stream);
                    let valid = result.is_ok() || matches!(result, Err(AuthError::ConsentDenied));
                    let body = if valid {
                        "ChatGPT sign-in received. Return to ParchMint to continue."
                    } else {
                        "This sign-in callback was not accepted. Return to ParchMint."
                    };
                    let status = if valid { "200 OK" } else { "400 Bad Request" };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                    match result {
                        // Stray browser requests and forged states must not consume
                        // the genuine pending authorization attempt.
                        Err(AuthError::InvalidCallback | AuthError::StateMismatch) => continue,
                        result => return result,
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(25))
                }
                Err(_) => return Err(AuthError::Listener),
            }
        }
    }

    fn read_request(&self, stream: &mut TcpStream) -> Result<Callback, AuthError> {
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .map_err(|_| AuthError::InvalidCallback)?;
        stream
            .set_write_timeout(Some(Duration::from_millis(200)))
            .map_err(|_| AuthError::InvalidCallback)?;
        let deadline = Instant::now();
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
            if bytes.len() >= MAX_CALLBACK_BYTES || deadline.elapsed() > Duration::from_secs(1) {
                return Err(AuthError::InvalidCallback);
            }
            let count = stream
                .read(&mut buffer)
                .map_err(|_| AuthError::InvalidCallback)?;
            if count == 0 {
                return Err(AuthError::InvalidCallback);
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
        if bytes.len() > MAX_CALLBACK_BYTES {
            return Err(AuthError::InvalidCallback);
        }
        let request = std::str::from_utf8(&bytes).map_err(|_| AuthError::InvalidCallback)?;
        let mut lines = request.split("\r\n");
        let mut first = lines.next().ok_or(AuthError::InvalidCallback)?.split(' ');
        if first.next() != Some("GET") {
            return Err(AuthError::InvalidCallback);
        }
        let target = first.next().ok_or(AuthError::InvalidCallback)?;
        if !matches!(first.next(), Some("HTTP/1.1" | "HTTP/1.0")) || first.next().is_some() {
            return Err(AuthError::InvalidCallback);
        }
        let expected_host = self
            .redirect_uri
            .trim_start_matches("http://")
            .trim_end_matches(CALLBACK_PATH);
        let mut host = None;
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').ok_or(AuthError::InvalidCallback)?;
            if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
                return Err(AuthError::InvalidCallback);
            }
        }
        if host != Some(expected_host) {
            return Err(AuthError::InvalidCallback);
        }
        self.validate_target(target)
    }

    pub(crate) fn validate_target(&self, target: &str) -> Result<Callback, AuthError> {
        if target.len() > MAX_CALLBACK_BYTES || target.contains('#') {
            return Err(AuthError::InvalidCallback);
        }
        let (path, query) = target.split_once('?').ok_or(AuthError::InvalidCallback)?;
        if path != CALLBACK_PATH {
            return Err(AuthError::InvalidCallback);
        }
        for (index, byte) in query.bytes().enumerate() {
            if byte == b'%'
                && !query
                    .as_bytes()
                    .get(index + 1..index + 3)
                    .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            {
                return Err(AuthError::InvalidCallback);
            }
        }
        let mut params = BTreeMap::new();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if params
                .insert(key.into_owned(), value.into_owned())
                .is_some()
            {
                return Err(AuthError::InvalidCallback);
            }
        }
        let state = params.get("state").ok_or(AuthError::StateMismatch)?;
        if !bool::from(state.as_bytes().ct_eq(self.state.expose().as_bytes())) {
            return Err(AuthError::StateMismatch);
        }
        if let Some(error) = params.get("error") {
            return Err(if error == "access_denied" {
                AuthError::ConsentDenied
            } else {
                AuthError::InvalidCallback
            });
        }
        let code = params
            .get("code")
            .filter(|code| crate::bounded_text(code, 8192))
            .ok_or(AuthError::InvalidCallback)?;
        let supplied_client = params.get("client_id");
        let client_id = if let Some(account) = &self.account {
            if supplied_client.is_some_and(|client| client != &account.client_id) {
                return Err(AuthError::IdentityMismatch);
            }
            account.client_id.clone()
        } else {
            supplied_client
                .filter(|client| valid_client_id(client))
                .cloned()
                .ok_or(AuthError::InvalidCallback)?
        };
        Ok(Callback {
            code: Secret::new(code),
            client_id,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Callback {
    pub code: Secret,
    pub client_id: String,
}
