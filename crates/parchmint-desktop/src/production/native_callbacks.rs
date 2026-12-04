use super::dependencies::*;
use super::*;
use parchmint_ui_api::{GitHubRepository, GitHubRepositoryId, GitHubRepositoryList};

#[derive(Default)]
pub(super) struct ProductionUiState {
    pub(super) appearance: Option<ResolvedAppearance>,
    projects: BTreeMap<WindowCapability, NativeProjectWindow>,
    locked_project: Option<PathBuf>,
}

pub(super) trait NativeDesktopDriver: Send + Sync {
    fn run(&self, startup: NativeDesktopStartup) -> Result<(), NativeDesktopError>;
}

pub(super) struct IcedDesktopDriver;

impl NativeDesktopDriver for IcedDesktopDriver {
    fn run(&self, startup: NativeDesktopStartup) -> Result<(), NativeDesktopError> {
        run_native_desktop(startup)
    }
}

pub(super) struct ProductionDesktopUi {
    pub(super) state: Mutex<ProductionUiState>,
    pub(super) registry: IcedWindowRegistry,
    pub(super) editor: Arc<EditorIcedAdapter>,
    pub(super) preferences: Arc<dyn PreferenceService>,
    pub(super) appearance: Arc<dyn AppearanceService>,
    pub(super) platform: UiPlatformServices,
    pub(super) controls: ProductionControls,
    pub(super) driver: Arc<dyn NativeDesktopDriver>,
    pub(super) default_workspace: PathBuf,
}

impl DesktopUi for ProductionDesktopUi {
    fn start(&self, startup: DesktopStartup) -> Result<(), DesktopUiError> {
        self.state
            .lock()
            .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?
            .appearance = Some(startup.appearance.appearance);
        Ok(())
    }

    fn project_opened(
        &self,
        project: &RequestedProjectPath,
        window: WindowCapability,
        session: parchmint_ui_api::ProjectSessionCapability,
    ) -> Result<(), DesktopUiError> {
        self.state
            .lock()
            .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?
            .projects
            .insert(
                window,
                NativeProjectWindow {
                    project: project.as_path().to_path_buf(),
                    window,
                    session,
                    project_ui: None,
                    editor: Some(self.editor.clone()),
                },
            );
        self.controls
            .observe(|| ProductionObservation::WindowOpened {
                window,
                session_id: session.session_id(),
                session_generation: session.generation(),
                typed_ports: false,
                native_editor: true,
            });
        Ok(())
    }

    fn project_opened_with_ui(
        &self,
        project: &RequestedProjectPath,
        window: WindowCapability,
        project_ui: ProjectUiProject,
    ) -> Result<(), DesktopUiError> {
        let session = project_ui.session();
        self.state
            .lock()
            .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?
            .projects
            .insert(
                window,
                NativeProjectWindow::typed(
                    project.as_path().to_path_buf(),
                    window,
                    project_ui,
                    self.editor.clone(),
                ),
            );
        self.controls
            .observe(|| ProductionObservation::WindowOpened {
                window,
                session_id: session.session_id(),
                session_generation: session.generation(),
                typed_ports: true,
                native_editor: true,
            });
        Ok(())
    }

    fn focus_window(&self, window: WindowCapability) -> Result<(), DesktopUiError> {
        let known = self
            .state
            .lock()
            .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?
            .projects
            .contains_key(&window);
        if !known {
            return Err(DesktopUiError::new("cannot focus a stale project window"));
        }
        self.controls
            .observe(|| ProductionObservation::WindowFocused(window));
        Ok(())
    }

    fn project_locked(&self, project: &RequestedProjectPath) -> Result<(), DesktopUiError> {
        self.state
            .lock()
            .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?
            .locked_project = Some(project.as_path().to_path_buf());
        self.controls
            .observe(|| ProductionObservation::ProjectLocked {
                path: project.as_path().to_path_buf(),
            });
        Ok(())
    }

    fn retain_window_for_final_save(&self, window: WindowCapability) -> Result<(), DesktopUiError> {
        self.controls
            .observe(|| ProductionObservation::WindowRetained(window));
        Ok(())
    }

