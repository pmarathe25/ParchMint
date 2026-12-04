mod panel;

use super::*;
use crate::design_tokens::{
    COMPACT_CONTROL_HEIGHT, CONTROL_HEIGHT, SPACING_4, SPACING_8, SPACING_12, SPACING_16,
    SPACING_24, UI_BODY, UI_HEADING,
};
use crate::icons::{Icon, icon_sized};
use crate::project_workspace::ContentState;
use iced::widget::{Column, Row, scrollable, text_editor};
use parchmint_history_api::{CheckpointId, CheckpointOriginals};
use parchmint_ui_api::{
    GitHubChoice, GitHubDeviceAuthorization, GitHubDraft, GitHubRepository, GitHubRepositoryId,
    GitHubRepositoryList, GitHubReview, GitHubSyncStatus,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone)]
pub(super) enum Action {
    Connect,
    Open,
    Manage,
    Close,
    Load,
    Authorize,
    CancelAuthorization,
    VerificationPage,
    BrowserCreation,
    GrantAccess,
    CopyCode,
    Name(String),
    Search(String),
    ShowRepositoryOptions,
    ShowCreation,
    ShowAccess,
    ShowScope,
    ShowConnectionOptions,
    BackToRepositories,
    BackToSync,
    ToggleDrafts,
    CreatePrivate,
    Select(GitHubRepositoryId),
    ConnectSelected,
    Inspect(GitHubRepository),
    Restore(GitHubRepositoryId, Option<CheckpointId>),
    Sync,
    ApplyPrepared,
    ConfirmDisconnect,
    CancelDisconnect,
    Disconnect,
    Review,
    BeginCombinedEdit(String),
    EditCombined(text_editor::Action),
    SaveCombinedEdit,
    Choose(String, String, GitHubChoice),
    Apply(String),
    ViewOriginals(CheckpointId),
    SelectOriginal(CheckpointId),
    CloseAnyway,
}

#[derive(Debug, Clone)]
pub(super) enum JobOutput {
    RepositoryList(GitHubRepositoryList),
    Authorization(GitHubDeviceAuthorization),
    Authorized,
    CreatedButNotConnected(GitHubRepository, String),
    Drafts(GitHubRepository, Vec<GitHubDraft>),
    Opened(PathBuf, Box<NativeProjectOpenResult>),
    Review {
        review: Option<PreparedReview>,
        choice_error: Option<String>,
    },
    Originals(CheckpointOriginals),
    Reconciled(Box<Reconciled>),
    Managed,
    Done,
}

pub(super) type JobResult = Result<JobOutput, String>;

#[derive(Debug, Clone)]
pub(super) struct Reconciled {
    saved: AutosaveTicket,
    projected: BTreeMap<SharedEditorSession, EditorRevision>,
    snapshot: Option<ProjectSnapshot>,
    adopted: bool,
    review: Option<PreparedReview>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct PreparedReview {
    review: GitHubReview,
    chapters: Vec<Option<[Vec<PreparedChapter>; 3]>>,
}

#[derive(Debug, Clone)]
struct PreparedChapter {
    title: String,
    semantic: parchmint_editor_api::SemanticDocument,
    notes: String,
}

fn prepare_review(review: Option<GitHubReview>) -> Option<PreparedReview> {
    review.map(|mut review| {
        let chapters = review
            .items
            .iter_mut()
            .map(|item| {
                item.chapter_versions.take().map(|versions| {
                    versions.map(|chapters| {
                        chapters
                            .into_iter()
                            .filter_map(|chapter| {
                                let session = parchmint_editor_core::EditorCoreSession::open(
                                    parchmint_editor_api::CanonicalDocumentLoad::new(
                                        parchmint_domain::DocumentId::default(),
                                        chapter.html,
                                    ),
                                )
                                .ok()?;
                                Some(PreparedChapter {
                                    title: chapter.title,
                                    semantic: session.prepare_projection().semantic().clone(),
                                    notes: chapter.notes,
                                })
                            })
                            .collect()
                    })
                })
            })
            .collect();
        PreparedReview { review, chapters }
    })
}

fn repository_name_id() -> iced::widget::Id {
    iced::widget::Id::new("github-repository-name")
}

fn repository_matches(repository: &GitHubRepository, query: &str) -> bool {
    query.is_empty() || repository.full_name.to_ascii_lowercase().contains(query)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Connect,
    Open,
    Manage,
    Background,
    Recovery,
    Originals,
    WarnClose,
}

struct CombinedEdit {
    key: String,
    content: text_editor::Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PickerPage {
    #[default]
    Repositories,
    Options,
    Create,
    Access,
    Scope,
    Connection,
}

struct Job {
    id: u64,
    activity: &'static str,
    can_cancel: bool,
}

struct Workflow {
    mode: Mode,
    job: Option<Job>,
    reconciling: bool,
    cancellation: Arc<AtomicBool>,
    repository_list: Option<GitHubRepositoryList>,
    picker_page: PickerPage,
    connect_selection: Option<GitHubRepositoryId>,
    show_drafts: bool,
    authorization: Option<GitHubDeviceAuthorization>,
    selected: Option<(GitHubRepository, Vec<GitHubDraft>)>,
    review: Option<PreparedReview>,
    combined_edit: Option<CombinedEdit>,
    originals: Option<CheckpointOriginals>,
    name: String,
    search: String,
    confirm_disconnect: bool,
    error: Option<String>,
}

impl Workflow {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            job: None,
            reconciling: false,
            cancellation: Arc::new(AtomicBool::new(false)),
            repository_list: None,
            picker_page: PickerPage::Repositories,
            connect_selection: None,
            show_drafts: false,
            authorization: None,
            selected: None,
            review: None,
            combined_edit: None,
            originals: None,
            name: String::new(),
            search: String::new(),
            confirm_disconnect: false,
            error: None,
        }
    }
}

