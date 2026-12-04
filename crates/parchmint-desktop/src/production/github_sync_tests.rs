use super::*;
use crate::{ProductionControls, ProductionProjectSession};
use parchmint_platform_api::{ApplicationPathService, ApplicationPaths, AsyncResult};
use parchmint_ui_api::CanonicalProjection;

struct DisposablePaths(ApplicationPaths);

impl ApplicationPathService for DisposablePaths {
    fn application_paths(&self) -> AsyncResult<ApplicationPaths> {
        let paths = self.0.clone();
        Box::pin(async move { Ok(paths) })
    }
}

fn production(session: &dyn ProjectSession) -> &ProductionProjectSession {
    session.as_any().downcast_ref().unwrap()
}

fn open(bootstrap: &DesktopBootstrap, path: &Path) -> Box<dyn ProjectSession> {
    bootstrap
        .project_filesystem
        .open(&RequestedProjectPath::new(path))
        .unwrap()
}

fn edit_chapter(session: &ProductionProjectSession, body: &str) {
    let snapshot = session.ui_snapshot().unwrap();
    let document = &snapshot.documents[0];
    session
        .project_persistence()
        .persist_editor_projection(CanonicalProjection::new(
            document.document_id,
            EditorRevision::from(document.revision.value() + 1),
            body,
            Vec::new(),
            Vec::new(),
            0,
        ))
        .unwrap();
}

fn save(session: &ProductionProjectSession) -> CheckpointId {
    let persistence = session.project_persistence();
    let (handle, _) = persistence
        .request_save(PersistenceSaveKind::Explicit)
        .unwrap();
    persistence.await_save(handle).unwrap().checkpoint
}