    fn project_closed(&self, window: WindowCapability) -> Result<(), DesktopUiError> {
        self.state
            .lock()
            .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?
            .projects
            .remove(&window);
        self.controls
            .observe(|| ProductionObservation::WindowClosed(window));
        Ok(())
    }

    fn final_save_failed(
        &self,
        window: WindowCapability,
        error: &ProjectFilesystemError,
    ) -> Result<(), DesktopUiError> {
        self.controls
            .observe(|| ProductionObservation::FinalSaveFailed {
                window,
                reason: error.to_string(),
            });
        Ok(())
    }

    fn run(&self, runtime: DesktopRuntime) -> Result<parchmint_ui_api::ExitCode, DesktopUiError> {
        self.run_native(runtime, None)
    }

    fn run_with_native_capture(
        &self,
        runtime: DesktopRuntime,
        capture: NativeCaptureRequest,
    ) -> Result<parchmint_ui_api::ExitCode, DesktopUiError> {
        self.run_native(runtime, Some(capture))
    }
}

impl ProductionDesktopUi {
    fn run_native(
        &self,
        runtime: DesktopRuntime,
        capture: Option<NativeCaptureRequest>,
    ) -> Result<parchmint_ui_api::ExitCode, DesktopUiError> {
        let (appearance, projects, locked_project) = {
            let state = self
                .state
                .lock()
                .map_err(|_| DesktopUiError::new("Iced desktop state is unavailable"))?;
            let appearance = state.appearance.ok_or_else(|| {
                DesktopUiError::new("Iced desktop was run before startup completed")
            })?;
            (
                appearance,
                state.projects.values().cloned().collect(),
                state.locked_project.clone(),
            )
        };
        let preferences = block_on(self.preferences.load())
            .map_err(|error| DesktopUiError::new(error.to_string()))?;
        let recent_projects =
            refresh_recent_projects(self.preferences.as_ref()).map_err(DesktopUiError::new)?;
        let appearance_mode = capture
            .as_ref()
            .map_or(preferences.values.appearance, |capture| {
                match capture.appearance {
                    ResolvedAppearance::Light => AppearanceMode::Light,
                    ResolvedAppearance::Dark => AppearanceMode::Dark,
                }
            });
        self.driver
            .run(NativeDesktopStartup {
                appearance: capture
                    .as_ref()
                    .map_or(appearance, |capture| capture.appearance),
                appearance_mode,
                recent_projects,
                projects,
                locked_project,
                capture,
                callbacks: Arc::new(ProductionUiCallbacks {
                    github_authorizations: Default::default(),
                    #[cfg(feature = "interaction-harness")]
                    controls: self.controls.clone(),
                    runtime,
                    default_workspace: self.default_workspace.clone(),
                    registry: self.registry.clone(),
                    editor: self.editor.clone(),
                    preferences: self.preferences.clone(),
                    appearance: self.appearance.clone(),
                    platform: self.platform.clone(),
                }),
            })
            .map_err(|error| DesktopUiError::new(error.to_string()))?;
        Ok(parchmint_ui_api::ExitCode::SUCCESS)
    }
}

struct ProductionUiCallbacks {
    github_authorizations: github_api::Authorizations,
    #[cfg(feature = "interaction-harness")]
    controls: ProductionControls,
    runtime: DesktopRuntime,
    pub(super) registry: IcedWindowRegistry,
    pub(super) editor: Arc<EditorIcedAdapter>,
    default_workspace: PathBuf,
    pub(super) preferences: Arc<dyn PreferenceService>,
    pub(super) appearance: Arc<dyn AppearanceService>,
    pub(super) platform: UiPlatformServices,
}

impl ProductionUiCallbacks {
    fn github_remote(
        &self,
        repository: GitHubRepositoryId,
    ) -> Result<(GitHubRepository, parchmint_history_git2::HistoryRemote), String> {
        #[cfg(feature = "interaction-harness")]
        if let Some(entry) = self.controls.github_repository() {
            let remote = self
                .controls
                .github_remote(repository.0)
                .ok_or("The test remote is unavailable.")?;
            return Ok((entry, remote));
        }
        let (metadata, remote) = github_api::verified_remote(
            self.platform
                .github_credentials
                .as_deref()
                .ok_or("System credential store is unavailable.")?,
            repository.0,
        )?;
        Ok((metadata.into(), remote))
    }
}