impl Drop for Workflow {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Workflows {
    dialogs: BTreeMap<window::Id, Workflow>,
    jobs: u64,
    close_confirmed: BTreeSet<window::Id>,
}

impl NativeDesktop {
    fn github_ports(&self, window: window::Id) -> Option<ProjectUiPorts> {
        let NativeWindow::Project(state) = self.windows.get(&window)? else {
            return None;
        };
        Some(state.project.project_ui.as_ref()?.ports.clone())
    }

    pub(super) fn github_status(&self, window: window::Id) -> Option<GitHubSyncStatus> {
        let ports = self.github_ports(window)?;
        ports
            .access()
            .ok()?
            .github_sync(|port| port.map(|port| port.status()))
            .ok()?
    }

    fn github_connected_repository(&self, window: window::Id) -> Option<GitHubRepository> {
        let ports = self.github_ports(window)?;
        project_service(&ports, |port| Ok(port.connected_repository()))
            .ok()
            .flatten()
    }

    pub(super) fn request_github_probe(&self, window: window::Id) {
        if let Some(ports) = self.github_ports(window) {
            let _ = project_service(&ports, |port| {
                port.request_background_sync();
                Ok(())
            });
        }
    }

    #[cfg(feature = "interaction-harness")]
    pub(super) fn probe_github_for_tests(&self, window: window::Id) -> Result<(), String> {
        let ports = self.github_ports(window).ok_or("No project is open.")?;
        project_service(&ports, |port| {
            port.probe_for_tests();
            Ok(())
        })
    }

    pub(super) fn github_status_tick(&mut self) -> Task<Message> {
        let windows = self
            .windows
            .keys()
            .copied()
            .filter_map(|window| {
                self.github_adoption_action(window)
                    .map(|action| (window, action))
            })
            .collect::<Vec<_>>();
        let tasks = windows
            .into_iter()
            .map(|(window, action)| {
                self.github
                    .dialogs
                    .insert(window, Workflow::new(Mode::Background));
                self.github_reconcile(window, action)
            })
            .collect::<Vec<_>>();
        Task::batch(tasks)
    }

    fn github_adoption_action(&self, window: window::Id) -> Option<Action> {
        if self.github_has_panel(window)
            || self.project_chooser == Some(window)
            || self.closing_windows.contains(&window)
        {
            return None;
        }
        let action = match self.github_status(window)? {
            GitHubSyncStatus::IncomingChanges => Action::ApplyPrepared,
            GitHubSyncStatus::AutomaticMergeReady => Action::Sync,
            _ => return None,
        };
        matches!(self.windows.get(&window), Some(NativeWindow::Project(state))
            if state.autosave.is_clean() && !state.pointer_down && state.resizing.is_none()
                && can_reconcile(state)
                && state.workspace.as_ref().is_some_and(|workspace|
                    workspace.save().claims_saved()
                        && workspace.modal().is_none()))
        .then_some(action)
    }

    fn github_has_unsaved_edits(&self, window: window::Id) -> bool {
        matches!(self.windows.get(&window), Some(NativeWindow::Project(state))
            if !state.autosave.is_clean()
                || state.workspace.as_ref().is_some_and(|workspace| !workspace.save().claims_saved()))
    }

    pub(super) fn github_blocks_project_input(&self, window: window::Id) -> bool {
        self.github
            .dialogs
            .get(&window)
            .is_some_and(|dialog| dialog.reconciling || dialog.mode == Mode::Recovery)
    }

    pub(super) fn github_is_recovering(&self, window: window::Id) -> bool {
        self.github
            .dialogs
            .get(&window)
            .is_some_and(|dialog| dialog.mode == Mode::Recovery)
    }

    pub(super) fn github_application_errors(&self) -> BTreeMap<String, String> {
        self.github
            .dialogs
            .iter()
            .filter_map(|(window, dialog)| {
                if !matches!(dialog.mode, Mode::Manage | Mode::Originals | Mode::Recovery) {
                    return None;
                }
                let error = dialog.error.as_ref()?;
                Some((format!("github:{window:?}"), error.clone()))
            })
            .collect()
    }

    pub(super) fn github_has_panel(&self, window: window::Id) -> bool {
        self.github.dialogs.contains_key(&window)
    }

    pub(super) fn clear_github_window(&mut self, window: window::Id) {
        self.github.dialogs.remove(&window);
        self.github.close_confirmed.remove(&window);
    }

    pub(super) fn github_warn_close(&mut self, window: window::Id) -> bool {
        if self.github.close_confirmed.remove(&window) {
            return false;
        }
        if self
            .github
            .dialogs
            .get(&window)
            .and_then(|dialog| dialog.job.as_ref())
            .is_some_and(|job| !job.can_cancel)
        {
            return true;
        }
        let status = self.github_status(window);
        if matches!(
            status,
            Some(
                GitHubSyncStatus::SavedOnDevice
                    | GitHubSyncStatus::Syncing
                    | GitHubSyncStatus::IncomingChanges
                    | GitHubSyncStatus::AutomaticMergeReady
                    | GitHubSyncStatus::Paused(_)
                    | GitHubSyncStatus::ReviewRequired { .. }
            )
        ) || status == Some(GitHubSyncStatus::Synced) && self.github_has_unsaved_edits(window)
        {
            self.github
                .dialogs
                .insert(window, Workflow::new(Mode::WarnClose));
            return true;
        }
        false
    }

