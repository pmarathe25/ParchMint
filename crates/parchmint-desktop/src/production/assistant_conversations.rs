//! Coalesced project-local chat persistence with one-time application-data migration.

use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use parchmint_ui_api::AssistantConversationState;
use sha2::{Digest, Sha256};

const MAX_BYTES: usize = 8 * 1024 * 1024;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

struct State {
    snapshot: Arc<AssistantConversationState>,
    generation: u64,
    persisted: u64,
    active: bool,
    failure: Option<String>,
}

struct Inner {
    path: PathBuf,
    directories: Vec<DirectoryGuard>,
    state: Mutex<State>,
    changed: Condvar,
}

/// Keep the directories alive and reject replacement before every publication.
/// The project lease is owned by the session; taking a second lease here is invalid.
struct DirectoryGuard {
    path: PathBuf,
    handle: fs::File,
}

impl DirectoryGuard {
    fn open(path: PathBuf) -> Result<Self, String> {
        let metadata = fs::symlink_metadata(&path).map_err(|_| history_path_error())?;
        if !metadata.is_dir() || unsafe_link(&metadata) {
            return Err(history_path_error());
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Directory access, without FILE_SHARE_DELETE: keep the directory
            // from being renamed/replaced while this store holds its handle.
            options.custom_flags(0x0200_0000).share_mode(0x0000_0003);
        }
        let handle = options.open(&path).map_err(|_| history_path_error())?;
        let guard = Self { path, handle };
        guard.verify()?;
        Ok(guard)
    }

    fn verify(&self) -> Result<(), String> {
        let current = fs::symlink_metadata(&self.path).map_err(|_| history_path_error())?;
        if !current.is_dir()
            || unsafe_link(&current)
            || fs::canonicalize(&self.path).map_err(|_| history_path_error())? != self.path
        {
            return Err(history_path_error());
        }
        let retained = self.handle.metadata().map_err(|_| history_path_error())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (current.dev(), current.ino()) != (retained.dev(), retained.ino()) {
                return Err(history_path_error());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if current.creation_time() != retained.creation_time() {
                return Err(history_path_error());
            }
        }
        Ok(())
    }
}

fn history_path_error() -> String {
    "Assistant history location changed or is unsafe; reopen the project.".into()
}

fn unsafe_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn verify_directories(directories: &[DirectoryGuard]) -> Result<(), String> {
    for directory in directories {
        directory.verify()?;
    }
    Ok(())
}

fn regular_file_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !unsafe_link(&metadata) => Ok(true),
        Ok(_) => Err(history_path_error()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(history_path_error()),
    }
}

/// A project lease owns one store. Queueing is nonblocking; a single worker
/// serializes and writes the newest snapshot in generation order.
#[derive(Clone)]
pub(super) struct ConversationStore(Arc<Inner>);