impl NativeDesktopCallbacks for ProductionUiCallbacks {
    fn github_drafts(
        &self,
        repository: GitHubRepositoryId,
    ) -> Result<Vec<parchmint_ui_api::GitHubDraft>, String> {
        let (_, remote) = self.github_remote(repository)?;
        match remote.inspect().map_err(|e| e.to_string())? {
            parchmint_history_git2::RemoteHistoryInspection::Empty => {
                Err("This repository is empty. Connect a local project first.".into())
            }
            parchmint_history_git2::RemoteHistoryInspection::Project { main, drafts } => {
                let published = (!drafts.is_empty()).then_some((main, "published draft"));
                Ok(published
                    .into_iter()
                    .chain(drafts.into_iter().map(|id| (id, "draft")))
                    .map(|(checkpoint, label)| {
                        let id = parchmint_domain::encode_stable_id(checkpoint.as_bytes());
                        parchmint_ui_api::GitHubDraft {
                            checkpoint,
                            label: format!("{label} {}", &id[..12]),
                        }
                    })
                    .collect())
            }
        }
    }

    fn open_github_repository(
        &self,
        repository: GitHubRepositoryId,
        parent: PathBuf,
        draft: Option<history::CheckpointId>,
    ) -> Result<NativeProjectOpenResult, String> {
        let (metadata, remote) = self.github_remote(repository)?;
        let (_, repo_name) = metadata
            .full_name
            .split_once('/')
            .ok_or("Invalid GitHub repository name.")?;
        let name = match draft {
            Some(checkpoint) => format!(
                "{repo_name}-draft-{}",
                parchmint_domain::encode_stable_id(checkpoint.as_bytes())
            ),
            None => repo_name.to_owned(),
        };
        let destination = parent.join(name);
        if destination.try_exists().map_err(|e| e.to_string())? {
            return Err("The selected folder already contains this project. Choose another folder or open the existing copy.".into());
        }
        // Stage on the destination volume. A failed fetch or validation leaves
        // the chosen folder free of partially materialized writing projects.
        let staging = tempfile::Builder::new()
            .prefix(".parchmint-download-")
            .tempdir_in(&parent)
            .map_err(|e| format!("Could not stage the project: {e}"))?;
        let downloaded = staging.path().join("project");
        remote
            .open_project(&downloaded, draft)
            .map_err(|e| e.to_string())?;
        if destination.try_exists().map_err(|e| e.to_string())? {
            return Err(
                "Another project now occupies the destination. Choose another folder.".into(),
            );
        }
        fs::rename(&downloaded, &destination)
            .map_err(|e| format!("Could not place the downloaded project: {e}"))?;
        if draft.is_none() {
            let paths = block_on(self.platform.application_paths.application_paths())
                .map_err(|e| e.to_string())?;
            super::github_sync::bind_downloaded_project(
                &paths.data().join("github-sync"),
                &destination,
                metadata,
            )
            .map_err(|e| {
                format!(
                    "The project was downloaded to {}. Open it locally to reconnect: {e}",
                    destination.display()
                )
            })?;
        }
        self.open_project(destination)
    }

    fn github_available(&self) -> bool {
        true
    }

    fn github_repositories(&self) -> Result<GitHubRepositoryList, String> {
        #[cfg(feature = "interaction-harness")]
        if let Some(entry) = self.controls.github_repository() {
            return Ok(GitHubRepositoryList::Repositories(vec![entry]));
        }
        github_api::discover_repositories(
            self.platform
                .github_credentials
                .as_deref()
                .ok_or("System credential store is unavailable.")?,
        )
    }

    fn begin_github_authorization(
        &self,
    ) -> Result<parchmint_ui_api::GitHubDeviceAuthorization, String> {
        self.github_authorizations.begin()
    }

