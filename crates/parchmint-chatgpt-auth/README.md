# ChatGPT authentication

Independently authored GPL Rust implementation of OpenAI's documented public
Sign in with ChatGPT flow for a local ParchMint installation. This crate does
not contain, link, or redistribute OpenAI's noncommercial SIWC devkit.

## Integration contract

Persist `HostId::generate()` once per installation before the first sign-in.
Use `HostId::parse()` to reload it. This identifier is nonsecret and must survive
sign-out. Keep separate `Account` metadata for each validated registration;
the email is only a display label. Retain the issued client ID and subject after
logout. Two registrations with the same email are not the same account mapping.

Construct `AuthClient::production()` on a worker. `begin` accepts `SignInTarget`
(`New`, `Returning(&Session)`, or `SignedOut(&Account)`) and returns a
`PendingSignIn` owning an already-bound ephemeral IPv4 loopback listener. Open
`pending.authorization_url().expose()` with the platform's system browser;
never log that URL. It includes authorization state and may contain an ID-token
hint. `Consent::EnablePlan` is only for an explicit request to enable plan use;
ordinary sign-in uses `Consent::SignIn`.

Call `finish(pending, cancelled)` on a worker, then recheck the initiating UI
generation/cancellation before persisting or activating the returned `Session`.
Dropping an attempt closes its listener. Callback waiting is bounded to three
minutes, checks cancellation, and refuses incorrect Host/path/state/duplicate
parameters. Code exchange is one-shot, with no HTTP retries or redirects. The
ID token must pass RSA signature, issuer, audience, authorized-party, temporal,
nonce, and optional access-token-hash validation. JWKS/discovery are fetched
from the official HTTPS authentication origin; token-provided key URLs are
never followed. Only the documented RS256 algorithm is accepted.

An identity-only sign-in is a valid `Session` with `plan_enabled() == false`.
Do not make inference requests or claim plan access in this state. The granted
token response scopes, never the browser callback scopes, decide permission.

Implement `ProtectedStore` using the existing platform `CredentialStore`, or an
explicitly selected process-memory fallback. Map platform failures to
`AuthError::Storage`; never add secret strings to errors. Construct
`LockedSessionStore::new(app_data.join("chatgpt/locks"), backend)`.
`save(&Session)` returns an opaque reference for preferences. `load(reference)`
checks its protected account identity against the reference. `Account` and
`HostId` may be serialized as nonsecret preferences; `Session` may not.

The store base64-encodes the credential bundle into random-generation chunks of
at most 1000 ASCII characters, below the Windows 2560-byte credential blob limit
even when UTF-16 encoded. It commits a generation pointer only after writing
every chunk. A per-process mutex and per-registration OS file lock protect the
entire load/refresh/save transaction across project windows and processes. All
store instances must use the same application-data lock directory. Ordinary
filesystem files contain only empty lock records, never credentials. Do not
delete lock files during operation. A crash before pointer commit can leave
unreferenced protected chunks; successful updates delete the preceding committed
generation on a best-effort basis. There is no plaintext fallback.

For inference, call `AuthClient::access_token(&store, &account)` and pass its
redacted `Secret` directly to the fixed OpenAI API adapter. This method reloads
under lock, refreshes near expiry, commits rotated tokens before exposing them,
and rejects missing plan scope or expired credentials. `Busy` means another
credential operation is running; retry on the worker with bounded backoff.
Do not call the lower-level `refresh` without the complete store transaction
lock. Refresh failures never trigger inference replay. Terminal refresh grants
clear tokens; temporary transport failures preserve them. If a rotated-token
save fails, cleanup is attempted and no access token is returned.

Stop/cancel active requests before `sign_out(&store, &account)`. It attempts
revocation then clears the local live pointer, including when remote revocation
fails. Show an unconfirmed-revocation notice and ChatGPT settings link on remote
failure. A storage error requires reporting that local cleanup could not be
confirmed. `clear(reference)` is available for explicit local disconnect. Keep
nonsecret registration metadata for later reauthorization.

## User authorization and terms

The desktop must show its privacy notice before processing identity, use the
approved Continue with ChatGPT label, explain plan usage, show the selected
account, and offer disconnection/Manage usage. Plan use cannot require a paid
ParchMint upgrade. Requests must be for the authenticated user's activity, with
express consent for background use. Do not pool accounts, circumvent usage
limits, use another user's plan, or expose a general API proxy. This crate does
not perform background inference or access ChatGPT conversation history.

Sources reviewed November 6, 2026:

- [OSS registration](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)
- [Sessions and rotation](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions)
- [Token reference](https://developers.openai.com/siwc/token-sharing-open-source/token-reference)
- [Errors](https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery)
- [Discovery](https://auth.openai.com/.well-known/openid-configuration)
- [SIWC terms](https://openai.com/policies/sign-in-with-chatgpt-terms/)

## Verification

`cargo test --locked -j 1 -p parchmint-chatgpt-auth` uses mocked remote HTTP,
synthetic RSA signatures, temporary empty lock files, and an in-memory protected
store. No test signs in, reads user credentials, or contacts OpenAI. The committed
`tests/fixtures/test-only-rsa.pk8` is a deliberately public, generated fixture
with no account or production use. It must never be used outside these tests.

The desktop integration must separately test native browser launch, cancellation,
account switching, storage failure messaging and session generation checks.
Live sign-in is user-driven and has not been verified by these offline tests.