impl ConversationStore {
    pub(super) fn open(
        directory: &Path,
        project_id: &[u8],
        project_path: &Path,
    ) -> Result<Self, String> {
        let canonical = fs::canonicalize(project_path)
            .map_err(|_| "Could not identify the project for assistant history.".to_owned())?;
        let mut digest = Sha256::new();
        digest.update(project_id);
        digest.update([0]);
        hash_path(&mut digest, &canonical);
        let name = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let legacy = directory.join(format!("{name}.json"));
        let marker = directory.join(format!("{name}.migrated"));
        let mut directories = vec![DirectoryGuard::open(canonical.clone())?];
        let mut parent = canonical;
        for name in [".parchmint", "assistant"] {
            verify_directories(&directories)?;
            let child = parent.join(name);
            match fs::symlink_metadata(&child) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&child).map_err(|_| history_path_error())?;
                    sync_directory(&parent).map_err(|_| history_path_error())?;
                }
                Err(_) => return Err(history_path_error()),
            }
            directories.push(DirectoryGuard::open(child.clone())?);
            parent = child;
        }
        restrict_directory(&parent).map_err(|_| history_path_error())?;
        let path = parent.join("conversations.json");
        let local_exists = regular_file_exists(&path)?;
        let migrated = regular_file_exists(&marker)?;
        let legacy_exists = !migrated && regular_file_exists(&legacy)?;
        let source = if local_exists || !legacy_exists {
            &path
        } else {
            &legacy
        };
        let snapshot = match fs::File::open(source) {
            Ok(file) => {
                let bytes = read_history(file)?;
                let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
                    "Assistant history is invalid; the existing file was preserved.".to_owned()
                })?;
                let version = value.get("version").and_then(serde_json::Value::as_u64);
                if !matches!(version, Some(1..=3)) {
                    return Err("Assistant history uses an unsupported version; the existing file was preserved.".into());
                }
                let mut snapshot: AssistantConversationState =
                    serde_json::from_value(value.get("state").cloned().ok_or_else(|| {
                        "Assistant history is invalid; the existing file was preserved.".to_owned()
                    })?)
                    .map_err(|_| {
                        "Assistant history is invalid; the existing file was preserved.".to_owned()
                    })?;
                let version = version.expect("version checked");
                validate_snapshot(&snapshot, version)?;
                if version < 3 {
                    migrate_unified_conversations(&mut snapshot);
                }
                if !local_exists {
                    publish_bytes(&path, &directories, 0, &bytes)?;
                }
                snapshot
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && !local_exists
                    && !legacy_exists =>
            {
                AssistantConversationState::default()
            }
            Err(_) => return Err("Could not read assistant history.".into()),
        };
        if legacy_exists {
            // Publish locally before retiring automatic import. Preserve the
            // original JSON for manual recovery, but never import it twice.
            // A crash between publication and this marker retries retirement
            // on the next open, with the local copy taking precedence.
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            restrict_file(&mut options);
            let file = options.open(&marker).map_err(|_| {
                "Could not finish assistant history migration; the original was preserved."
                    .to_owned()
            })?;
            file.sync_all().and_then(|_| sync_directory(directory))
                .map_err(|_| "Could not durably finish assistant history migration; the original was preserved.".to_owned())?;
        }
        Ok(Self(Arc::new(Inner {
            path,
            directories,
            state: Mutex::new(State {
                snapshot: Arc::new(snapshot),
                generation: 0,
                persisted: 0,
                active: false,
                failure: None,
            }),
            changed: Condvar::new(),
        })))
    }

    pub(super) fn snapshot(&self) -> Result<AssistantConversationState, String> {
        let snapshot = self
            .0
            .state
            .lock()
            .map(|state| Arc::clone(&state.snapshot))
            .map_err(|_| "Assistant history is unavailable.".to_owned())?;
        Ok(snapshot.as_ref().clone())
    }

    pub(super) fn write_pending(&self) -> Result<bool, String> {
        let state = self
            .0
            .state
            .lock()
            .map_err(|_| "Assistant history is unavailable.".to_owned())?;
        if state.active {
            Ok(true)
        } else if let Some(error) = &state.failure {
            Err(error.clone())
        } else if state.persisted != state.generation {
            Err("Assistant history could not be saved.".into())
        } else {
            Ok(false)
        }
    }

    pub(super) fn queue(&self, snapshot: AssistantConversationState) -> Result<(), String> {
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| "Assistant history is unavailable.".to_owned())?;
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| "Assistant history is unavailable.".to_owned())?;
        state.snapshot = Arc::new(snapshot);
        state.failure = None;
        if !state.active {
            state.active = true;
            let inner = self.0.clone();
            std::thread::Builder::new()
                .name("parchmint-assistant-history".into())
                .spawn(move || {
                    let recovery = inner.clone();
                    if std::panic::catch_unwind(|| write_pending(inner)).is_err()
                        && let Ok(mut state) = recovery.state.lock()
                    {
                        state.failure =
                            Some("Assistant history worker stopped unexpectedly.".into());
                        state.active = false;
                        recovery.changed.notify_all();
                    }
                })
                .map_err(|_| {
                    state.active = false;
                    "Could not start the assistant history worker.".to_owned()
                })?;
        }
        Ok(())
    }

    /// Waits on a worker, never from the UI thread. A failed save leaves the
    /// prior file untouched and prevents a paid request or successful close.
    pub(super) fn flush(&self) -> Result<(), String> {
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| "Assistant history is unavailable.".to_owned())?;
        while state.active {
            state = self
                .0
                .changed
                .wait(state)
                .map_err(|_| "Assistant history is unavailable.".to_owned())?;
        }
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        if state.persisted != state.generation {
            return Err("Assistant history could not be saved.".into());
        }
        Ok(())
    }
}

