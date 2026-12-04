//! Git transport and validation for project History.

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;

use std::{collections::BTreeMap, fs, path::Path};

use git2::{
    AutotagOption, Cred, CredentialType, Direction, FetchOptions, Oid, PushOptions,
    RemoteCallbacks, RemoteRedirect, Repository,
};
use parchmint_project_format::{CanonicalCodec, CanonicalInputSet};
use parchmint_project_fs::{FsAtomicWriter, NativeAtomicFileOps, UntrustedProjectPath};
use parchmint_project_repository::AtomicWriter;

use super::*;

// A lightweight tag reserves the repository without taking its default branch.
const IDENTITY_REF: &str = "refs/tags/parchmint-project";
const IDENTITY_MESSAGE: &str = "parchmint-project/v1\n";
const RECOVERY_PREFIX: &str = "refs/heads/parchmint-recovery/";
const INCOMING_PREFIX: &str = "refs/parchmint/incoming/";
const RETAINED_PREFIX: &str = "refs/parchmint/retained/";
const FORMAT_PATH: &str = ".parchmint/format-version";

/// Transport for one already-authorized private remote.
pub struct HistoryRemote {
    url: String,
    token: Option<String>,
    #[cfg(test)]
    test: tests::TransferObservation,
}

/// Verified remote contents suitable for the repository picker.
#[derive(Debug, PartialEq, Eq)]
pub enum RemoteHistoryInspection {
    Empty,
    Project {
        main: CheckpointId,
        drafts: Vec<CheckpointId>,
    },
}

/// Validated tips from one fetch. Full Git identities stay inside this adapter.
pub struct RemoteHistory {
    identity: Option<(String, Oid)>,
    main: Option<Oid>,
    drafts: Vec<Oid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRelation {
    Equal,
    Upload {
        local: CheckpointId,
    },
    Adopt {
        expected: Option<CheckpointId>,
        remote: CheckpointId,
    },
    Diverged {
        base: CheckpointId,
        originals: CheckpointOriginals,
    },
}

impl RemoteHistory {
    pub fn main(&self) -> Option<CheckpointId> {
        self.main.map(checkpoint_id)
    }

    pub fn drafts(&self) -> Vec<CheckpointId> {
        self.drafts.iter().copied().map(checkpoint_id).collect()
    }
}

impl HistoryRemote {
    pub fn github(url: &str, token: &str) -> Result<Self, HistoryError> {
        let repo = url
            .strip_prefix("https://github.com/")
            .and_then(|url| url.strip_suffix(".git"));
        if token.is_empty() || !repo.is_some_and(is_github_repository_path) {
            return Err(sync_error(
                "validate remote",
                "invalid GitHub repository or credential",
            ));
        }
        Ok(Self {
            url: url.into(),
            token: Some(token.to_owned()),
            #[cfg(test)]
            test: Default::default(),
        })
    }

    #[cfg(test)]
    fn bare(path: &Path) -> Self {
        Self {
            url: path.to_string_lossy().into_owned(),
            token: None,
            test: Default::default(),
        }
    }

    /// Test-control transport for disconnected, disposable repositories.
    #[cfg(feature = "test-control")]
    pub fn local_for_tests(path: &Path) -> Result<Self, HistoryError> {
        if !path.is_absolute() {
            return Err(sync_error(
                "open test repository",
                "test repository must use an absolute path",
            ));
        }
        Repository::open_bare(path).map_err(|error| sync_error("open test repository", error))?;
        Ok(Self {
            url: path.to_string_lossy().into_owned(),
            token: None,
            #[cfg(test)]
            test: Default::default(),
        })
    }

    #[cfg(feature = "test-control")]
    pub fn create_local_for_tests(path: &Path) -> Result<Self, HistoryError> {
        Repository::init_bare(path).map_err(|error| sync_error("create test repository", error))?;
        Self::local_for_tests(path)
    }

    pub fn inspect(&self) -> Result<RemoteHistoryInspection, HistoryError> {
        let scratch = tempfile::tempdir().map_err(|error| sync_error("stage inspection", error))?;
        let repository = Repository::init_bare(scratch.path())
            .map_err(|error| sync_error("stage inspection", error))?;
        // The ordinary picker needs only the advertised ref names and main ID.
        // Opening stages and validates the actual project before exposing it.
        let refs = self.advertised(&repository)?;
        validate_ref_names(&refs)?;
        if refs.is_empty() {
            return Ok(RemoteHistoryInspection::Empty);
        }
        if let Some(main) = refs.get(MAIN_REF)
            && !refs.keys().any(|name| name.starts_with(RECOVERY_PREFIX))
        {
            return Ok(RemoteHistoryInspection::Project {
                main: checkpoint_id(*main),
                drafts: Vec::new(),
            });
        }
        let fetched = self.fetch(&repository)?;
        match fetched.main() {
            Some(main) => Ok(RemoteHistoryInspection::Project {
                main,
                drafts: outstanding_drafts(&repository, &fetched)?
                    .into_iter()
                    .map(checkpoint_id)
                    .collect(),
            }),
            None if fetched.identity.is_none() => Ok(RemoteHistoryInspection::Empty),
            None => Err(sync_error(
                "open remote project",
                "The project is being initialized. Retry after its first checkpoint has synced.",
            )),
        }
    }

