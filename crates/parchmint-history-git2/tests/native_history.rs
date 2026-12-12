use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use parchmint_history_api::{
    CheckpointCategory, HistoryError, HistoryPageQuery, HistoryReinitializeAvailability,
    HistoryStore, MaintenanceBudget,
};
use parchmint_project_fs::{
    FsError, NativeProjectFileSystem, ProjectFileSystem, UntrustedProjectPath,
};

mod common;

use common::{LockedProject, ProjectVersion, TEST_DOCUMENT, checkpoint, named_checkpoint};

const HELPER_MODE: &str = "PARCHMINT_HISTORY_GIT2_HELPER_MODE";
const HELPER_PATH: &str = "PARCHMINT_HISTORY_GIT2_HELPER_PATH";

#[test]
fn initialization_creates_private_linear_main_and_reopens_existing_history() {
    let project = LockedProject::new("initialize");
    let first_version = ProjectVersion::named("First draft");
    project.write(&first_version);
    let canonical_before = first_version.bytes();

    let store = project.store();
    let state = store
        .initialize(project.project.clone())
        .expect("new History should initialize");
    assert_eq!(state.project, project.project);
    assert_eq!(state.checkpoint_count, 0);
    assert_eq!(
        fs::read_to_string(project.path.join(".git/HEAD"))
            .expect("embedded repository should have HEAD"),
        "ref: refs/heads/main\n"
    );
    let config = fs::read_to_string(project.path.join(".git/config"))
        .expect("embedded repository should have local configuration");
    assert!(
        !config.contains("[remote "),
        "History must not configure remotes"
    );
    assert!(config.contains("filemode = false"));
    assert!(config.contains("autocrlf = false"));
    assert!(config.contains("symlinks = false"));
    for (path, bytes) in canonical_before {
        assert_eq!(project.read(&path), bytes, "initialize changed {path}");
    }

    let first = checkpoint(&store, 1, &first_version, CheckpointCategory::ExplicitSave)
        .expect("first checkpoint should commit");
    drop(store);

    let reopened = project.store();
    let reopened_state = reopened
        .initialize(project.project.clone())
        .expect("existing History should reopen");
    assert_eq!(reopened_state.checkpoint_count, 1);
    assert_eq!(
        reopened
            .list(HistoryPageQuery::newest_first(10))
            .expect("reopened History should list")
            .checkpoints[0]
            .id,
        first
    );
}

#[test]
fn checkpoints_are_idempotent_and_named_unchanged_snapshots_are_committed() {
    let project = LockedProject::new("checkpoint");
    let version = ProjectVersion::named("Stable draft");
    project.write(&version);
    let excluded: [(&str, &[u8]); 6] = [
        (".parchmint/recovery/pending.bin", b"recovery"),
        (".parchmint/cache/search.sqlite", b"cache"),
        (
            ".parchmint/assistant/conversations.json",
            b"private conversations",
        ),
        (".parchmint/workspace-layout.json", b"workspace"),
        (".parchmint/appearance.json", b"appearance"),
        (".parchmint/global-dictionary.txt", b"global"),
    ];
    for (path, bytes) in excluded {
        let target = project.path.join(path);
        fs::create_dir_all(target.parent().expect("excluded file should have a parent"))
            .expect("excluded file parent should be created");
        fs::write(target, bytes).expect("excluded fixture should be written");
    }
    let store = project.initialize();

    let mut forbidden_resources = version.hashes();
    let existing_hash = *forbidden_resources
        .values()
        .next()
        .expect("canonical fixture should not be empty");
    forbidden_resources.insert(
        parchmint_project_format::CanonicalRelativePath::parse(".parchmint/recovery/pending.bin")
            .expect("recovery fixture path should be syntactically canonical"),
        existing_hash,
    );
    assert!(matches!(
        store.checkpoint(parchmint_history_api::CheckpointInput {
            intent_hash: parchmint_history_api::CheckpointIntentHash::from_bytes([0; 32]),
            resources: forbidden_resources,
            category: CheckpointCategory::ExplicitSave,
            affected_documents: vec![TEST_DOCUMENT],
            name: None,
            recorded_at_unix_millis: Some(1_725_000_000_000),
        }),
        Err(HistoryError::InvalidInput { .. })
    ));

    let omitted = project.path.join("manuscript/omitted.html");
    fs::write(&omitted, b"<p>omitted canonical resource</p>\n")
        .expect("omitted canonical fixture should be written");
    assert!(matches!(
        checkpoint(&store, 0, &version, CheckpointCategory::ExplicitSave),
        Err(HistoryError::InvalidInput { .. })
    ));
    fs::remove_file(omitted).expect("omitted canonical fixture should be removed");

    let save = checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave)
        .expect("checkpoint should commit");
    assert_eq!(
        checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave)
            .expect("identical checkpoint intent should be idempotent"),
        save
    );
    let named = named_checkpoint(&store, 2, &version, "Before restructuring")
        .expect("an unchanged named snapshot should create an empty commit");
    assert_ne!(named, save);

    let page = store
        .list(HistoryPageQuery::newest_first(10))
        .expect("History should list");
    assert_eq!(page.checkpoints.len(), 2);
    assert_eq!(page.checkpoints[0].id, named);
    assert_eq!(page.checkpoints[0].sequence, 2);
    assert_eq!(page.checkpoints[0].recorded_at_unix_millis, Some(2));
    assert_eq!(
        page.checkpoints[0]
            .name
            .as_ref()
            .expect("named checkpoint should retain its name")
            .as_str(),
        "Before restructuring"
    );
    assert_eq!(page.checkpoints[1].id, save);
    assert_eq!(page.checkpoints[1].sequence, 1);
    assert_eq!(page.checkpoints[1].recorded_at_unix_millis, Some(1));
    let preview = store.preview(save).expect("checkpoint should preview");
    assert_eq!(preview.resources, version.hashes());
    let paths = store
        .preview_resource_paths(save)
        .expect("checkpoint paths should preview without materializing every resource");
    assert_eq!(paths.checkpoint.id, save);
    assert_eq!(
        paths.resource_paths,
        version.hashes().into_keys().collect::<Vec<_>>()
    );
    let restore = store.restore(save).expect("checkpoint should restore");
    let restore_paths: Vec<_> = restore
        .writes()
        .writes
        .iter()
        .map(|write| write.path.as_str())
        .collect();
    assert!(restore_paths.iter().all(|path| {
        !path.starts_with(".parchmint/recovery/")
            && !path.starts_with(".parchmint/cache/")
            && !path.starts_with(".parchmint/assistant/")
            && !path.contains("workspace")
            && !path.contains("appearance")
            && !path.contains("global-dictionary")
    }));
}

