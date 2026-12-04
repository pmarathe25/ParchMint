use super::*;
use parchmint_domain::{
    DocumentId, NodeId, Project, ProjectCommand, ProjectId, ResearchOriginal, ResearchSourceId,
    apply_project_command, encode_stable_id,
};
use parchmint_project_format::CanonicalProjectPathMap;
use parchmint_project_fs::{FsProjectRepository, ProjectLockLease};
use parchmint_project_repository::{ProjectPath, ProjectRepository};
use parchmint_save::{
    InMemoryCheckpointIntentStore, ProjectSaveCoordinator, SaveCoordinator, SavePriority,
    SaveRequest, SaveRevisionVector,
};

type Resources = BTreeMap<CanonicalRelativePath, Vec<u8>>;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

#[derive(Default)]
pub(super) struct TransferObservation {
    pub(super) lose_next_confirmation: AtomicBool,
    largest_download: AtomicUsize,
}

impl TransferObservation {
    pub(super) fn observe<'a>(&'a self, callbacks: &mut RemoteCallbacks<'a>) {
        callbacks.transfer_progress(|progress| {
            self.largest_download
                .fetch_max(progress.received_bytes(), Relaxed);
            true
        });
    }

    fn take_download_bytes(&self) -> usize {
        self.largest_download.swap(0, Relaxed)
    }
}

// libgit2's local push transport writes the negotiated pack directly into the
// bare remote. Its progress callback does not always report the byte count.
// Project paths must have no linked ancestors. On macOS the system temp
// directory commonly starts with /var, which links to /private/var.
fn project_tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
}

fn received_pack_bytes(remote: &Path) -> usize {
    fs::read_dir(remote.join("objects/pack"))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        .map(|entry| entry.metadata().unwrap().len() as usize)
        .sum()
}
const PROJECT: ProjectId = ProjectId::from_bytes([1; 16]);
const CHAPTER: DocumentId = DocumentId::from_bytes([2; 16]);
const CHAPTER_NODE: NodeId = NodeId::from_bytes([3; 16]);
const SOURCE: DocumentId = DocumentId::from_bytes([4; 16]);
const PDF: &[u8] = b"%PDF-1.7\r\n\0\xffoffline original";

enum Draft {
    Base,
    Deleted(CheckpointId),
    Rewritten,
}

fn fixture(draft: Draft) -> Resources {
    fixture_with_original(draft, PDF)
}