    /// Materializes a verified project into a new staging directory. The
    /// caller publishes that directory after any application-level checks.
    pub fn open_project(
        &self,
        stage: &Path,
        draft: Option<CheckpointId>,
    ) -> Result<CheckpointId, HistoryError> {
        let files = NativeProjectFileSystem::new();
        let untrusted = UntrustedProjectPath::new(stage);
        let (_, lease) = files
            .create_root(untrusted.clone())
            .map_err(|error| sync_error("create staging project", error))?;
        let repository = initialize_new_repository(stage)?;
        let fetched = self.fetch(&repository)?;
        let (identity, _) = fetched.identity.as_ref().ok_or_else(|| {
            sync_error("open remote project", "repository has no ParchMint project")
        })?;
        let main = fetched
            .main
            .ok_or_else(|| sync_error("open remote project", "main is missing"))?;
        let target = match draft {
            None => main,
            Some(id) if checkpoint_id(main) == id => main,
            Some(id) => fetched
                .drafts
                .iter()
                .copied()
                .find(|oid| checkpoint_id(*oid) == id)
                .ok_or(HistoryError::UnknownCheckpoint { checkpoint: id })?,
        };
        let bytes = validated_snapshot(&repository, target)?.bytes;
        // The staging directory is private to this open operation. Reacquire
        // its write lease after installing the original's portable root ID.
        drop(lease);
        let root_id_path = stage.join(".parchmint/root-id");
        install_root_id(&root_id_path, identity)?;
        let (capability, _lease) = files
            .acquire(untrusted)
            .map_err(|error| sync_error("lock staged project", error))?;
        repository
            .config()
            .and_then(|mut config| config.set_str(HISTORY_ID, identity))
            .map_err(|error| sync_error("bind staged History", error))?;
        let writer = FsAtomicWriter::new(NativeAtomicFileOps::new(capability));
        let staged = writer
            .stage(AtomicWritePlan::new(to_writes(bytes)))
            .map_err(|error| sync_error("stage checkpoint files", error))?;
        writer
            .commit(staged)
            .map_err(|error| sync_error("materialize checkpoint files", error))?;
        update_main(&repository, None, target)?;
        Ok(checkpoint_id(target))
    }

    fn callbacks(&self) -> RemoteCallbacks<'_> {
        let mut callbacks = RemoteCallbacks::new();
        #[cfg(test)]
        self.test.observe(&mut callbacks);
        if let Some(token) = self.token.as_deref() {
            let mut attempted = false;
            callbacks.credentials(move |url, _, allowed| {
                if url != self.url
                    || attempted
                    || !allowed.contains(CredentialType::USER_PASS_PLAINTEXT)
                {
                    return Err(git2::Error::from_str(
                        "GitHub rejected the saved credential",
                    ));
                }
                attempted = true;
                Cred::userpass_plaintext("x-access-token", token)
            });
        }
        callbacks
    }