#[test]
fn unchanged_ordinary_saves_reuse_the_current_checkpoint() {
    let project = LockedProject::new("unchanged-save");
    let version = ProjectVersion::named("Stable draft");
    project.write(&version);
    let store = project.initialize();

    let initial = checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave)
        .expect("initial checkpoint should commit");
    let unchanged_autosave = checkpoint(&store, 2, &version, CheckpointCategory::Autosave)
        .expect("unchanged autosave should reuse the current checkpoint");
    let unchanged_structural =
        checkpoint(&store, 3, &version, CheckpointCategory::StructuralChange)
            .expect("unchanged structural save should reuse the current checkpoint");

    assert_eq!(unchanged_autosave, initial);
    assert_eq!(unchanged_structural, initial);
    assert_eq!(
        store
            .list(HistoryPageQuery::newest_first(10))
            .expect("History should list")
            .checkpoints
            .len(),
        1
    );

    let milestone = named_checkpoint(&store, 4, &version, "Ready to share")
        .expect("named milestone should remain an intentional marker");
    assert_ne!(milestone, initial);
    assert_eq!(
        store
            .list(HistoryPageQuery::newest_first(10))
            .expect("History should list")
            .checkpoints
            .len(),
        2
    );
}

#[test]
fn bookkeeping_only_saves_do_not_create_history_but_authored_manifest_edits_do() {
    let project = LockedProject::new("bookkeeping-save");
    let version = |revision, title: &str| {
        ProjectVersion::named("Stable draft").with_manifest_suffix(&format!(
            "\n[project]\ntitle = {title:?}\nrevision = {revision}\n\
             [parchmint-persistence]\nrecovery-project-revision = {revision}\n\
             save-identity = \"save-{revision}\"\n\
             [parchmint-persistence.document-revisions]\nchapter = {revision}\n"
        ))
    };
    let first = version(1, "A book");
    project.write(&first);
    let store = project.initialize();
    let initial = checkpoint(&store, 1, &first, CheckpointCategory::ExplicitSave).unwrap();
    let bookkeeping = version(9, "A book");
    project.write(&bookkeeping);
    for (intent, category) in [
        (2, CheckpointCategory::Autosave),
        (3, CheckpointCategory::StructuralChange),
        (4, CheckpointCategory::ExplicitSave),
        (6, CheckpointCategory::Restoration),
    ] {
        assert_eq!(
            checkpoint(&store, intent, &bookkeeping, category).unwrap(),
            initial
        );
    }
    assert_eq!(
        fs::read(project.path.join("project.toml")).unwrap(),
        bookkeeping.bytes()
            [&parchmint_project_format::CanonicalRelativePath::parse("project.toml").unwrap()]
    );
    let renamed = version(10, "A different book");
    project.write(&renamed);
    let changed = checkpoint(&store, 5, &renamed, CheckpointCategory::StructuralChange).unwrap();
    assert_ne!(changed, initial);
    assert_eq!(
        store
            .list(HistoryPageQuery::newest_first(10))
            .unwrap()
            .checkpoints
            .len(),
        2
    );
}