fn read_history(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read assistant history.".to_owned())?;
    if bytes.len() > MAX_BYTES {
        return Err(
            "Assistant history is too large to open; the existing file was preserved.".into(),
        );
    }
    Ok(bytes)
}

fn validate_snapshot(snapshot: &AssistantConversationState, version: u64) -> Result<(), String> {
    let invalid = || {
        "Assistant history has invalid conversations; the existing file was preserved.".to_owned()
    };
    let mut modes = std::collections::BTreeSet::new();
    let mut active_modes = std::collections::BTreeSet::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut imports = std::collections::BTreeSet::new();
    let mut active_count = 0;
    for thread in &snapshot.threads {
        let mode = match thread.mode {
            parchmint_assistant_api::AssistantMode::Ask => 0,
            parchmint_assistant_api::AssistantMode::Check => 1,
            parchmint_assistant_api::AssistantMode::Research => 2,
        };
        if version == 1 {
            if !modes.insert(mode) {
                return Err(invalid());
            }
            continue;
        }
        modes.insert(mode);
        active_count += usize::from(thread.active);
        if thread.id.is_empty()
            || thread.id.len() > 128
            || thread.title.trim().is_empty()
            || thread.title.chars().count() > 80
            || !ids.insert(&thread.id)
            || (version == 2 && thread.active && !active_modes.insert(mode))
            || (version == 2 && mode != 2 && thread.research_import.is_some())
            || (version == 3 && thread.interrupted_modes.len() != thread.interrupted_prompts.len())
            || (version == 3 && thread.turns.iter().any(|turn| turn.mode.is_none()))
            || thread
                .research_import
                .as_ref()
                .is_some_and(|draft| !imports.insert(draft.nonce))
        {
            return Err(invalid());
        }
    }
    if version != 1
        && (snapshot.research_import.is_some()
            || (version == 2 && modes != active_modes)
            || (version == 3 && active_count != usize::from(!snapshot.threads.is_empty())))
    {
        return Err(invalid());
    }
    Ok(())
}

fn migrate_unified_conversations(snapshot: &mut AssistantConversationState) {
    let rank = |mode| match mode {
        parchmint_assistant_api::AssistantMode::Ask => 0,
        parchmint_assistant_api::AssistantMode::Check => 1,
        parchmint_assistant_api::AssistantMode::Research => 2,
    };
    let selected = snapshot
        .threads
        .iter()
        .enumerate()
        .filter(|(_, thread)| thread.active)
        .min_by_key(|(_, thread)| rank(thread.mode))
        .or_else(|| {
            snapshot
                .threads
                .iter()
                .enumerate()
                .min_by_key(|(_, thread)| rank(thread.mode))
        })
        .map(|(index, _)| index);
    for (index, thread) in snapshot.threads.iter_mut().enumerate() {
        thread.active = Some(index) == selected;
        for turn in &mut thread.turns {
            turn.mode = Some(thread.mode);
        }
        thread.interrupted_modes = vec![thread.mode; thread.interrupted_prompts.len()];
    }
}

#[cfg(windows)]
fn hash_path(digest: &mut Sha256, path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    for unit in path.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
}

#[cfg(unix)]
fn hash_path(digest: &mut Sha256, path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    digest.update(path.as_os_str().as_bytes());
}