    fn remote<'a>(&self, repository: &'a Repository) -> Result<git2::Remote<'a>, HistoryError> {
        let remote = repository
            .remote_anonymous(&self.url)
            .map_err(|_| transfer_error("configure anonymous Git remote"))?;
        if self.token.is_some() {
            if remote.url_bytes() != self.url.as_bytes()
                || remote
                    .pushurl_bytes()
                    .is_some_and(|url| url != self.url.as_bytes())
            {
                return Err(sync_error(
                    "verify GitHub destination",
                    "Git configuration redirected the selected private repository.",
                ));
            }
            // connect_auth (used to discover refs) reads the repository setting.
            // Fetch and push additionally specify this in their transfer options.
            let mut config = repository
                .config()
                .and_then(|config| config.open_level(git2::ConfigLevel::Local))
                .map_err(|_| transfer_error("configure GitHub connection"))?;
            if config.get_bool("http.followRedirects") != Ok(false) {
                config
                    .set_bool("http.followRedirects", false)
                    .map_err(|_| transfer_error("configure GitHub connection"))?;
            }
        }
        Ok(remote)
    }

    fn advertised(&self, repository: &Repository) -> Result<BTreeMap<String, Oid>, HistoryError> {
        let mut remote = self.remote(repository)?;
        let connection = remote
            .connect_auth(Direction::Fetch, Some(self.callbacks()), None)
            .map_err(|_| transfer_error("contact Git remote"))?;
        let mut refs = BTreeMap::new();
        for head in connection
            .list()
            .map_err(|_| transfer_error("read remote branches"))?
        {
            let name = head.name();
            if name.starts_with("refs/") {
                refs.insert(name.to_owned(), head.oid());
            }
        }
        Ok(refs)
    }

    fn fetch(&self, repository: &Repository) -> Result<RemoteHistory, HistoryError> {
        let refs = self.advertised(repository)?;
        validate_ref_names(&refs)?;
        if !refs.is_empty() {
            let mut remote = self.remote(repository)?;
            let refspecs: Vec<_> = refs
                .keys()
                .map(|name| format!("+{name}:{}", incoming_ref(name)))
                .collect();
            let mut options = FetchOptions::new();
            options
                .remote_callbacks(self.callbacks())
                .download_tags(AutotagOption::None)
                .follow_redirects(RemoteRedirect::None)
                .update_fetchhead(false);
            remote
                .fetch(&refspecs, Some(&mut options), None)
                .map_err(|error| {
                    if error.class() == git2::ErrorClass::Filesystem
                        && error.message().starts_with("path too long:")
                    {
                        sync_error(
                            "fetch project checkpoints",
                            "Git's file path limit was reached. Use a shorter project folder path and retry.",
                        )
                    } else {
                        transfer_error("fetch project checkpoints")
                    }
                })?;
            for (reference, expected) in &refs {
                let actual = repository
                    .refname_to_id(&incoming_ref(reference))
                    .map_err(|_| transfer_error("read fetched checkpoint reference"))?;
                if actual != *expected {
                    return Err(sync_error(
                        "fetch project checkpoints",
                        "remote changed during fetch; retry",
                    ));
                }
            }
        }
        let fetched = parse_refs(repository, &refs)?;
        self.validate_history(repository, &fetched)?;
        Ok(fetched)
    }

    fn validate_history(
        &self,
        repository: &Repository,
        fetched: &RemoteHistory,
    ) -> Result<(), HistoryError> {
        let Some((_, root)) = fetched.identity.as_ref() else {
            return Ok(());
        };
        let records = history_records_from(
            repository,
            fetched
                .main
                .into_iter()
                .chain(fetched.drafts.iter().copied())
                .chain([*root]),
        )?;
        for record in records {
            if record.parents.is_empty() && record.oid != *root {
                return Err(corrupt("remote contains unrelated History"));
            }
            let validated = format!("refs/parchmint/validated/{}", record.oid);
            if repository.refname_to_id(&validated) != Ok(record.oid) {
                validate_checkpoint(repository, record.oid)?;
                repository
                    .reference(&validated, record.oid, false, "Validate remote checkpoint")
                    .map_err(|error| storage_git("retain validated checkpoint", error))?;
            }
        }
        Ok(())
    }

    fn publish(
        &self,
        repository: &Repository,
        outputs: &[(String, Option<Oid>, Option<Oid>)],
    ) -> Result<(), HistoryError> {
        let mut remote = self.remote(repository)?;
        let mut rejected = false;
        let mut callbacks = self.callbacks();
        callbacks.push_negotiation(|updates| {
            for update in updates {
                let name = update.dst_refname()?;
                if !outputs.iter().any(|(reference, old, new)| {
                    name == reference
                        && update.src() == old.unwrap_or(Oid::ZERO_SHA1)
                        && update.dst() == new.unwrap_or(Oid::ZERO_SHA1)
                }) {
                    return Err(git2::Error::from_str("remote changed before publication"));
                }
            }
            Ok(())
        });
        callbacks.push_update_reference(|_, error| {
            rejected |= error.is_some();
            Ok(())
        });
        let refspecs: Vec<_> = outputs
            .iter()
            .map(|(name, _, oid)| {
                let Some(oid) = oid else {
                    return Ok(format!(":{name}"));
                };
                let source = retained_ref(*oid);
                repository
                    .reference(&source, *oid, false, "Retain checkpoint for publication")
                    .or_else(|error| match repository.refname_to_id(&source) {
                        Ok(existing) if existing == *oid => repository.find_reference(&source),
                        _ => Err(error),
                    })
                    .map_err(|error| storage_git("retain publication checkpoint", error))?;
                Ok(format!("{source}:{name}"))
            })
            .collect::<Result<_, HistoryError>>()?;
        let mut options = PushOptions::new();
        options
            .remote_callbacks(callbacks)
            .follow_redirects(RemoteRedirect::None);
        let push = remote.push(&refspecs, Some(&mut options));
        drop(options);
        #[cfg(test)]
        if self
            .test
            .lose_next_confirmation
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(transfer_error("confirm project checkpoints"));
        }
        // A failed push can have reached GitHub. Exact observed remote refs
        // are the only basis for acknowledgement.
        let observed = self.advertised(repository)?;
        if outputs
            .iter()
            .all(|(name, _, oid)| observed.get(name) == oid.as_ref())
        {
            return Ok(());
        }
        if rejected || push.is_err() {
            return Err(transfer_error("publish project checkpoints"));
        }
        Err(sync_error(
            "confirm project checkpoints",
            "remote changed before publication was confirmed",
        ))
    }
}

