use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    time::{SystemTime, UNIX_EPOCH},
};

use parchmint_preferences::{
    AppearanceController, AppearanceMode, ApplicationPreferences, AssistantAuthentication,
    AssistantPreferences, AssistantProvider, FilePreferenceStore, PreferenceCommand,
    PreferenceCoordinator, PreferenceError, PreferenceRevision, PreferenceService, PreferenceStore,
    RecentProject, ResolvedAppearance, ThemeSnapshot,
};

struct TemporaryFile {
    path: PathBuf,
}

#[test]
fn assistant_configuration_is_shared_and_survives_restart() {
    let file = TemporaryFile::new("assistant");
    let store: Arc<dyn PreferenceStore> = Arc::new(FilePreferenceStore::new(file.path()));
    let service = PreferenceCoordinator::new(store);
    let initial = block_on(service.load()).unwrap();
    assert_eq!(initial.values.assistant.model, "gpt-6.1-terra");
    let profile = AssistantPreferences {
        provider: AssistantProvider::OpenAiCompatible,
        model: "local-model".into(),
        endpoint: "http://localhost:8080/v1".into(),
        authentication: AssistantAuthentication::None,
        compatible_function_tools: false,
        compatible_streaming: true,
        credential_reference: None,
        credential_binding: None,
        monthly_budget_cents: 8_000,
        warning_cents: 6_000,
        reset_day: 1,
        ..AssistantPreferences::default()
    };
    block_on(service.update(
        initial.revision,
        PreferenceCommand::SetAssistant(Box::new(profile.clone())),
    ))
    .unwrap();
    let reopened = block_on(FilePreferenceStore::new(file.path()).load()).unwrap();
    assert_eq!(reopened.values.assistant, profile);
}

impl TemporaryFile {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("test clock should be after the Unix epoch")
            .as_nanos();
        Self {
            path: std::env::temp_dir().join(format!("parchmint-preferences-{label}-{nonce}.json")),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[test]
fn full_system_prompts_round_trip_exactly_and_restore_independently() {
    let file = TemporaryFile::new("assistant-system-prompts");
    fs::write(file.path(), br#"{"version":2,"revision":4,"preferences":{"appearance":"Dark","recent_projects":[],"global_dictionary":[]}}"#).unwrap();
    let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(file.path())));
    let current = block_on(service.load()).unwrap();
    assert_eq!(current.values.assistant.ask_system_prompt, None);
    assert_eq!(current.values.assistant.research_system_prompt, None);
    let mut profile = current.values.assistant;
    profile.ask_system_prompt = Some("  Full Ask prompt\nwith deliberate whitespace.\n".into());
    profile.research_system_prompt = Some(String::new());
    let saved = block_on(service.update(
        current.revision,
        PreferenceCommand::SetAssistant(Box::new(profile.clone())),
    ))
    .unwrap();
    assert_eq!(
        block_on(FilePreferenceStore::new(file.path()).load())
            .unwrap()
            .values
            .assistant,
        profile
    );
    profile.ask_system_prompt = None;
    let restored = block_on(service.update(
        saved.revision,
        PreferenceCommand::SetAssistant(Box::new(profile)),
    ))
    .unwrap();
    let reopened = block_on(FilePreferenceStore::new(file.path()).load()).unwrap();
    assert_eq!(reopened, restored);
    assert_eq!(reopened.values.assistant.ask_system_prompt, None);
    assert_eq!(
        reopened.values.assistant.research_system_prompt,
        Some(String::new())
    );
}

#[test]
fn oversized_system_prompts_are_rejected_without_replacing_saved_preferences() {
    let file = TemporaryFile::new("assistant-system-prompt-limit");
    let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(file.path())));
    let current = block_on(service.load()).unwrap();
    let mut profile = current.values.assistant;
    profile.ask_system_prompt =
        Some("é".repeat(parchmint_preferences::MAX_ASSISTANT_SYSTEM_PROMPT_BYTES / 2));
    let saved = block_on(service.update(
        current.revision,
        PreferenceCommand::SetAssistant(Box::new(profile.clone())),
    ))
    .unwrap();
    let original = fs::read(file.path()).unwrap();
    profile.ask_system_prompt.as_mut().unwrap().push('é');
    assert!(matches!(
        block_on(service.update(
            saved.revision,
            PreferenceCommand::SetAssistant(Box::new(profile))
        )),
        Err(PreferenceError::InvalidAssistantSettings(_))
    ));
    assert_eq!(fs::read(file.path()).unwrap(), original);
    let mut values = saved.values.clone();
    values.assistant.research_system_prompt =
        Some("x".repeat(parchmint_preferences::MAX_ASSISTANT_SYSTEM_PROMPT_BYTES + 1));
    assert!(matches!(
        block_on(FilePreferenceStore::new(file.path()).compare_and_save(saved.revision, &values)),
        Err(PreferenceError::InvalidAssistantSettings(_))
    ));
    assert_eq!(block_on(service.load()).unwrap(), saved);
    assert_eq!(fs::read(file.path()).unwrap(), original);
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let parker = Arc::new(ThreadParker {
        thread: std::thread::current(),
    });
    let waker = Waker::from(parker);
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