    fn finish_github_authorization(
        &self,
        authorization: &parchmint_ui_api::GitHubDeviceAuthorization,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        self.github_authorizations.finish(
            &authorization.request_id,
            &cancelled,
            self.platform
                .github_credentials
                .as_deref()
                .ok_or("System credential store is unavailable.")?,
        )
    }

    fn open_github_link(&self, window: WindowCapability, url: String) -> Result<(), String> {
        if url != github_api::VERIFY_URL
            && url != github_api::CREATE_URL
            && url != github_api::installation_url()
        {
            return Err("Unknown GitHub link.".into());
        }
        let intent = parchmint_platform_api::ValidatedExternalIntent::https_url(url)
            .map_err(|e| e.to_string())?;
        block_on(self.platform.external_open.open(window, intent))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn github_creation_url(&self) -> Option<String> {
        Some(github_api::CREATE_URL.into())
    }

    fn github_installation_url(&self) -> String {
        github_api::installation_url()
    }

    fn create_github_repository(&self, name: String) -> Result<GitHubRepository, String> {
        let token = github_api::stored_token(
            self.platform
                .github_credentials
                .as_deref()
                .ok_or("System credential store is unavailable.")?,
        )?;
        Ok(github_api::GitHubClient::new()?
            .create_private(&token, &name)?
            .into())
    }

    fn connect_chatgpt_plan(
        &self,
        window: parchmint_platform_api::WindowCapability,
        expected: parchmint_preferences::AssistantPreferences,
        account_key: Option<String>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        super::assistant_config::connect_chatgpt_plan(
            self.preferences.as_ref(),
            &self.platform,
            window,
            expected,
            account_key,
            cancelled,
        )
    }

    fn retry_chatgpt_plan(
        &self,
        expected: parchmint_preferences::AssistantPreferences,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        super::assistant_config::retry_chatgpt_plan(self.preferences.as_ref(), expected)
    }

    fn begin_chatgpt_disconnect(
        &self,
        expected: parchmint_preferences::AssistantPreferences,
    ) -> Result<(), String> {
        // This immediate local try-lock must precede UI cancellation and the
        // in-memory gate, so a nonowner instance changes nothing on failure.
        super::assistant_config::require_chatgpt_process(&self.platform)?;
        super::assistant_config::begin_chatgpt_disconnect(&expected)
    }

    fn disconnect_chatgpt_plan(
        &self,
        expected: parchmint_preferences::AssistantPreferences,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        super::assistant_config::disconnect_chatgpt_plan(
            self.preferences.as_ref(),
            &self.platform,
            expected,
        )
    }

    fn assistant_preferences(&self) -> parchmint_preferences::AssistantPreferences {
        let mut profile = block_on(self.preferences.load())
            .map_or_else(|_| Default::default(), |snapshot| snapshot.values.assistant);
        if let Some(reference) = profile.credential_reference.as_deref()
            && reference.starts_with("session_")
            && !self
                .platform
                .session_credentials
                .as_ref()
                .is_some_and(|store| store.read(reference).is_ok_and(|value| value.is_some()))
        {
            profile.credential_reference = None;
            profile.credential_binding = None;
        }
        profile
    }

    fn configure_assistant(
        &self,
        profile: parchmint_preferences::AssistantPreferences,
        key: parchmint_ui_iced::AssistantSecretDraft,
        session_only: bool,
        remove_key: bool,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        super::assistant_config::configure(
            self.preferences.as_ref(),
            &self.platform,
            profile,
            key.expose(),
            session_only,
            remove_key,
        )
    }

    fn assistant_models(
        &self,
        profile: parchmint_preferences::AssistantPreferences,
    ) -> Result<Vec<String>, String> {
        let provider = super::assistant_config::provider(&profile)?;
        let access = super::assistant_config::plan_access_ticket(&profile)
            .map_err(|error| error.to_string())?;
        let credential = super::assistant_config::read_credential(
            &self.platform,
            &profile,
            &provider.credential_binding(),
        )?;
        if profile.authentication != parchmint_preferences::AssistantAuthentication::None
            && credential.is_none()
        {
            return Err(if profile.authentication
                == parchmint_preferences::AssistantAuthentication::ChatGptPlan
            {
                "Continue with ChatGPT to connect your plan in Settings"
            } else {
                "Set up an API key in Settings"
            }
            .into());
        }
        let secret = parchmint_assistant_api::SecretString::new(
            credential.as_ref().map_or("", |value| value.expose()),
        );
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        super::assistant_config::validate_plan_access(access.as_ref())
            .map_err(|error| error.to_string())?;
        let models = provider
            .list_assistant_models(&secret, &cancelled)
            .map_err(|_| {
                "Could not load models. Check and save your provider connection in Settings, then reopen the model picker."
                    .to_owned()
            })?
            .into_iter()
            .map(|model| model.id)
            .collect::<Vec<_>>();
        Ok(models)
    }

    fn choose_assistant_model(
        &self,
        expected: parchmint_preferences::AssistantPreferences,
        model: String,
    ) -> Result<parchmint_preferences::AssistantPreferences, String> {
        super::assistant_config::choose_model(self.preferences.as_ref(), expected, model)
    }

    fn preference_changes(&self) -> Option<parchmint_editor_api::EventStream<PreferenceChange>> {
        Some(self.preferences.changes())
    }

    fn open_project(&self, project: PathBuf) -> Result<NativeProjectOpenResult, String> {
        let result = self
            .runtime
            .open_project(project.clone())
            .map_err(|error| error.to_string())?;
        Ok(match result {
            crate::OpenProjectResult::Opened { window, session } => {
                let project_ui = self
                    .runtime
                    .project_ui(session)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "production project UI ports are unavailable".to_owned())?;
                NativeProjectOpenResult::Opened(NativeProjectWindow::typed(
                    project,
                    window,
                    project_ui,
                    self.editor.clone(),
                ))
            }
            crate::OpenProjectResult::Focused(window) => NativeProjectOpenResult::Focused(window),
            crate::OpenProjectResult::Locked => NativeProjectOpenResult::Locked,
        })
    }