impl Git2HistoryStore {
    pub fn checkpoint_device(
        &self,
        checkpoint: CheckpointId,
    ) -> Result<Option<String>, HistoryError> {
        self.run_serialized("read checkpoint device", |root| {
            let repository = open_repository(root)?;
            let commit = find_checkpoint_commit(&repository, checkpoint)?;
            Ok(commit
                .author()
                .name()
                .ok()
                .filter(|alias| valid_device_alias(alias))
                .map(str::to_owned))
        })
    }

    pub fn tip(&self) -> Result<Option<CheckpointId>, HistoryError> {
        self.run_serialized("read local tip", |root| {
            Ok(head_oid(&open_repository(root)?)?.map(checkpoint_id))
        })
    }

    pub fn fetch_remote(&self, remote: &HistoryRemote) -> Result<RemoteHistory, HistoryError> {
        // Transport opens its own repository handle. Holding the local gate
        // across network I/O would prevent offline saves from completing.
        let root = self.checked_root("fetch History")?;
        let repository = open_repository(&root)?;
        let fetched = remote.fetch(&repository)?;
        require_identity(&repository, &fetched)?;
        Ok(fetched)
    }

    pub fn compare_remote(&self, fetched: &RemoteHistory) -> Result<HistoryRelation, HistoryError> {
        self.run_serialized("compare History", |root| {
            let repository = open_repository(root)?;
            require_identity(&repository, fetched)?;
            let local = head_oid(&repository)?;
            Ok(match (local, fetched.main) {
                (local, remote) if local == remote => HistoryRelation::Equal,
                (Some(local), None) => {
                    if let Some((_, remote_root)) = fetched.identity.as_ref()
                        && !descends(&repository, local, *remote_root)?
                    {
                        return Err(corrupt("local and remote History are unrelated"));
                    }
                    HistoryRelation::Upload {
                        local: checkpoint_id(local),
                    }
                }
                (None, Some(remote)) => HistoryRelation::Adopt {
                    expected: None,
                    remote: checkpoint_id(remote),
                },
                (Some(local), Some(remote)) if descends(&repository, local, remote)? => {
                    HistoryRelation::Upload {
                        local: checkpoint_id(local),
                    }
                }
                (Some(local), Some(remote)) if descends(&repository, remote, local)? => {
                    HistoryRelation::Adopt {
                        expected: Some(checkpoint_id(local)),
                        remote: checkpoint_id(remote),
                    }
                }
                (Some(local), Some(remote)) => {
                    let draft = newer_remote_draft(&repository, fetched, local)?.unwrap_or(local);
                    divergence(&repository, remote, draft)?
                }
                (None, None) => HistoryRelation::Equal,
            })
        })
    }

    pub fn review_drafts(
        &self,
        fetched: &RemoteHistory,
    ) -> Result<Option<HistoryRelation>, HistoryError> {
        self.run_serialized("find remote drafts", |root| {
            let repository = open_repository(root)?;
            let Some(main) = fetched.main else {
                return Ok(None);
            };
            let drafts = outstanding_drafts(&repository, fetched)?;
            drafts
                .first()
                .map(|draft| divergence(&repository, main, *draft))
                .transpose()
        })
    }

    /// Looks for a newer saved version of the specific draft being reviewed.
    pub fn review_newer_draft(
        &self,
        fetched: &RemoteHistory,
        previous: CheckpointId,
    ) -> Result<Option<HistoryRelation>, HistoryError> {
        self.run_serialized("recheck remote draft", |root| {
            let repository = open_repository(root)?;
            let Some(main) = fetched.main else {
                return Ok(None);
            };
            let previous = find_checkpoint_commit(&repository, previous)?.id();
            newer_remote_draft(&repository, fetched, previous)?
                .map(|draft| divergence(&repository, main, draft))
                .transpose()
        })
    }

    pub fn publish_remote(
        &self,
        remote: &HistoryRemote,
        fetched: &RemoteHistory,
        checkpoint: CheckpointId,
    ) -> Result<(), HistoryError> {
        let root = self.checked_root("publish History")?;
        let repository = open_repository(&root)?;
        require_identity(&repository, fetched)?;
        let oid = resolve_checkpoint(&repository, checkpoint)?.oid;
        if let Some(published) = fetched.main
            && !descends(&repository, oid, published)?
        {
            return Err(sync_error(
                "publish History",
                "only fast-forward publication is allowed",
            ));
        }
        if fetched.identity.is_none() {
            let identity = repository_history_id(&repository)?;
            let records = history_records_from(&repository, [oid])?;
            let first = records
                .iter()
                .find(|record| record.parents.is_empty())
                .ok_or_else(|| corrupt("History has no root checkpoint"))?;
            // A single globally named ref is the claim on this repository.
            // Separate pushes ensure that a rejected claim can never publish
            // main, even if the server allows partial multi-ref updates.
            let marker = write_identity(&repository, &identity, first.oid)?;
            remote.publish(&repository, &[(IDENTITY_REF.into(), None, Some(marker))])?;
        }
        if fetched.main == Some(oid) {
            return Ok(());
        }
        remote.publish(&repository, &[(MAIN_REF.into(), fetched.main, Some(oid))])
    }