#[test]
fn legacy_empty_versions_are_hidden_without_rewriting_history() {
    let project = LockedProject::new("legacy-empty-history");
    let first = ProjectVersion::named("First draft");
    project.write(&first);
    let store = project.initialize();
    let initial = checkpoint(&store, 1, &first, CheckpointCategory::ExplicitSave).unwrap();
    let repository = git2::Repository::open(&project.path).unwrap();
    let parent = repository.head().unwrap().peel_to_commit().unwrap();
    let message = parent
        .message()
        .unwrap()
        .replace("sequence=1", "sequence=2")
        .replace(&"01".repeat(32), &"02".repeat(32));
    let legacy = repository
        .commit(
            Some("refs/heads/main"),
            &parent.author(),
            &parent.committer(),
            &message,
            &parent.tree().unwrap(),
            &[&parent],
        )
        .unwrap();
    let second = ProjectVersion::named("Second draft");
    project.write(&second);
    let changed = checkpoint(&store, 3, &second, CheckpointCategory::Autosave).unwrap();
    let first_page = store.list(HistoryPageQuery::newest_first(1)).unwrap();
    assert_eq!(first_page.checkpoints[0].id, changed);
    let mut query = HistoryPageQuery::newest_first(1);
    query.cursor = first_page.next_cursor;
    let second_page = store.list(query).unwrap();
    assert_eq!(second_page.checkpoints[0].id, initial);
    assert!(second_page.next_cursor.is_none());
    assert!(
        repository.find_commit(legacy).is_ok(),
        "old objects remain intact"
    );
    assert_eq!(
        repository
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .parent_id(0)
            .unwrap(),
        legacy
    );
}

#[test]
fn checkpoint_resource_bytes_are_immutable_and_survive_reopen() {
    let project = LockedProject::new("resource-read-reopen");
    let first = ProjectVersion::named("Checkpoint body");
    project.write(&first);
    let store = project.initialize();
    let checkpoint = checkpoint(&store, 1, &first, CheckpointCategory::ExplicitSave)
        .expect("checkpoint should commit");
    let document_path = first
        .bytes()
        .into_keys()
        .find(|path| path.as_str().ends_with(".html"))
        .expect("fixture should contain a document");
    let expected = first.bytes()[&document_path].clone();

    project.write(&ProjectVersion::named("Current body"));
    drop(store);

    let reopened = project.store();
    reopened
        .initialize(project.project.clone())
        .expect("History should reopen");
    let resource = reopened
        .read_resource(checkpoint, &document_path)
        .expect("checkpoint resource should remain readable");
    assert_eq!(resource.checkpoint, checkpoint);
    assert_eq!(resource.path, document_path);
    assert_eq!(resource.bytes, expected);
    assert_eq!(resource.content_hash, first.hashes()[&resource.path]);
}

#[test]
fn checkpoint_retries_return_the_original_after_the_project_advances() {
    let project = LockedProject::new("checkpoint-retry");
    let first = ProjectVersion::named("First draft");
    let second = ProjectVersion::named("Second draft");
    project.write(&first);
    let store = project.initialize();

    let original = checkpoint(&store, 1, &first, CheckpointCategory::ExplicitSave)
        .expect("first checkpoint should commit");
    project.write(&second);
    checkpoint(&store, 2, &second, CheckpointCategory::ExplicitSave)
        .expect("later checkpoint should commit");

    assert_eq!(
        checkpoint(&store, 1, &first, CheckpointCategory::ExplicitSave)
            .expect("a completed intent retry should be idempotent"),
        original
    );
}

#[test]
fn first_page_can_be_read_without_loading_a_distant_ancestor() {
    let project = LockedProject::new("paged-ancestor");
    let store = project.initialize();
    let mut oldest = String::new();
    let mut latest = None;
    for index in 1..=8 {
        let version = ProjectVersion::named(&format!("Chapter {index}"));
        project.write(&version);
        latest =
            Some(checkpoint(&store, index, &version, CheckpointCategory::ExplicitSave).unwrap());
        if index == 1 {
            oldest = git2::Repository::open(&project.path)
                .unwrap()
                .refname_to_id("refs/heads/main")
                .unwrap()
                .to_string();
        }
    }
    let (directory, file) = oldest.split_at(2);
    let old_object = project.path.join(".git/objects").join(directory).join(file);
    make_writable(&old_object);
    fs::write(old_object, b"damaged fixture object").unwrap();
    let page = store.list(HistoryPageQuery::newest_first(1)).unwrap();
    assert_eq!(Some(page.checkpoints[0].id), latest);
    assert!(page.next_cursor.is_some());
    assert!(store.list(HistoryPageQuery::newest_first(16)).is_err());
}