    fn github_job(
        &mut self,
        window: window::Id,
        activity: &'static str,
        can_cancel: bool,
        work: impl FnOnce() -> JobResult + Send + 'static,
    ) -> Task<Message> {
        let Some(dialog) = self.github.dialogs.get_mut(&window) else {
            return Task::none();
        };
        self.github.jobs += 1;
        let job = self.github.jobs;
        dialog.job = Some(Job {
            id: job,
            activity,
            can_cancel,
        });
        dialog.error = None;
        Task::perform(
            Self::run_blocking_operation("GitHub", work),
            move |result| Message::GitHubFinished(window, job, result),
        )
    }

    pub(super) fn update_github(&mut self, window: window::Id, action: Action) -> Task<Message> {
        if !self.windows.contains_key(&window) {
            return Task::none();
        }
        let callbacks = Arc::clone(&self.callbacks);
        let capability = self
            .capability_for_window(window)
            .unwrap_or(LAUNCHER_CAPABILITY);
        if matches!(action, Action::Connect | Action::Open | Action::Manage) {
            if !callbacks.github_available() || self.github_has_panel(window) {
                return Task::none();
            }
            let mode = match action {
                Action::Connect => Mode::Connect,
                Action::Open => Mode::Open,
                _ => Mode::Manage,
            };
            self.project_chooser = None;
            self.github.dialogs.insert(window, Workflow::new(mode));
            if matches!(mode, Mode::Connect | Mode::Open) {
                return self.update_github(window, Action::Load);
            }
            if mode == Mode::Manage
                && matches!(
                    self.github_status(window),
                    Some(GitHubSyncStatus::ReviewRequired { .. })
                )
            {
                return self.update_github(window, Action::Review);
            }
            return Task::none();
        }
        if let Action::ViewOriginals(checkpoint) = action {
            if self.github_has_panel(window) {
                return Task::none();
            }
            let Some(ports) = self.github_ports(window) else {
                return Task::none();
            };
            self.github
                .dialogs
                .insert(window, Workflow::new(Mode::Originals));
            return self.github_job(window, "Loading originals…", true, move || {
                let originals = ports
                    .access()
                    .map_err(|err| err.to_string())?
                    .history(|history| history.originals(checkpoint))
                    .map_err(|err| err.to_string())?
                    .map_err(|err| err.to_string())?;
                originals
                    .map(JobOutput::Originals)
                    .ok_or_else(|| "Originals are unavailable for this checkpoint.".into())
            });
        }
        let Some(dialog) = self.github.dialogs.get_mut(&window) else {
            return Task::none();
        };
        if matches!(action, Action::Close) {
            if dialog.mode == Mode::Recovery {
                return Task::none();
            } else if dialog.job.is_none() && dialog.combined_edit.is_some() {
                dialog.combined_edit = None;
            } else if dialog.job.as_ref().is_none_or(|job| job.can_cancel) {
                self.github.dialogs.remove(&window);
            }
            return Task::none();
        }
        if matches!(action, Action::CopyCode) {
            return dialog
                .authorization
                .as_ref()
                .map_or_else(Task::none, |authorization| {
                    iced::clipboard::write(authorization.user_code.clone())
                });
        }
        if matches!(action, Action::CancelAuthorization) {
            if dialog.job.as_ref().is_none_or(|job| job.can_cancel) {
                dialog.cancellation.store(true, Ordering::Relaxed);
                dialog.cancellation = Arc::new(AtomicBool::new(false));
                dialog.authorization = None;
                dialog.job = None;
                dialog.error = None;
            }
            return Task::none();
        }
        if dialog.job.is_some() {
            return Task::none();
        }

        match action {
            Action::Load => self.github_job(window, "Loading repositories…", true, move || {
                callbacks
                    .github_repositories()
                    .map(JobOutput::RepositoryList)
            }),
            Action::Authorize => {
                self.github_job(window, "Requesting a sign-in code…", true, move || {
                    callbacks
                        .begin_github_authorization()
                        .map(JobOutput::Authorization)
                })
            }
            Action::VerificationPage => {
                let Some(authorization) = dialog.authorization.clone() else {
                    return Task::none();
                };
                let cancellation = Arc::clone(&dialog.cancellation);
                self.github_job(window, "Waiting for GitHub sign-in…", true, move || {
                    callbacks
                        .open_github_link(capability, authorization.verification_uri.clone())?;
                    callbacks.finish_github_authorization(&authorization, cancellation)?;
                    Ok(JobOutput::Authorized)
                })
            }
            Action::BrowserCreation | Action::GrantAccess => {
                let url = match action {
                    Action::BrowserCreation => {
                        let Some(url) = callbacks.github_creation_url() else {
                            return Task::none();
                        };
                        url
                    }
                    _ => callbacks.github_installation_url(),
                };
                self.github_job(window, "Opening your browser…", true, move || {
                    callbacks.open_github_link(capability, url)?;
                    Ok(JobOutput::Done)
                })
            }
            Action::Name(name) => {
                dialog.name = name;
                Task::none()
            }
            Action::Search(search) => {
                dialog.search = search;
                if let Some(GitHubRepositoryList::Repositories(repositories)) =
                    &dialog.repository_list
                    && let Some(selection) = dialog.connect_selection
                    && !repositories.iter().any(|repository| {
                        repository.id == selection
                            && repository_matches(repository, &dialog.search.trim().to_lowercase())
                    })
                {
                    dialog.connect_selection = None;
                }
                Task::none()
            }
            Action::ShowRepositoryOptions
            | Action::ShowCreation
            | Action::ShowAccess
            | Action::ShowScope
            | Action::ShowConnectionOptions
            | Action::BackToRepositories
            | Action::BackToSync => {
                dialog.picker_page = match action {
                    Action::ShowRepositoryOptions => PickerPage::Options,
                    Action::ShowCreation => PickerPage::Create,
                    Action::ShowAccess => PickerPage::Access,
                    Action::ShowScope => PickerPage::Scope,
                    Action::ShowConnectionOptions => PickerPage::Connection,
                    _ => PickerPage::Repositories,
                };
                dialog.selected = None;
                dialog.show_drafts = false;
                dialog.error = None;
                if dialog.picker_page == PickerPage::Create {
                    return iced::widget::operation::focus(repository_name_id());
                }
                Task::none()
            }
            Action::ToggleDrafts => {
                dialog.show_drafts = !dialog.show_drafts;
                Task::none()
            }
            Action::CreatePrivate => {
                let name = dialog.name.trim().to_owned();
                let Some(ports) = self.github_ports(window) else {
                    return Task::none();
                };
                self.github_job(
                    window,
                    "Creating a private repository…",
                    false,
                    move || {
                        let repository = callbacks.create_github_repository(name)?;
                        Ok(
                            match project_service(&ports, |port| port.connect(repository.id)) {
                                Ok(()) => JobOutput::Managed,
                                Err(error) => JobOutput::CreatedButNotConnected(repository, error),
                            },
                        )
                    },
                )
            }
            Action::Select(repository) => {
                dialog.connect_selection = Some(repository);
                dialog.error = None;
                Task::none()
            }
            Action::ConnectSelected => {
                let Some(repository) = dialog.connect_selection else {
                    return Task::none();
                };
                let Some(ports) = self.github_ports(window) else {
                    return Task::none();
                };
                self.github_job(window, "Connecting repository…", false, move || {
                    project_service(&ports, |port| port.connect(repository))?;
                    Ok(JobOutput::Managed)
                })
            }
            Action::Inspect(repository) => {
                self.github_job(window, "Checking project versions…", true, move || {
                    let drafts = callbacks.github_drafts(repository.id)?;
                    Ok(JobOutput::Drafts(repository, drafts))
                })
            }
            Action::Restore(repository, draft) => {
                self.github_job(window, "Opening project copy…", false, move || {
                    let Some(destination) = callbacks.choose_project_directory(
                        capability,
                        "Choose the Parent Folder for the Project Copy",
                    )?
                    else {
                        return Ok(JobOutput::Done);
                    };
                    let opened =
                        callbacks.open_github_repository(repository, destination.clone(), draft)?;
                    Ok(JobOutput::Opened(destination, Box::new(opened)))
                })
            }
            Action::ConfirmDisconnect | Action::CancelDisconnect => {
                dialog.confirm_disconnect = matches!(action, Action::ConfirmDisconnect);
                dialog.error = None;
                Task::none()
            }
            Action::Sync | Action::ApplyPrepared | Action::Apply(_) => {
                self.github_reconcile(window, action)
            }
            Action::BeginCombinedEdit(key) => {
                if let Some(item) = dialog
                    .review
                    .as_ref()
                    .and_then(|prepared| prepared.review.items.iter().find(|item| item.key == key))
                    && let Some(initial) = item.editable_chapter.as_deref()
                {
                    let initial = match &item.choice {
                        Some(GitHubChoice::EditedChapter(saved)) => saved,
                        _ => initial,
                    };
                    dialog.combined_edit = Some(CombinedEdit {
                        key,
                        content: text_editor::Content::with_text(initial),
                    });
                }
                Task::none()
            }
            Action::EditCombined(action) => {
                if let Some(edit) = dialog.combined_edit.as_mut() {
                    edit.content.perform(action);
                }
                Task::none()
            }
            Action::SaveCombinedEdit => {
                let (Some(edit), Some(review)) =
                    (dialog.combined_edit.as_ref(), dialog.review.as_ref())
                else {
                    return Task::none();
                };
                let action = Action::Choose(
                    review.review.id.clone(),
                    edit.key.clone(),
                    GitHubChoice::EditedChapter(edit.content.text()),
                );
                self.update_github(window, action)
            }
            Action::Disconnect | Action::Review | Action::Choose(..) => {
                let Some(ports) = self.github_ports(window) else {
                    return Task::none();
                };
                let (activity, can_cancel) = match action {
                    Action::Disconnect => ("Disconnecting from GitHub…", false),
                    Action::Review => ("Loading changes for review…", true),
                    _ => ("Saving draft choice…", false),
                };
                self.github_job(window, activity, can_cancel, move || {
                    project_service(&ports, |port| match action {
                        Action::Disconnect => port.disconnect().map(|()| JobOutput::Managed),
                        Action::Review => Ok(JobOutput::Review {
                            review: prepare_review(port.review()?),
                            choice_error: None,
                        }),
                        Action::Choose(id, key, choice) => {
                            let choice_error = port.choose(id, key, choice).err();
                            Ok(JobOutput::Review {
                                review: prepare_review(port.review()?),
                                choice_error,
                            })
                        }
                        _ => unreachable!("only session actions use this worker"),
                    })
                })
            }
            Action::SelectOriginal(checkpoint) => {
                self.github.dialogs.remove(&window);
                self.update_project_surface(
                    window,
                    ProjectSurfaceMessage::Project(ProjectMessage::SelectHistoryOriginal(
                        parchmint_domain::encode_stable_id(checkpoint.as_bytes()),
                    )),
                )
            }
            Action::CloseAnyway => {
                if dialog.mode != Mode::Recovery {
                    self.github.dialogs.remove(&window);
                }
                self.github.close_confirmed.insert(window);
                self.close_window(window)
            }
            _ => Task::none(),
        }
    }