    /// Retains the review inputs before the desktop persists any choices.
    pub fn pin_originals(
        &self,
        base: CheckpointId,
        originals: CheckpointOriginals,
    ) -> Result<(), HistoryError> {
        self.run_serialized("retain draft checkpoints", |root| {
            let repository = open_repository(root)?;
            retain_originals(&repository, base, originals).map(|_| ())
        })
    }

    /// Pins and confirms both exact originals independently of the main branch.
    pub fn back_up_originals(
        &self,
        remote: &HistoryRemote,
        fetched: &RemoteHistory,
        base: CheckpointId,
        originals: CheckpointOriginals,
    ) -> Result<(), HistoryError> {
        let root = self.checked_root("retain draft checkpoints")?;
        let repository = open_repository(&root)?;
        let identity = repository_history_id(&repository)?;
        require_identity(&repository, fetched)?;
        let mut outputs = Vec::new();
        let mut required = Vec::new();
        for oid in retain_originals(&repository, base, originals)? {
            let reference = format!("{RECOVERY_PREFIX}{identity}/{oid}");
            if !fetched.drafts.contains(&oid) {
                outputs.push((reference.clone(), None, Some(oid)));
            }
            required.push((reference, oid));
        }
        if !outputs.is_empty() {
            remote.publish(&repository, &outputs)?;
        }
        let observed = remote.advertised(&repository)?;
        if required
            .iter()
            .any(|(name, oid)| observed.get(name) != Some(oid))
        {
            return Err(transfer_error("confirm both original checkpoints"));
        }
        Ok(())
    }

    /// Drops redundant remote recovery refs only once their original commits
    /// are reachable through a confirmed published main.
    pub fn clean_resolved_drafts(
        &self,
        remote: &HistoryRemote,
        fetched: &RemoteHistory,
    ) -> Result<(), HistoryError> {
        let Some(main) = fetched.main else {
            return Ok(());
        };
        if fetched.drafts.is_empty() {
            return Ok(());
        }
        let root = self.checked_root("inspect resolved drafts")?;
        let repository = open_repository(&root)?;
        require_identity(&repository, fetched)?;
        let identity = repository_history_id(&repository)?;
        // One recovery ref holds the published original while the independent
        // draft is awaiting review. Keep both until reconciliation is complete.
        if !outstanding_drafts(&repository, fetched)?.is_empty() {
            return Ok(());
        }
        let observed = remote.advertised(&repository)?;
        if observed.get(MAIN_REF) != Some(&main) {
            return Err(sync_error(
                "clean up resolved drafts",
                "remote changed during cleanup; retry",
            ));
        }
        let mut resolved = Vec::new();
        for oid in &fetched.drafts {
            if descends(&repository, main, *oid)? {
                resolved.push((
                    format!("{RECOVERY_PREFIX}{identity}/{oid}"),
                    Some(*oid),
                    None,
                ));
            }
        }
        if !resolved.is_empty() {
            remote.publish(&repository, &resolved)?;
        }
        Ok(())
    }

    pub fn sync_snapshot(&self, checkpoint: CheckpointId) -> Result<RestorePlan, HistoryError> {
        self.run_serialized("stage sync snapshot", |root| {
            let repository = open_repository(root)?;
            let oid = find_checkpoint_commit(&repository, checkpoint)?.id();
            let snapshot = validated_snapshot(&repository, oid)?;
            let files = current_canonical_paths(root)?;
            let target = snapshot.resources.keys().cloned().collect();
            let deletions = files.difference(&target).cloned().collect();
            RestorePlan::complete(
                checkpoint,
                snapshot.resources,
                AtomicWritePlan::new(to_writes(snapshot.bytes)),
                deletions,
            )
        })
    }