#[test]
fn newest_first_order_and_cursor_continuation_stay_stable_after_an_append() {
    let project = LockedProject::new("ordering");
    let store = project.initialize();
    let versions = [
        ProjectVersion::named("One"),
        ProjectVersion::named("Two"),
        ProjectVersion::named("Three"),
        ProjectVersion::named("Four"),
    ];
    let mut ids = Vec::new();
    for (index, version) in versions[..3].iter().enumerate() {
        project.write(version);
        ids.push(
            checkpoint(
                &store,
                index as u8 + 1,
                version,
                CheckpointCategory::Autosave,
            )
            .expect("ordered checkpoint should commit"),
        );
    }

    let first_page = store
        .list(HistoryPageQuery::newest_first(2))
        .expect("first page should list");
    assert_eq!(
        first_page
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.id)
            .collect::<Vec<_>>(),
        vec![ids[2], ids[1]]
    );
    assert_eq!(
        first_page
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.sequence)
            .collect::<Vec<_>>(),
        vec![3, 2]
    );

    project.write(&versions[3]);
    let fourth = checkpoint(&store, 4, &versions[3], CheckpointCategory::Autosave)
        .expect("new checkpoint should append");
    let continuation = store
        .list(HistoryPageQuery {
            cursor: first_page.next_cursor,
            limit: 2,
            affected_document: None,
        })
        .expect("an issued cursor should keep its original continuation");
    assert_eq!(
        continuation
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.id)
            .collect::<Vec<_>>(),
        vec![ids[0]]
    );
    assert!(continuation.next_cursor.is_none());

    let all = store
        .list(HistoryPageQuery::newest_first(10))
        .expect("complete History should list");
    assert_eq!(
        all.checkpoints
            .iter()
            .map(|checkpoint| checkpoint.id)
            .collect::<Vec<_>>(),
        vec![fourth, ids[2], ids[1], ids[0]]
    );
    assert!(
        all.checkpoints
            .iter()
            .all(|summary| summary.affected_documents == [TEST_DOCUMENT])
    );
}

#[test]
fn document_history_keeps_named_milestones_with_stable_pagination() {
    use parchmint_history_api::{CheckpointInput, CheckpointIntentHash, SnapshotName};

    let project = LockedProject::new("document-milestone");
    let version = ProjectVersion::named("Draft");
    project.write(&version);
    let store = project.initialize();
    let first = checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave).unwrap();
    let milestone = store
        .checkpoint(CheckpointInput {
            intent_hash: CheckpointIntentHash::from_bytes([2; 32]),
            resources: version.hashes(),
            category: CheckpointCategory::NamedSnapshot,
            affected_documents: Vec::new(),
            name: Some(SnapshotName::new("Milestone").unwrap()),
            recorded_at_unix_millis: Some(2),
        })
        .unwrap();
    let page = store
        .list(HistoryPageQuery {
            cursor: None,
            limit: 1,
            affected_document: Some(TEST_DOCUMENT),
        })
        .unwrap();
    assert_eq!(page.checkpoints[0].id, milestone);
    assert!(page.checkpoints[0].affected_documents.is_empty());
    let next = store
        .list(HistoryPageQuery {
            cursor: page.next_cursor,
            limit: 1,
            affected_document: Some(TEST_DOCUMENT),
        })
        .unwrap();
    assert_eq!(next.checkpoints[0].id, first);
    assert!(next.next_cursor.is_none());
}