    fn github_reconcile(&mut self, window: window::Id, action: Action) -> Task<Message> {
        let Some(ports) = self.github_ports(window) else {
            return Task::none();
        };
        let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) else {
            return Task::none();
        };
        if !can_reconcile(state) {
            if let Some(dialog) = self.github.dialogs.get_mut(&window) {
                dialog.error = Some("Finish saving your edits, then try GitHub Sync again.".into());
            }
            return Task::none();
        }
        let plans = match Self::projection_plans(state) {
            Ok(plans) => plans,
            Err(error) => {
                if let Some(dialog) = self.github.dialogs.get_mut(&window) {
                    if dialog.mode == Mode::Background {
                        dialog.mode = Mode::Manage;
                    }
                    dialog.error = Some(error);
                }
                return Task::none();
            }
        };
        let adapter = state.project.editor_adapter().cloned();
        let saved = AutosaveTicket {
            dirty_sessions: state.autosave.dirty_sessions.clone(),
        };
        state.autosave.save_in_flight = true;
        let background = self.github.dialogs.get_mut(&window).is_some_and(|dialog| {
            dialog.reconciling = true;
            dialog.mode == Mode::Background
        });
        let activity = match action {
            Action::ApplyPrepared => "Applying saved changes from GitHub…",
            Action::Apply(_) => "Applying review…",
            _ => "Syncing with GitHub…",
        };
        self.github_job(window, activity, false, move || {
            let run = run_projection_sequence(
                &plans,
                |plan| {
                    let adapter = adapter
                        .as_ref()
                        .ok_or("The project editor is unavailable.")?;
                    Self::persist_projection(&ports, adapter, plan)
                },
                || {
                    let access = ports.access().map_err(|error| error.to_string())?;
                    if let Some((handle, _)) = access
                        .persistence(|port| port.request_save_if_changed(ProjectSaveKind::Explicit))
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?
                    {
                        access
                            .persistence(|port| port.await_save(handle))
                            .map_err(|error| error.to_string())?
                            .map_err(|error| error.to_string())?;
                    }
                    let (adopted, review, error) = project_service(&ports, |port| {
                        let before = port.adopted_generation();
                        let result = match action {
                            Action::Sync => port.sync(),
                            Action::ApplyPrepared => port.apply_prepared(),
                            Action::Apply(id) => port.apply_review(id),
                            _ => unreachable!("only sync and apply can reconcile"),
                        };
                        let adopted = port.adopted_generation() != before;
                        if background {
                            return Ok((adopted, None, result.err()));
                        }
                        let review = match port.review() {
                            Ok(review) => Ok(prepare_review(review)),
                            Err(error) => Err(error),
                        };
                        let (review, error) = match review {
                            Ok(review) => (review, result.err()),
                            Err(error) => (None, result.err().or(Some(error))),
                        };
                        Ok((adopted, review, error))
                    })?;
                    let snapshot = access
                        .snapshot(|query| query.snapshot())
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?;
                    Ok::<_, String>((snapshot, adopted, review, error))
                },
            );
            let (snapshot, adopted, review, error) = match run.result {
                Ok((snapshot, adopted, review, error)) => (Some(snapshot), adopted, review, error),
                Err(error) => (None, false, None, Some(error)),
            };
            Ok(JobOutput::Reconciled(Box::new(Reconciled {
                saved,
                projected: run.projected,
                snapshot,
                adopted,
                review,
                error,
            })))
        })
    }