struct ThreadParker {
    thread: std::thread::Thread,
}

impl Wake for ThreadParker {
    fn wake(self: Arc<Self>) {
        self.thread.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.thread.unpark();
    }
}

#[test]
fn first_appearance_save_creates_missing_configuration_directories() {
    let root = TemporaryFile::new("first-run");
    let directory = root.path().join("parchmint");
    let path = directory.join("preferences.json");
    let service: Arc<dyn PreferenceService> = Arc::new(PreferenceCoordinator::new(Arc::new(
        FilePreferenceStore::new(&path),
    )));
    let controller = AppearanceController::new(Arc::clone(&service));
    let initial = block_on(service.load()).unwrap();
    controller
        .initialize(&initial, ResolvedAppearance::Light)
        .unwrap();
    assert!(
        !root.path().exists(),
        "loading defaults must remain read-only"
    );

    let saved = block_on(controller.set_mode(initial.revision, AppearanceMode::Dark)).unwrap();
    assert_eq!(saved.appearance, ResolvedAppearance::Dark);
    assert_eq!(
        block_on(FilePreferenceStore::new(&path).load())
            .unwrap()
            .values
            .appearance,
        AppearanceMode::Dark,
    );
    fs::remove_file(path).unwrap();
    fs::remove_dir(directory).unwrap();
    fs::remove_dir(root.path()).unwrap();
}