fn fixture_with_original(draft: Draft, original: &[u8]) -> Resources {
    let mut project = Project::new(PROJECT);
    let sibling = DocumentId::from_bytes([9; 16]);
    for command in [
        ProjectCommand::create_document(
            CHAPTER_NODE,
            CHAPTER,
            NodeId::manuscript_root(),
            0,
            "Departure",
        ),
        ProjectCommand::create_document(
            NodeId::from_bytes([8; 16]),
            sibling,
            NodeId::manuscript_root(),
            1,
            "Arrival",
        ),
        ProjectCommand::create_document(
            NodeId::from_bytes([5; 16]),
            SOURCE,
            NodeId::research_root(),
            0,
            "Map",
        ),
    ] {
        project = apply_project_command(&project, project.revision, command)
            .unwrap()
            .project;
    }
    let source = ResearchSourceId::from_bytes([6; 16]);
    project.research_originals.insert(
        source,
        ResearchOriginal {
            document: SOURCE,
            filename: "map.pdf".into(),
            media_type: "application/pdf".into(),
            source_url: None,
            retrieved_at_unix_seconds: 1,
            byte_length: original.len() as u64,
            sha256: *ContentHash::of_bytes(original).as_bytes(),
        },
    );
    let mut documents = BTreeMap::from([
        (SOURCE, "<p>Map</p>".into()),
        (sibling, "<p>Arrival.</p>".into()),
    ]);
    let mut annotations = BTreeMap::new();
    let codec = ProjectFormatCodec::default();
    if let Draft::Deleted(base) = draft {
        project = apply_project_command(
            &project,
            project.revision,
            ProjectCommand::delete_node_from_checkpoint(CHAPTER_NODE, 33, base),
        )
        .unwrap()
        .project;
    } else {
        let (line, note) = match draft {
            Draft::Rewritten => ("north", "The laptop draft follows the coast."),
            _ => ("south", "The first draft crosses the bridge."),
        };
        let block = "14141414141414141414141414141414";
        documents.insert(
            CHAPTER,
            format!(r#"<p data-block-id="{block}"><strong>{line}</strong></p>"#),
        );
        let json = format!(
            r#"{{"schema":"parchmint.annotation-sidecar/v1","document_id":"{}","threads":[{{"id":"12121212121212121212121212121212","resolved":false,"messages":[{{"id":"13131313131313131313131313131313","body":"{note}"}}],"anchor":{{"kind":"range","block_id":"{block}","start":0,"end":5,"quote":"{line}","context_before":"","context_after":"","orphaned":false}}}}]}}"#,
            encode_stable_id(CHAPTER.as_bytes())
        );
        annotations.insert(
            CHAPTER,
            codec
                .decode_annotations(json.as_bytes())
                .unwrap()
                .typed_threads()
                .unwrap(),
        );
    }
    let binary = CanonicalRelativePath::parse(format!(
        "research/originals/{}.bin",
        encode_stable_id(source.as_bytes())
    ))
    .unwrap();
    codec
        .encode_domain_project_with_annotations(
            &project,
            &documents,
            &annotations,
            &BTreeMap::from([(binary, original.to_vec())]),
            &CanonicalProjectPathMap::default(),
            &Default::default(),
        )
        .unwrap()
        .resources
        .into_iter()
        .map(|(path, resource)| (path, resource.bytes))
        .collect()
}

struct Device {
    store: Arc<Git2HistoryStore>,
    writer: Arc<FsAtomicWriter<NativeAtomicFileOps>>,
    _lease: ProjectLockLease,
}

impl Device {
    fn open(path: &Path, create: bool) -> Self {
        let path = UntrustedProjectPath::new(path);
        let files = NativeProjectFileSystem::new();
        let (root, lease) = if create {
            files.create_root(path)
        } else {
            files.acquire(path)
        }
        .unwrap();
        let store = Arc::new(Git2HistoryStore::new(root.clone()));
        if create {
            store.initialize(ProjectRootCapability::new(1)).unwrap();
        }
        Self {
            store,
            writer: Arc::new(FsAtomicWriter::new(NativeAtomicFileOps::new(root))),
            _lease: lease,
        }
    }

    fn save(
        &self,
        resources: &Resources,
        intent: u8,
        originals: Option<CheckpointOriginals>,
        category: CheckpointCategory,
    ) -> CheckpointId {
        let current = self
            .store
            .tip()
            .unwrap()
            .map(|id| self.store.preview(id).unwrap().resources)
            .unwrap_or_default();
        let deletes = current
            .keys()
            .filter(|path| !resources.contains_key(*path))
            .map(|path| path.as_str().into())
            .collect();
        let writes = AtomicWritePlan::with_deletions(to_writes(resources.clone()), deletes);
        let input = CheckpointInput {
            intent_hash: CheckpointIntentHash::from_bytes([intent; 32]),
            resources: resources
                .iter()
                .map(|(path, bytes)| (path.clone(), ContentHash::of_bytes(bytes)))
                .collect(),
            category,
            affected_documents: vec![CHAPTER],
            name: None,
            recorded_at_unix_millis: Some(intent.into()),
        };
        if let Some(originals) = originals {
            let staged = self.writer.stage(writes).unwrap();
            self.writer.commit(staged).unwrap();
            return self.store.checkpoint_combined(input, originals).unwrap();
        }
        let save = ProjectSaveCoordinator::new(
            PROJECT,
            self.writer.clone(),
            self.store.clone(),
            Arc::new(InMemoryCheckpointIntentStore::new()),
        )
        .unwrap();
        let revisions = SaveRevisionVector {
            project_revision: u64::from(intent).into(),
            open_documents: BTreeMap::new(),
            closed_resources: BTreeMap::new(),
            canonical_hashes: BTreeMap::new(),
            generation: u64::from(intent).into(),
        };
        save.request(SaveRequest::new(
            revisions,
            writes,
            input,
            SavePriority::Explicit,
        ))
        .unwrap()
        .wait()
        .unwrap()
        .checkpoint
    }

    fn snapshot(&self, id: CheckpointId) -> Resources {
        self.store
            .restore(id)
            .unwrap()
            .writes()
            .writes
            .iter()
            .map(|resource| {
                (
                    CanonicalRelativePath::parse(&resource.path).unwrap(),
                    resource.bytes.clone(),
                )
            })
            .collect()
    }
}

#[test]
fn remote_validation_rejects_out_of_bounds_live_notes_and_preserves_orphans() {
    let server = tempfile::tempdir().unwrap();
    Repository::init_bare(server.path()).unwrap();
    let remote = HistoryRemote::bare(server.path());
    let devices = project_tempdir();
    let author_root = devices.path().join("author");
    let author = Device::open(&author_root, true);
    let mut orphaned = fixture(Draft::Base);
    let annotations = CanonicalRelativePath::parse(format!(
        "annotations/{}.json",
        encode_stable_id(CHAPTER.as_bytes())
    ))
    .unwrap();
    let original = String::from_utf8(orphaned[&annotations].clone()).unwrap();
    let outside = original.replace("\"end\": 5", "\"end\": 100");
    assert_ne!(outside, original);
    orphaned.insert(
        annotations.clone(),
        outside
            .replace("\"orphaned\": false", "\"orphaned\": true")
            .into_bytes(),
    );
    let base = author.save(&orphaned, 1, None, CheckpointCategory::ExplicitSave);
    author
        .store
        .publish_remote(&remote, &author.store.fetch_remote(&remote).unwrap(), base)
        .unwrap();
    assert!(matches!(
        remote.inspect().unwrap(),
        RemoteHistoryInspection::Project { main, .. } if main == base
    ));

    let mut invalid = orphaned;
    invalid.insert(annotations, outside.into_bytes());
    let broken = author.save(&invalid, 2, None, CheckpointCategory::ExplicitSave);
    // An external writer can publish a Git-valid checkpoint without running
    // ParchMint's validation. Push through the adapter's transport directly.
    let repository = open_repository(&author_root).unwrap();
    let oid = |id| find_checkpoint_commit(&repository, id).unwrap().id();
    remote
        .publish(
            &repository,
            &[(MAIN_REF.into(), Some(oid(base)), Some(oid(broken)))],
        )
        .unwrap();
    let error = remote
        .open_project(&devices.path().join("reader"), None)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("note anchor ends outside its chapter"),
        "{error}"
    );
}