#[test]
fn restore_returns_a_complete_plan_without_mutating_files_or_rewinding_history() {
    let project = LockedProject::new("restore");
    let first_version = ProjectVersion::named("First draft");
    let second_version = ProjectVersion::named("Second draft");
    let current_version = ProjectVersion::named("Unsaved current draft");
    project.write(&first_version);
    let store = project.initialize();
    let source = checkpoint(&store, 1, &first_version, CheckpointCategory::ExplicitSave)
        .expect("source checkpoint should commit");
    project.write(&second_version);
    let second = checkpoint(&store, 2, &second_version, CheckpointCategory::ExplicitSave)
        .expect("second checkpoint should commit");
    project.write(&current_version);
    let obsolete = project.path.join("manuscript/obsolete.html");
    fs::write(&obsolete, b"<p>obsolete</p>\n").expect("obsolete canonical file should be written");
    let before_restore = store
        .list(HistoryPageQuery::newest_first(10))
        .expect("History should list before restore");

    let plan = store
        .restore(source)
        .expect("whole-project restore plan should load");
    assert_eq!(plan.source(), source);
    assert_eq!(plan.resources(), &first_version.hashes());
    let writes: BTreeMap<_, _> = plan
        .writes()
        .writes
        .iter()
        .map(|write| (write.path.clone(), write.bytes.clone()))
        .collect();
    let expected_writes: BTreeMap<_, _> = first_version
        .bytes()
        .into_iter()
        .map(|(path, bytes)| (path.as_str().to_owned(), bytes))
        .collect();
    assert_eq!(writes, expected_writes);
    assert_eq!(
        plan.deletions(),
        &[
            parchmint_project_format::CanonicalRelativePath::parse("manuscript/obsolete.html")
                .expect("obsolete path should be canonical")
        ]
    );
    for (path, bytes) in current_version.bytes() {
        assert_eq!(project.read(&path), bytes, "restore changed current {path}");
    }
    assert_eq!(
        store
            .list(HistoryPageQuery::newest_first(10))
            .expect("History should remain listable"),
        before_restore
    );

    for write in &plan.writes().writes {
        fs::write(project.path.join(&write.path), &write.bytes)
            .expect("normal save path should apply restore write");
    }
    for deletion in plan.deletions() {
        fs::remove_file(project.path.join(deletion.as_str()))
            .expect("normal save path should apply restore deletion");
    }
    let restoration = checkpoint(&store, 3, &first_version, CheckpointCategory::Restoration)
        .expect("applied restore should append a restoration checkpoint");
    let after_restore = store
        .list(HistoryPageQuery::newest_first(10))
        .expect("History should list after restoration checkpoint");
    assert_eq!(after_restore.checkpoints[0].id, restoration);
    assert_eq!(after_restore.checkpoints[1].id, second);
    assert_eq!(after_restore.checkpoints[2].id, source);
    assert_eq!(
        store
            .preview(source)
            .expect("source checkpoint should remain reachable")
            .resources,
        first_version.hashes()
    );
}

#[test]
fn a_corrupt_git_object_is_reported_without_touching_current_files_or_other_projects() {
    let damaged_project = LockedProject::new("corrupt");
    let saved = ProjectVersion::named("Saved draft");
    let current = ProjectVersion::named("Current readable draft");
    damaged_project.write(&saved);
    let damaged_store = damaged_project.initialize();
    let checkpoint_id = checkpoint(&damaged_store, 1, &saved, CheckpointCategory::ExplicitSave)
        .expect("checkpoint should commit before corruption");
    damaged_project.write(&current);

    let healthy_project = LockedProject::new("corrupt-isolation");
    let healthy_version = ProjectVersion::named("Independent project");
    healthy_project.write(&healthy_version);
    let healthy_store = healthy_project.initialize();
    let healthy_id = checkpoint(
        &healthy_store,
        1,
        &healthy_version,
        CheckpointCategory::ExplicitSave,
    )
    .expect("independent checkpoint should commit");

    corrupt_head_object(&damaged_project.path);
    assert!(matches!(
        damaged_store.preview(checkpoint_id),
        Err(HistoryError::CorruptHistory { .. })
    ));
    assert!(matches!(
        damaged_store.verify(),
        Err(HistoryError::CorruptHistory { .. })
    ));
    for (path, bytes) in current.bytes() {
        assert_eq!(
            damaged_project.read(&path),
            bytes,
            "corrupt History changed current {path}"
        );
    }
    assert_eq!(
        healthy_store
            .preview(healthy_id)
            .expect("another project's History should remain readable")
            .resources,
        healthy_version.hashes()
    );
}

#[test]
fn app_managed_corrupt_history_can_be_preserved_and_reinitialized_explicitly() {
    let project = LockedProject::new("corrupt-reinitialize");
    let saved = ProjectVersion::named("Saved before corruption");
    let current = ProjectVersion::named("Current canonical state");
    project.write(&saved);
    let store = project.initialize();
    checkpoint(&store, 1, &saved, CheckpointCategory::ExplicitSave)
        .expect("checkpoint should commit before corruption");
    project.write(&current);
    corrupt_head_object(&project.path);

    assert_eq!(
        store
            .reinitialize_availability()
            .expect("reinitialization availability should be typed"),
        HistoryReinitializeAvailability::Ready {
            preserves_existing: true,
        }
    );
    let report = store
        .reinitialize(project.project.clone())
        .expect("explicit reinitialization should preserve damaged app History");
    assert_eq!(report.state.checkpoint_count, 0);
    let preserved = report
        .preserved_history
        .expect("damaged History should be preserved");
    assert!(project.path.join(&preserved).is_dir());
    assert!(matches!(
        store.reinitialize_availability(),
        Ok(HistoryReinitializeAvailability::NotNeeded)
    ));
    assert!(
        store
            .list(HistoryPageQuery::newest_first(10))
            .expect("new History should be readable")
            .checkpoints
            .is_empty()
    );
    for (path, bytes) in current.bytes() {
        assert_eq!(project.read(&path), bytes, "reinitialize changed {path}");
    }
}

