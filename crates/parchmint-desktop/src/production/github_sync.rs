//! Session-owned GitHub backup and conflict review.

#[cfg(test)]
#[path = "github_sync_tests.rs"]
mod tests;

use super::{
    composition::SharedServices,
    dependencies::*,
    github_api,
    github_review::{ReviewFile, checkpoint_label, read_json, write_json},
    project_session::{ControlledSearch, history_root_id, project_id},
};
use parchmint_history_api::{
    CheckpointCategory, CheckpointId, CheckpointInput, CheckpointIntentHash, RestorePlan,
};
use parchmint_history_git2::{HistoryRelation, HistoryRemote, RemoteHistory};
use parchmint_platform_api::CredentialStore;
use parchmint_project_format::{CanonicalInputSet, ProjectMergePlan};
use parchmint_project_fs::{ProjectRootCapability, UntrustedProjectPath};
use parchmint_project_repository::{AtomicWritePlan, AtomicWriter};
use parchmint_ui_api::{
    GitHubChoice, GitHubRepository, GitHubRepositoryId, GitHubReview, GitHubSyncStatus,
    ProjectGitHubSyncPort,
};
use serde::{Deserialize, Serialize};
use std::sync::{Weak, mpsc};

const FORMAT_PATH: &str = ".parchmint/format-version";
const REOPEN_AFTER_ADOPTION: &str =
    "Close and reopen the project to finish applying the synced checkpoint.";

#[derive(Serialize, Deserialize)]
struct Binding {
    repository: u64,
    #[serde(default)]
    full_name: Option<String>,
}