#[cfg(feature = "interaction-harness")]
#[test]
fn an_observed_incoming_checkpoint_applies_after_the_remote_goes_offline() {
    use parchmint_ui_api::{
        ProjectSessionAuthority, ProjectSessionCapability, ProjectSessionRegistry, ProjectUiPorts,
    };

    struct SessionAuthority(ProjectSessionRegistry);

    impl ProjectSessionAuthority for SessionAuthority {
        fn is_current(&self, session: ProjectSessionCapability) -> bool {
            self.0.is_current(session)
        }
    }

    let workspace = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let paths = ApplicationPaths::new(
        workspace.path().join("config"),
        workspace.path().join("app-data"),
        workspace.path().join("cache"),
    );
    let app_data = paths.data().join("github-sync");
    let mut platform = NativePlatform::initialize().unwrap();
    platform.application_paths = Arc::new(DisposablePaths(paths));
    let controls = ProductionControls::default();
    let server_path = workspace.path().join("server.git");
    controls
        .set_github_remote(&server_path, "writer/novel".into())
        .unwrap();
    let repository = controls.github_repository().unwrap();
    let remote = HistoryRemote::local_for_tests(&server_path).unwrap();
    let bootstrap = super::super::composition::assemble_with_platform(
        controls.clone(),
        platform,
        Arc::new(super::super::native_callbacks::IcedDesktopDriver),
    )
    .unwrap();
    let ports_for = |session: &dyn ProjectSession| {
        let services = bootstrap
            .project_filesystem
            .ui_services(session)
            .unwrap()
            .unwrap();
        let mut registry = ProjectSessionRegistry::new();
        let session = registry.register(1);
        ProjectUiPorts::new(session, services, Arc::new(SessionAuthority(registry)))
    };
    let peer_path = workspace.path().join("peer");
    {
        let files = FsProjectRepository::native();
        files
            .create(RepositoryCreateProject {
                path: ProjectPath::new(&peer_path),
                manifest: "[project]\ntitle = \"Novel\"\n".into(),
                documents: BTreeMap::new(),
            })
            .unwrap();
    }
    let peer = open(&bootstrap, &peer_path);
    assert!(
        production(peer.as_ref())
            .ui_snapshot()
            .unwrap()
            .documents
            .is_empty()
    );
    // Connecting a clean, empty project establishes its first checkpoint
    // without requiring an editor document.
    ports_for(peer.as_ref())
        .access()
        .unwrap()
        .github_sync(|port| {
            let port = port.unwrap();
            port.connect(repository.id).unwrap();
            assert_eq!(port.connected_repository(), Some(repository.clone()));
        })
        .unwrap();
    let peer = production(peer.as_ref());
    let history = Git2HistoryStore::new(peer.test_root());
    let base = history.tip().unwrap().unwrap();
    let copy_path = workspace.path().join("copy");
    assert_eq!(remote.open_project(&copy_path, None).unwrap(), base);
    bind_downloaded_project(&app_data, &copy_path, repository.clone()).unwrap();
    let copy = open(&bootstrap, &copy_path);
    ports_for(copy.as_ref())
        .access()
        .unwrap()
        .github_sync(|port| assert_eq!(port.unwrap().connected_repository(), Some(repository)))
        .unwrap();
    let copy_project = production(copy.as_ref());
    let copy_binding = local_record_path(
        &app_data,
        copy_project.test_root().checked_path().unwrap(),
        copy_project.project_id(),
        "binding",
    );
    drop(copy);
    write_json(&copy_binding, &serde_json::json!({"repository": 1})).unwrap();
    let copy = open(&bootstrap, &copy_path);
    controls
        .set_github_remote(&server_path, "writer/renamed-novel".into())
        .unwrap();

    peer.project_persistence()
        .create_document(parchmint_application::CreateDocumentWorkflow {
            node: NodeId::from_bytes([23; 16]),
            document: DocumentId::from_bytes([24; 16]),
            parent: NodeId::manuscript_root(),
            index: 0,
            title: "Chapter".into(),
        })
        .unwrap();
    edit_chapter(peer, "<p>Saved checkpoint before disconnect.</p>");
    let incoming = save(peer);
    history
        .publish_remote(&remote, &history.fetch_remote(&remote).unwrap(), incoming)
        .unwrap();
    let ports = ports_for(copy.as_ref());
    ports
        .access()
        .unwrap()
        .github_sync(|port| {
            let port = port.unwrap();
            assert!(port.connected_repository().is_none());
            assert_eq!(port.status(), GitHubSyncStatus::SavedOnDevice);
            port.probe_for_tests();
            assert_eq!(port.status(), GitHubSyncStatus::IncomingChanges);
            fs::rename(&server_path, workspace.path().join("offline.git")).unwrap();
            let repository = controls.github_repository().unwrap();
            assert_eq!(port.connected_repository(), Some(repository.clone()));
            let saved = read_json::<Binding>(&copy_binding).unwrap().unwrap();
            assert_eq!(saved.full_name, Some(repository.full_name));
            port.apply_prepared().unwrap();
            assert_eq!(port.status(), GitHubSyncStatus::Synced);
            assert_eq!(port.adopted_generation(), 1);
            port.disconnect().unwrap();
            assert!(port.connected_repository().is_none());
        })
        .unwrap();
    let copy = production(copy.as_ref());
    assert_eq!(
        Git2HistoryStore::new(copy.test_root()).tip().unwrap(),
        Some(incoming)
    );
    assert!(
        copy.ui_snapshot().unwrap().documents[0]
            .body
            .contains("Saved checkpoint before disconnect.")
    );
}