#[test]
fn stale_git_lock_recovery_requires_the_current_project_lock_owner() {
    let mut project = LockedProject::new("stale-lock");
    let first_version = ProjectVersion::named("Before interruption");
    let second_version = ProjectVersion::named("After recovery");
    project.write(&first_version);
    let store = project.initialize();
    checkpoint(&store, 1, &first_version, CheckpointCategory::ExplicitSave)
        .expect("first checkpoint should commit");

    assert!(matches!(
        NativeProjectFileSystem::new().acquire(UntrustedProjectPath::new(project.path.clone())),
        Err(FsError::Locked { .. })
    ));
    let git_lock = project.path.join(".git/index.lock");
    fs::write(&git_lock, b"interrupted owner").expect("stale Git lock should be simulated");
    project.write(&second_version);
    project.release_lock();

    assert!(
        store
            .checkpoint(parchmint_history_api::CheckpointInput {
                intent_hash: parchmint_history_api::CheckpointIntentHash::from_bytes([2; 32]),
                resources: second_version.hashes(),
                category: CheckpointCategory::ExplicitSave,
                affected_documents: vec![TEST_DOCUMENT],
                name: None,
                recorded_at_unix_millis: Some(1_725_000_000_000),
            })
            .is_err()
    );
    assert!(
        git_lock.exists(),
        "a former owner must not remove the Git lock"
    );

    project.reacquire();
    let recovered = project.store();
    let state = recovered
        .initialize(project.project.clone())
        .expect("the current project owner should recover stale Git locks");
    assert_eq!(state.checkpoint_count, 1);
    let resumed = checkpoint(
        &recovered,
        2,
        &second_version,
        CheckpointCategory::ExplicitSave,
    )
    .expect("checkpointing should continue after stale-lock recovery");
    assert!(!git_lock.exists(), "recovered Git lock should be removed");
    assert_eq!(
        recovered
            .list(HistoryPageQuery::newest_first(10))
            .expect("recovered History should list")
            .checkpoints[0]
            .id,
        resumed
    );
}

#[test]
fn stale_main_reference_lock_is_recovered_inside_history() {
    let project = LockedProject::new("stale-main-lock");
    let version = ProjectVersion::named("Before interruption");
    project.write(&version);
    let store = project.initialize();
    checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave)
        .expect("first checkpoint should commit");

    let git_lock = project.path.join(".git/refs/heads/main.lock");
    fs::write(&git_lock, b"interrupted owner").expect("stale main lock should be simulated");
    let state = store
        .initialize(project.project.clone())
        .expect("the project owner should recover a nested stale lock");

    assert_eq!(state.checkpoint_count, 1);
    assert!(!git_lock.exists(), "nested stale lock should be removed");
}

#[cfg(any(unix, windows))]
#[test]
fn stale_lock_recovery_rejects_symlinked_parent_directories() {
    for symlinked_parent in ["refs", "refs/heads"] {
        let project = LockedProject::new(&format!(
            "stale-lock-symlink-{}",
            symlinked_parent.replace('/', "-")
        ));
        let store = project.initialize();
        let external = tempfile::tempdir().expect("external directory should be created");
        let victim_parent = if symlinked_parent == "refs" {
            let heads = external.path().join("heads");
            fs::create_dir(&heads).expect("external heads directory should be created");
            heads
        } else {
            external.path().to_path_buf()
        };
        let victim = victim_parent.join("main.lock");
        fs::write(&victim, b"external victim").expect("external victim should be created");

        let link = project.path.join(".git").join(symlinked_parent);
        fs::remove_dir_all(&link).expect("Git lock parent should be replaceable in the fixture");
        create_directory_symlink(external.path(), &link);

        assert!(matches!(
            store.initialize(project.project.clone()),
            Err(HistoryError::CorruptHistory { .. })
        ));
        assert_eq!(
            fs::read(&victim).expect("external victim should remain readable"),
            b"external victim"
        );
    }
}