impl From<GitHubRepository> for Binding {
    fn from(repository: GitHubRepository) -> Self {
        Self {
            repository: repository.id.0,
            full_name: Some(repository.full_name),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Adoption {
    expected: Option<[u8; 16]>,
    target: [u8; 16],
}

impl Adoption {
    fn new(expected: Option<CheckpointId>, target: CheckpointId) -> Self {
        Self {
            expected: expected.map(|value| *value.as_bytes()),
            target: *target.as_bytes(),
        }
    }

    fn expected(&self) -> Option<CheckpointId> {
        self.expected.map(CheckpointId::from_bytes)
    }

    fn target(&self) -> CheckpointId {
        CheckpointId::from_bytes(self.target)
    }
}

fn local_record_path(app_data: &Path, path: &Path, project: ProjectId, extension: &str) -> PathBuf {
    let mut key = Sha256::new();
    key.update(project.as_bytes());
    key.update(path.as_os_str().as_encoded_bytes());
    let digest = key.finalize();
    let key = parchmint_domain::encode_stable_id(digest[..16].try_into().expect("fixed length"));
    app_data.join(format!("{key}.{extension}.json"))
}

/// A downloaded main copy is bound only after it reaches its final location.
pub(super) fn bind_downloaded_project(
    app_data: &Path,
    path: &Path,
    repository: GitHubRepository,
) -> Result<(), String> {
    let (root, _lease) = NativeProjectFileSystem::new()
        .acquire(UntrustedProjectPath::new(path))
        .map_err(stringify)?;
    let key = project_id(&root, &BTreeMap::new());
    let path = local_record_path(
        app_data,
        root.checked_path().map_err(stringify)?,
        key,
        "binding",
    );
    write_json(&path, &Binding::from(repository))
}

/// Human-readable, pseudonymous label scoped to one application-data profile.
pub(super) fn device_alias(app_data: &Path) -> Option<Arc<str>> {
    let path = app_data.join("device.json");
    if let Some(alias) = read_json::<String>(&path).ok()? {
        return Some(alias.into());
    }
    fs::create_dir_all(app_data).ok()?;
    let temporary = tempfile::NamedTempFile::new_in(app_data).ok()?;
    let digest = Sha256::digest(temporary.path().as_os_str().as_encoded_bytes());
    let key = u32::from_be_bytes(digest[..4].try_into().expect("fixed length"));
    let alias = format!("Device {key:08x}");
    serde_json::to_writer(temporary.as_file(), &alias).ok()?;
    temporary.as_file().sync_all().ok()?;
    match temporary.persist_noclobber(&path) {
        Ok(_) => Some(alias.into()),
        Err(_) => read_json::<String>(&path).ok()?.map(Arc::from),
    }
}

/// Finish an interrupted file/ref change before decoding the next
/// application session. Native filesystem open has already reconciled any
/// incomplete file replacement. Ref and file application are repeatable.
pub(super) fn recover_adoption(
    root: &ProjectRootCapability,
    history: &Git2HistoryStore,
    app_data: &Path,
    project: ProjectId,
) -> Result<(), String> {
    let path = root.checked_path().map_err(stringify)?;
    let intent_path = local_record_path(app_data, path, project, "adoption");
    let Some(intent): Option<Adoption> = read_json(&intent_path)? else {
        return Ok(());
    };
    history
        .initialize(HistoryRoot::new(history_root_id(project)))
        .map_err(stringify)?;
    if history
        .adopted_locally(intent.target())
        .map_err(stringify)?
    {
        return remove_file(&intent_path);
    }
    let plan = history.sync_snapshot(intent.target()).map_err(stringify)?;
    write_adoption(root, history, &intent, &plan)?;
    remove_file(&intent_path)
}

struct State {
    binding: Option<Binding>,
    worker: Option<mpsc::Sender<()>>,
    status: GitHubSyncStatus,
    confirmed_save: Option<parchmint_save::SaveGeneration>,
    observed: Option<CheckpointId>,
    review: Option<ReviewFile>,
    incoming: Option<PreparedAdoption>,
    /// Remote polling continues on idle time. Local saves can request
    /// immediate publication through the next observed checkpoint.
    last_attempt: Option<std::time::Instant>,
}

struct PreparedAdoption {
    generation: (u64, u64),
    expected: Option<CheckpointId>,
    target: CheckpointId,
    has_recovery_branches: bool,
}

pub(super) struct GitHubSync {
    weak_self: Weak<Self>,
    root: ProjectRootCapability,
    history: Git2HistoryStore,
    persistence: Arc<ProjectPersistenceCoordinator>,
    save: Arc<ProjectSaveCoordinator>,
    credentials: Arc<dyn CredentialStore>,
    binding_path: PathBuf,
    adoption_path: PathBuf,
    review_path: PathBuf,
    search: Arc<ControlledSearch>,
    #[cfg(feature = "interaction-harness")]
    controls: super::ProductionControls,
    adopted_generation: AtomicU64,
    state: Mutex<State>,
    operation: Mutex<()>,
}

impl GitHubSync {
    pub(super) fn new(
        root: ProjectRootCapability,
        persistence: Arc<ProjectPersistenceCoordinator>,
        save: Arc<ProjectSaveCoordinator>,
        credentials: Arc<dyn CredentialStore>,
        project: ProjectId,
        search: Arc<ControlledSearch>,
        shared: &SharedServices,
    ) -> Result<Arc<Self>, String> {
        let path = root.checked_path().map_err(stringify)?;
        let app_data = &shared.github_sync_data;
        let binding_path = local_record_path(app_data, path, project, "binding");
        let review_path = local_record_path(app_data, path, project, "review");
        let adoption_path = local_record_path(app_data, path, project, "adoption");
        let binding = read_json::<Binding>(&binding_path);
        let repository = binding
            .as_ref()
            .ok()
            .and_then(|binding| binding.as_ref().map(|binding| binding.repository));
        let review = read_intended_review(&review_path, repository);
        let status = match (&binding, &review) {
            (Err(error), _) | (_, Err(error)) => GitHubSyncStatus::Paused(error.clone()),
            (_, Ok(Some(review))) => GitHubSyncStatus::ReviewRequired {
                both_drafts_backed_up: review.both_backed_up,
            },
            _ if repository.is_some() => GitHubSyncStatus::SavedOnDevice,
            _ => GitHubSyncStatus::Disconnected,
        };
        let sync = Arc::new_cyclic(|weak_self| Self {
            weak_self: weak_self.clone(),
            history: Git2HistoryStore::new(root.clone())
                .with_device_alias(shared.github_device_alias.clone()),
            root,
            persistence,
            save,
            credentials,
            binding_path,
            adoption_path,
            review_path,
            search,
            #[cfg(feature = "interaction-harness")]
            controls: shared.controls.clone(),
            adopted_generation: AtomicU64::new(0),
            state: Mutex::new(State {
                binding: binding.unwrap_or_default(),
                worker: None,
                status,
                confirmed_save: None,
                observed: None,
                review: review.unwrap_or_default(),
                incoming: None,
                last_attempt: None,
            }),
            operation: Mutex::new(()),
        });
        if repository.is_some() {
            sync.state.lock().map_err(|_| unavailable())?.worker = sync.start_worker()?;
        }
        Ok(sync)
    }

    fn start_worker(&self) -> Result<Option<mpsc::Sender<()>>, String> {
        #[cfg(feature = "interaction-harness")]
        if self.controls.uses_manual_github_probes() {
            return Ok(None);
        }
        let weak = self.weak_self.clone();
        let (worker, stop) = mpsc::channel();
        thread::Builder::new()
            .name("parchmint-github-sync".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stop.recv_timeout(std::time::Duration::from_secs(2))
                {
                    let Some(sync) = weak.upgrade() else {
                        break;
                    };
                    sync.poll();
                }
            })
            .map_err(stringify)?;
        Ok(Some(worker))
    }

    fn poll(&self) {
        let Ok(_operation) = self.operation.try_lock() else {
            return;
        };
        let (repository, observed, due) = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            let Some(binding) = &state.binding else {
                return;
            };
            if matches!(state.status, GitHubSyncStatus::RecoveryRequired(_)) {
                return;
            }
            let due = state
                .last_attempt
                .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(60));
            (binding.repository, state.observed, due)
        };
        if !self.save_settled() {
            return;
        }
        let saved_generation = self.save.saved_generation();
        let Ok(tip) = self.history.tip() else {
            return;
        };
        if !due && observed == tip {
            if saved_generation == self.save.saved_generation()
                && let Ok(mut state) = self.state.lock()
                && state.status == GitHubSyncStatus::Synced
            {
                // A save that reused the already confirmed checkpoint can
                // advance its acknowledgement without another transfer.
                state.confirmed_save = saved_generation;
            }
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            state.observed = tip;
            state.last_attempt = Some(std::time::Instant::now());
            state.status = GitHubSyncStatus::Syncing;
        }
        // The worker may publish acknowledged saves and back up drafts.
        // Adopting live editor state needs the UI's input interlock.
        if let Err(error) = self.run_sync(repository, false, None) {
            self.pause(error);
        }
    }