    /// Prepares a validated combined checkpoint without changing working
    /// files or the local main branch. Its durable ref keeps it available
    /// across an interrupted project file transaction.
    pub fn prepare_combined(
        &self,
        originals: CheckpointOriginals,
        expected: CheckpointId,
        input: CheckpointInput,
        resources: BTreeMap<CanonicalRelativePath, Vec<u8>>,
    ) -> Result<CheckpointId, HistoryError> {
        self.run_serialized("prepare combined checkpoint", |root| {
            let repository = open_repository(root)?;
            input.validate()?;
            if input.category != CheckpointCategory::Combined {
                return Err(invalid_originals("requires the combined category"));
            }
            validate_resource_paths(resources.keys())?;
            let published = find_checkpoint_commit(&repository, originals.published)?;
            let draft = find_checkpoint_commit(&repository, originals.draft)?;
            let parents = [published.id(), draft.id()];
            let current = head_oid(&repository)?
                .ok_or_else(|| invalid_originals("the local checkpoint changed"))?;
            // A recovery branch can supersede a draft that is still open on
            // this device. The replacement must contain this exact local tip.
            if checkpoint_id(current) != expected
                || parents[0] == parents[1]
                || (!descends(&repository, parents[0], current)?
                    && !descends(&repository, parents[1], current)?)
            {
                return Err(invalid_originals("the local checkpoint changed"));
            }
            repository
                .merge_base(parents[0], parents[1])
                .map_err(|error| corrupt_git("find originals' common base", error))?;
            let ancestry = history_records_from(&repository, parents)?;
            let sequence = ancestry[0]
                .metadata
                .sequence
                .checked_add(1)
                .ok_or_else(|| corrupt("checkpoint sequence overflowed"))?;
            let mut index = repository
                .index()
                .map_err(|error| storage_git("open History index", error))?;
            index
                .clear()
                .map_err(|error| storage_git("clear History index", error))?;
            if !resources.keys().eq(input.resources.keys()) {
                return Err(invalid_originals(
                    "resolution resources do not match its manifest",
                ));
            }
            for (path, bytes) in resources {
                if input.resources[&path] != ContentHash::of_bytes(&bytes) {
                    return Err(invalid_originals(
                        "resolution bytes do not match its manifest",
                    ));
                }
                stage_blob(&mut index, &path, &bytes)?;
            }
            let tree = index
                .write_tree()
                .map_err(|error| storage_git("write resolution tree", error))?;
            let oid = write_checkpoint(
                &repository,
                tree,
                &[&published, &draft],
                self.checkpoint_author(),
                &CommitMetadata {
                    sequence,
                    intent_hash: input.intent_hash,
                    category: input.category,
                    affected_documents: canonical_documents(&input.affected_documents),
                    name: None,
                    recorded_at_unix_millis: input.recorded_at_unix_millis,
                },
            )?;
            validate_checkpoint(&repository, oid)?;
            retain(&repository, oid)?;
            Ok(checkpoint_id(oid))
        })
    }

    /// Installs the exact checked incoming tip after the project's canonical
    /// files have durably replaced the previous snapshot.
    pub fn adopt_remote(
        &self,
        expected: Option<CheckpointId>,
        incoming: CheckpointId,
    ) -> Result<(), HistoryError> {
        self.run_serialized("advance synced History", |root| {
            let repository = open_repository(root)?;
            let (current, incoming) = adoption_tips(&repository, expected, incoming)?;
            if current == Some(incoming) {
                return Ok(());
            }
            update_main(&repository, current, incoming)
        })
    }

    /// Checks the expected local tip before file replacement and keeps the
    /// exact incoming checkpoint reachable independently of later fetches.
    pub fn pin_adoption(
        &self,
        expected: Option<CheckpointId>,
        incoming: CheckpointId,
    ) -> Result<(), HistoryError> {
        self.run_serialized("retain synced checkpoint", |root| {
            let repository = open_repository(root)?;
            let (_, incoming) = adoption_tips(&repository, expected, incoming)?;
            retain(&repository, incoming)
        })
    }

    pub fn adopted_locally(&self, checkpoint: CheckpointId) -> Result<bool, HistoryError> {
        self.run_serialized("check synced checkpoint", |root| {
            let repository = open_repository(root)?;
            let target = find_checkpoint_commit(&repository, checkpoint)?.id();
            let Some(current) = head_oid(&repository)? else {
                return Ok(false);
            };
            descends(&repository, current, target)
        })
    }
}

fn retain_originals(
    repository: &Repository,
    base: CheckpointId,
    originals: CheckpointOriginals,
) -> Result<[Oid; 2], HistoryError> {
    let base = find_checkpoint_commit(repository, base)?.id();
    let published = find_checkpoint_commit(repository, originals.published)?.id();
    let draft = find_checkpoint_commit(repository, originals.draft)?.id();
    for oid in [published, draft] {
        if !descends(repository, oid, base)? {
            return Err(corrupt("original does not descend from the reviewed base"));
        }
    }
    for oid in [base, published, draft] {
        retain(repository, oid)?;
    }
    Ok([published, draft])
}

fn adoption_tips(
    repository: &Repository,
    expected: Option<CheckpointId>,
    incoming: CheckpointId,
) -> Result<(Option<Oid>, Oid), HistoryError> {
    let current = head_oid(repository)?;
    let incoming = find_checkpoint_commit(repository, incoming)?.id();
    if current == Some(incoming) {
        return Ok((current, incoming));
    }
    if current.map(checkpoint_id) != expected {
        return Err(sync_error(
            "advance synced History",
            "the local checkpoint changed; retry",
        ));
    }
    if let Some(old) = current
        && !descends(repository, incoming, old)?
    {
        return Err(sync_error(
            "advance synced History",
            "history can only fast-forward",
        ));
    }
    Ok((current, incoming))
}

fn outstanding_drafts(
    repository: &Repository,
    fetched: &RemoteHistory,
) -> Result<Vec<Oid>, HistoryError> {
    let mut remaining = Vec::new();
    for draft in fetched.drafts.iter().copied() {
        let mut superseded = false;
        for tip in fetched
            .main
            .into_iter()
            .chain(fetched.drafts.iter().copied().filter(|tip| *tip != draft))
        {
            if descends(repository, tip, draft)? {
                superseded = true;
                break;
            }
        }
        if !superseded {
            remaining.push(draft);
        }
    }
    Ok(remaining)
}