fn write_pending(inner: Arc<Inner>) {
    loop {
        let (generation, snapshot) = match inner.state.lock() {
            Ok(state) => (state.generation, Arc::clone(&state.snapshot)),
            Err(_) => return,
        };
        let result = write_snapshot(&inner.path, &inner.directories, generation, &snapshot);
        let Ok(mut state) = inner.state.lock() else {
            return;
        };
        match result {
            Ok(()) => state.persisted = generation,
            Err(error) => {
                // A newer, smaller snapshot may have arrived while this one
                // was being written. Give that generation its own attempt.
                if state.generation != generation {
                    continue;
                }
                state.failure = Some(error);
                state.active = false;
                inner.changed.notify_all();
                return;
            }
        }
        if state.generation == generation {
            state.active = false;
            inner.changed.notify_all();
            return;
        }
    }
}

fn write_snapshot(
    path: &Path,
    directories: &[DirectoryGuard],
    generation: u64,
    snapshot: &AssistantConversationState,
) -> Result<(), String> {
    let fail = || "Could not durably save assistant history.".to_owned();
    validate_snapshot(snapshot, 3)?;
    // Serialize directly into the versioned envelope, without materializing a
    // second tree of every conversation string as serde_json::Value.
    let mut bytes = br#"{"version":3,"state":"#.to_vec();
    serde_json::to_writer(&mut bytes, snapshot).map_err(|_| fail())?;
    bytes.push(b'}');
    if bytes.len() > MAX_BYTES {
        return Err(
            "Assistant history exceeds the local size limit; the previous copy was preserved."
                .into(),
        );
    }
    publish_bytes(path, directories, generation, &bytes)
}

fn publish_bytes(
    path: &Path,
    directories: &[DirectoryGuard],
    generation: u64,
    bytes: &[u8],
) -> Result<(), String> {
    let fail = || "Could not durably save assistant history.".to_owned();
    let parent = path.parent().ok_or_else(fail)?;
    verify_directories(directories)?;
    let before = history_file_stamp(path)?;
    let temporary = parent.join(format!(
        ".assistant-history-{}-{generation}-{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        restrict_file(&mut options);
        let mut file = options.open(&temporary).map_err(|_| fail())?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| fail())?;
        drop(file);
        verify_directories(directories)?;
        if history_file_stamp(path)? != before || !regular_file_exists(&temporary)? {
            return Err(history_path_error());
        }
        fs::rename(&temporary, path).map_err(|_| fail())?;
        sync_directory(parent).map_err(|_| fail())
    })();
    if result.is_err() && verify_directories(directories).is_ok() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[derive(PartialEq, Eq)]
struct HistoryFileStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    node: (u64, u64),
}

fn history_file_stamp(path: &Path) -> Result<Option<HistoryFileStamp>, String> {
    if !regular_file_exists(path)? {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| history_path_error())?;
    if !metadata.is_file() || unsafe_link(&metadata) {
        return Err(history_path_error());
    }
    Ok(Some(HistoryFileStamp {
        length: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        #[cfg(unix)]
        node: {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        },
    }))
}

#[cfg(unix)]
fn restrict_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn restrict_directory(path: &Path) -> std::io::Result<()> {
    fs::metadata(path).map(|_| ())
}

#[cfg(unix)]
fn restrict_file(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
}