    fn save_settled(&self) -> bool {
        let save = self.save.status();
        save.active.is_none()
            && save.queued_requests == 0
            && save.state != parchmint_save::SaveState::Error
    }

    fn set_status(&self, status: GitHubSyncStatus) {
        if let Ok(mut state) = self.state.lock() {
            state.status = status;
        }
    }

    fn pause(&self, error: String) {
        if let Ok(mut state) = self.state.lock() {
            if matches!(state.status, GitHubSyncStatus::RecoveryRequired(_)) {
                return;
            }
            state.status =
                state
                    .review
                    .as_ref()
                    .map_or(GitHubSyncStatus::Paused(error), |review| {
                        GitHubSyncStatus::ReviewRequired {
                            both_drafts_backed_up: review.both_backed_up,
                        }
                    });
        }
    }

    fn verified_remote(&self, repository: u64) -> Result<HistoryRemote, String> {
        let (metadata, remote) = self.verified_repository(repository)?;
        let name_changed = self
            .state
            .lock()
            .map_err(|_| unavailable())?
            .binding
            .as_ref()
            .is_some_and(|binding| {
                binding.repository == repository
                    && binding.full_name.as_ref() != Some(&metadata.full_name)
            });
        if name_changed {
            let binding = Binding::from(metadata);
            write_json(&self.binding_path, &binding)?;
            self.state.lock().map_err(|_| unavailable())?.binding = Some(binding);
        }
        Ok(remote)
    }

    fn verified_repository(
        &self,
        repository: u64,
    ) -> Result<(GitHubRepository, HistoryRemote), String> {
        #[cfg(feature = "interaction-harness")]
        if let Some(metadata) = self.controls.github_repository() {
            let remote = self
                .controls
                .github_remote(repository)
                .ok_or("The test repository is offline.")?;
            return Ok((metadata, remote));
        }
        let (metadata, remote) =
            github_api::verified_remote(self.credentials.as_ref(), repository)?;
        Ok((metadata.into(), remote))
    }

    fn repository(&self) -> Result<u64, String> {
        self.state
            .lock()
            .map_err(|_| unavailable())?
            .binding
            .as_ref()
            .map(|binding| binding.repository)
            .ok_or_else(|| "Connect this project to a private GitHub repository first.".into())
    }