fn newer_remote_draft(
    repository: &Repository,
    fetched: &RemoteHistory,
    previous: Oid,
) -> Result<Option<Oid>, HistoryError> {
    for draft in outstanding_drafts(repository, fetched)? {
        if draft != previous && descends(repository, draft, previous)? {
            return Ok(Some(draft));
        }
    }
    Ok(None)
}

fn require_identity(repository: &Repository, fetched: &RemoteHistory) -> Result<(), HistoryError> {
    if let Some((identity, _)) = fetched.identity.as_ref()
        && repository_history_id(repository)? != *identity
    {
        return Err(sync_error(
            "validate remote project",
            "remote belongs to a different ParchMint project",
        ));
    }
    Ok(())
}

fn unrelated_repository() -> HistoryError {
    sync_error(
        "validate remote repository",
        "repository is populated with unrelated branches or objects",
    )
}

fn validate_ref_names(refs: &BTreeMap<String, Oid>) -> Result<(), HistoryError> {
    if refs.is_empty() {
        return Ok(());
    }
    if !refs.contains_key(IDENTITY_REF) {
        return Err(unrelated_repository());
    }
    for (name, oid) in refs {
        if name == MAIN_REF || name == IDENTITY_REF {
            continue;
        }
        let (key, hex) = name
            .strip_prefix(RECOVERY_PREFIX)
            .and_then(|name| name.split_once('/'))
            .ok_or_else(unrelated_repository)?;
        if !valid_identity(key) || hex != oid.to_string() || !refs.contains_key(MAIN_REF) {
            return Err(unrelated_repository());
        }
    }
    Ok(())
}

fn parse_refs(
    repository: &Repository,
    refs: &BTreeMap<String, Oid>,
) -> Result<RemoteHistory, HistoryError> {
    let identity = refs
        .get(IDENTITY_REF)
        .map(|oid| read_identity(repository, *oid))
        .transpose()?;
    let mut drafts = Vec::new();
    for (name, oid) in refs {
        if let Some(key) = name.strip_prefix(RECOVERY_PREFIX) {
            let expected = &identity.as_ref().ok_or_else(unrelated_repository)?.0;
            if key.split_once('/').map(|(key, _)| key) != Some(expected.as_str()) {
                return Err(unrelated_repository());
            }
            drafts.push(*oid);
        }
    }
    Ok(RemoteHistory {
        identity,
        main: refs.get(MAIN_REF).copied(),
        drafts,
    })
}

fn valid_identity(identity: &str) -> bool {
    identity.len() == 16 && identity.bytes().all(is_lower_hex)
}

fn write_identity(repository: &Repository, identity: &str, root: Oid) -> Result<Oid, HistoryError> {
    let root = repository
        .find_commit(root)
        .map_err(|error| corrupt_git("open root checkpoint", error))?;
    let tree = root
        .tree()
        .map_err(|error| corrupt_git("open root checkpoint tree", error))?;
    let signature = Signature::new("ParchMint", "history@parchmint.invalid", &Time::new(0, 0))
        .map_err(|error| storage_git("create project identity signature", error))?;
    repository
        .commit(
            None,
            &signature,
            &signature,
            &format!("{IDENTITY_MESSAGE}{identity}\n"),
            &tree,
            &[&root],
        )
        .map_err(|error| storage_git("write remote project identity", error))
}

fn read_identity(repository: &Repository, oid: Oid) -> Result<(String, Oid), HistoryError> {
    let marker = repository
        .find_commit(oid)
        .map_err(|_| unrelated_repository())?;
    let identity = marker
        .message()
        .ok()
        .and_then(|message| message.strip_prefix(IDENTITY_MESSAGE))
        .and_then(|message| message.strip_suffix('\n'))
        .filter(|identity| valid_identity(identity))
        .ok_or_else(unrelated_repository)?;
    if marker.parent_count() != 1 {
        return Err(unrelated_repository());
    }
    let root = marker.parent(0).map_err(|_| unrelated_repository())?;
    if root.parent_count() != 0 || root.tree_id() != marker.tree_id() {
        return Err(unrelated_repository());
    }
    Ok((identity.to_owned(), root.id()))
}

fn sync_tree_id(repository: &Repository, oid: Oid) -> Result<Oid, HistoryError> {
    repository
        .find_commit(oid)
        .map(|commit| commit.tree_id())
        .map_err(|error| corrupt_git("open synced checkpoint", error))
}

fn validate_checkpoint(repository: &Repository, oid: Oid) -> Result<(), HistoryError> {
    let bytes = load_snapshot_bytes(repository, sync_tree_id(repository, oid)?)?;
    validate_resources(bytes)
}

fn validated_snapshot(repository: &Repository, oid: Oid) -> Result<SnapshotData, HistoryError> {
    let snapshot = load_snapshot(repository, sync_tree_id(repository, oid)?)?;
    validate_resources(snapshot.bytes.clone())?;
    Ok(snapshot)
}