#[test]
fn typing_after_fetch_starts_blocks_adoption_and_interrupted_ref_update_reopens_exactly() {
    let workspace = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let peer_path = workspace.path().join("peer");
    let current_path = workspace.path().join("current");
    let restarted_path = workspace.path().join("restart");
    let paths = ApplicationPaths::new(
        workspace.path().join("config"),
        workspace.path().join("app-data"),
        workspace.path().join("cache"),
    );
    let app_data = paths.data().join("github-sync");
    let remote =
        HistoryRemote::create_local_for_tests(&workspace.path().join("server.git")).unwrap();
    let mut platform = NativePlatform::initialize().unwrap();
    platform.application_paths = Arc::new(DisposablePaths(paths));
    let bootstrap = super::super::composition::assemble_with_platform(
        ProductionControls::disabled(),
        platform,
        Arc::new(super::super::native_callbacks::IcedDesktopDriver),
    )
    .unwrap();
    let peer = bootstrap
        .project_filesystem
        .create(&NewProjectRequest::new("Novel", &peer_path, None))
        .unwrap();
    let peer = production(peer.as_ref());
    edit_chapter(peer, "<p>Shared beginning.</p>");
    let base = save(peer);
    let peer_history = Git2HistoryStore::new(peer.test_root());
    peer_history
        .publish_remote(&remote, &peer_history.fetch_remote(&remote).unwrap(), base)
        .unwrap();
    remote.open_project(&current_path, None).unwrap();
    remote.open_project(&restarted_path, None).unwrap();
    let current = open(&bootstrap, &current_path);
    let current = production(current.as_ref());
    let persistence = current.project_persistence();
    let before_fetch = persistence.sync_generation().unwrap();

    edit_chapter(peer, "<p>Incoming revision.</p>");
    let incoming = save(peer);
    peer_history
        .publish_remote(
            &remote,
            &peer_history.fetch_remote(&remote).unwrap(),
            incoming,
        )
        .unwrap();

    let current_history = Git2HistoryStore::new(current.test_root());
    current_history.fetch_remote(&remote).unwrap();
    let plan = current_history.sync_snapshot(incoming).unwrap();
    edit_chapter(current, "<p>Typed while fetching.</p>");
    assert!(
        persistence
            .adopt_synced_snapshot(before_fetch, &plan, || {
                panic!("stale adoption must not touch canonical files or their ref");
            })
            .is_err()
    );
    let current_tip = save(current);
    assert_ne!(current_tip, incoming);
    assert!(
        current.ui_snapshot().unwrap().documents[0]
            .body
            .contains("Typed while fetching")
    );

    let restart = open(&bootstrap, &restarted_path);
    let restarting = production(restart.as_ref());
    let root = restarting.test_root();
    let project = restarting.project_id();
    let restarted_history = Git2HistoryStore::new(root.clone());
    let fetched = restarted_history.fetch_remote(&remote).unwrap();
    assert_eq!(
        restarted_history.compare_remote(&fetched).unwrap(),
        HistoryRelation::Adopt {
            expected: Some(base),
            remote: incoming,
        }
    );
    let plan = restarted_history.sync_snapshot(incoming).unwrap();
    restarted_history
        .pin_adoption(Some(base), incoming)
        .unwrap();
    let marker = local_record_path(&app_data, root.checked_path().unwrap(), project, "adoption");
    write_json(&marker, &Adoption::new(Some(base), incoming)).unwrap();
    let writer = FsAtomicWriter::new(NativeAtomicFileOps::new(root.clone()));
    commit_files(&writer, &plan).unwrap();
    assert_eq!(restarted_history.tip().unwrap(), Some(base));
    drop(restart);

    let reopened = open(&bootstrap, &restarted_path);
    let session = production(reopened.as_ref());
    assert!(
        session.ui_snapshot().unwrap().documents[0]
            .body
            .contains("Incoming revision")
    );
    assert_eq!(
        Git2HistoryStore::new(session.test_root()).tip().unwrap(),
        Some(incoming)
    );
    assert!(!marker.exists());
    assert!(
        session
            .project_persistence()
            .request_save_if_changed(PersistenceSaveKind::Explicit)
            .unwrap()
            .is_none()
    );
    drop(reopened);
    let again = open(&bootstrap, &restarted_path);
    assert_eq!(
        Git2HistoryStore::new(production(again.as_ref()).test_root())
            .tip()
            .unwrap(),
        Some(incoming)
    );
}