    fn ensure_checkpoint(&self) -> Result<(), String> {
        if matches!(self.status(), GitHubSyncStatus::RecoveryRequired(_)) {
            return Err(REOPEN_AFTER_ADOPTION.into());
        }
        let requested = if self.history.tip().map_err(stringify)?.is_none() {
            Some(
                self.persistence
                    .request_initial_sync_checkpoint()
                    .map_err(stringify)?,
            )
        } else {
            self.persistence
                .request_save_if_changed(PersistenceSaveKind::Explicit)
                .map_err(stringify)?
        };
        if let Some((save, _)) = requested {
            self.persistence.await_save(save).map_err(stringify)?;
        }
        Ok(())
    }

    fn run_sync(
        &self,
        repository: u64,
        apply_snapshot: bool,
        review_id: Option<&str>,
    ) -> Result<(), String> {
        if !self.save_settled() {
            return Err("Finish saving on this device before syncing.".into());
        }
        self.state.lock().map_err(|_| unavailable())?.incoming = None;
        let generation = self.persistence.sync_generation().map_err(stringify)?;
        let remote = self.verified_remote(repository)?;
        let mut fetched = self.history.fetch_remote(&remote).map_err(stringify)?;
        // A rejected main update can mean that another device published
        // after our fetch. Compare again before deciding how to proceed.
        for attempt in 0..2 {
            let relation = self.history.compare_remote(&fetched).map_err(stringify)?;
            if review_id.is_some()
                && !matches!(
                    relation,
                    HistoryRelation::Diverged { .. } | HistoryRelation::Equal
                )
            {
                self.request_background_sync();
                return Err(
                    "The remote or local checkpoint changed. Sync again to update the review."
                        .into(),
                );
            }
            match relation {
                HistoryRelation::Equal => {
                    let drafts = self.history.review_drafts(&fetched).map_err(stringify)?;
                    if let Some(HistoryRelation::Diverged { base, originals }) = drafts {
                        return self.reconcile_drafts(
                            generation,
                            &fetched,
                            ReviewFile::new(repository, base, originals),
                            apply_snapshot,
                            review_id,
                        );
                    }
                    self.record_synced(fetched.main())?;
                    self.clean_up(repository, &fetched);
                    return Ok(());
                }
                HistoryRelation::Upload { local } => {
                    let remote = self.verified_remote(repository)?;
                    match self.history.publish_remote(&remote, &fetched, local) {
                        Ok(()) => {
                            if !fetched.drafts().is_empty() {
                                let latest =
                                    self.history.fetch_remote(&remote).map_err(stringify)?;
                                if let Some(HistoryRelation::Diverged { base, originals }) =
                                    self.history.review_drafts(&latest).map_err(stringify)?
                                {
                                    return self.reconcile_drafts(
                                        generation,
                                        &latest,
                                        ReviewFile::new(repository, base, originals),
                                        false,
                                        None,
                                    );
                                }
                                self.clean_up(repository, &latest);
                            }
                            self.record_synced(Some(local))?;
                            return Ok(());
                        }
                        Err(_) if attempt == 0 => {
                            fetched = self.history.fetch_remote(&remote).map_err(stringify)?;
                        }
                        Err(error) => return Err(stringify(error)),
                    }
                }
                HistoryRelation::Adopt { expected, remote } => {
                    if !apply_snapshot {
                        let mut state = self.state.lock().map_err(|_| unavailable())?;
                        state.incoming = Some(PreparedAdoption {
                            generation,
                            expected,
                            target: remote,
                            has_recovery_branches: !fetched.drafts().is_empty(),
                        });
                        state.status = GitHubSyncStatus::IncomingChanges;
                        return Ok(());
                    }
                    self.adopt(generation, expected, remote)?;
                    if let Some(HistoryRelation::Diverged { base, originals }) =
                        self.history.review_drafts(&fetched).map_err(stringify)?
                    {
                        let generation = self.persistence.sync_generation().map_err(stringify)?;
                        return self.reconcile_drafts(
                            generation,
                            &fetched,
                            ReviewFile::new(repository, base, originals),
                            false,
                            None,
                        );
                    }
                    self.record_synced(Some(remote))?;
                    self.clean_up(repository, &fetched);
                    return Ok(());
                }
                HistoryRelation::Diverged { base, originals } => {
                    return self.reconcile_drafts(
                        generation,
                        &fetched,
                        ReviewFile::new(repository, base, originals),
                        apply_snapshot,
                        review_id,
                    );
                }
            }
        }
        Err("GitHub changed during sync. Try again.".into())
    }