#[test]
fn embedded_history_identity_must_match_the_project_root() {
    let project = LockedProject::new("history-identity");
    let version = ProjectVersion::named("Bound draft");
    project.write(&version);
    let store = project.initialize();
    checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave)
        .expect("checkpoint should commit before identity damage");

    let config_path = project.path.join(".git/config");
    let config = fs::read_to_string(&config_path).expect("History config should be readable");
    let history_id = fs::read_to_string(project.path.join(".parchmint/root-id"))
        .expect("project identity should be readable");
    let damaged = config.replace(history_id.trim(), "ffffffffffffffff");
    assert_ne!(
        damaged, config,
        "History identity should be present in config"
    );
    fs::write(config_path, damaged).expect("History identity should be damaged");

    assert!(matches!(
        project.store().initialize(project.project.clone()),
        Err(HistoryError::CorruptHistory { .. })
    ));
}

#[test]
fn line_endings_are_normalized_without_changing_checkpoint_identity() {
    let project = LockedProject::new("line-endings");
    let version = ProjectVersion::named("Portable draft");
    project.write_crlf(&version);
    let store = project.initialize();

    let crlf_checkpoint = checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave)
        .expect("CRLF working files should match canonical hashes");
    let preview = store
        .preview(crlf_checkpoint)
        .expect("portable checkpoint should preview");
    assert_eq!(preview.resources, version.hashes());
    let restore = store
        .restore(crlf_checkpoint)
        .expect("portable checkpoint should restore");
    for write in &restore.writes().writes {
        if write.path != ".parchmint/format-version" {
            assert!(
                !write.bytes.windows(2).any(|window| window == b"\r\n"),
                "restored canonical bytes should use LF: {}",
                write.path
            );
        }
    }

    project.write(&version);
    let named = named_checkpoint(&store, 2, &version, "Portable marker")
        .expect("LF files should produce the same tree and allow a named empty commit");
    let page = store
        .list(HistoryPageQuery::newest_first(10))
        .expect("portable History should list");
    assert_eq!(page.checkpoints[0].id, named);
    assert_eq!(page.checkpoints[1].id, crlf_checkpoint);
}

#[test]
fn research_originals_are_checkpointed_and_restored_byte_for_byte() {
    use parchmint_project_format::CanonicalRelativePath;

    let project = LockedProject::new("opaque-original");
    let path = "research/originals/0123456789abcdef0123456789abcdef.bin";
    let original = b"original\r\nbytes\x00\xff\r\nend";
    let version = ProjectVersion::named("Original research").with_opaque_resource(path, original);
    project.write(&version);
    let store = project.initialize();
    let checkpoint_id = checkpoint(&store, 1, &version, CheckpointCategory::ExplicitSave).unwrap();
    let path = CanonicalRelativePath::parse(path).unwrap();
    assert_eq!(
        store.read_resource(checkpoint_id, &path).unwrap().bytes,
        original
    );
    let changed = ProjectVersion::named("Changed research")
        .with_opaque_resource(path.as_str(), b"changed\r\nbytes\0");
    project.write(&changed);
    checkpoint(&store, 2, &changed, CheckpointCategory::ExplicitSave).unwrap();
    let restore = store.restore(checkpoint_id).unwrap();
    let restored = restore
        .writes()
        .writes
        .iter()
        .find(|write| write.path == path.as_str())
        .unwrap();
    assert_eq!(restored.bytes, original);
    store.verify().unwrap();
}

#[test]
fn maintenance_honors_its_object_budget_and_retains_every_checkpoint() {
    let project = LockedProject::new("maintenance");
    let store = project.initialize();
    for index in 1..=3 {
        let version = ProjectVersion::named(&format!("Draft {index}"));
        project.write(&version);
        checkpoint(&store, index, &version, CheckpointCategory::Autosave)
            .expect("maintenance fixture checkpoint should commit");
    }

    let no_work = store
        .maintain(MaintenanceBudget::new(0))
        .expect("zero-budget maintenance should be a no-op");
    assert_eq!(no_work.checked_objects, 0);
    assert_eq!(no_work.retained_checkpoints, 3);
    let loose_before = loose_object_count(&project.path);

    let bounded = store
        .maintain(MaintenanceBudget::new(1))
        .expect("bounded maintenance should complete");
    assert_eq!(bounded.checked_objects, 1);
    assert_eq!(bounded.retained_checkpoints, 3);
    assert_eq!(loose_object_count(&project.path) + 1, loose_before);
    let pack_directory = project.path.join(".git/objects/pack");
    let pack_files: Vec<_> = fs::read_dir(pack_directory)
        .expect("maintenance pack directory should exist")
        .map(|entry| {
            entry
                .expect("maintenance pack entry should be readable")
                .path()
        })
        .collect();
    assert!(pack_files.iter().any(|path| {
        path.extension()
            .is_some_and(|extension| extension == "pack")
    }));
    assert!(
        pack_files
            .iter()
            .any(|path| path.extension().is_some_and(|extension| extension == "idx"))
    );
    assert_eq!(
        store
            .list(HistoryPageQuery::newest_first(10))
            .expect("maintenance must retain History")
            .checkpoints
            .len(),
        3
    );
}