#[test]
fn stale_empty_observations_cannot_publish_two_unrelated_projects() {
    let server = tempfile::tempdir().unwrap();
    Repository::init_bare(server.path()).unwrap();
    let remote = HistoryRemote::bare(server.path());
    let devices = project_tempdir();
    let winner = Device::open(&devices.path().join("winner"), true);
    let contender = Device::open(&devices.path().join("contender"), true);
    let winner_tip = winner.save(
        &fixture(Draft::Base),
        1,
        None,
        CheckpointCategory::ExplicitSave,
    );
    let contender_tip = contender.save(
        &fixture(Draft::Rewritten),
        2,
        None,
        CheckpointCategory::ExplicitSave,
    );
    let winner_observed = winner.store.fetch_remote(&remote).unwrap();
    let contender_observed = contender.store.fetch_remote(&remote).unwrap();

    // Interrupt the winner as soon as it claims the repository, before it
    // publishes main. The unrelated writer still expects an empty remote.
    let root = winner.store.checked_root("test identity claim").unwrap();
    let repository = open_repository(&root).unwrap();
    let marker = write_identity(
        &repository,
        &repository_history_id(&repository).unwrap(),
        head_oid(&repository).unwrap().unwrap(),
    )
    .unwrap();
    remote
        .publish(&repository, &[(IDENTITY_REF.into(), None, Some(marker))])
        .unwrap();
    assert!(
        contender
            .store
            .publish_remote(&remote, &contender_observed, contender_tip)
            .is_err()
    );
    assert!(contender.store.fetch_remote(&remote).is_err());
    assert_eq!(
        remote.advertised(&repository).unwrap(),
        BTreeMap::from([(IDENTITY_REF.into(), marker)])
    );

    winner
        .store
        .publish_remote(&remote, &winner_observed, winner_tip)
        .unwrap();
    assert_eq!(
        remote.inspect().unwrap(),
        RemoteHistoryInspection::Project {
            main: winner_tip,
            drafts: vec![]
        }
    );
    assert_eq!(contender.store.tip().unwrap(), Some(contender_tip));
}