    fn record_synced(&self, confirmed: Option<CheckpointId>) -> Result<(), String> {
        let saved_through = self.save.saved_generation();
        let local = self.history.tip().map_err(stringify)?;
        let save_unchanged = saved_through == self.save.saved_generation();
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        state.confirmed_save = saved_through;
        state.observed = confirmed;
        state.status = if local == confirmed && confirmed.is_some() && save_unchanged {
            GitHubSyncStatus::Synced
        } else {
            GitHubSyncStatus::SavedOnDevice
        };
        state.review = None;
        drop(state);
        remove_file(&self.review_path)
    }

    fn clean_up(&self, repository: u64, fetched: &RemoteHistory) {
        if !fetched.drafts().is_empty()
            && let Ok(remote) = self.verified_remote(repository)
        {
            let _ = self.history.clean_resolved_drafts(&remote, fetched);
        }
    }

    fn adopt(
        &self,
        generation: (u64, u64),
        expected: Option<CheckpointId>,
        target: CheckpointId,
    ) -> Result<(), String> {
        let plan = self.history.sync_snapshot(target).map_err(stringify)?;
        let intent = Adoption::new(expected, target);
        let mut intent_persisted = false;
        let result = self
            .persistence
            .adopt_synced_snapshot(generation, &plan, || {
                if !self.save_settled() {
                    return Err(
                        "Finish saving on this device before applying the synced checkpoint."
                            .into(),
                    );
                }
                self.history
                    .pin_adoption(expected, target)
                    .map_err(stringify)?;
                write_json(&self.adoption_path, &intent)?;
                intent_persisted = true;
                let commit = write_adoption(&self.root, &self.history, &intent, &plan);
                if commit.is_ok() {
                    return Ok(());
                }
                let recovered = reconcile_file_writes(&self.root)
                    .and_then(|()| write_adoption(&self.root, &self.history, &intent, &plan));
                if recovered.is_err() {
                    self.persistence.require_reopen_for_sync();
                }
                recovered
            });
        if let Err(error) = result {
            if intent_persisted {
                self.persistence.require_reopen_for_sync();
                let detail = format!("{REOPEN_AFTER_ADOPTION} {error}");
                self.set_status(GitHubSyncStatus::RecoveryRequired(detail.clone()));
                return Err(detail);
            }
            return Err(stringify(error));
        }
        self.adopted_generation.fetch_add(1, Ordering::Release);
        let _ = self.search.refresh_live();
        // A leftover record is harmless. On reopen the installed target can
        // be found through local main, including saves made after this one.
        let _ = remove_file(&self.adoption_path);
        Ok(())
    }

    fn plan(
        &self,
        base: CheckpointId,
        published: CheckpointId,
        draft: CheckpointId,
    ) -> Result<ProjectMergePlan, String> {
        let read = |id| input_set(self.history.sync_snapshot(id).map_err(stringify)?);
        ProjectFormatCodec::default()
            .plan_merge(read(base)?, read(draft)?, read(published)?)
            .map_err(stringify)
    }

