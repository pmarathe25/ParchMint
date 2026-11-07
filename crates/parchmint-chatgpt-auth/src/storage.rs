//! Complete credential-generation transactions, including rotating refreshes.
//! Only lock files touch ordinary filesystem storage; tokens are held by the
//! injected OS-protected store (or explicitly selected in-memory session store).

use std::{
    fs::{self, File, OpenOptions},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::{Account, AuthError, MAX_DOCUMENT_BYTES, Secret, Session, random_secret};

/// Implement using the platform OS credential store. Never implement a silent
/// plaintext fallback. Each write must atomically replace one entry; operations
/// must not print keys' values or include them in errors. A deliberately chosen
/// process-memory store is also supported, with no persistence across launches.
pub trait ProtectedStore: Send + Sync {
    fn read(&self, key: &str) -> Result<Option<Secret>, AuthError>;
    fn write(&self, key: &str, value: &Secret) -> Result<(), AuthError>;
    fn delete(&self, key: &str) -> Result<(), AuthError>;
}

pub trait SessionStore: Send + Sync {
    /// Keep the returned guard alive for load -> refresh -> durable save.
    fn lock(&self, account: &Account) -> Result<Box<dyn SessionStoreGuard + '_>, AuthError>;
}

pub trait SessionStoreGuard {
    fn load(&mut self) -> Result<Option<Session>, AuthError>;
    fn save(&mut self, session: &Session) -> Result<(), AuthError>;
    fn clear(&mut self) -> Result<(), AuthError>;
}

/// Chunking keeps each secret below Windows Credential Manager's 2560-byte
/// blob limit even if the platform adapter represents passwords as UTF-16.
/// A random generation's chunks are written first, then its pointer is committed
/// in one OS-store write. A reader never sees a mixed refresh-token generation.
pub struct LockedSessionStore {
    directory: PathBuf,
    backend: Arc<dyn ProtectedStore>,
    operations: Mutex<()>,
}

#[derive(Serialize, Deserialize)]
struct Pointer {
    version: u8,
    generation: String,
    chunks: usize,
}

const CHUNK_CHARACTERS: usize = 1000;
const MAX_CHUNKS: usize = 352;

impl LockedSessionStore {
    pub fn new(directory: PathBuf, backend: Arc<dyn ProtectedStore>) -> Self {
        Self {
            directory,
            backend,
            operations: Mutex::new(()),
        }
    }

    pub fn save(&self, session: &Session) -> Result<String, AuthError> {
        let reference = session.account().storage_key();
        self.lock_reference(&reference)?.save(session)?;
        Ok(reference)
    }

    /// Resolve an opaque preference reference, checking the protected account's
    /// identity hashes back to the same reference. No tokens enter preferences.
    pub fn load(&self, reference: &str) -> Result<Option<Session>, AuthError> {
        self.lock_reference(reference)?.load()
    }

    /// Explicit local disconnect, also useful when remote revocation could not
    /// be confirmed. The UI must tell the user to disconnect in ChatGPT settings.
    pub fn clear(&self, reference: &str) -> Result<(), AuthError> {
        self.lock_reference(reference)?.clear()
    }

    fn lock_reference(&self, reference: &str) -> Result<Guard<'_>, AuthError> {
        if !valid_reference(reference) {
            return Err(AuthError::Storage);
        }
        let operations = self.operations.try_lock().map_err(|_| AuthError::Busy)?;
        fs::create_dir_all(&self.directory).map_err(|_| AuthError::Storage)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join(format!("{reference}.lock")))
            .map_err(|_| AuthError::Storage)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => AuthError::Busy,
            std::fs::TryLockError::Error(_) => AuthError::Storage,
        })?;
        Ok(Guard {
            _operations: operations,
            _file: file,
            backend: self.backend.as_ref(),
            reference: reference.to_owned(),
        })
    }
}

impl SessionStore for LockedSessionStore {
    fn lock(&self, account: &Account) -> Result<Box<dyn SessionStoreGuard + '_>, AuthError> {
        Ok(Box::new(self.lock_reference(&account.storage_key())?))
    }
}

struct Guard<'a> {
    _operations: MutexGuard<'a, ()>,
    // Closing the file releases the OS lock; never unlink a lock file, since
    // other processes may already be waiting with an open handle to it.
    _file: File,
    backend: &'a dyn ProtectedStore,
    reference: String,
}