#[cfg(not(unix))]
fn restrict_file(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    fs::metadata(path).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parchmint_assistant_api::AssistantMode;
    use parchmint_ui_api::AssistantSavedThread;

    fn cleanup(root: &Path) {
        assert!(root.starts_with(std::env::temp_dir()));
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("parchmint-assistant-")
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn migration_fixture(label: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "parchmint-assistant-{label}-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let data = root.join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        let mut digest = Sha256::new();
        digest.update(b"project");
        digest.update([0]);
        hash_path(&mut digest, &fs::canonicalize(&project).unwrap());
        let name = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let legacy = data.join(format!("{name}.json"));
        (root, project, data, legacy)
    }

    #[test]
    fn queued_snapshots_remain_immutable_and_direct_envelope_round_trips() {
        let (root, project, data, _) = migration_fixture("shared-snapshot");
        let store = ConversationStore::open(&data, b"project", &project).unwrap();
        let first = AssistantConversationState::default();
        store.queue(first.clone()).unwrap();
        store.flush().unwrap();
        let held = Arc::clone(&store.0.state.lock().unwrap().snapshot);
        let mut second = first.clone();
        second.threads.push(AssistantSavedThread {
            mode: AssistantMode::Ask,
            id: "retained".into(),
            title: "Retained draft".into(),
            auto_title: false,
            active: true,
            research_import: None,
            draft: "Newest draft with quotes \" and a newline\n".into(),
            prompt_history: Vec::new(),
            turns: Vec::new(),
            note_proposal: None,
            interrupted_prompts: Vec::new(),
            interrupted_modes: Vec::new(),
            pinned_context: Vec::new(),
            excluded_context: Vec::new(),
            context_scope: None,
            selection_only: false,
        });
        store.queue(second.clone()).unwrap();
        store.flush().unwrap();
        assert_eq!(held.as_ref(), &first);
        assert!(!Arc::ptr_eq(&held, &store.0.state.lock().unwrap().snapshot));
        let bytes = fs::read(&store.0.path).unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["version"], 3);
        assert_eq!(
            serde_json::from_value::<AssistantConversationState>(envelope["state"].clone())
                .unwrap(),
            second
        );
        assert_eq!(
            ConversationStore::open(&data, b"project", &project)
                .unwrap()
                .snapshot()
                .unwrap(),
            second
        );
        drop(store);
        cleanup(&root);
    }

    #[test]
    fn migrates_legacy_once_and_does_not_resurrect_deleted_conversations() {
        for version in [1, 2] {
            let (root, project, data, legacy) = migration_fixture("once");
            let old = serde_json::to_vec(&serde_json::json!({"version":version,"state":{"threads":[{
                "mode":"Ask","id":"old","title":"Old","active":true,"draft":"preserved draft","turns":[],"note_proposal":null,"interrupted_prompts":[]
            }]}})).unwrap();
            fs::write(&legacy, &old).unwrap();
            let store = ConversationStore::open(&data, b"project", &project).unwrap();
            assert_eq!(
                store.snapshot().unwrap().threads[0].draft,
                "preserved draft"
            );
            assert_eq!(fs::read(&store.0.path).unwrap(), old);
            assert_eq!(fs::read(&legacy).unwrap(), old);
            assert!(legacy.with_extension("migrated").is_file());
            store.queue(AssistantConversationState::default()).unwrap();
            store.flush().unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&fs::read(&store.0.path).unwrap())
                    .unwrap()["version"],
                3
            );
            let path = store.0.path.clone();
            drop(store);
            let reopened = ConversationStore::open(&data, b"project", &project).unwrap();
            assert!(reopened.snapshot().unwrap().threads.is_empty());
            drop(reopened);
            fs::remove_file(path).unwrap();
            let reopened = ConversationStore::open(&data, b"project", &project).unwrap();
            assert!(reopened.snapshot().unwrap().threads.is_empty());
            drop(reopened);
            assert_eq!(fs::read(legacy).unwrap(), old);
            cleanup(&root);
        }
    }

    #[test]
    fn invalid_legacy_history_is_preserved_without_a_migration_marker() {
        let (root, project, data, legacy) = migration_fixture("invalid-migration");
        fs::write(&legacy, b"invalid legacy history").unwrap();
        assert!(ConversationStore::open(&data, b"project", &project).is_err());
        assert_eq!(fs::read(&legacy).unwrap(), b"invalid legacy history");
        assert!(!legacy.with_extension("migrated").exists());
        assert!(
            !project
                .join(".parchmint/assistant/conversations.json")
                .exists()
        );
        cleanup(&root);
    }

    #[test]
    fn local_history_wins_when_migration_was_interrupted_before_retirement() {
        let (root, project, data, legacy) = migration_fixture("interrupted-migration");
        let store = ConversationStore::open(&data, b"project", &project).unwrap();
        store.queue(AssistantConversationState::default()).unwrap();
        store.flush().unwrap();
        drop(store);
        fs::write(&legacy, b"obsolete or invalid older history").unwrap();
        let reopened = ConversationStore::open(&data, b"project", &project).unwrap();
        assert!(reopened.snapshot().unwrap().threads.is_empty());
        assert!(legacy.with_extension("migrated").exists());
        drop(reopened);
        cleanup(&root);
    }

    #[test]
    fn invalid_project_history_does_not_fall_back_to_legacy() {
        let (root, project, data, legacy) = migration_fixture("invalid-local");
        let store = ConversationStore::open(&data, b"project", &project).unwrap();
        let path = store.0.path.clone();
        drop(store);
        fs::write(&path, b"preserve invalid local history").unwrap();
        fs::write(&legacy, b"{\"version\":2,\"state\":{\"threads\":[]}}").unwrap();
        assert!(ConversationStore::open(&data, b"project", &project).is_err());
        assert_eq!(fs::read(path).unwrap(), b"preserve invalid local history");
        assert!(!legacy.with_extension("migrated").exists());
        cleanup(&root);
    }

    #[test]
    fn version_two_migration_preserves_workflows_and_selects_one_active_conversation() {
        let result = serde_json::json!({
            "response": {"text":"Answer", "project_citations":[], "unverified_project_citations":[], "web_citations":[], "tool_calls":[], "usage":null},
            "context":[], "context_truncated":false,
            "estimated_cost_micros":null,"estimated_period_total_micros":null,
            "usage_warning":null,"web_retrieved_at_unix_seconds":null,
            "provider_binding":"provider","notes_derived":false
        });
        let threads: Vec<_> = ["Research", "Check", "Ask"]
            .into_iter()
            .map(|mode| {
                serde_json::json!({
                    "mode":mode,"id":mode,"title":mode,"active":true,"draft":mode,
                    "turns":[{"question":"question","result":result}],
                    "note_proposal":null,"interrupted_prompts":["pending"]
                })
            })
            .collect();
        let mut snapshot: AssistantConversationState =
            serde_json::from_value(serde_json::json!({"threads":threads})).unwrap();
        validate_snapshot(&snapshot, 2).unwrap();
        assert!(validate_snapshot(&snapshot, 3).is_err());
        migrate_unified_conversations(&mut snapshot);
        validate_snapshot(&snapshot, 3).unwrap();
        assert_eq!(snapshot.threads.len(), 3);
        assert_eq!(
            snapshot
                .threads
                .iter()
                .filter(|thread| thread.active)
                .count(),
            1
        );
        assert_eq!(
            snapshot
                .threads
                .iter()
                .find(|thread| thread.active)
                .unwrap()
                .mode,
            AssistantMode::Ask
        );
        for thread in &snapshot.threads {
            assert_eq!(thread.turns[0].mode, Some(thread.mode));
            assert_eq!(thread.interrupted_modes, [thread.mode]);
            assert_eq!(thread.id, thread.draft);
        }
    }

    #[test]
    fn retains_directory_identity_for_root_and_both_metadata_components() {
        for component in ["", ".parchmint", ".parchmint/assistant"] {
            let (root, project, data, _) = migration_fixture("directory-identity");
            let store = ConversationStore::open(&data, b"project", &project).unwrap();
            let source = if component.is_empty() {
                project.clone()
            } else {
                project.join(component)
            };
            let moved = root.join("moved");
            #[cfg(unix)]
            {
                fs::rename(&source, &moved).unwrap();
                fs::create_dir(&source).unwrap();
                store.queue(AssistantConversationState::default()).unwrap();
                assert!(store.flush().is_err());
                assert!(fs::read_dir(&source).unwrap().next().is_none());
            }
            #[cfg(windows)]
            {
                assert!(fs::rename(&source, &moved).is_err());
                store.queue(AssistantConversationState::default()).unwrap();
                store.flush().unwrap();
            }
            drop(store);
            cleanup(&root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_history_directories_and_files() {
        use std::os::unix::fs::symlink;
        for target in [
            ".parchmint",
            ".parchmint/assistant",
            ".parchmint/assistant/conversations.json",
        ] {
            let (root, project, data, _) = migration_fixture("symlink");
            let outside = root.join("outside");
            let destination = project.join(target);
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            if target.ends_with(".json") {
                fs::write(&outside, b"do not touch").unwrap();
            } else {
                fs::create_dir(&outside).unwrap();
            }
            symlink(&outside, &destination).unwrap();
            assert!(ConversationStore::open(&data, b"project", &project).is_err());
            fs::remove_file(&destination).unwrap();
            cleanup(&root);
        }
    }

    #[test]
    fn coalesced_drafts_survive_reopen_and_follow_project_copies() {
        let root = std::env::temp_dir().join(format!(
            "parchmint-assistant-history-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let copy = root.join("copy");
        let data = root.join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&copy).unwrap();
        let store = ConversationStore::open(&data, b"same-project-id", &project).unwrap();
        for index in 0..20 {
            store
                .queue(AssistantConversationState {
                    threads: vec![AssistantSavedThread {
                        mode: AssistantMode::Ask,
                        id: "test-ask".into(),
                        title: "Test".into(),
                        auto_title: false,
                        active: true,
                        research_import: None,
                        draft: format!("draft {index}"),
                        prompt_history: Vec::new(),
                        turns: Vec::new(),
                        note_proposal: None,
                        interrupted_prompts: Vec::new(),
                        interrupted_modes: Vec::new(),
                        pinned_context: Vec::new(),
                        excluded_context: Vec::new(),
                        context_scope: None,
                        selection_only: false,
                    }],
                    ..Default::default()
                })
                .unwrap();
        }
        store.flush().unwrap();
        let path = store.0.path.clone();
        drop(store);
        let reopened = ConversationStore::open(&data, b"same-project-id", &project).unwrap();
        assert_eq!(reopened.snapshot().unwrap().threads[0].draft, "draft 19");
        let copied_directory = copy.join(".parchmint/assistant");
        fs::create_dir_all(&copied_directory).unwrap();
        fs::copy(&path, copied_directory.join("conversations.json")).unwrap();
        assert_eq!(
            ConversationStore::open(&data, b"same-project-id", &copy)
                .unwrap()
                .snapshot()
                .unwrap()
                .threads[0]
                .draft,
            "draft 19"
        );
        drop(reopened);
        fs::write(&path, b"invalid history").unwrap();
        assert!(ConversationStore::open(&data, b"same-project-id", &project).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"invalid history");
        cleanup(&root);
    }

    #[test]
    fn older_saved_threads_default_to_automatic_context() {
        let state: AssistantConversationState = serde_json::from_value(serde_json::json!({
            "threads": [{
                "mode": "Ask",
                "draft": "question",
                "turns": [],
                "note_proposal": null,
                "interrupted_prompts": []
            }]
        }))
        .unwrap();
        assert!(state.threads[0].pinned_context.is_empty());
        assert!(state.threads[0].excluded_context.is_empty());
        assert!(state.threads[0].context_scope.is_none());
        assert!(!state.threads[0].selection_only);
        assert!(state.threads[0].id.is_empty());
        assert!(validate_snapshot(&state, 1).is_ok());
        assert!(validate_snapshot(&state, 3).is_err());
    }

    #[test]
    fn reads_version_one_history_and_preserves_invalid_version_two() {
        let root = std::env::temp_dir().join(format!(
            "parchmint-assistant-migration-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let data = root.join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        let store = ConversationStore::open(&data, b"project", &project).unwrap();
        let path = store.0.path.clone();
        drop(store);
        let old = serde_json::json!({"version":1,"state":{"threads":[{
            "mode":"Ask","draft":"old draft","turns":[],"note_proposal":null,"interrupted_prompts":[]
        }]}});
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let reopened = ConversationStore::open(&data, b"project", &project).unwrap();
        assert_eq!(reopened.snapshot().unwrap().threads[0].draft, "old draft");
        drop(reopened);
        let invalid = serde_json::json!({"version":2,"state":{"threads":[{
            "mode":"Ask","id":"same","title":"A","active":true,"draft":"first","turns":[],"note_proposal":null,"interrupted_prompts":[]
        },{
            "mode":"Ask","id":"same","title":"B","active":false,"draft":"second","turns":[],"note_proposal":null,"interrupted_prompts":[]
        }]}});
        let bytes = serde_json::to_vec(&invalid).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(ConversationStore::open(&data, b"project", &project).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        cleanup(&root);
    }

    #[test]
    fn older_saved_results_load_without_original_provenance_fields() {
        let result: parchmint_ui_api::AssistantWorkflowResult = serde_json::from_value(serde_json::json!({
            "response": {"text":"Answer", "project_citations":[], "unverified_project_citations":[], "web_citations":[], "tool_calls":[], "usage":null},
            "context":[{"source_id":"S1", "document_id":"doc", "document_revision":1, "section":"Lore", "title":"Lore", "anchor":null, "text":"passage"}],
            "context_truncated":false,
            "estimated_cost_micros":null,
            "estimated_period_total_micros":null,
            "usage_warning":null,
            "web_retrieved_at_unix_seconds":null,
            "provider_binding":"provider",
            "notes_derived":false
        })).unwrap();
        assert!(result.context_warnings.is_empty());
        assert!(result.context[0].original.is_none());
        assert!(result.check_report.is_none());
        assert!(!result.check_report_invalid);
    }

    #[test]
    fn oversized_history_preserves_previous_copy_and_can_be_retried() {
        let root = std::env::temp_dir().join(format!(
            "parchmint-assistant-history-limit-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let data = root.join("data");
        fs::create_dir_all(&project).unwrap();
        let store = ConversationStore::open(&data, b"project", &project).unwrap();
        let saved = |draft: String| AssistantConversationState {
            threads: vec![AssistantSavedThread {
                mode: AssistantMode::Ask,
                id: "test-ask".into(),
                title: "Test".into(),
                auto_title: false,
                active: true,
                research_import: None,
                draft,
                prompt_history: Vec::new(),
                turns: Vec::new(),
                note_proposal: None,
                interrupted_prompts: Vec::new(),
                interrupted_modes: Vec::new(),
                pinned_context: Vec::new(),
                excluded_context: Vec::new(),
                context_scope: None,
                selection_only: false,
            }],
            ..Default::default()
        };
        store.queue(saved("safe draft".into())).unwrap();
        store.flush().unwrap();
        let original = fs::read(&store.0.path).unwrap();
        store.queue(saved("x".repeat(MAX_BYTES))).unwrap();
        assert!(store.flush().is_err());
        assert!(store.write_pending().is_err());
        assert_eq!(fs::read(&store.0.path).unwrap(), original);
        store.queue(saved("recovered draft".into())).unwrap();
        store.flush().unwrap();
        assert_eq!(store.write_pending(), Ok(false));
        assert_eq!(
            ConversationStore::open(&data, b"project", &project)
                .unwrap()
                .snapshot()
                .unwrap()
                .threads[0]
                .draft,
            "recovered draft"
        );
        drop(store);
        cleanup(&root);
    }

    #[test]
    fn oversized_history_is_read_only_up_to_the_limit_and_preserved() {
        struct CountingReader(usize);
        impl Read for CountingReader {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.0 += output.len();
                output.fill(b'x');
                Ok(output.len())
            }
        }
        let mut reader = CountingReader(0);
        assert!(read_history(&mut reader).unwrap_err().contains("too large"));
        assert_eq!(reader.0, MAX_BYTES + 1);

        let root = std::env::temp_dir().join(format!(
            "parchmint-assistant-oversized-load-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let data = root.join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        let store = ConversationStore::open(&data, b"project", &project).unwrap();
        let path = store.0.path.clone();
        drop(store);
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"preserve").unwrap();
        file.set_len(MAX_BYTES as u64 + 1).unwrap();
        drop(file);
        assert!(
            ConversationStore::open(&data, b"project", &project)
                .err()
                .unwrap()
                .contains("too large")
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES as u64 + 1);
        let mut prefix = [0; 8];
        fs::File::open(&path)
            .unwrap()
            .read_exact(&mut prefix)
            .unwrap();
        assert_eq!(&prefix, b"preserve");
        cleanup(&root);
    }
}