    fn reconcile_drafts(
        &self,
        generation: (u64, u64),
        fetched: &RemoteHistory,
        review: ReviewFile,
        apply_snapshot: bool,
        review_id: Option<&str>,
    ) -> Result<(), String> {
        let repository = review.repo_id;
        let base = review.base;
        let originals = review.originals;
        let (review, remote) = self.stage_review(fetched, review)?;

        let plan = self.plan(base, originals.published, originals.draft)?;
        if !apply_snapshot {
            if plan.conflicts().is_empty() {
                self.set_status(GitHubSyncStatus::AutomaticMergeReady);
            }
            return Ok(());
        }
        match review_id {
            Some(expected) if expected != review.id() => {
                return Err(
                    "The checkpoint inputs changed. Review the updated drafts first.".into(),
                );
            }
            None if !plan.conflicts().is_empty() => return Ok(()),
            _ => {}
        }
        let local = self
            .history
            .tip()
            .map_err(stringify)?
            .ok_or_else(|| "Missing local checkpoint.".to_string())?;
        let encoding = plan.resolve(&review.selections(&plan)).map_err(stringify)?;
        let resources: BTreeMap<_, _> = encoding
            .resources
            .into_iter()
            .map(|(path, value)| (path, value.bytes))
            .collect();
        let hashes: BTreeMap<_, _> = resources
            .iter()
            .map(|(path, bytes)| (path.clone(), ContentHash::of_bytes(bytes)))
            .collect();
        let mut digest = Sha256::new();
        let review_id = review.id();
        digest.update((review_id.len() as u64).to_be_bytes());
        digest.update(review_id.as_bytes());
        for (path, hash) in &hashes {
            digest.update((path.as_str().len() as u64).to_be_bytes());
            digest.update(path.as_str().as_bytes());
            digest.update(hash.as_bytes());
        }
        let input = CheckpointInput {
            intent_hash: CheckpointIntentHash::from_bytes(digest.finalize().into()),
            resources: hashes,
            category: CheckpointCategory::Combined,
            affected_documents: encoding.paths.documents.keys().copied().collect(),
            name: None,
            recorded_at_unix_millis: chrono::Utc::now().timestamp_millis().try_into().ok(),
        };
        // Changes during review must be reconciled before we write the
        // proposed result. A lost publication leaves the combined checkpoint
        // reachable from local main and both originals reachable remotely.
        let latest = self.history.fetch_remote(&remote).map_err(stringify)?;
        if latest.main() != Some(originals.published) {
            self.request_background_sync();
            return Err(
                "GitHub advanced while the review was open. Sync again to update the review."
                    .into(),
            );
        }
        if let Some(HistoryRelation::Diverged { base, originals }) = self
            .history
            .review_newer_draft(&latest, originals.draft)
            .map_err(stringify)?
        {
            self.stage_review(&latest, ReviewFile::new(repository, base, originals))?;
            return Err("A newer draft was backed up. Review the updated drafts first.".into());
        }
        let combined = self
            .history
            .prepare_combined(originals, local, input, resources)
            .map_err(stringify)?;
        self.adopt(generation, Some(local), combined)?;
        {
            let mut state = self.state.lock().map_err(|_| unavailable())?;
            state.review = None;
        }
        let remote = self.verified_remote(repository)?;
        self.history
            .publish_remote(&remote, &latest, combined)
            .map_err(stringify)?;
        let latest = self.history.fetch_remote(&remote).map_err(stringify)?;
        if latest.main() != Some(combined) {
            self.set_status(GitHubSyncStatus::SavedOnDevice);
            self.request_background_sync();
            return Ok(());
        }
        if let Some(HistoryRelation::Diverged { base, originals }) =
            self.history.review_drafts(&latest).map_err(stringify)?
        {
            // This checkpoint is already durable. Offer the next pair of
            // originals without applying any additional resolution.
            self.stage_review(&latest, ReviewFile::new(repository, base, originals))?;
            return Ok(());
        }
        self.record_synced(Some(combined))?;
        self.clean_up(repository, &latest);
        Ok(())
    }

    fn stage_review(
        &self,
        fetched: &RemoteHistory,
        mut review: ReviewFile,
    ) -> Result<(ReviewFile, HistoryRemote), String> {
        self.history
            .pin_originals(review.base, review.originals)
            .map_err(stringify)?;
        if let Some(previous) = self
            .state
            .lock()
            .map_err(|_| unavailable())?
            .review
            .as_ref()
        {
            review.carry_choices_from(previous);
        }
        self.publish_review(review.clone())?;
        let remote = self.verified_remote(review.repo_id)?;
        self.history
            .back_up_originals(&remote, fetched, review.base, review.originals)
            .map_err(stringify)?;
        review.both_backed_up = true;
        self.publish_review(review.clone())?;
        Ok((review, remote))
    }

    fn publish_review(&self, review: ReviewFile) -> Result<(), String> {
        review.save(&self.review_path)?;
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        state.status = GitHubSyncStatus::ReviewRequired {
            both_drafts_backed_up: review.both_backed_up,
        };
        state.review = Some(review);
        Ok(())
    }
}

impl ProjectGitHubSyncPort for GitHubSync {
    fn adopted_generation(&self) -> u64 {
        self.adopted_generation.load(Ordering::Acquire)
    }

    fn status(&self) -> GitHubSyncStatus {
        let (status, confirmed_save) = match self.state.lock() {
            Ok(state) => (state.status.clone(), state.confirmed_save),
            Err(_) => return GitHubSyncStatus::Paused(unavailable()),
        };
        if status == GitHubSyncStatus::Synced && confirmed_save != self.save.saved_generation() {
            return GitHubSyncStatus::SavedOnDevice;
        }
        status
    }