    pub(super) fn finish_github(
        &mut self,
        window: window::Id,
        job: u64,
        result: JobResult,
    ) -> Task<Message> {
        let requires_reopen = matches!(
            self.github_status(window),
            Some(GitHubSyncStatus::RecoveryRequired(_))
        );
        let Some(dialog) = self
            .github
            .dialogs
            .get_mut(&window)
            .filter(|dialog| dialog.job.as_ref().is_some_and(|current| current.id == job))
        else {
            return Task::none();
        };
        dialog.job = None;
        if std::mem::take(&mut dialog.reconciling)
            && let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window)
        {
            state.autosave.save_in_flight = false;
        }
        match result {
            Err(error) => {
                if requires_reopen {
                    dialog.mode = Mode::Recovery;
                } else if dialog.mode == Mode::Background {
                    dialog.mode = Mode::Manage;
                }
                dialog.error = Some(error);
            }
            Ok(JobOutput::RepositoryList(list)) => {
                if let Some(selection) = dialog.connect_selection
                    && !matches!(&list, GitHubRepositoryList::Repositories(repositories)
                        if repositories.iter().any(|repository| repository.id == selection))
                {
                    dialog.connect_selection = None;
                }
                dialog.repository_list = Some(list);
                dialog.picker_page = PickerPage::Repositories;
                dialog.selected = None;
            }
            Ok(JobOutput::Authorization(authorization)) => {
                dialog.authorization = Some(authorization)
            }
            Ok(JobOutput::Authorized) => {
                dialog.authorization = None;
                if dialog.mode == Mode::Manage {
                    dialog.picker_page = PickerPage::Repositories;
                    self.request_github_probe(window);
                } else {
                    dialog.repository_list = None;
                    return self.update_github(window, Action::Load);
                }
            }
            Ok(JobOutput::CreatedButNotConnected(repository, error)) => {
                dialog.connect_selection = Some(repository.id);
                let repositories = match &mut dialog.repository_list {
                    Some(GitHubRepositoryList::Repositories(repositories)) => repositories,
                    _ => unreachable!("creation is available from a loaded repository picker"),
                };
                repositories.retain(|existing| existing.id != repository.id);
                repositories.insert(0, repository);
                dialog.picker_page = PickerPage::Repositories;
                dialog.search.clear();
                dialog.name.clear();
                dialog.error = Some(error);
            }
            Ok(JobOutput::Drafts(repository, drafts)) => {
                dialog.selected = Some((repository, drafts))
            }
            Ok(JobOutput::Review {
                review,
                choice_error,
            }) => {
                let same_inputs = dialog
                    .review
                    .as_ref()
                    .zip(review.as_ref())
                    .is_some_and(|(prior, next)| prior.review.id == next.review.id);
                dialog.review = review;
                if choice_error.is_none() || !same_inputs {
                    dialog.combined_edit = None;
                }
                dialog.error = choice_error;
            }
            Ok(JobOutput::Originals(originals)) => dialog.originals = Some(originals),
            Ok(JobOutput::Managed) => {
                *dialog = Workflow::new(Mode::Manage);
            }
            Ok(JobOutput::Reconciled(completion)) => {
                let Reconciled {
                    saved,
                    projected,
                    snapshot,
                    adopted,
                    review,
                    error,
                } = *completion;
                let background = dialog.mode == Mode::Background;
                if error.is_none() || snapshot.is_some() {
                    *dialog = Workflow::new(Mode::Manage);
                    if !background {
                        dialog.review = review;
                    }
                }
                dialog.error = error;
                if requires_reopen {
                    dialog.mode = Mode::Recovery;
                }
                if background && dialog.error.is_none() && !requires_reopen {
                    self.github.dialogs.remove(&window);
                }
                if let Some(NativeWindow::Project(state)) = self.windows.get_mut(&window) {
                    state.autosave.save_in_flight = false;
                    state.autosave.record_projected(projected);
                    if snapshot.is_some() {
                        state.autosave.finish_save(&saved);
                    }
                    if let Some(snapshot) = snapshot {
                        if adopted {
                            return self.finish_project_effect(
                                window,
                                None,
                                None,
                                Ok(ProjectEffectCompletion::AdoptedSnapshot(Box::new(snapshot))),
                            );
                        }
                        Self::accept_persistence_snapshot(state, snapshot);
                    }
                }
            }
            Ok(JobOutput::Opened(project, opened)) => {
                self.github.dialogs.remove(&window);
                return self.finish_project_open(project, Ok(*opened));
            }
            Ok(JobOutput::Done) => {}
        }
        Task::none()
    }
}