impl Guard<'_> {
    fn pointer(&self) -> Result<Option<Pointer>, AuthError> {
        let Some(secret) = self.backend.read(&self.reference)? else {
            return Ok(None);
        };
        if secret.expose().len() > CHUNK_CHARACTERS {
            return Err(AuthError::Storage);
        }
        let pointer: Pointer =
            serde_json::from_str(secret.expose()).map_err(|_| AuthError::Storage)?;
        if pointer.version != 1
            || pointer.generation.len() != 43
            || !pointer
                .generation
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            || !(1..=MAX_CHUNKS).contains(&pointer.chunks)
        {
            return Err(AuthError::Storage);
        }
        Ok(Some(pointer))
    }

    fn chunk_key(&self, pointer: &Pointer, index: usize) -> String {
        format!("{}_{}_{}", self.reference, pointer.generation, index)
    }

    fn delete_chunks(&self, pointer: &Pointer) -> Result<(), AuthError> {
        let mut result = Ok(());
        for index in 0..pointer.chunks {
            if self
                .backend
                .delete(&self.chunk_key(pointer, index))
                .is_err()
            {
                result = Err(AuthError::Storage);
            }
        }
        result
    }
}

impl SessionStoreGuard for Guard<'_> {
    fn load(&mut self) -> Result<Option<Session>, AuthError> {
        let Some(pointer) = self.pointer()? else {
            return Ok(None);
        };
        let mut encoded = zeroize::Zeroizing::new(String::new());
        for index in 0..pointer.chunks {
            let chunk = self
                .backend
                .read(&self.chunk_key(&pointer, index))?
                .ok_or(AuthError::Storage)?;
            if chunk.expose().is_empty()
                || chunk.expose().len() > CHUNK_CHARACTERS
                || !chunk.expose().is_ascii()
            {
                return Err(AuthError::Storage);
            }
            encoded.push_str(chunk.expose());
        }
        let bytes = zeroize::Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(encoded.as_bytes())
                .map_err(|_| AuthError::Storage)?,
        );
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(AuthError::Storage);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| AuthError::Storage)?;
        let session = Session::from_protected_storage(&Secret::new(text))?;
        if session.account().storage_key() != self.reference {
            return Err(AuthError::IdentityMismatch);
        }
        Ok(Some(session))
    }

    fn save(&mut self, session: &Session) -> Result<(), AuthError> {
        if session.account().storage_key() != self.reference {
            return Err(AuthError::IdentityMismatch);
        }
        let old = self.pointer()?;
        let secret = session.encode_for_protected_storage()?;
        if secret.expose().len() > MAX_DOCUMENT_BYTES {
            return Err(AuthError::Storage);
        }
        let encoded = zeroize::Zeroizing::new(URL_SAFE_NO_PAD.encode(secret.expose().as_bytes()));
        let chunks = encoded.len().div_ceil(CHUNK_CHARACTERS);
        if !(1..=MAX_CHUNKS).contains(&chunks) {
            return Err(AuthError::Storage);
        }
        let pointer = Pointer {
            version: 1,
            generation: random_secret()?.expose().to_owned(),
            chunks,
        };
        for (index, chunk) in encoded.as_bytes().chunks(CHUNK_CHARACTERS).enumerate() {
            let chunk = Secret::new(std::str::from_utf8(chunk).map_err(|_| AuthError::Storage)?);
            if self
                .backend
                .write(&self.chunk_key(&pointer, index), &chunk)
                .is_err()
            {
                let _ = self.delete_chunks(&pointer);
                return Err(AuthError::Storage);
            }
        }
        let record = Secret::new(serde_json::to_string(&pointer).map_err(|_| AuthError::Storage)?);
        if self.backend.write(&self.reference, &record).is_err() {
            let _ = self.delete_chunks(&pointer);
            return Err(AuthError::Storage);
        }
        // The new pointer is committed: never report a failed refresh merely
        // because deleting obsolete chunks failed and cause old-token replay.
        if let Some(old) = old {
            let _ = self.delete_chunks(&old);
        }
        Ok(())
    }

    fn clear(&mut self) -> Result<(), AuthError> {
        let old = self.pointer();
        // Delete the live pointer first so no future request can resume these
        // tokens, even if deletion of individual secret chunks fails.
        self.backend.delete(&self.reference)?;
        match old {
            Ok(Some(old)) => self.delete_chunks(&old),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn valid_reference(value: &str) -> bool {
    value.strip_prefix("chatgpt_").is_some_and(|suffix| {
        suffix.len() == 64 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}