    fn connected_repository(&self) -> Option<GitHubRepository> {
        let state = self.state.lock().ok()?;
        let binding = state.binding.as_ref()?;
        Some(GitHubRepository {
            id: GitHubRepositoryId(binding.repository),
            full_name: binding.full_name.clone()?,
        })
    }

    fn request_background_sync(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.last_attempt = None;
        }
    }

    #[cfg(feature = "interaction-harness")]
    fn probe_for_tests(&self) {
        self.request_background_sync();
        self.poll();
    }

    fn connect(&self, repository: GitHubRepositoryId) -> Result<(), String> {
        let _operation = self.operation.lock().map_err(|_| unavailable())?;
        self.root.checked_path().map_err(stringify)?;
        self.ensure_checkpoint()?;
        let (mut metadata, remote) = self.verified_repository(repository.0)?;
        let mut fetched = self.history.fetch_remote(&remote).map_err(stringify)?;
        if fetched.main().is_none()
            && let HistoryRelation::Upload { local } =
                self.history.compare_remote(&fetched).map_err(stringify)?
        {
            let (current_metadata, remote) = self.verified_repository(repository.0)?;
            metadata = current_metadata;
            if let Err(error) = self.history.publish_remote(&remote, &fetched, local) {
                fetched = self.history.fetch_remote(&remote).map_err(stringify)?;
                if !matches!(
                    self.history.compare_remote(&fetched).map_err(stringify)?,
                    HistoryRelation::Equal
                ) {
                    return Err(stringify(error));
                }
            }
        } else {
            self.history.compare_remote(&fetched).map_err(stringify)?;
        }
        let binding = Binding::from(metadata);
        let worker = self.start_worker()?;
        write_json(&self.binding_path, &binding)?;
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        state.worker = worker;
        state.binding = Some(binding);
        state.status = GitHubSyncStatus::SavedOnDevice;
        state.last_attempt = None;
        state.confirmed_save = None;
        state.observed = None;
        state.incoming = None;
        state.review =
            read_intended_review(&self.review_path, Some(repository.0)).unwrap_or_default();
        Ok(())
    }

    fn sync(&self) -> Result<(), String> {
        let _operation = self.operation.lock().map_err(|_| unavailable())?;
        self.ensure_checkpoint()?;
        let repository = self.repository()?;
        self.set_status(GitHubSyncStatus::Syncing);
        let result = self.run_sync(repository, true, None);
        if let Err(error) = &result {
            self.pause(error.clone());
        }
        result
    }

    fn apply_prepared(&self) -> Result<(), String> {
        let Ok(_operation) = self.operation.try_lock() else {
            return Ok(());
        };
        let Some(incoming) = self
            .state
            .lock()
            .map_err(|_| unavailable())?
            .incoming
            .take()
        else {
            return Ok(());
        };
        let install = || {
            if !self.save_settled()
                || self.history.tip().map_err(stringify)? != incoming.expected
                || self.persistence.sync_generation().map_err(stringify)? != incoming.generation
                || self.persistence.has_unsaved_changes().map_err(stringify)?
            {
                return Ok(false);
            }
            self.adopt(incoming.generation, incoming.expected, incoming.target)?;
            Ok(true)
        };
        let result = match install() {
            Ok(true) if !incoming.has_recovery_branches => {
                self.record_synced(Some(incoming.target))
            }
            Ok(_) => {
                self.set_status(GitHubSyncStatus::SavedOnDevice);
                self.request_background_sync();
                Ok(())
            }
            Err(error) => Err(error),
        };
        if let Err(error) = &result {
            self.pause(error.clone());
            self.request_background_sync();
        }
        result
    }

    fn disconnect(&self) -> Result<(), String> {
        let _operation = self.operation.lock().map_err(|_| unavailable())?;
        if matches!(self.status(), GitHubSyncStatus::RecoveryRequired(_)) {
            return Err(REOPEN_AFTER_ADOPTION.into());
        }
        self.root.checked_path().map_err(stringify)?;
        remove_file(&self.binding_path)?;
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        state.binding = None;
        state.worker = None;
        state.confirmed_save = None;
        state.observed = None;
        state.review = None;
        state.incoming = None;
        state.status = GitHubSyncStatus::Disconnected;
        Ok(())
    }

    fn review(&self) -> Result<Option<GitHubReview>, String> {
        let _operation = self.operation.lock().map_err(|_| unavailable())?;
        let state = self.state.lock().map_err(|_| unavailable())?;
        let Some(review) = state.review.clone() else {
            return Ok(None);
        };
        drop(state);
        let plan = self.plan(
            review.base,
            review.originals.published,
            review.originals.draft,
        )?;
        let mut view = review.view(&plan);
        if let Some(device) = self
            .history
            .checkpoint_device(review.originals.draft)
            .map_err(stringify)?
        {
            view.local_label = checkpoint_label(&device, review.originals.draft);
        }
        if let Some(device) = self
            .history
            .checkpoint_device(review.originals.published)
            .map_err(stringify)?
        {
            view.published_label = checkpoint_label(&device, review.originals.published);
        }
        Ok(Some(view))
    }

    fn choose(&self, review_id: String, key: String, choice: GitHubChoice) -> Result<(), String> {
        let _operation = self.operation.lock().map_err(|_| unavailable())?;
        let state = self.state.lock().map_err(|_| unavailable())?;
        let Some(mut review) = state
            .review
            .clone()
            .filter(|review| review.id() == review_id)
        else {
            return Err("Review the current draft checkpoints before choosing a version.".into());
        };
        drop(state);
        let plan = self.plan(
            review.base,
            review.originals.published,
            review.originals.draft,
        )?;
        review.choose(&plan, &key, choice)?;
        self.publish_review(review)
    }

    fn apply_review(&self, review_id: String) -> Result<(), String> {
        let _operation = self.operation.lock().map_err(|_| unavailable())?;
        self.ensure_checkpoint()?;
        let result = self.run_sync(self.repository()?, true, Some(&review_id));
        if let Err(error) = &result {
            self.pause(error.clone());
        }
        result
    }
}