#[test]
fn embedded_history_needs_neither_a_git_executable_nor_network_transport() {
    let mut project = LockedProject::new("offline");
    let version = ProjectVersion::named("Offline draft");
    project.write(&version);
    project.release_lock();

    let missing_tools = project.path.join("missing-tools");
    let status = Command::new(env::current_exe().expect("test executable should be available"))
        .args(["--exact", "embedded_history_helper", "--nocapture"])
        .env(HELPER_MODE, "checkpoint")
        .env(HELPER_PATH, &project.path)
        .env("PATH", &missing_tools)
        .env("GIT_EXEC_PATH", &missing_tools)
        .env("GIT_PROXY_COMMAND", &missing_tools)
        .status()
        .expect("embedded History helper should start");
    assert!(
        status.success(),
        "History should work with Git and network helpers unavailable"
    );

    let config = fs::read_to_string(project.path.join(".git/config"))
        .expect("embedded repository config should be readable");
    assert!(!config.contains("[remote "));
    assert!(!project.path.join(".gitmodules").exists());
}

#[test]
fn embedded_history_helper() {
    if env::var_os(HELPER_MODE).as_deref() != Some(std::ffi::OsStr::new("checkpoint")) {
        return;
    }
    let path = PathBuf::from(env::var_os(HELPER_PATH).expect("helper path should be provided"));
    let (root, _lease) = NativeProjectFileSystem::new()
        .acquire(UntrustedProjectPath::new(path))
        .expect("helper should acquire the project lock");
    let store = parchmint_history_git2::Git2HistoryStore::new(root);
    store
        .initialize(parchmint_project_repository::ProjectRootCapability::new(
            0x09,
        ))
        .expect("helper should initialize embedded History");
    checkpoint(
        &store,
        1,
        &ProjectVersion::named("Offline draft"),
        CheckpointCategory::ExplicitSave,
    )
    .expect("helper should create a checkpoint without external Git");
}

fn corrupt_head_object(project: &Path) {
    let head = fs::read_to_string(project.join(".git/HEAD")).expect("HEAD should be readable");
    let reference = head
        .strip_prefix("ref: ")
        .expect("History HEAD should be symbolic")
        .trim();
    let object_id = fs::read_to_string(project.join(".git").join(reference))
        .expect("main reference should be readable");
    let object_id = object_id.trim();
    assert_eq!(object_id.len(), 40, "Git object ID should be SHA-1");
    let object_path = project
        .join(".git/objects")
        .join(&object_id[..2])
        .join(&object_id[2..]);
    make_writable(&object_path);
    fs::write(object_path, b"corrupt object").expect("HEAD object should be corrupted");
}

fn loose_object_count(project: &Path) -> usize {
    fs::read_dir(project.join(".git/objects"))
        .expect("Git object directory should be readable")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().len() == 2)
        .map(|entry| {
            fs::read_dir(entry.path())
                .expect("loose object bucket should be readable")
                .filter_map(Result::ok)
                .filter(|object| object.path().is_file())
                .count()
        })
        .sum()
}

#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)
        .expect("Git object metadata should be readable")
        .permissions();
    permissions.set_mode(permissions.mode() | 0o200);
    fs::set_permissions(path, permissions).expect("Git object should be made writable");
}

#[cfg(unix)]
fn create_directory_symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("directory symlink should be created");
}

#[cfg(windows)]
fn create_directory_symlink(target: &Path, link: &Path) {
    match std::os::windows::fs::symlink_dir(target, link) {
        Ok(()) => {}
        Err(error)
            if error.raw_os_error() == Some(1314)
                || error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            let result = Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "New-Item -ItemType Junction -Path $env:PM_TEST_LINK -Target $env:PM_TEST_TARGET -ErrorAction Stop | Out-Null",
                ])
                .env("PM_TEST_LINK", link)
                .env("PM_TEST_TARGET", target)
                .output()
                .expect("junction helper should start");
            assert!(
                result.status.success(),
                "junction should be created: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        Err(error) => panic!("directory symlink should be created: {error}"),
    }
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)] // Windows has no mode bits to preserve.
fn make_writable(path: &Path) {
    let mut permissions = fs::metadata(path)
        .expect("Git object metadata should be readable")
        .permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).expect("Git object should be made writable");
}