fn validate_resources(
    mut resources: BTreeMap<CanonicalRelativePath, Vec<u8>>,
) -> Result<(), HistoryError> {
    let format = CanonicalRelativePath::parse(FORMAT_PATH).expect("fixed format path");
    let codec = ProjectFormatCodec::default();
    let model = codec
        .decode_project(CanonicalInputSet {
            format_control: resources.remove(&format),
            resources,
        })
        .map_err(|error| corrupt(format!("invalid synced project: {error}")))?;
    let manifest_path = CanonicalRelativePath::parse("project.toml").expect("fixed manifest path");
    let styles_path = CanonicalRelativePath::parse("styles.css").expect("fixed stylesheet path");
    use parchmint_project_format::CanonicalResource;
    let Some(CanonicalResource::Manifest(manifest)) = model.resources.get(&manifest_path) else {
        return Err(corrupt("synced project has no manifest"));
    };
    let styles = match model.resources.get(&styles_path) {
        Some(CanonicalResource::Styles(styles)) => Some(styles),
        _ => None,
    };
    let domain = codec
        .decode_domain_project_with_styles(manifest, styles, Default::default())
        .map_err(|error| corrupt(format!("invalid synced project structure: {error}")))?;
    if let Some((project, paths)) = domain {
        project
            .validate()
            .map_err(|error| corrupt(format!("invalid synced project structure: {error}")))?;
        let documents: BTreeSet<_> = paths.documents.values().collect();
        let mut bodies = BTreeMap::new();
        for (id, path) in &paths.documents {
            let Some(CanonicalResource::Document(body)) = model.resources.get(path) else {
                return Err(corrupt("synced project is missing a declared document"));
            };
            bodies.insert(encode_hex(id.as_bytes()), body);
        }
        for (path, resource) in &model.resources {
            match resource {
                CanonicalResource::Document(_) if !documents.contains(path) => {
                    return Err(corrupt("synced project contains an unlisted document"));
                }
                CanonicalResource::Annotations(notes) => {
                    let body = bodies.get(notes.document_id()).ok_or_else(|| {
                        corrupt("synced annotations refer to an unlisted document")
                    })?;
                    notes.validate_ranges_in(body).map_err(|error| {
                        corrupt(format!("invalid synced document annotations: {error}"))
                    })?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn to_writes(resources: BTreeMap<CanonicalRelativePath, Vec<u8>>) -> Vec<StagedResource> {
    resources
        .into_iter()
        .map(|(path, bytes)| StagedResource {
            path: path.as_str().to_owned(),
            bytes,
        })
        .collect()
}

fn divergence(
    repository: &Repository,
    published: Oid,
    draft: Oid,
) -> Result<HistoryRelation, HistoryError> {
    let base = repository
        .merge_base(published, draft)
        .map_err(|error| corrupt_git("find local and remote common ancestry", error))?;
    Ok(HistoryRelation::Diverged {
        base: checkpoint_id(base),
        originals: CheckpointOriginals {
            published: checkpoint_id(published),
            draft: checkpoint_id(draft),
        },
    })
}

fn descends(repository: &Repository, tip: Oid, ancestor: Oid) -> Result<bool, HistoryError> {
    if tip == ancestor {
        return Ok(true);
    }
    repository
        .graph_descendant_of(tip, ancestor)
        .map_err(|error| corrupt_git("compare checkpoint ancestry", error))
}

fn install_root_id(path: &Path, identity: &str) -> Result<(), HistoryError> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .truncate(true)
        .write(true)
        .open(path)
        .map_err(|error| sync_error("replace staged identity", error))?;
    writeln!(file, "{identity}")
        .and_then(|()| file.sync_all())
        .map_err(|error| sync_error("flush staged identity", error))
}

fn is_github_repository_path(path: &str) -> bool {
    let component = |value: &str| {
        !value.is_empty()
            && value != "."
            && value != ".."
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    path.split_once('/')
        .is_some_and(|(owner, repo)| component(owner) && component(repo))
}

fn incoming_ref(remote: &str) -> String {
    format!("{INCOMING_PREFIX}{}", remote.trim_start_matches("refs/"))
}

fn retained_ref(oid: Oid) -> String {
    format!("{RETAINED_PREFIX}{oid}")
}

fn retain(repository: &Repository, oid: Oid) -> Result<(), HistoryError> {
    let reference = retained_ref(oid);
    if repository.refname_to_id(&reference) != Ok(oid) {
        repository
            .reference(&reference, oid, false, "Retain original checkpoint")
            .map_err(|error| storage_git("retain original checkpoint", error))?;
    }
    Ok(())
}

fn transfer_error(operation: &'static str) -> HistoryError {
    sync_error(
        operation,
        "Git transfer could not be confirmed. Check connectivity and repository access, then retry.",
    )
}

fn sync_error(operation: &'static str, reason: impl ToString) -> HistoryError {
    HistoryError::Storage {
        operation,
        reason: reason.to_string(),
    }
}