#[test]
fn a_chapter_edit_does_not_retransfer_a_shared_binary_in_either_direction() {
    let server = tempfile::tempdir().unwrap();
    Repository::init_bare(server.path()).unwrap();
    let remote = HistoryRemote::bare(server.path());
    let workspace = project_tempdir();
    let a = Device::open(&workspace.path().join("a"), true);
    let mut seed = 2026_u32;
    // Incompressible fixture so retransferring the binary is measurable.
    let original: Vec<_> = (0..1024 * 1024)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let initial = a.save(
        &fixture_with_original(Draft::Base, &original),
        1,
        None,
        CheckpointCategory::ExplicitSave,
    );
    a.store
        .publish_remote(&remote, &a.store.fetch_remote(&remote).unwrap(), initial)
        .unwrap();
    let b_path = workspace.path().join("b");
    remote.open_project(&b_path, None).unwrap();
    let b = Device::open(&b_path, false);
    let up = received_pack_bytes(server.path());
    let down = remote.test.take_download_bytes();
    assert!(
        up >= original.len() / 2 && down >= original.len() / 2,
        "initial bytes: up {up}, down {down}"
    );
    let changed = a.save(
        &fixture_with_original(Draft::Rewritten, &original),
        2,
        None,
        CheckpointCategory::ExplicitSave,
    );
    a.store
        .publish_remote(&remote, &a.store.fetch_remote(&remote).unwrap(), changed)
        .unwrap();
    assert_eq!(b.store.fetch_remote(&remote).unwrap().main(), Some(changed));
    let after_edit = received_pack_bytes(server.path());
    for bytes in [after_edit - up, remote.test.take_download_bytes()] {
        assert!(
            (1..original.len() / 8).contains(&bytes),
            "incremental transfer sent {bytes} bytes"
        );
    }
    a.store
        .publish_remote(&remote, &a.store.fetch_remote(&remote).unwrap(), changed)
        .unwrap();
    b.store.fetch_remote(&remote).unwrap();
    assert_eq!(received_pack_bytes(server.path()), after_edit);
    assert_eq!(remote.test.take_download_bytes(), 0);
}

#[test]
fn a_newer_recovery_branch_supersedes_the_draft_under_review() {
    let server = tempfile::tempdir().unwrap();
    Repository::init_bare(server.path()).unwrap();
    let remote = HistoryRemote::bare(server.path());
    let devices = project_tempdir();
    let a = Device::open(&devices.path().join("a"), true);
    let base = a.save(
        &fixture(Draft::Base),
        1,
        None,
        CheckpointCategory::ExplicitSave,
    );
    a.store
        .publish_remote(&remote, &a.store.fetch_remote(&remote).unwrap(), base)
        .unwrap();
    let b_path = devices.path().join("b");
    remote.open_project(&b_path, None).unwrap();
    let b = Device::open(&b_path, false);
    let d_path = devices.path().join("d");
    remote.open_project(&d_path, None).unwrap();
    let d = Device::open(&d_path, false);
    let main = a.save(
        &fixture(Draft::Deleted(base)),
        2,
        None,
        CheckpointCategory::StructuralChange,
    );
    a.store
        .publish_remote(&remote, &a.store.fetch_remote(&remote).unwrap(), main)
        .unwrap();
    let draft = b.save(
        &fixture(Draft::Rewritten),
        3,
        None,
        CheckpointCategory::ExplicitSave,
    );
    let original = CheckpointOriginals {
        published: main,
        draft,
    };
    let seen = b.store.fetch_remote(&remote).unwrap();
    b.store
        .back_up_originals(&remote, &seen, base, original)
        .unwrap();
    let seen = b.store.fetch_remote(&remote).unwrap();
    assert_eq!(b.store.review_newer_draft(&seen, draft).unwrap(), None);

    let c_path = devices.path().join("c");
    remote.open_project(&c_path, Some(draft)).unwrap();
    let c = Device::open(&c_path, false);
    let resources = fixture_with_original(Draft::Rewritten, b"%PDF-1.7 relocated research");
    let revised_draft = c.save(&resources, 4, None, CheckpointCategory::ExplicitSave);
    let originals = CheckpointOriginals {
        published: main,
        draft: revised_draft,
    };
    let seen = c.store.fetch_remote(&remote).unwrap();
    c.store
        .back_up_originals(&remote, &seen, base, originals)
        .unwrap();
    let independent = d.save(
        &fixture_with_original(Draft::Base, b"%PDF-1.7 independent research"),
        6,
        None,
        CheckpointCategory::ExplicitSave,
    );
    let seen = d.store.fetch_remote(&remote).unwrap();
    d.store
        .back_up_originals(
            &remote,
            &seen,
            base,
            CheckpointOriginals {
                published: main,
                draft: independent,
            },
        )
        .unwrap();

    let latest = b.store.fetch_remote(&remote).unwrap();
    let expected = HistoryRelation::Diverged { base, originals };
    assert_eq!(latest.main(), Some(main));
    assert_eq!(
        b.store.review_newer_draft(&latest, draft).unwrap(),
        Some(expected)
    );
    assert_eq!(b.store.compare_remote(&latest).unwrap(), expected);
    let combined = b
        .store
        .prepare_combined(
            originals,
            draft,
            CheckpointInput {
                intent_hash: CheckpointIntentHash::from_bytes([5; 32]),
                resources: resources
                    .iter()
                    .map(|(path, bytes)| (path.clone(), ContentHash::of_bytes(bytes)))
                    .collect(),
                category: CheckpointCategory::Combined,
                affected_documents: vec![CHAPTER],
                name: None,
                recorded_at_unix_millis: None,
            },
            resources,
        )
        .unwrap();
    assert_eq!(b.store.tip().unwrap(), Some(draft));
    let snapshot = b.store.sync_snapshot(combined).unwrap();
    let writes = AtomicWritePlan::with_deletions(
        snapshot.writes().writes.clone(),
        snapshot
            .deletions()
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect(),
    );
    b.writer.commit(b.writer.stage(writes).unwrap()).unwrap();
    b.store.adopt_remote(Some(draft), combined).unwrap();
    assert_eq!(b.store.originals(combined).unwrap(), Some(originals));
    b.store.publish_remote(&remote, &latest, combined).unwrap();

    let published = b.store.fetch_remote(&remote).unwrap();
    assert_eq!(
        b.store.review_drafts(&published).unwrap(),
        Some(HistoryRelation::Diverged {
            base,
            originals: CheckpointOriginals {
                published: combined,
                draft: independent
            },
        })
    );
    b.store.clean_resolved_drafts(&remote, &published).unwrap();
    assert_eq!(
        remote.inspect().unwrap(),
        RemoteHistoryInspection::Project {
            main: combined,
            drafts: vec![independent],
        }
    );
}