fn can_reconcile(state: &NativeProjectState) -> bool {
    !state.autosave.save_in_flight
        && !state.autosave.recovery_projection_in_flight
        && !state.project_mutations.blocks_close()
        && !state.opaque_mutations.blocks_close()
        && state.deferred_inspector_commits.pending.is_empty()
        && state.workspace.as_ref().is_none_or(|workspace| {
            !workspace.editor().has_pending_scratch()
                && matches!(
                    workspace.content_state(),
                    ContentState::Ready | ContentState::Empty
                )
        })
}

fn project_service<T>(
    ports: &ProjectUiPorts,
    use_port: impl FnOnce(&dyn parchmint_ui_api::ProjectGitHubSyncPort) -> Result<T, String>,
) -> Result<T, String> {
    ports
        .access()
        .map_err(|err| err.to_string())?
        .github_sync(|port| use_port(port.ok_or_else(|| "GitHub Sync is unavailable".to_owned())?))
        .map_err(|err| err.to_string())?
}

impl NativeDesktop {
    pub(super) fn github_status_label(&self, window: window::Id) -> Option<&'static str> {
        let status = self.github_status(window)?;
        if matches!(
            status,
            GitHubSyncStatus::Synced | GitHubSyncStatus::SavedOnDevice
        ) && self.github_has_unsaved_edits(window)
        {
            return Some("Unsaved local changes");
        }
        let label = match status {
            GitHubSyncStatus::Disconnected => return None,
            GitHubSyncStatus::SavedOnDevice => "Saved on this device",
            GitHubSyncStatus::Syncing => "Syncing",
            GitHubSyncStatus::Synced => "Synced",
            GitHubSyncStatus::IncomingChanges => "GitHub update available",
            GitHubSyncStatus::AutomaticMergeReady => "GitHub changes ready to combine",
            GitHubSyncStatus::RecoveryRequired(_) => "Reopen to finish GitHub Sync",
            GitHubSyncStatus::Paused(_) => "GitHub Sync paused",
            GitHubSyncStatus::ReviewRequired { .. } => "Review changes",
        };
        Some(label)
    }
}