    fn close_project(&self, project: PathBuf) -> Result<(), String> {
        let request = self
            .runtime
            .begin_final_save(&project)
            .map_err(|error| error.to_string())?;
        match self
            .runtime
            .resolve_final_save(request, Ok(()))
            .map_err(|error| error.to_string())?
        {
            crate::FinalSaveResolution::Closed(_) => Ok(()),
            crate::FinalSaveResolution::SaveFailed => {
                Err(format!("final save failed for {}", project.display()))
            }
            crate::FinalSaveResolution::IgnoredStale => {
                Err(format!("project window is stale: {}", project.display()))
            }
        }
    }

    fn close_clean_project(&self, project: PathBuf) -> Result<(), String> {
        self.runtime
            .close_clean_project(&project)
            .map_err(|error| error.to_string())
    }

    fn create_project(
        &self,
        request: NativeNewProjectRequest,
    ) -> Result<NativeProjectOpenResult, String> {
        let project = request.destination.clone();
        let result = self
            .runtime
            .create_project(NewProjectRequest::new(
                request.title,
                request.destination,
                request.author,
            ))
            .map_err(|error| error.to_string())?;
        Ok(match result {
            crate::OpenProjectResult::Opened { window, session } => {
                let project_ui = self
                    .runtime
                    .project_ui(session)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "production project UI ports are unavailable".to_owned())?;
                NativeProjectOpenResult::Opened(NativeProjectWindow::typed(
                    project,
                    window,
                    project_ui,
                    self.editor.clone(),
                ))
            }
            crate::OpenProjectResult::Focused(window) => NativeProjectOpenResult::Focused(window),
            crate::OpenProjectResult::Locked => NativeProjectOpenResult::Locked,
        })
    }

    fn choose_project_directory(
        &self,
        window: WindowCapability,
        title: &'static str,
    ) -> Result<Option<PathBuf>, String> {
        block_on(self.platform.dialogs.choose_path(
            window,
            PathDialog {
                kind: PathDialogKind::OpenDirectory,
                title: Some(title.to_owned()),
            },
        ))
        .map_err(|error| error.to_string())
        .map(|result| {
            result
                .into_value()
                .map(|selection| selection.as_path().to_path_buf())
        })
    }

    fn default_workspace(&self) -> Option<PathBuf> {
        Some(self.default_workspace.clone())
    }

    fn open_default_workspace(&self) -> Result<NativeProjectOpenResult, String> {
        if self.default_workspace.exists() {
            self.open_project(self.default_workspace.clone())
        } else {
            self.create_project(NativeNewProjectRequest {
                title: "My Writing".into(),
                destination: self.default_workspace.clone(),
                author: None,
            })
        }
    }

    fn resume_last_project(&self) -> bool {
        true
    }

    fn recent_projects(&self) -> Result<Option<Vec<parchmint_preferences::RecentProject>>, String> {
        refresh_recent_projects(self.preferences.as_ref()).map(Some)
    }

    fn keybindings(&self) -> parchmint_preferences::Keybindings {
        block_on(self.preferences.load()).map_or_else(
            |_| Default::default(),
            |snapshot| snapshot.values.keybindings,
        )
    }
    fn set_keybindings(&self, bindings: parchmint_preferences::Keybindings) -> Result<(), String> {
        parchmint_preferences::validate_keybindings(&bindings)?;
        let current = block_on(self.preferences.load()).map_err(|error| error.to_string())?;
        block_on(self.preferences.update(
            current.revision,
            parchmint_preferences::PreferenceCommand::SetKeybindings(bindings),
        ))
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn ui_zoom_percent(&self) -> u16 {
        block_on(self.preferences.load()).map_or(100, |snapshot| {
            snapshot.values.ui_zoom_percent.clamp(75, 150)
        })
    }

    fn set_ui_zoom(&self, value: u16) -> Result<(), String> {
        let current = block_on(self.preferences.load()).map_err(|error| error.to_string())?;
        block_on(self.preferences.update(
            current.revision,
            parchmint_preferences::PreferenceCommand::SetUiZoom(value),
        ))
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn reduced_motion(&self) -> bool {
        block_on(self.preferences.load()).is_ok_and(|snapshot| snapshot.values.reduced_motion)
    }

    fn set_reduced_motion(&self, value: bool) -> Result<(), String> {
        let current = block_on(self.preferences.load()).map_err(|error| error.to_string())?;
        block_on(self.preferences.update(
            current.revision,
            parchmint_preferences::PreferenceCommand::SetReducedMotion(value),
        ))
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn set_appearance(&self, mode: AppearanceMode) -> Result<ResolvedAppearance, String> {
        if mode == AppearanceMode::System {
            let system = block_on(self.platform.system_appearance.current_appearance())
                .map(resolved_appearance)
                .map_err(|error| error.to_string())?;
            self.appearance
                .system_appearance_changed(system)
                .map_err(|error| error.to_string())?;
        }
        let current = block_on(self.preferences.load()).map_err(|error| error.to_string())?;
        block_on(self.appearance.set_mode(current.revision, mode))
            .map(|snapshot| snapshot.appearance)
            .map_err(|error| error.to_string())
    }

    fn system_appearance_changed(
        &self,
        appearance: ResolvedAppearance,
    ) -> Result<Option<ResolvedAppearance>, String> {
        self.appearance
            .system_appearance_changed(appearance)
            .map(|snapshot| snapshot.map(|snapshot| snapshot.appearance))
            .map_err(|error| error.to_string())
    }

    fn project_window_created(&self, window: WindowCapability) {
        self.registry.register_window(window);
    }

    fn project_window_destroyed(&self, window: WindowCapability) {
        self.registry.close_window(window);
    }
}

fn refresh_recent_projects(
    preferences: &dyn PreferenceService,
) -> Result<Vec<parchmint_preferences::RecentProject>, String> {
    let mut current = block_on(preferences.load()).map_err(|error| error.to_string())?;
    let missing = current.values.recent_projects.iter().filter(|project| {
        matches!(std::fs::metadata(&project.path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    }).map(|project| project.path.clone()).collect::<Vec<_>>();
    for path in missing {
        current = block_on(preferences.update(
            current.revision,
            parchmint_preferences::PreferenceCommand::RemoveRecentProject(path),
        ))
        .map_err(|error| error.to_string())?;
    }
    Ok(current.values.recent_projects)
}