#[test]
fn preference_file_is_versioned_and_round_trips_recent_projects_dictionary_and_appearance() {
    let file = TemporaryFile::new("versioned");
    let store = FilePreferenceStore::new(file.path());
    let values = ApplicationPreferences {
        assistant: Default::default(),
        keybindings: Default::default(),
        ui_zoom_percent: 125,
        reduced_motion: true,
        appearance: AppearanceMode::Dark,
        recent_projects: vec![
            RecentProject::new("Second", "/work/second.parchment", 20),
            RecentProject::new("First", "/work/first.parchment", 10),
        ],
        global_dictionary: ["ParchMint", "reflow"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    };

    let saved = store.compare_and_save(PreferenceRevision::from(0), &values);
    let saved = block_on(saved).expect("first preference save should succeed");
    assert_eq!(saved.revision, PreferenceRevision::from(1));
    assert_eq!(saved.values, values);

    let raw = fs::read_to_string(file.path()).expect("preference file should exist");
    assert!(
        raw.contains("\"version\":2"),
        "storage must carry its schema version"
    );
    assert_eq!(
        block_on(store.load()).expect("versioned preferences should load"),
        saved
    );
}

#[test]
fn version_one_recent_paths_migrate_to_typed_records_and_newest_open_wins() {
    let file = TemporaryFile::new("recent-migration");
    fs::write(
        file.path(),
        br#"{"version":1,"revision":4,"preferences":{"appearance":"Dark","recent_projects":["/work/old-book","/work/other"],"global_dictionary":["ParchMint"]}}"#,
    )
    .expect("legacy preferences should be written");
    let store: Arc<dyn PreferenceStore> = Arc::new(FilePreferenceStore::new(file.path()));
    let service = PreferenceCoordinator::new(store);

    let migrated = block_on(service.load()).expect("version one preferences should migrate");
    assert_eq!(migrated.values.appearance, AppearanceMode::Dark);
    assert_eq!(migrated.values.global_dictionary, ["ParchMint"]);
    assert_eq!(
        migrated.values.recent_projects,
        [
            RecentProject::new("old-book", "/work/old-book", 0),
            RecentProject::new("other", "/work/other", 0),
        ]
    );

    let updated = block_on(service.update(
        migrated.revision,
        PreferenceCommand::AddRecentProject(RecentProject::new("Old Book", "/work/old-book", 99)),
    ))
    .expect("migrated recent project should update in place");
    assert_eq!(
        updated.values.recent_projects,
        [
            RecentProject::new("Old Book", "/work/old-book", 99),
            RecentProject::new("other", "/work/other", 0),
        ]
    );
    assert_eq!(updated.values.appearance, AppearanceMode::Dark);
    assert_eq!(updated.values.global_dictionary, ["ParchMint"]);
}

#[test]
fn stale_revision_is_rejected_without_overwriting_the_newer_preferences() {
    let file = TemporaryFile::new("stale");
    let store = FilePreferenceStore::new(file.path());
    let first = ApplicationPreferences {
        appearance: AppearanceMode::Light,
        ..ApplicationPreferences::default()
    };
    let current = store.compare_and_save(PreferenceRevision::from(0), &first);
    let current = block_on(current).expect("initial save should succeed");

    let mut stale = first.clone();
    stale.appearance = AppearanceMode::Dark;
    assert!(matches!(
        block_on(store.compare_and_save(PreferenceRevision::from(0), &stale)),
        Err(PreferenceError::StaleRevision { expected, actual })
            if expected == PreferenceRevision::from(0) && actual == current.revision
    ));
    assert_eq!(
        block_on(store.load()).expect("newer preferences should remain"),
        current
    );
}

#[test]
fn unreadable_preference_file_is_preserved_for_diagnosis() {
    let file = TemporaryFile::new("unreadable");
    fs::write(file.path(), b"{not valid preference data").expect("fixture should be written");
    let before = fs::read(file.path()).expect("fixture should be readable by the test");
    let store = FilePreferenceStore::new(file.path());

    assert!(matches!(
        block_on(store.load()),
        Err(PreferenceError::UnreadableFile { .. })
    ));
    assert!(matches!(
        block_on(store.compare_and_save(
            PreferenceRevision::from(0),
            &ApplicationPreferences::default(),
        )),
        Err(PreferenceError::UnreadableFile { .. })
    ));
    assert_eq!(
        fs::read(file.path()).expect("unreadable fixture must be preserved"),
        before
    );
}

#[test]
fn coordinator_applies_recent_projects_and_global_dictionary_as_application_changes() {
    let file = TemporaryFile::new("coordinator");
    let store: Arc<dyn PreferenceStore> = Arc::new(FilePreferenceStore::new(file.path()));
    let service = PreferenceCoordinator::new(store);
    let mut changes = service.changes();

    let initial = block_on(service.load()).expect("coordinator should load defaults");
    let recent = block_on(service.update(
        initial.revision,
        PreferenceCommand::AddRecentProject(RecentProject::new("Book", "/work/book.parchment", 17)),
    ))
    .expect("recent project update should succeed");
    let dictionary = block_on(service.update(
        recent.revision,
        PreferenceCommand::AddGlobalDictionaryWord("ParchMint".into()),
    ))
    .expect("global dictionary update should succeed");

    assert_eq!(
        dictionary.values.recent_projects,
        [RecentProject::new("Book", "/work/book.parchment", 17)]
    );
    assert_eq!(dictionary.values.global_dictionary, ["ParchMint"]);
    assert!(dictionary.revision > recent.revision);
    assert_eq!(
        changes
            .next()
            .expect("recent-project update should publish"),
        parchmint_preferences::PreferenceChange { snapshot: recent }
    );
    assert_eq!(
        changes.next().expect("dictionary update should publish"),
        parchmint_preferences::PreferenceChange {
            snapshot: dictionary
        }
    );
}

#[test]
fn recent_project_operations_publish_complete_newest_first_launcher_snapshots() {
    let file = TemporaryFile::new("recent-operations");
    let store: Arc<dyn PreferenceStore> = Arc::new(FilePreferenceStore::new(file.path()));
    let service = PreferenceCoordinator::new(store);
    let mut changes = service.changes();
    let mut current = block_on(service.load()).expect("load defaults");

    for project in [
        RecentProject::new("First", "/work/first.parchment", 10),
        RecentProject::new("Second", "/work/second.parchment", 20),
        RecentProject::new("First renamed", "/work/first.parchment", 30),
    ] {
        current = block_on(service.update(
            current.revision,
            PreferenceCommand::AddRecentProject(project),
        ))
        .expect("recent project operation");
        let published = changes.next().expect("complete launcher snapshot");
        assert_eq!(published.snapshot, current);
    }
    assert_eq!(
        current.values.recent_projects,
        [
            RecentProject::new("First renamed", "/work/first.parchment", 30),
            RecentProject::new("Second", "/work/second.parchment", 20),
        ]
    );

    current = block_on(service.update(
        current.revision,
        PreferenceCommand::RemoveRecentProject("/work/second.parchment".into()),
    ))
    .expect("remove recent project");
    assert_eq!(
        changes.next().expect("removal launcher snapshot").snapshot,
        current
    );
    assert_eq!(
        block_on(service.load())
            .expect("durable recent projects")
            .values
            .recent_projects,
        [RecentProject::new(
            "First renamed",
            "/work/first.parchment",
            30,
        )]
    );
}

#[test]
fn appearance_modes_resolve_and_system_events_publish_snapshots() {
    let file = TemporaryFile::new("appearance");
    let store: Arc<dyn PreferenceStore> = Arc::new(FilePreferenceStore::new(file.path()));
    let service: Arc<dyn PreferenceService> = Arc::new(PreferenceCoordinator::new(store));
    let controller = AppearanceController::new(Arc::clone(&service));
    let snapshot = controller
        .initialize(
            &block_on(service.load()).expect("defaults should load"),
            ResolvedAppearance::Dark,
        )
        .expect("System should resolve from the OS appearance");
    assert_eq!(snapshot.appearance, ResolvedAppearance::Dark);
    let mut changes = controller.changes();

    let light = block_on(controller.set_mode(PreferenceRevision::from(0), AppearanceMode::Light))
        .expect("explicit Light should be accepted");
    assert_eq!(light.appearance, ResolvedAppearance::Light);
    let dark = block_on(controller.set_mode(PreferenceRevision::from(1), AppearanceMode::Dark))
        .expect("explicit Dark should be accepted");
    assert_eq!(dark.appearance, ResolvedAppearance::Dark);
    assert_eq!(changes.next().expect("Light update should publish"), light);
    assert_eq!(changes.next().expect("Dark update should publish"), dark);
    assert!(
        controller
            .system_appearance_changed(ResolvedAppearance::Light)
            .expect("event should be handled")
            .is_none()
    );

    let system = block_on(controller.set_mode(PreferenceRevision::from(2), AppearanceMode::System))
        .expect("System should be accepted");
    assert_eq!(system.appearance, ResolvedAppearance::Light);
    assert_eq!(
        changes.next().expect("System update should publish"),
        system
    );
    let event = controller
        .system_appearance_changed(ResolvedAppearance::Dark)
        .expect("System event should resolve")
        .expect("System event should publish a snapshot");
    assert_eq!(event.appearance, ResolvedAppearance::Dark);
    assert_eq!(event.generation, 5);
    assert_eq!(
        changes
            .next()
            .expect("System event should reach subscribers"),
        event
    );
}

#[test]
fn theme_snapshots_are_numbered_and_applied_to_all_windows_in_stable_id_order() {
    let snapshots = [
        ThemeSnapshot::new(ResolvedAppearance::Light, 4),
        ThemeSnapshot::new(ResolvedAppearance::Dark, 5),
    ];
    let mut applied = Vec::new();
    let windows = [9_u64, 2, 7];
    ThemeSnapshot::apply_to_windows(&snapshots, &windows, |window, snapshot| {
        applied.push((window, snapshot.generation));
    });
    assert_eq!(applied, [(2, 4), (7, 4), (9, 4), (2, 5), (7, 5), (9, 5)]);
}

#[test]
fn application_preferences_do_not_modify_project_state() {
    let file = TemporaryFile::new("application-only");
    let project = TemporaryFile::new("project-state");
    let project_state = b"canonical project state";
    fs::write(project.path(), project_state).expect("project fixture should be written");
    let store = FilePreferenceStore::new(file.path());
    let values = ApplicationPreferences {
        assistant: Default::default(),
        keybindings: Default::default(),
        ui_zoom_percent: 100,
        reduced_motion: true,
        appearance: AppearanceMode::Dark,
        recent_projects: vec![RecentProject::new(
            "Project",
            project.path().display().to_string(),
            1,
        )],
        global_dictionary: vec!["ParchMint".into()],
    };
    block_on(store.compare_and_save(PreferenceRevision::from(0), &values))
        .expect("application preferences should save");

    assert_eq!(
        fs::read(project.path()).expect("preference save must not rewrite a project"),
        project_state
    );
}

#[test]
fn reduced_motion_defaults_for_existing_files_and_persists_through_the_service() {
    let file = TemporaryFile::new("reduced-motion");
    fs::write(file.path(), br#"{"version":2,"revision":4,"preferences":{"appearance":"Dark","recent_projects":[],"global_dictionary":[]}}"#).unwrap();
    let store: Arc<dyn PreferenceStore> = Arc::new(FilePreferenceStore::new(file.path()));
    let service = PreferenceCoordinator::new(store);
    let current = block_on(service.load()).unwrap();
    assert!(!current.values.reduced_motion);
    let saved =
        block_on(service.update(current.revision, PreferenceCommand::SetReducedMotion(true)))
            .unwrap();
    assert!(saved.values.reduced_motion);
    let reopened = block_on(FilePreferenceStore::new(file.path()).load()).unwrap();
    assert_eq!(reopened, saved);
    assert_eq!(reopened.values.appearance, AppearanceMode::Dark);
}

#[test]
fn custom_keybindings_round_trip_and_conflicts_do_not_replace_the_saved_map() {
    use parchmint_preferences::{Keybindings, Shortcut};
    let file = TemporaryFile::new("keybindings");
    let service = PreferenceCoordinator::new(Arc::new(FilePreferenceStore::new(file.path())));
    let current = block_on(service.load()).unwrap();
    assert!(current.values.keybindings.is_empty());
    let primary = if cfg!(target_os = "macos") { 8 } else { 1 };
    let bindings = Keybindings::from([
        ("file.save".into(), Some(Shortcut::new("S", primary | 2))),
        ("format.bold".into(), None),
    ]);
    let saved = block_on(service.update(
        current.revision,
        PreferenceCommand::SetKeybindings(bindings.clone()),
    ))
    .unwrap();
    let reopened = block_on(FilePreferenceStore::new(file.path()).load()).unwrap();
    assert_eq!(reopened.values.keybindings, bindings);
    let mut conflicting = bindings;
    conflicting.insert("file.open".into(), Some(Shortcut::new("S", primary | 2)));
    assert!(matches!(
        block_on(service.update(
            saved.revision,
            PreferenceCommand::SetKeybindings(conflicting)
        )),
        Err(PreferenceError::InvalidKeybindings(_))
    ));
    assert_eq!(
        block_on(FilePreferenceStore::new(file.path()).load()).unwrap(),
        saved
    );
}