#[cfg(all(test, feature = "interaction-harness"))]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeGitHub {
        authorized: AtomicBool,
        fail_list: AtomicBool,
        empty_list: AtomicBool,
        extra_repositories: AtomicBool,
        opened: Mutex<Option<(GitHubRepositoryId, PathBuf, CheckpointId)>>,
    }

    const REPOSITORY: GitHubRepositoryId = GitHubRepositoryId(42);
    const DRAFT: CheckpointId = CheckpointId::from_bytes([17; 16]);

    impl NativeDesktopCallbacks for FakeGitHub {
        fn github_available(&self) -> bool {
            true
        }

        fn github_repositories(&self) -> Result<GitHubRepositoryList, String> {
            if !self.authorized.load(Ordering::Relaxed) {
                return Ok(GitHubRepositoryList::SignInRequired);
            }
            if self.fail_list.load(Ordering::Relaxed) {
                return Err("GitHub could not load repositories.".into());
            }
            if self.empty_list.load(Ordering::Relaxed) {
                return Ok(GitHubRepositoryList::Repositories(Vec::new()));
            }
            let mut repositories = vec![GitHubRepository {
                id: REPOSITORY,
                full_name: "novelist/disposable-draft".into(),
            }];
            if self.extra_repositories.load(Ordering::Relaxed) {
                repositories.extend((43..48).map(|id| GitHubRepository {
                    id: GitHubRepositoryId(id),
                    full_name: format!("novelist/archive-{id}"),
                }));
            }
            Ok(GitHubRepositoryList::Repositories(repositories))
        }

        fn begin_github_authorization(&self) -> Result<GitHubDeviceAuthorization, String> {
            Ok(GitHubDeviceAuthorization {
                user_code: "ABCD-EFGH".into(),
                verification_uri: "https://github.com/login/device".into(),
                request_id: "mock-authorization".into(),
            })
        }

        fn finish_github_authorization(
            &self,
            authorization: &GitHubDeviceAuthorization,
            cancelled: Arc<AtomicBool>,
        ) -> Result<(), String> {
            assert_eq!(authorization.request_id, "mock-authorization");
            assert!(!cancelled.load(Ordering::Relaxed));
            self.authorized.store(true, Ordering::Relaxed);
            Ok(())
        }

        fn open_github_link(&self, _window: WindowCapability, url: String) -> Result<(), String> {
            assert_eq!(url, "https://github.com/login/device");
            Ok(())
        }

        fn github_drafts(
            &self,
            repository: GitHubRepositoryId,
        ) -> Result<Vec<GitHubDraft>, String> {
            assert_eq!(repository, REPOSITORY);
            Ok(vec![GitHubDraft {
                label: "Laptop draft".into(),
                checkpoint: DRAFT,
            }])
        }

        fn open_project(&self, _: PathBuf) -> Result<NativeProjectOpenResult, String> {
            Ok(NativeProjectOpenResult::Locked)
        }

        fn close_project(&self, _: PathBuf) -> Result<(), String> {
            Ok(())
        }

        fn choose_project_directory(
            &self,
            _: WindowCapability,
            _: &'static str,
        ) -> Result<Option<PathBuf>, String> {
            Ok(Some(PathBuf::from("disposable-parent")))
        }

        fn open_github_repository(
            &self,
            repository: GitHubRepositoryId,
            destination: PathBuf,
            draft: Option<CheckpointId>,
        ) -> Result<NativeProjectOpenResult, String> {
            let draft = draft.expect("open the requested draft by its checkpoint identity");
            *self.opened.lock().unwrap() = Some((repository, destination.clone(), draft));
            Ok(NativeProjectOpenResult::Opened(NativeProjectWindow {
                project: destination.join("disposable-draft-copy"),
                window: WindowCapability::new(12, 1),
                session: parchmint_ui_api::ProjectSessionRegistry::new().register(12),
                project_ui: None,
                editor: None,
            }))
        }
    }

    fn launcher(callbacks: Arc<FakeGitHub>) -> NativeDesktopHarness {
        let mut harness = NativeDesktopHarness::boot(NativeDesktopStartup {
            appearance: ResolvedAppearance::Light,
            appearance_mode: AppearanceMode::Light,
            recent_projects: Vec::new(),
            projects: Vec::new(),
            locked_project: None,
            capture: None,
            callbacks,
        })
        .unwrap();
        harness
            .resize(HarnessWindow::Launcher, 900.0, 620.0)
            .unwrap();
        harness
    }

    #[test]
    fn launcher_authorizes_and_recovers_the_selected_draft() {
        let callbacks = Arc::new(FakeGitHub::default());
        callbacks.extra_repositories.store(true, Ordering::Relaxed);
        let mut harness = launcher(callbacks.clone());
        let window = HarnessWindow::Launcher;
        harness.click_text(window, "Open from GitHub").unwrap();
        assert!(!harness.contains_text(window, "What sync includes").unwrap());
        capture(&mut harness, "github-sign-in.png");
        harness.click_text(window, "Sign in to GitHub").unwrap();
        assert!(harness.text_is_visible(window, "ABCD-EFGH").unwrap());
        assert!(
            harness
                .target_is_visible(window, crate::HarnessTarget::GitHubCopyCode)
                .unwrap()
        );
        harness
            .click_target(window, crate::HarnessTarget::GitHubCopyCode)
            .unwrap();
        assert_eq!(harness.take_clipboard_write().as_deref(), Some("ABCD-EFGH"));
        assert!(!harness.contains_text(window, "Device code").unwrap());
        capture(&mut harness, "github-device-code.png");
        harness.resize(window, 600.0, 414.0).unwrap();
        capture(&mut harness, "github-device-code-compact.png");
        harness.hold_completions();
        harness.click_text(window, "Open GitHub").unwrap();
        assert!(
            harness
                .text_is_visible(window, "Waiting for GitHub sign-in…")
                .unwrap()
        );
        assert!(harness.text_is_visible(window, "ABCD-EFGH").unwrap());
        assert!(
            harness
                .target_is_visible(window, crate::HarnessTarget::GitHubCopyCode)
                .unwrap()
        );
        harness
            .click_target(window, crate::HarnessTarget::GitHubCopyCode)
            .unwrap();
        assert_eq!(harness.take_clipboard_write().as_deref(), Some("ABCD-EFGH"));
        capture(&mut harness, "github-awaiting-sign-in.png");
        harness.release_completions(true).unwrap();
        assert!(!harness.contains_text(window, "Sign in to GitHub").unwrap());
        harness
            .type_into(window, "Find a repository", "disposable")
            .unwrap();
        assert!(
            !harness
                .contains_text(window, "novelist/archive-43")
                .unwrap()
        );
        for label in [
            "novelist/disposable-draft",
            "Recover a draft",
            "Recover Laptop draft",
        ] {
            harness.click_text(window, label).unwrap();
        }
        assert!(harness.has_window(HarnessWindow::Project));
        assert_eq!(
            *callbacks.opened.lock().unwrap(),
            Some((REPOSITORY, PathBuf::from("disposable-parent"), DRAFT))
        );
    }

    #[test]
    fn launcher_sign_in_accepts_keyboard_activation_without_leaving_the_dialog() {
        let callbacks = Arc::new(FakeGitHub::default());
        let mut harness = launcher(callbacks);
        let window = HarnessWindow::Launcher;
        harness.click_text(window, "Open from GitHub").unwrap();
        harness.press_shift_key(window, HarnessKey::Tab).unwrap();
        harness.press_key(window, HarnessKey::Enter).unwrap();
        assert!(harness.text_is_visible(window, "ABCD-EFGH").unwrap());
        assert!(!harness.has_window(HarnessWindow::Project));
        harness.press_key(window, HarnessKey::Escape).unwrap();
        assert!(!harness.contains_text(window, "ABCD-EFGH").unwrap());
    }

    fn capture(harness: &mut NativeDesktopHarness, name: &str) {
        if let Some(directory) = std::env::var_os("PARCHMINT_REVIEW_ARTIFACTS") {
            harness
                .snapshot(HarnessWindow::Launcher, PathBuf::from(directory).join(name))
                .unwrap();
        }
    }

    #[test]
    fn repository_discovery_error_after_sign_in_has_one_retry_action() {
        let callbacks = Arc::new(FakeGitHub::default());
        let mut harness = launcher(callbacks.clone());
        let window = HarnessWindow::Launcher;
        harness.click_text(window, "Open from GitHub").unwrap();
        harness.click_text(window, "Sign in to GitHub").unwrap();
        callbacks.fail_list.store(true, Ordering::Relaxed);
        harness.click_text(window, "Open GitHub").unwrap();
        assert!(
            harness
                .text_is_visible(window, "GitHub could not load repositories.")
                .unwrap()
        );
        assert!(harness.text_is_visible(window, "Retry").unwrap());
        for label in [
            "Sign in to GitHub",
            "No private repositories are available to ParchMint.",
            "No repositories match your search.",
        ] {
            assert!(!harness.contains_text(window, label).unwrap());
        }
        callbacks.fail_list.store(false, Ordering::Relaxed);
        harness.click_text(window, "Retry").unwrap();
        assert!(
            harness
                .text_is_visible(window, "novelist/disposable-draft")
                .unwrap()
        );
    }

    #[test]
    fn empty_repository_picker_offers_direct_access_then_refreshes() {
        let callbacks = Arc::new(FakeGitHub::default());
        callbacks.authorized.store(true, Ordering::Relaxed);
        callbacks.empty_list.store(true, Ordering::Relaxed);
        let mut harness = launcher(callbacks.clone());
        let window = HarnessWindow::Launcher;
        harness.click_text(window, "Open from GitHub").unwrap();
        assert!(
            harness
                .text_is_visible(
                    window,
                    "No private repositories are available to ParchMint."
                )
                .unwrap()
        );
        for label in ["Options", "New private repository…", "Sign in to GitHub"] {
            assert!(!harness.contains_text(window, label).unwrap());
        }
        harness.click_text(window, "Grant access…").unwrap();
        assert!(
            harness
                .text_is_visible(window, "Grant repository access")
                .unwrap()
        );
        callbacks.empty_list.store(false, Ordering::Relaxed);
        harness.click_text(window, "Refresh repositories").unwrap();
        assert!(
            harness
                .text_is_visible(window, "novelist/disposable-draft")
                .unwrap()
        );
    }

    #[test]
    fn cancelled_picker_ignores_an_older_repository_result() {
        let callbacks = Arc::new(FakeGitHub::default());
        callbacks.authorized.store(true, Ordering::Relaxed);
        let mut harness = launcher(callbacks.clone());
        let window = HarnessWindow::Launcher;
        harness.hold_completions();
        harness.click_text(window, "Open from GitHub").unwrap();
        harness.click_text(window, "Cancel").unwrap();
        callbacks.authorized.store(false, Ordering::Relaxed);
        harness.click_text(window, "Open from GitHub").unwrap();

        harness.release_completions(true).unwrap();

        assert!(
            harness
                .text_is_visible(window, "Sign in to GitHub")
                .unwrap()
        );
        assert!(
            !harness
                .contains_text(window, "novelist/disposable-draft")
                .unwrap()
        );
    }
}