fn input_set(plan: RestorePlan) -> Result<CanonicalInputSet, String> {
    let mut inputs = CanonicalInputSet::default();
    for write in &plan.writes().writes {
        if write.path == FORMAT_PATH {
            inputs.format_control = Some(write.bytes.clone());
        } else {
            let path = CanonicalRelativePath::parse(&write.path).map_err(stringify)?;
            inputs.resources.insert(path, write.bytes.clone());
        }
    }
    Ok(inputs)
}

fn read_intended_review(
    path: &Path,
    repository: Option<u64>,
) -> Result<Option<ReviewFile>, String> {
    if let Some(repository) = repository {
        return Ok(ReviewFile::read(path)?.filter(|review| review.repo_id == repository));
    }
    Ok(None)
}

fn write_adoption(
    root: &ProjectRootCapability,
    history: &Git2HistoryStore,
    intent: &Adoption,
    plan: &RestorePlan,
) -> Result<(), String> {
    history
        .pin_adoption(intent.expected(), intent.target())
        .map_err(stringify)?;
    if history.tip().map_err(stringify)? == Some(intent.target()) {
        return Ok(());
    }
    let writer = FsAtomicWriter::new(NativeAtomicFileOps::new(root.clone()));
    commit_files(&writer, plan)?;
    history
        .adopt_remote(intent.expected(), intent.target())
        .map_err(stringify)
}

fn reconcile_file_writes(root: &ProjectRootCapability) -> Result<(), String> {
    let transactions = NativeProjectFileSystem::new()
        .transaction_records(root)
        .map_err(stringify)?;
    let writer = FsAtomicWriter::new(NativeAtomicFileOps::new(root.clone()));
    for record in transactions {
        writer.reconcile(record).map_err(stringify)?;
    }
    Ok(())
}

fn commit_files(writer: &impl AtomicWriter, plan: &RestorePlan) -> Result<(), String> {
    let writes = AtomicWritePlan::with_deletions(
        plan.writes().writes.clone(),
        plan.deletions()
            .iter()
            .map(|path| path.as_str().to_string())
            .collect(),
    );
    let staged = writer.stage(writes).map_err(stringify)?;
    writer.commit(staged).map_err(stringify)?;
    Ok(())
}

fn remove_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(stringify(error)),
    }
}

fn unavailable() -> String {
    "The project sync service is unavailable.".into()
}

fn stringify(error: impl ToString) -> String {
    error.to_string()
}