#[test]
fn both_offline_drafts_survive_device_loss_review_and_remote_branch_cleanup() {
    for deletion_published_first in [true, false] {
        for choose_deletion in [true, false] {
            recovery_round_trip(deletion_published_first, choose_deletion);
        }
    }
}

fn recovery_round_trip(deletion_first: bool, choose_deletion: bool) {
    let server = tempfile::tempdir().unwrap();
    Repository::init_bare(server.path()).unwrap();
    let remote = HistoryRemote::bare(server.path());
    let (originals, deleted, rewritten, deletion, rewrite) = {
        let a_dir = project_tempdir();
        let b_dir = project_tempdir();
        let a = Device::open(&a_dir.path().join("novel"), true);
        let base = a.save(
            &fixture(Draft::Base),
            1,
            None,
            CheckpointCategory::ExplicitSave,
        );
        a.store
            .publish_remote(&remote, &a.store.fetch_remote(&remote).unwrap(), base)
            .unwrap();
        let b_path = b_dir.path().join("novel");
        remote.open_project(&b_path, None).unwrap();
        let b = Device::open(&b_path, false);
        let deleted = a.save(
            &fixture(Draft::Deleted(base)),
            2,
            None,
            CheckpointCategory::StructuralChange,
        );
        let rewritten = b.save(
            &fixture(Draft::Rewritten),
            3,
            None,
            CheckpointCategory::ExplicitSave,
        );
        let (publisher, first, late) = if deletion_first {
            (&a, deleted, &b)
        } else {
            (&b, rewritten, &a)
        };
        publisher
            .store
            .publish_remote(
                &remote,
                &publisher.store.fetch_remote(&remote).unwrap(),
                first,
            )
            .unwrap();
        let seen = late.store.fetch_remote(&remote).unwrap();
        let HistoryRelation::Diverged {
            base: common,
            originals,
        } = late.store.compare_remote(&seen).unwrap()
        else {
            panic!("offline drafts should diverge")
        };
        assert_eq!(common, base);
        remote.test.lose_next_confirmation.store(true, Relaxed);
        assert!(
            late.store
                .back_up_originals(&remote, &seen, base, originals)
                .is_err()
        );
        // The writer retries after losing the acknowledgement of a successful transfer.
        let confirmed = late.store.fetch_remote(&remote).unwrap();
        late.store
            .back_up_originals(&remote, &confirmed, base, originals)
            .unwrap();
        let expected = (
            originals,
            deleted,
            rewritten,
            a.snapshot(deleted),
            b.snapshot(rewritten),
        );
        drop((a, b));
        a_dir
            .close()
            .expect("remove the first device's project and Git database");
        b_dir
            .close()
            .expect("remove the second device's project and Git database");
        expected
    }; // Both original devices and their object databases have been removed.

    let codec = ProjectFormatCodec::default();
    let manifest = CanonicalRelativePath::parse("project.toml").unwrap();
    let (removed, _) = codec
        .decode_domain_project(
            &codec.decode_manifest(&deletion[&manifest]).unwrap(),
            PROJECT,
        )
        .unwrap()
        .unwrap();
    assert!(removed.deleted.contains_key(&CHAPTER_NODE));
    let (_, paths) = codec
        .decode_domain_project(
            &codec.decode_manifest(&rewrite[&manifest]).unwrap(),
            PROJECT,
        )
        .unwrap()
        .unwrap();
    let chapter_path = &paths.documents[&CHAPTER];
    assert!(!deletion.contains_key(chapter_path));
    assert!(
        std::str::from_utf8(&rewrite[chapter_path])
            .unwrap()
            .contains("<strong>north</strong>")
    );
    let annotation_path = CanonicalRelativePath::parse(format!(
        "annotations/{}.json",
        encode_stable_id(CHAPTER.as_bytes())
    ))
    .unwrap();
    let notes = codec
        .decode_annotations(&rewrite[&annotation_path])
        .unwrap()
        .typed_threads()
        .unwrap();
    assert_eq!(
        notes[0].messages[0].body,
        "The laptop draft follows the coast."
    );
    assert!(
        std::str::from_utf8(&rewrite[&annotation_path])
            .unwrap()
            .contains("north")
    );
    assert!(rewrite.values().any(|bytes| bytes == PDF));
    assert!(deletion.values().any(|bytes| bytes == PDF));

    let RemoteHistoryInspection::Project { main, drafts } = remote.inspect().unwrap() else {
        panic!("missing remote project")
    };
    assert_eq!(main, originals.published);
    assert_eq!(drafts, [originals.draft]);
    let copies = project_tempdir();
    for (tip, expected) in [(deleted, &deletion), (rewritten, &rewrite)] {
        let path = copies.path().join(encode_stable_id(tip.as_bytes()));
        assert_eq!(remote.open_project(&path, Some(tip)).unwrap(), tip);
        verify_copy(&path, tip, expected);
    }

    let c_path = copies.path().join("resolution");
    remote.open_project(&c_path, None).unwrap();
    let c = Device::open(&c_path, false);
    let observed = c.store.fetch_remote(&remote).unwrap();
    assert!(
        matches!(c.store.review_drafts(&observed).unwrap(), Some(HistoryRelation::Diverged {originals: found, ..}) if found == originals)
    );
    let chosen = if choose_deletion { &deletion } else { &rewrite };
    let resolved = c.save(chosen, 4, Some(originals), CheckpointCategory::Combined);
    c.store
        .publish_remote(&remote, &observed, resolved)
        .unwrap();
    let published = c.store.fetch_remote(&remote).unwrap();
    c.store.clean_resolved_drafts(&remote, &published).unwrap();
    drop(c);
    // With only main and the project identity ref, the merge must own both originals.
    let bare = Repository::open_bare(server.path()).unwrap();
    assert_eq!(
        bare.references_glob("refs/heads/parchmint-recovery/*")
            .unwrap()
            .count(),
        0
    );
    let final_path = copies.path().join("replacement");
    remote.open_project(&final_path, None).unwrap();
    verify_copy(&final_path, resolved, chosen);
    let d = Device::open(&final_path, false);
    d.store
        .maintain(MaintenanceBudget::new(usize::MAX))
        .unwrap();
    assert_eq!(d.store.originals(resolved).unwrap(), Some(originals));
    for (tip, expected, intent) in [(deleted, &deletion, 5), (rewritten, &rewrite, 6)] {
        let original = d.snapshot(tip);
        assert_eq!(&original, expected);
        let restored = d.save(&original, intent, None, CheckpointCategory::Restoration);
        assert_eq!(d.snapshot(restored), original);
        assert_eq!(&d.snapshot(resolved), chosen);
    }
}

fn verify_copy(path: &Path, tip: CheckpointId, expected: &Resources) {
    for (resource, bytes) in expected {
        assert_eq!(
            fs::read(path.join(resource.as_str())).unwrap(),
            *bytes,
            "{}",
            resource.as_str()
        );
    }
    {
        let device = Device::open(path, false);
        assert_eq!(device.store.tip().unwrap(), Some(tip));
        assert_eq!(&device.snapshot(tip), expected);
    }
    FsProjectRepository::native()
        .open(ProjectPath::new(path))
        .expect("recovered project must pass the normal repository open");
}
